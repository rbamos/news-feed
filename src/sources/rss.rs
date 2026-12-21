//! RSS and Atom feeds.

use std::time::Duration;

use anyhow::{Context, Result};

use crate::config::Feed;
use crate::db::NewArticle;
use crate::fetch::Fetcher;
use crate::text::{article_to_text, fragment_to_text};

/// Feeds with this much text in the entry are treated as full text.
const FULL_TEXT_THRESHOLD: usize = 2_000;
/// Most entries taken from one feed per run.
const MAX_ENTRIES: usize = 100;

/// Only http(s) links are kept: they end up as links in the digest.
pub fn web_link(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    (matches!(url.scheme(), "https" | "http") && url.host_str().is_some()).then(|| url.into())
}

/// Parses a feed document into articles. Pure, so it is easy to test and fuzz.
pub fn parse(source: &str, bytes: &[u8]) -> Result<Vec<NewArticle>> {
    let feed = feed_rs::parser::parse(bytes).context("not a valid RSS/Atom feed")?;
    let mut out = Vec::new();
    for entry in feed.entries.into_iter().take(MAX_ENTRIES) {
        let Some(url) = entry.links.iter().find_map(|l| web_link(&l.href)) else {
            continue;
        };
        let title = entry
            .title
            .map(|t| fragment_to_text(&t.content))
            .unwrap_or_default();
        if title.is_empty() {
            continue;
        }
        let summary = entry
            .summary
            .map(|t| fragment_to_text(&t.content))
            .unwrap_or_default();
        let body = entry
            .content
            .and_then(|c| c.body)
            .map(|b| fragment_to_text(&b))
            .unwrap_or_default();
        out.push(NewArticle {
            source: source.to_string(),
            url,
            title,
            published: entry
                .published
                .or(entry.updated)
                .map(|d| d.timestamp().as_second()),
            summary,
            body,
        });
    }
    Ok(out)
}

/// Fetches a feed and, if configured, the full text of entries it carries only a teaser for.
/// `is_known` skips the page fetch for articles already stored.
pub async fn collect(
    fetcher: &Fetcher,
    feed: &Feed,
    is_known: impl Fn(&str) -> bool,
) -> Result<Vec<NewArticle>> {
    let bytes = fetcher.get(&feed.url).await?;
    let mut articles = parse(&feed.name, &bytes)?;
    articles.retain(|a| !is_known(&a.url));
    if feed.full_text {
        for article in &mut articles {
            if article.body.chars().count() >= FULL_TEXT_THRESHOLD || !fetcher.allows(&article.url)
            {
                continue;
            }
            // Be polite: one page at a time, with a pause between them.
            tokio::time::sleep(Duration::from_millis(1500)).await;
            match fetcher.get(&article.url).await {
                Ok(page) => {
                    let text = article_to_text(&String::from_utf8_lossy(&page));
                    if text.len() > article.body.len() {
                        article.body = text;
                    }
                }
                Err(e) => eprintln!("  {}: full text unavailable: {e:#}", feed.name),
            }
        }
    }
    Ok(articles)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RSS: &[u8] = br#"<?xml version="1.0"?>
<rss version="2.0" xmlns:content="http://purl.org/rss/1.0/modules/content/">
<channel><title>Example</title>
<item>
  <title>Route &amp; access news</title>
  <link>https://www.example.com/a/1</link>
  <description><![CDATA[<p>Teaser text.</p>]]></description>
  <content:encoded><![CDATA[<p>Full body.</p><p>More.</p>]]></content:encoded>
  <pubDate>Sun, 20 Dec 2026 10:00:00 GMT</pubDate>
</item>
<item>
  <title>Script link</title>
  <link>javascript:alert(1)</link>
</item>
</channel></rss>"#;

    #[test]
    fn parses_items_and_drops_non_web_links() {
        let items = parse("Example", RSS).unwrap();
        assert_eq!(items.len(), 1);
        let a = &items[0];
        assert_eq!(a.title, "Route & access news");
        assert_eq!(a.url, "https://www.example.com/a/1");
        assert_eq!(a.summary, "Teaser text.");
        assert_eq!(a.body, "Full body.\n\nMore.");
        assert!(a.published.is_some());
    }

    #[test]
    fn external_entities_are_not_resolved() {
        let xxe = br#"<?xml version="1.0"?>
<!DOCTYPE rss [<!ENTITY xxe SYSTEM "file:///etc/passwd">]>
<rss version="2.0"><channel><title>x</title>
<item><title>&xxe;</title><link>https://www.example.com/x</link></item>
</channel></rss>"#;
        // Either rejected or parsed without the file's contents: never expanded.
        if let Ok(items) = parse("x", xxe) {
            assert!(items.iter().all(|a| !a.title.contains("root:")));
        }
    }

    #[test]
    fn web_link_filter() {
        assert!(web_link("https://a.test/x").is_some());
        assert!(web_link(" http://a.test/x ").is_some());
        assert!(web_link("javascript:alert(1)").is_none());
        assert!(web_link("data:text/html,hi").is_none());
        assert!(web_link("file:///etc/passwd").is_none());
    }
}
