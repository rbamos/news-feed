//! Outbound HTTP for collection: https only, host allowlist (checked again on
//! every redirect), response size cap, and errors that never contain the URL
//! (URLs can carry API keys).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reqwest::redirect;
use url::Url;

use crate::config::Http;

#[derive(Clone)]
pub struct Fetcher {
    client: reqwest::Client,
    allowed: Arc<HashSet<String>>,
    max_bytes: usize,
}

pub fn host_of(raw: &str) -> Option<String> {
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

fn is_allowed(allowed: &HashSet<String>, url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|h| allowed.contains(&h.to_ascii_lowercase()))
}

impl Fetcher {
    pub fn new(http: &Http, allowed_hosts: impl IntoIterator<Item = String>) -> Result<Fetcher> {
        let allowed: Arc<HashSet<String>> = Arc::new(
            allowed_hosts
                .into_iter()
                .map(|h| h.to_ascii_lowercase())
                .collect(),
        );
        let policy_hosts = allowed.clone();
        let policy = redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if is_allowed(&policy_hosts, attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("redirect to a host that is not allowed")
            }
        });
        let client = reqwest::Client::builder()
            .user_agent(http.user_agent.clone())
            .timeout(Duration::from_secs(http.timeout_secs))
            .connect_timeout(Duration::from_secs(10))
            .redirect(policy)
            .https_only(true)
            .build()?;
        Ok(Fetcher {
            client,
            allowed,
            max_bytes: http.max_response_bytes,
        })
    }

    pub fn allows(&self, raw: &str) -> bool {
        Url::parse(raw).is_ok_and(|u| is_allowed(&self.allowed, &u))
    }

    /// GETs a URL and returns its (decompressed) body, at most `max_bytes` long.
    pub async fn get(&self, raw: &str) -> Result<Vec<u8>> {
        let url = Url::parse(raw).map_err(|_| anyhow!("invalid URL"))?;
        if !is_allowed(&self.allowed, &url) {
            bail!(
                "host {} is not on the allowlist",
                url.host_str().unwrap_or("?")
            );
        }
        let host = url.host_str().unwrap_or("?").to_string();
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| anyhow!("request to {host} failed: {}", e.without_url()))?;
        let status = response.status();
        if !status.is_success() {
            bail!("{host} answered HTTP {status}");
        }
        if response
            .content_length()
            .is_some_and(|len| len as usize > self.max_bytes)
        {
            bail!("response from {host} is larger than the size cap");
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| anyhow!("reading from {host} failed: {}", e.without_url()))?
        {
            if body.len() + chunk.len() > self.max_bytes {
                bail!("response from {host} is larger than the size cap");
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_requires_https_and_exact_host() {
        let f = Fetcher::new(&Http::default(), ["www.example.com".to_string()]).unwrap();
        assert!(f.allows("https://www.example.com/feed"));
        assert!(f.allows("https://WWW.EXAMPLE.COM/feed"));
        assert!(!f.allows("http://www.example.com/feed"));
        assert!(!f.allows("https://example.com/feed"));
        assert!(!f.allows("https://www.example.com.evil.test/feed"));
        assert!(!f.allows("file:///etc/passwd"));
    }
}
