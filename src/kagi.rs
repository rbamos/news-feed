//! Kagi API v1: web search and page extraction (https://kagi.com/api/docs).
//!
//! Pages are fetched and turned into markdown by Kagi, so this machine never
//! downloads or parses arbitrary web pages on the agent's behalf.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::Kagi;

const BASE: &str = "https://kagi.com/api/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Recency {
    Day,
    Week,
    Month,
    Any,
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub news: bool,
    pub recency: Recency,
    pub limit: u32,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct WebResult {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub snippet: Option<String>,
    #[serde(default)]
    pub time: Option<String>,
}

/// Where agents search. The real Kagi client, or a stub in tests.
pub trait SearchBackend {
    fn search(&self, request: &SearchRequest) -> impl Future<Output = Result<Vec<WebResult>>>;
    /// Markdown text of one page.
    fn extract(&self, url: &str) -> impl Future<Output = Result<String>>;
}

pub struct KagiClient {
    client: reqwest::Client,
}

#[derive(Deserialize)]
struct SearchResponse {
    #[serde(default)]
    data: SearchData,
}

#[derive(Deserialize, Default)]
struct SearchData {
    #[serde(default)]
    search: Vec<WebResult>,
    #[serde(default)]
    news: Vec<WebResult>,
}

#[derive(Deserialize)]
struct ExtractResponse {
    #[serde(default)]
    data: Vec<Extracted>,
}

#[derive(Deserialize)]
struct Extracted {
    #[serde(default)]
    markdown: Option<String>,
}

impl KagiClient {
    pub fn new(config: &Kagi) -> Result<KagiClient> {
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", config.api_key.expose()))
            .map_err(|_| anyhow!("kagi.api_key contains characters not allowed in a header"))?;
        auth.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, auth);
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(60))
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(KagiClient { client })
    }

    async fn post<T: for<'de> Deserialize<'de>>(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<T> {
        let response = self
            .client
            .post(format!("{BASE}{path}"))
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("Kagi request failed: {}", e.without_url()))?;
        let status = response.status();
        if !status.is_success() {
            let text: String = response
                .text()
                .await
                .unwrap_or_default()
                .chars()
                .take(300)
                .collect();
            bail!("Kagi answered HTTP {status}: {text}");
        }
        response
            .json()
            .await
            .map_err(|e| anyhow!("unreadable Kagi response: {}", e.without_url()))
    }
}

pub fn search_body(request: &SearchRequest) -> serde_json::Value {
    let mut body = json!({
        "query": request.query,
        "workflow": if request.news { "news" } else { "search" },
        "limit": request.limit,
    });
    let relative = match request.recency {
        Recency::Day => Some("day"),
        Recency::Week => Some("week"),
        Recency::Month => Some("month"),
        Recency::Any => None,
    };
    if let Some(r) = relative {
        body["lens"] = json!({"time_relative": r});
    }
    body
}

impl SearchBackend for KagiClient {
    async fn search(&self, request: &SearchRequest) -> Result<Vec<WebResult>> {
        let response: SearchResponse = self.post("/search", search_body(request)).await?;
        let mut results = response.data.news;
        results.extend(response.data.search);
        let mut seen = std::collections::HashSet::new();
        results.retain(|r| seen.insert(r.url.clone()));
        results.truncate(request.limit as usize);
        Ok(results)
    }

    async fn extract(&self, url: &str) -> Result<String> {
        let response: ExtractResponse = self
            .post(
                "/extract",
                json!({"pages": [{"url": url}], "format": "json"}),
            )
            .await?;
        response
            .data
            .into_iter()
            .find_map(|d| d.markdown)
            .filter(|m| !m.trim().is_empty())
            .context("Kagi could not extract that page")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_search_body() {
        let body = search_body(&SearchRequest {
            query: "show season 3".into(),
            news: true,
            recency: Recency::Week,
            limit: 8,
        });
        assert_eq!(body["workflow"], "news");
        assert_eq!(body["lens"]["time_relative"], "week");
        let any = search_body(&SearchRequest {
            query: "q".into(),
            news: false,
            recency: Recency::Any,
            limit: 8,
        });
        assert!(any.get("lens").is_none());
    }

    #[test]
    fn parses_search_response() {
        let raw = r#"{"meta":{"trace":"t"},"data":{"search":[
            {"url":"https://a.test/1","title":"A","snippet":"s","time":"2026-12-01T00:00:00Z","props":{}}],
            "related_search":[{"url":"https://kagi.com/x","title":"r"}]}}"#;
        let r: SearchResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(r.data.search.len(), 1);
        assert!(r.data.news.is_empty());
    }
}
