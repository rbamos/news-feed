//! Schedules in plain words: "daily 07:00", "weekdays 08:30", "weekly mon 09:00",
//! "every 6h", "every 2d". Times are in the configured timezone.
//!
//! The systemd timer runs news-feed hourly; each run does whatever is due.

use std::fmt;

use anyhow::{Result, bail};
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Weekday};
use jiff::tz::TimeZone;
use serde::Deserialize;

/// Slack for "every" rules, so a timer that fires a little early still counts.
const EARLY_SLACK_SECS: i64 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Days {
    Every,
    Weekdays,
    On(Weekday),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// At a time of day, on some days.
    At { days: Days, hour: i8, minute: i8 },
    /// At most once per this many seconds.
    Every { seconds: i64 },
}

/// One or more rules; due when any of them is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule(pub Vec<Rule>);

fn parse_time(text: &str) -> Result<(i8, i8)> {
    let (h, m) = text
        .split_once(':')
        .ok_or_else(|| anyhow::anyhow!("expected a time like 07:30, got {text:?}"))?;
    let (h, m): (i8, i8) = (h.parse()?, m.parse()?);
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        bail!("{text:?} is not a time of day");
    }
    Ok((h, m))
}

fn parse_weekday(text: &str) -> Result<Weekday> {
    Ok(match text.get(..3).unwrap_or(text) {
        "mon" => Weekday::Monday,
        "tue" => Weekday::Tuesday,
        "wed" => Weekday::Wednesday,
        "thu" => Weekday::Thursday,
        "fri" => Weekday::Friday,
        "sat" => Weekday::Saturday,
        "sun" => Weekday::Sunday,
        _ => bail!("{text:?} is not a day of the week"),
    })
}

impl Rule {
    pub fn parse(text: &str) -> Result<Rule> {
        let lower = text.trim().to_ascii_lowercase();
        let words: Vec<&str> = lower.split_whitespace().collect();
        let rule = match words.as_slice() {
            ["daily", time] => {
                let (hour, minute) = parse_time(time)?;
                Rule::At {
                    days: Days::Every,
                    hour,
                    minute,
                }
            }
            ["weekdays", time] => {
                let (hour, minute) = parse_time(time)?;
                Rule::At {
                    days: Days::Weekdays,
                    hour,
                    minute,
                }
            }
            ["weekly", day, time] => {
                let (hour, minute) = parse_time(time)?;
                Rule::At {
                    days: Days::On(parse_weekday(day)?),
                    hour,
                    minute,
                }
            }
            ["every", amount] => {
                let (number, unit) = amount.split_at(amount.len().saturating_sub(1));
                let n: i64 = number.parse().map_err(|_| {
                    anyhow::anyhow!("expected something like \"every 6h\", got {text:?}")
                })?;
                let seconds = match unit {
                    "h" => n * 3_600,
                    "d" => n * 86_400,
                    _ => bail!("use h or d in {text:?}, e.g. \"every 6h\""),
                };
                if seconds < 3_600 {
                    bail!("{text:?}: the shortest interval is 1h");
                }
                Rule::Every { seconds }
            }
            _ => bail!(
                "cannot read schedule {text:?}; use \"daily 07:00\", \"weekdays 08:30\", \
                 \"weekly mon 09:00\" or \"every 6h\""
            ),
        };
        Ok(rule)
    }

    fn matches(days: Days, weekday: Weekday) -> bool {
        match days {
            Days::Every => true,
            Days::Weekdays => !matches!(weekday, Weekday::Saturday | Weekday::Sunday),
            Days::On(d) => d == weekday,
        }
    }

    /// The most recent scheduled time at or before `now`.
    fn last_occurrence(&self, now: Timestamp, tz: &TimeZone) -> Option<Timestamp> {
        let Rule::At { days, hour, minute } = *self else {
            return None;
        };
        let mut date: Date = tz.to_datetime(now).date();
        for _ in 0..8 {
            if Rule::matches(days, date.weekday()) {
                let local =
                    DateTime::new(date.year(), date.month(), date.day(), hour, minute, 0, 0)
                        .ok()?;
                let at = tz.to_ambiguous_timestamp(local).compatible().ok()?;
                if at <= now {
                    return Some(at);
                }
            }
            date = date.yesterday().ok()?;
        }
        None
    }

    /// Due when a scheduled time has passed since the last run. Never run: due.
    pub fn is_due(&self, last_run: Option<i64>, now: i64, tz: &TimeZone) -> bool {
        let Some(last) = last_run else {
            return true;
        };
        match self {
            Rule::Every { seconds } => now - last >= seconds - EARLY_SLACK_SECS,
            Rule::At { .. } => Timestamp::from_second(now)
                .ok()
                .and_then(|t| self.last_occurrence(t, tz))
                .is_some_and(|at| at.as_second() > last),
        }
    }
}

impl Schedule {
    pub fn is_due(&self, last_run: Option<i64>, now: i64, tz: &TimeZone) -> bool {
        self.0.iter().any(|r| r.is_due(last_run, now, tz))
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rule::Every { seconds } if seconds % 86_400 == 0 => {
                write!(f, "every {}d", seconds / 86_400)
            }
            Rule::Every { seconds } => write!(f, "every {}h", seconds / 3_600),
            Rule::At { days, hour, minute } => {
                let days = match days {
                    Days::Every => "daily".to_string(),
                    Days::Weekdays => "weekdays".to_string(),
                    Days::On(d) => format!("weekly {}", format!("{d:?}")[..3].to_ascii_lowercase()),
                };
                write!(f, "{days} {hour:02}:{minute:02}")
            }
        }
    }
}

impl fmt::Display for Schedule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts: Vec<String> = self.0.iter().map(Rule::to_string).collect();
        f.write_str(&parts.join(", "))
    }
}

/// In the config: one schedule string or a list of them.
impl<'de> Deserialize<'de> for Schedule {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum OneOrMany {
            One(String),
            Many(Vec<String>),
        }
        let texts = match OneOrMany::deserialize(d)? {
            OneOrMany::One(s) => vec![s],
            OneOrMany::Many(v) => v,
        };
        if texts.is_empty() {
            return Err(serde::de::Error::custom(
                "a schedule needs at least one entry",
            ));
        }
        texts
            .iter()
            .map(|t| Rule::parse(t))
            .collect::<Result<Vec<_>>>()
            .map(Schedule)
            .map_err(|e| serde::de::Error::custom(format!("{e:#}")))
    }
}

pub fn timezone(name: Option<&str>) -> Result<TimeZone> {
    match name {
        None | Some("UTC") => Ok(TimeZone::UTC),
        Some(n) => TimeZone::get(n).map_err(|e| anyhow::anyhow!("unknown timezone {n:?}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(text: &str) -> i64 {
        crate::clock::parse_rfc3339(text).unwrap()
    }

    #[test]
    fn parses_and_displays() {
        for text in [
            "daily 07:00",
            "weekdays 08:30",
            "weekly mon 09:05",
            "every 6h",
            "every 2d",
        ] {
            assert_eq!(Rule::parse(text).unwrap().to_string(), text);
        }
        assert_eq!(
            Rule::parse("Weekly Monday 9:05").unwrap().to_string(),
            "weekly mon 09:05"
        );
        for bad in [
            "daily 25:00",
            "every 10m",
            "every 0h",
            "sometimes",
            "weekly funday 07:00",
            "every xh",
        ] {
            assert!(Rule::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn daily_is_due_once_after_its_time() {
        let rule = Rule::parse("daily 07:00").unwrap();
        let tz = TimeZone::UTC;
        assert!(
            rule.is_due(None, ts("2026-12-21T03:00:00Z"), &tz),
            "never run"
        );
        let ran = ts("2026-12-20T07:05:00Z");
        assert!(!rule.is_due(Some(ran), ts("2026-12-21T06:59:00Z"), &tz));
        assert!(rule.is_due(Some(ran), ts("2026-12-21T07:01:00Z"), &tz));
        assert!(!rule.is_due(
            Some(ts("2026-12-21T07:01:00Z")),
            ts("2026-12-21T12:00:00Z"),
            &tz
        ));
    }

    #[test]
    fn uses_the_configured_timezone() {
        // 07:00 in New York is 12:00 UTC in December.
        let tz = timezone(Some("America/New_York")).unwrap();
        let rule = Rule::parse("daily 07:00").unwrap();
        let ran = ts("2026-12-20T12:30:00Z");
        assert!(!rule.is_due(Some(ran), ts("2026-12-21T11:30:00Z"), &tz));
        assert!(rule.is_due(Some(ran), ts("2026-12-21T12:30:00Z"), &tz));
    }

    #[test]
    fn weekdays_and_weekly_skip_other_days() {
        let tz = TimeZone::UTC;
        let weekdays = Rule::parse("weekdays 08:00").unwrap();
        // Fri 2026-12-18 run; Sat and Sun are not due; Mon is.
        let fri = ts("2026-12-18T08:10:00Z");
        assert!(!weekdays.is_due(Some(fri), ts("2026-12-19T09:00:00Z"), &tz));
        assert!(!weekdays.is_due(Some(fri), ts("2026-12-20T09:00:00Z"), &tz));
        assert!(weekdays.is_due(Some(fri), ts("2026-12-21T09:00:00Z"), &tz));
        let weekly = Rule::parse("weekly mon 09:00").unwrap();
        let mon = ts("2026-12-14T09:30:00Z");
        assert!(!weekly.is_due(Some(mon), ts("2026-12-20T23:00:00Z"), &tz));
        assert!(weekly.is_due(Some(mon), ts("2026-12-21T09:30:00Z"), &tz));
    }

    #[test]
    fn every_has_a_little_slack() {
        let rule = Rule::parse("every 6h").unwrap();
        let tz = TimeZone::UTC;
        assert!(!rule.is_due(Some(0), 5 * 3_600, &tz));
        assert!(rule.is_due(Some(0), 6 * 3_600 - 300, &tz));
    }

    #[test]
    fn deserializes_one_or_many() {
        #[derive(Deserialize)]
        struct T {
            s: Schedule,
        }
        let one: T = toml::from_str("s = \"daily 07:00\"").unwrap();
        assert_eq!(one.s.0.len(), 1);
        let many: T = toml::from_str("s = [\"daily 06:30\", \"daily 18:30\"]").unwrap();
        assert_eq!(many.s.to_string(), "daily 06:30, daily 18:30");
        assert!(toml::from_str::<T>("s = []").is_err());
        assert!(toml::from_str::<T>("s = \"hourly\"").is_err());
    }
}
