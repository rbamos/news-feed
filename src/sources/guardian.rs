//! The Guardian Open Platform content API (free key: https://open-platform.theguardian.com).

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::Guardian;
use crate::db::NewArticle;
use crate::fetch::Fetcher;
use crate::sources::rss::web_link;
use crate::text::fragment_to_text;

pub const HOST: &str = "content.guardianapis.com";

#[derive(Deserialize)]
struct Envelope {
    response: Response,
}

#[derive(Deserialize)]
struct Response {
    status: String,
    #[serde(default)]
    results: Vec<Item>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Item {
    web_url: String,
    web_title: String,
    web_publication_date: Option<String>,
    #[serde(default)]
    fields: Fields,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Fields {
    #[serde(default)]
    trail_text: String,
    #[serde(default)]
    body_text: String,
}

pub fn parse(bytes: &[u8]) -> Result<Vec<NewArticle>> {
    let envelope: Envelope =
        serde_json::from_slice(bytes).context("unexpected Guardian API response")?;
    if envelope.response.status != "ok" {
        bail!("Guardian API status {:?}", envelope.response.status);
    }
    Ok(envelope
        .response
        .results
        .into_iter()
        .filter_map(|item| {
            Some(NewArticle {
                source: "The Guardian".to_string(),
                url: web_link(&item.web_url)?,
                title: fragment_to_text(&item.web_title),
                published: item
                    .web_publication_date
                    .and_then(|d| chrono::DateTime::parse_from_rfc3339(&d).ok())
                    .map(|d| d.timestamp()),
                summary: fragment_to_text(&item.fields.trail_text),
                body: fragment_to_text(&item.fields.body_text),
            })
        })
        .collect())
}

pub async fn collect(fetcher: &Fetcher, config: &Guardian) -> Result<Vec<NewArticle>> {
    let mut url = url::Url::parse(&format!("https://{HOST}/search"))?;
    url.query_pairs_mut()
        .append_pair("section", &config.sections.join("|"))
        .append_pair("order-by", "newest")
        .append_pair("page-size", &config.page_size.min(50).to_string())
        .append_pair("show-fields", "trailText,bodyText")
        .append_pair("api-key", config.api_key.expose());
    // The fetcher keeps URLs (and so this key) out of its error messages.
    parse(&fetcher.get(url.as_str()).await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_search_results() {
        let json = br#"{"response":{"status":"ok","results":[
            {"webUrl":"https://www.theguardian.com/world/2026/dec/20/x","webTitle":"A headline",
             "webPublicationDate":"2026-12-20T10:00:00Z",
             "fields":{"trailText":"<strong>Trail</strong>","bodyText":"Body text."}}]}}"#;
        let items = parse(json).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].summary, "Trail");
        assert_eq!(items[0].body, "Body text.");
        assert!(items[0].published.is_some());
    }

    #[test]
    fn error_status_is_reported() {
        assert!(parse(br#"{"response":{"status":"error"}}"#).is_err());
    }
}
