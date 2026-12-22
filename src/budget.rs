//! Monthly spend cap.
//!
//! Before agents run, this month's spend is worked out:
//! - DeepInfra: the larger of its billing API's month total and what this
//!   program recorded itself (the API total can lag behind).
//! - Kagi: its API reports no usage, so this program counts its own calls at
//!   the configured prices.
//!
//! During a run, every Kagi call and every model reply that reports its cost
//! is counted against what is left, and the run stops when it runs out.
//! With a cap set, failing to read DeepInfra's spend stops agents from running
//! (fail closed). This is a client-side guard: also set the server-side caps
//! DeepInfra (per API key) and Kagi (dashboard) offer.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::Deserialize;

use crate::config::{Budget, Config, Secret};
use crate::db::Db;
use crate::fetch::host_of;

pub const DEEPINFRA: &str = "deepinfra";
pub const KAGI: &str = "kagi";
const DEEPINFRA_HOST: &str = "api.deepinfra.com";

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub provider: &'static str,
    pub usd: f64,
    pub note: String,
}

/// Spend during this process, against what was left of the cap when it started.
#[derive(Debug)]
pub struct Meter {
    /// USD left this month when the process started. `None`: no cap.
    remaining: Option<f64>,
    entries: Mutex<Vec<Entry>>,
    /// How many entries have been written to the ledger.
    flushed: Mutex<usize>,
}

impl Meter {
    pub fn unlimited() -> Arc<Meter> {
        Arc::new(Meter {
            remaining: None,
            entries: Mutex::new(Vec::new()),
            flushed: Mutex::new(0),
        })
    }

    pub fn with_remaining(usd: f64) -> Arc<Meter> {
        Arc::new(Meter {
            remaining: Some(usd),
            entries: Mutex::new(Vec::new()),
            flushed: Mutex::new(0),
        })
    }

    pub fn add(&self, provider: &'static str, usd: f64, note: impl Into<String>) {
        if usd.is_finite() && usd > 0.0 {
            self.entries.lock().unwrap().push(Entry {
                provider,
                usd,
                note: note.into(),
            });
        }
    }

    /// USD recorded so far by this process, written to the ledger or not.
    pub fn used(&self) -> f64 {
        self.entries.lock().unwrap().iter().map(|e| e.usd).sum()
    }

    /// USD still available, or `None` without a cap.
    pub fn left(&self) -> Option<f64> {
        self.remaining.map(|r| r - self.used())
    }

    pub fn exhausted(&self) -> bool {
        self.left().is_some_and(|l| l <= 0.0)
    }

    /// Writes entries not yet in the database ledger. They keep counting
    /// against this process's remaining budget.
    pub fn flush(&self, db: &Db, now: i64) -> Result<()> {
        let entries = self.entries.lock().unwrap();
        let mut flushed = self.flushed.lock().unwrap();
        for e in &entries[*flushed..] {
            db.record_spend(now, e.provider, e.usd, &e.note)?;
            *flushed += 1;
        }
        Ok(())
    }
}

/// Prices for Kagi calls, from the config (zero without a budget).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct KagiPrices {
    pub per_search: f64,
    pub per_page: f64,
}

impl KagiPrices {
    pub fn from_config(budget: Option<&Budget>) -> KagiPrices {
        budget.map_or_else(KagiPrices::default, |b| KagiPrices {
            per_search: b.kagi_usd_per_search.unwrap_or(0.0),
            per_page: b.kagi_usd_per_page.unwrap_or(0.0),
        })
    }
}

/// Unix seconds at the start of the current calendar month, UTC.
pub fn month_start(now: i64) -> i64 {
    Timestamp::from_second(now)
        .ok()
        .and_then(|t| {
            t.to_zoned_datetime(TimeZone::UTC)
                .date()
                .first_of_month()
                .to_zoned_datetime(TimeZone::UTC)
                .ok()
        })
        .map_or(0, |z| z.timestamp().as_second())
}

#[derive(Deserialize)]
struct UsageOut {
    months: Vec<UsageMonth>,
}

#[derive(Deserialize)]
struct UsageMonth {
    /// Cents.
    total_cost: i64,
}

pub fn parse_deepinfra_usage(body: &[u8]) -> Result<f64> {
    let usage: UsageOut = serde_json::from_slice(body)
        .map_err(|_| anyhow!("unexpected DeepInfra billing response"))?;
    Ok(usage.months.iter().map(|m| m.total_cost).sum::<i64>() as f64 / 100.0)
}

/// This month's DeepInfra spend in USD, from its billing API. The key needs
/// the `billing:read` scope.
pub async fn deepinfra_month_usd(key: &Secret) -> Result<f64> {
    let mut auth = HeaderValue::from_str(&format!("Bearer {}", key.expose()))
        .map_err(|_| anyhow!("DeepInfra key contains characters not allowed in a header"))?;
    auth.set_sensitive(true);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let response = client
        .get(format!(
            "https://{DEEPINFRA_HOST}/payment/usage?from=current"
        ))
        .header(AUTHORIZATION, auth)
        .send()
        .await
        .map_err(|e| anyhow!("DeepInfra billing request failed: {}", e.without_url()))?;
    let status = response.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        bail!(
            "DeepInfra refused the billing query (HTTP {status}); the key needs the billing:read \
             scope, or set llm.billing_api_key to a key that has it"
        );
    }
    if !status.is_success() {
        bail!("DeepInfra billing API answered HTTP {status}");
    }
    let body = response.bytes().await.map_err(|e| {
        anyhow!(
            "reading DeepInfra billing response failed: {}",
            e.without_url()
        )
    })?;
    parse_deepinfra_usage(&body)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Status {
    pub cap: f64,
    pub deepinfra_api: Option<f64>,
    pub deepinfra_recorded: f64,
    pub kagi_recorded: f64,
}

impl Status {
    pub fn spent(&self) -> f64 {
        self.deepinfra_api
            .unwrap_or(0.0)
            .max(self.deepinfra_recorded)
            + self.kagi_recorded
    }
}

pub enum Gate {
    Open(Arc<Meter>),
    /// The cap is reached: skip agents. Carries the status for the notice.
    CapReached(Status),
}

/// Decides whether agents may run. `deepinfra_api` is `None` when the LLM is
/// not DeepInfra, so there is no billing API to ask.
pub fn decide(budget: &Budget, status: Status) -> Gate {
    let left = budget.monthly_usd - status.spent();
    if left < budget.reserve_usd {
        Gate::CapReached(status)
    } else {
        Gate::Open(Meter::with_remaining(left))
    }
}

pub fn uses_deepinfra(config: &Config) -> bool {
    host_of(&config.llm.base_url).as_deref() == Some(DEEPINFRA_HOST)
}

/// Reads this month's spend. Fails if DeepInfra's billing API cannot be read.
pub async fn status(config: &Config, budget: &Budget, db: &Db, now: i64) -> Result<Status> {
    let since = month_start(now);
    let deepinfra_api = if uses_deepinfra(config) {
        let key = config
            .llm
            .billing_api_key
            .as_ref()
            .unwrap_or(&config.llm.api_key);
        Some(deepinfra_month_usd(key).await?)
    } else {
        None
    };
    Ok(Status {
        cap: budget.monthly_usd,
        deepinfra_api,
        deepinfra_recorded: db.spend_since(DEEPINFRA, since)?,
        kagi_recorded: db.spend_since(KAGI, since)?,
    })
}

/// The gate for this process: open without a cap, otherwise per this month's spend.
pub async fn gate(config: &Config, db: &Db, now: i64) -> Result<Gate> {
    match &config.budget {
        None => Ok(Gate::Open(Meter::unlimited())),
        Some(budget) => {
            let status = status(config, budget, db, now).await.map_err(|e| {
                e.context("cannot check the monthly spend cap; agents will not run")
            })?;
            Ok(decide(budget, status))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(cap: f64) -> Budget {
        Budget {
            monthly_usd: cap,
            reserve_usd: 0.25,
            kagi_usd_per_search: Some(0.012),
            kagi_usd_per_page: Some(0.004),
        }
    }

    fn status(api: Option<f64>, recorded: f64, kagi: f64) -> Status {
        Status {
            cap: 10.0,
            deepinfra_api: api,
            deepinfra_recorded: recorded,
            kagi_recorded: kagi,
        }
    }

    #[test]
    fn month_start_is_first_of_month_utc() {
        let t = crate::clock::parse_rfc3339("2026-12-21T15:30:00Z").unwrap();
        let start = month_start(t);
        assert_eq!(
            crate::clock::format(start, "%Y-%m-%d %H:%M:%S").unwrap(),
            "2026-12-01 00:00:00"
        );
    }

    #[test]
    fn uses_the_larger_deepinfra_figure_plus_kagi() {
        assert_eq!(status(Some(3.0), 4.0, 1.0).spent(), 5.0);
        assert_eq!(status(Some(6.0), 4.0, 1.0).spent(), 7.0);
        assert_eq!(status(None, 4.0, 1.0).spent(), 5.0);
    }

    #[test]
    fn closes_within_the_reserve_of_the_cap() {
        assert!(matches!(
            decide(&budget(10.0), status(Some(9.0), 0.0, 0.0)),
            Gate::Open(_)
        ));
        assert!(matches!(
            decide(&budget(10.0), status(Some(9.8), 0.0, 0.0)),
            Gate::CapReached(_)
        ));
        assert!(matches!(
            decide(&budget(10.0), status(Some(12.0), 0.0, 0.0)),
            Gate::CapReached(_)
        ));
        match decide(&budget(10.0), status(Some(4.0), 0.0, 1.0)) {
            Gate::Open(meter) => assert_eq!(meter.left(), Some(5.0)),
            Gate::CapReached(_) => panic!("should be open"),
        }
    }

    #[test]
    fn meter_counts_entries_and_flushes_to_ledger() {
        let db = Db::open_in_memory().unwrap();
        let meter = Meter::with_remaining(0.03);
        meter.add(KAGI, 0.012, "search");
        meter.add(KAGI, f64::NAN, "ignored");
        meter.add(KAGI, -1.0, "ignored");
        assert!(!meter.exhausted());
        meter.flush(&db, 100).unwrap();
        meter.flush(&db, 100).unwrap();
        assert!(
            (db.spend_since(KAGI, 0).unwrap() - 0.012).abs() < 1e-9,
            "flushed once"
        );
        // Flushed spend still counts against this process.
        meter.add(KAGI, 0.012, "search");
        meter.add(KAGI, 0.012, "search");
        assert!(meter.exhausted());
        assert!(!Meter::unlimited().exhausted());
    }

    #[test]
    fn parses_deepinfra_usage_in_cents() {
        let body = br#"{"months":[{"period":"2026.12","interval":{"fr":0,"to":1},"items":[],
            "total_cost":1234,"invoice_id":"NOT_FINAL"}],"initial_month":"2026.01"}"#;
        assert_eq!(parse_deepinfra_usage(body).unwrap(), 12.34);
        assert!(parse_deepinfra_usage(b"{}").is_err());
    }
}
