//! Configuration loading.
//!
//! The repository is public, so nothing secret or personal lives in it. The
//! config file (with API keys, SMTP password, webhook URL and your interests)
//! lives outside the repo, and loading refuses a file that is readable by other
//! users or that sits inside a git checkout.

use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::schedule::{Rule, Schedule};

/// A string that never appears in `Debug` or `Display` output.
#[derive(Clone, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// IANA timezone for schedules and dates, e.g. "America/Denver". Default UTC.
    pub timezone: Option<String>,
    #[serde(default)]
    pub storage: Storage,
    #[serde(default)]
    pub http: Http,
    pub llm: Llm,
    #[serde(default)]
    pub feeds: Vec<Feed>,
    pub guardian: Option<Guardian>,
    /// Web search for the agents. Without it, agents only see collected articles.
    pub kagi: Option<Kagi>,
    pub digest: Digest,
    #[serde(default)]
    pub tasks: Vec<Task>,
    /// Monthly spend cap across the LLM and Kagi.
    pub budget: Option<Budget>,
    #[serde(default)]
    pub delivery: Delivery,
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    /// SQLite database path. Defaults to `$XDG_DATA_HOME/news-feed/articles.db`,
    /// or `$STATE_DIRECTORY/articles.db` under systemd.
    pub database: Option<PathBuf>,
    /// Articles older than this are deleted after each collection.
    pub retention_days: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Http {
    /// Sent with every request. Identify the client honestly; do not imitate a browser.
    #[serde(default = "default_user_agent")]
    pub user_agent: String,
    #[serde(default = "default_max_bytes")]
    pub max_response_bytes: usize,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

impl Default for Http {
    fn default() -> Self {
        Http {
            user_agent: default_user_agent(),
            max_response_bytes: default_max_bytes(),
            timeout_secs: default_timeout(),
        }
    }
}

fn default_user_agent() -> String {
    concat!(
        "news-feed/",
        env!("CARGO_PKG_VERSION"),
        " (personal feed reader; +https://github.com/rbamos/news-feed)"
    )
    .to_string()
}
fn default_max_bytes() -> usize {
    5 * 1024 * 1024
}
fn default_timeout() -> u64 {
    30
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Llm {
    /// OpenAI-compatible base URL (DeepInfra by default).
    #[serde(default = "default_llm_base")]
    pub base_url: String,
    pub api_key: Secret,
    /// Model id, e.g. "deepseek-ai/DeepSeek-V4.1-Flash". Must support tool calling.
    pub model: String,
    #[serde(default = "default_max_turns")]
    pub max_turns: u32,
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u32,
    pub temperature: Option<f32>,
    /// Key used only to read this month's spend from DeepInfra's billing API
    /// (needs the `billing:read` scope). Defaults to `api_key`.
    pub billing_api_key: Option<Secret>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// Most to spend per calendar month (UTC), in USD, across the LLM and Kagi.
    pub monthly_usd: f64,
    /// Agents do not start with less than this left.
    #[serde(default = "default_reserve")]
    pub reserve_usd: f64,
    /// Kagi reports no usage through its API, so news-feed counts its own
    /// calls at these prices (see https://kagi.com/api/pricing).
    pub kagi_usd_per_search: Option<f64>,
    pub kagi_usd_per_page: Option<f64>,
}

fn default_reserve() -> f64 {
    0.25
}

fn default_llm_base() -> String {
    "https://api.deepinfra.com/v1/openai".to_string()
}
fn default_max_turns() -> u32 {
    16
}
fn default_max_tokens() -> u32 {
    8000
}

#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Feed {
    pub name: String,
    pub url: String,
    /// Fetch each new article's page for full text, when the feed carries only a teaser.
    #[serde(default)]
    pub full_text: bool,
    /// Hosts article pages may be fetched from. Defaults to the feed's own host.
    #[serde(default)]
    pub article_hosts: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guardian {
    pub api_key: Secret,
    /// Guardian section ids, e.g. ["world", "technology"].
    pub sections: Vec<String>,
    #[serde(default = "default_page_size")]
    pub page_size: u32,
}

fn default_page_size() -> u32 {
    30
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kagi {
    pub api_key: Secret,
    /// Searches one agent run may make (Kagi bills per search).
    #[serde(default = "default_searches")]
    pub max_searches: u32,
    /// Pages one agent run may read through Kagi's extract API (billed per page).
    #[serde(default = "default_reads")]
    pub max_reads: u32,
}

fn default_searches() -> u32 {
    10
}
fn default_reads() -> u32 {
    6
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Always report what was found.
    #[default]
    Report,
    /// Report only when something changed since the last run.
    Watch,
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Deliver {
    /// Include the result in the next digest.
    #[default]
    Digest,
    /// Send the result as its own message right away.
    Now,
}

/// A research or news task in plain words, run by an agent on a schedule.
#[derive(Debug, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct Task {
    pub name: String,
    /// What to do, in plain words.
    pub prompt: String,
    /// When: "daily 07:00", "weekdays 08:30", "weekly mon 09:00", "every 6h", or a list.
    pub schedule: Schedule,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub deliver: Deliver,
    /// Override [kagi] max_searches / max_reads for this task.
    pub max_searches: Option<u32>,
    pub max_reads: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Digest {
    /// What you care about, most important first. The agent ranks stories against these.
    pub interests: Vec<String>,
    /// Upper bound on how far back "new since the last digest" reaches.
    #[serde(default = "default_lookback")]
    pub lookback_hours: u32,
    #[serde(default = "default_max_items")]
    pub max_items: u32,
    /// When the digest goes out (the timer runs hourly).
    #[serde(default = "default_digest_schedule")]
    pub schedule: Schedule,
}

fn default_digest_schedule() -> Schedule {
    Schedule(vec![
        Rule::parse("daily 06:30").unwrap(),
        Rule::parse("daily 18:30").unwrap(),
    ])
}

fn default_lookback() -> u32 {
    36
}
fn default_max_items() -> u32 {
    15
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Delivery {
    pub email: Option<Email>,
    pub gmail: Option<Gmail>,
    pub discord: Option<Discord>,
}

impl Delivery {
    pub fn is_empty(&self) -> bool {
        self.email.is_none() && self.gmail.is_none() && self.discord.is_none()
    }
}

#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum SmtpTls {
    /// TLS from the first byte (usually port 465).
    #[default]
    Implicit,
    /// STARTTLS upgrade (usually port 587). Required, never optional.
    Starttls,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Email {
    pub smtp_host: String,
    pub smtp_port: Option<u16>,
    #[serde(default)]
    pub tls: SmtpTls,
    pub username: String,
    pub password: Secret,
    pub from: String,
    pub to: String,
}

/// Gmail through its API, with a token that can only send. See `news-feed gmail-auth`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gmail {
    /// From your Google Cloud OAuth client of type "Desktop app".
    pub client_id: String,
    /// Google issues desktop clients a secret too; it is required but not
    /// what protects the account (the refresh token is).
    pub client_secret: Secret,
    /// Set after running `news-feed gmail-auth`.
    pub refresh_token: Option<Secret>,
    /// The Gmail address you authorized, e.g. "News digest <you.news@gmail.com>".
    pub from: String,
    pub to: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Discord {
    pub webhook_url: Secret,
}

impl Config {
    pub fn parse(text: &str) -> Result<Config> {
        let config: Config = toml::from_str(text).context("config file is not valid")?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<()> {
        require_https(&self.llm.base_url, "llm.base_url")?;
        for feed in &self.feeds {
            require_https(&feed.url, &format!("feed {:?}", feed.name))?;
        }
        if let Some(discord) = &self.delivery.discord {
            let url = url::Url::parse(discord.webhook_url.expose())
                .map_err(|_| anyhow::anyhow!("delivery.discord.webhook_url is not a URL"))?;
            let host = url.host_str().unwrap_or_default();
            if url.scheme() != "https" || !(host == "discord.com" || host == "discordapp.com") {
                bail!("delivery.discord.webhook_url must be an https://discord.com webhook");
            }
        }
        if let Some(b) = &self.budget {
            let amounts = [
                Some(b.monthly_usd),
                Some(b.reserve_usd),
                b.kagi_usd_per_search,
                b.kagi_usd_per_page,
            ];
            if amounts.iter().flatten().any(|v| !v.is_finite() || *v < 0.0) || b.monthly_usd <= 0.0
            {
                bail!("[budget] amounts must be positive numbers");
            }
            if self.kagi.is_some()
                && (b.kagi_usd_per_search.is_none() || b.kagi_usd_per_page.is_none())
            {
                bail!(
                    "[budget] needs kagi_usd_per_search and kagi_usd_per_page when [kagi] is set: \
                     Kagi has no usage API, so news-feed counts its calls at these prices"
                );
            }
        }
        crate::schedule::timezone(self.timezone.as_deref())?;
        let mut names = std::collections::HashSet::new();
        for task in &self.tasks {
            if !names.insert(task.name.as_str()) {
                bail!("task {:?} is listed twice", task.name);
            }
            if task.prompt.trim().is_empty() {
                bail!("task {:?} has an empty prompt", task.name);
            }
            if task.mode == Mode::Watch && self.kagi.is_none() {
                bail!(
                    "task {:?} is a watch task and needs [kagi] to search the web",
                    task.name
                );
            }
        }
        if self.digest.interests.is_empty() {
            bail!("digest.interests must list at least one topic");
        }
        Ok(())
    }

    pub fn database_path(&self) -> Result<PathBuf> {
        if let Some(path) = &self.storage.database {
            return Ok(path.clone());
        }
        if let Some(dir) = std::env::var_os("STATE_DIRECTORY") {
            return Ok(PathBuf::from(dir).join("articles.db"));
        }
        let base = match std::env::var_os("XDG_DATA_HOME") {
            Some(dir) => PathBuf::from(dir),
            None => home()?.join(".local/share"),
        };
        Ok(base.join("news-feed/articles.db"))
    }
}

fn require_https(raw: &str, what: &str) -> Result<()> {
    match url::Url::parse(raw) {
        Ok(url) if url.scheme() == "https" && url.host_str().is_some() => Ok(()),
        _ => bail!("{what}: URL must be https"),
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

/// Where the config comes from, in order: `--config`, `$NEWS_FEED_CONFIG`,
/// a systemd credential named `config`, then `$XDG_CONFIG_HOME/news-feed/config.toml`.
pub fn locate(explicit: Option<PathBuf>) -> Result<(PathBuf, bool)> {
    if let Some(path) = explicit {
        return Ok((path, false));
    }
    if let Some(path) = std::env::var_os("NEWS_FEED_CONFIG") {
        return Ok((PathBuf::from(path), false));
    }
    if let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
        let path = PathBuf::from(dir).join("config");
        if path.exists() {
            // systemd owns this directory and its permissions.
            return Ok((path, true));
        }
    }
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => home()?.join(".config"),
    };
    Ok((base.join("news-feed/config.toml"), false))
}

pub fn load(explicit: Option<PathBuf>) -> Result<Config> {
    let (path, managed) = locate(explicit)?;
    if !managed {
        check_file_is_private(&path)?;
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("cannot read config {}", path.display()))?;
    Config::parse(&text).with_context(|| format!("in {}", path.display()))
}

/// Refuses a config that other users can read, that someone else owns, or that
/// lives inside a git work tree (where it could be committed to the public repo).
pub fn check_file_is_private(path: &Path) -> Result<()> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("cannot read config {}", path.display()))?;
    if !meta.is_file() {
        bail!("config {} is not a regular file", path.display());
    }
    if meta.mode() & 0o077 != 0 {
        bail!(
            "config {} is readable by other users; run: chmod 600 {}",
            path.display(),
            path.display()
        );
    }
    let my_uid = std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .context("cannot determine current user")?;
    if meta.uid() != my_uid {
        bail!("config {} is owned by another user", path.display());
    }
    let absolute = std::fs::canonicalize(path)?;
    if let Some(repo) = enclosing_git_dir(&absolute) {
        bail!(
            "config {} is inside the git work tree {}; keep it outside the repository \
             (default: ~/.config/news-feed/config.toml)",
            path.display(),
            repo.display()
        );
    }
    Ok(())
}

fn enclosing_git_dir(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .skip(1)
        .find(|dir| dir.join(".git").exists())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const MINIMAL: &str = r#"
        [llm]
        api_key = "sk-test-123"
        model = "some/model"

        [digest]
        interests = ["climbing"]
    "#;

    #[test]
    fn example_config_parses() {
        let config = Config::parse(include_str!("../config.example.toml")).unwrap();
        assert!(config.kagi.is_some());
        assert!(!config.tasks.is_empty());
        assert!(config.tasks.iter().any(|t| t.mode == Mode::Watch));
        crate::schedule::timezone(config.timezone.as_deref()).unwrap();
    }

    #[test]
    fn budget_needs_kagi_prices_and_positive_amounts() {
        let kagi = "\n[kagi]\napi_key = \"k\"\n";
        let no_prices = format!("{MINIMAL}{kagi}\n[budget]\nmonthly_usd = 10.0\n");
        assert!(
            Config::parse(&no_prices)
                .unwrap_err()
                .to_string()
                .contains("kagi_usd_per_search")
        );
        let ok = format!(
            "{MINIMAL}{kagi}\n[budget]\nmonthly_usd = 10.0\nkagi_usd_per_search = 0.012\nkagi_usd_per_page = 0.004\n"
        );
        assert_eq!(
            Config::parse(&ok).unwrap().budget.unwrap().reserve_usd,
            0.25
        );
        let negative = format!("{MINIMAL}\n[budget]\nmonthly_usd = -5.0\n");
        assert!(Config::parse(&negative).is_err());
        let nan = format!("{MINIMAL}\n[budget]\nmonthly_usd = nan\n");
        assert!(Config::parse(&nan).is_err());
    }

    #[test]
    fn tasks_parse_with_defaults_and_watch_needs_kagi() {
        let report = format!(
            "{MINIMAL}\n[[tasks]]\nname = \"x\"\nprompt = \"Summarize climbing news\"\nschedule = \"weekly mon 09:00\"\n"
        );
        let config = Config::parse(&report).unwrap();
        assert_eq!(config.tasks[0].mode, Mode::Report);
        assert_eq!(config.tasks[0].deliver, Deliver::Digest);
        assert_eq!(
            config.digest.schedule.to_string(),
            "daily 06:30, daily 18:30"
        );
        let watch = format!("{report}mode = \"watch\"\n");
        let err = Config::parse(&watch).unwrap_err().to_string();
        assert!(err.contains("kagi"), "{err}");
        let bad_schedule = report.replace("weekly mon 09:00", "whenever");
        assert!(Config::parse(&bad_schedule).is_err());
    }

    #[test]
    fn gmail_delivery_parses_and_hides_secrets() {
        let text = format!(
            "{MINIMAL}\n[delivery.gmail]\nclient_id = \"id.apps.googleusercontent.com\"\n\
             client_secret = \"cs-SECRET\"\nrefresh_token = \"rt-SECRET\"\n\
             from = \"a@gmail.com\"\nto = \"b@example.com\"\n"
        );
        let config = Config::parse(&text).unwrap();
        assert!(!config.delivery.is_empty());
        let debug = format!("{:?}", config.delivery.gmail.unwrap());
        assert!(!debug.contains("SECRET"), "{debug}");
        let unauthorized = text.replace("refresh_token = \"rt-SECRET\"\n", "");
        assert!(
            Config::parse(&unauthorized)
                .unwrap()
                .delivery
                .gmail
                .unwrap()
                .refresh_token
                .is_none()
        );
    }

    #[test]
    fn rejects_unknown_timezone() {
        let text = format!("timezone = \"Mars/Olympus\"\n{MINIMAL}");
        assert!(Config::parse(&text).is_err());
    }

    #[test]
    fn secrets_are_redacted_in_debug() {
        let config = Config::parse(MINIMAL).unwrap();
        let printed = format!("{config:?}");
        assert!(!printed.contains("sk-test-123"));
        assert!(printed.contains("[redacted]"));
    }

    #[test]
    fn rejects_unknown_fields() {
        let text = format!("{MINIMAL}\n[storage]\ndatabse = \"x\"\n");
        assert!(Config::parse(&text).is_err());
    }

    #[test]
    fn rejects_plain_http_feeds_and_foreign_webhooks() {
        let http_feed =
            format!("{MINIMAL}\n[[feeds]]\nname = \"x\"\nurl = \"http://example.com/rss\"\n");
        assert!(Config::parse(&http_feed).is_err());
        let webhook = format!(
            "{MINIMAL}\n[delivery.discord]\nwebhook_url = \"https://evil.example/api/webhooks/1/x\"\n"
        );
        assert!(Config::parse(&webhook).is_err());
    }

    #[test]
    fn refuses_world_readable_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, MINIMAL).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = check_file_is_private(&path).unwrap_err().to_string();
        assert!(err.contains("chmod 600"), "{err}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        check_file_is_private(&path).unwrap();
    }

    #[test]
    fn refuses_config_inside_git_checkout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, MINIMAL).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = check_file_is_private(&path).unwrap_err().to_string();
        assert!(err.contains("git work tree"), "{err}");
    }
}
