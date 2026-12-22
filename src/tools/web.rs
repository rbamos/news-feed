//! Web tools for agents, backed by Kagi.
//!
//! The model never handles URLs. Search results are stored and returned as ids;
//! `read_web_page` takes an id, and only one returned by a search in this run.
//! So the model cannot build a URL (to smuggle data out, or to aim the fetcher
//! somewhere), and every link a reader later sees comes from search results.
//! Searches and reads are counted against a per-run budget.

use std::collections::HashSet;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::json;

use crate::budget::{KAGI, KagiPrices, Meter};
use crate::db::{Db, NewArticle};
use crate::fetch::host_of;
use crate::harness::{Step, err, ok};
use crate::kagi::{Recency, SearchBackend, SearchRequest};
use crate::llm::ToolDef;
use crate::sources::rss::web_link;
use crate::text::{MAX_TEXT_CHARS, fragment_to_text};
use crate::tools::archive::{MAX_TEXT_FOR_MODEL, truncate};

const RESULTS_PER_SEARCH: u32 = 8;
const MAX_QUERY_CHARS: usize = 200;

pub struct Web<'a, S> {
    pub backend: &'a S,
    pub db: &'a Db,
    pub now: i64,
    pub searches_left: u32,
    pub reads_left: u32,
    readable: HashSet<i64>,
    meter: Arc<Meter>,
    prices: KagiPrices,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    news: bool,
    recency: Option<Recency>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    id: i64,
}

impl<'a, S: SearchBackend> Web<'a, S> {
    pub fn new(backend: &'a S, db: &'a Db, now: i64, searches: u32, reads: u32) -> Self {
        Web {
            backend,
            db,
            now,
            searches_left: searches,
            reads_left: reads,
            readable: HashSet::new(),
            meter: Meter::unlimited(),
            prices: KagiPrices::default(),
        }
    }

    /// Counts each Kagi call against the monthly budget at these prices.
    pub fn metered(mut self, meter: Arc<Meter>, prices: KagiPrices) -> Self {
        self.meter = meter;
        self.prices = prices;
        self
    }

    pub fn defs(&self) -> Vec<ToolDef> {
        vec![
            ToolDef::function(
                "web_search",
                "Search the web. Call this to look for follow-ups, updates or confirmation \
                 that the stored articles do not cover. Each search is limited and costs \
                 money, so make queries specific. Returns ids, titles and snippets.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Search terms."},
                        "news": {"type": "boolean", "description": "Search news sources only. Default false."},
                        "recency": {"type": "string", "enum": ["day", "week", "month", "any"],
                                    "description": "Only pages from this period. Default any."}
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
            ),
            ToolDef::function(
                "read_web_page",
                "Read the text of a page returned by web_search, by its id. Call this when \
                 a snippet is not enough to be sure of a fact. Reads are limited.",
                json!({
                    "type": "object",
                    "properties": {"id": {"type": "integer"}},
                    "required": ["id"],
                    "additionalProperties": false
                }),
            ),
        ]
    }

    pub fn handles(name: &str) -> bool {
        matches!(name, "web_search" | "read_web_page")
    }

    pub async fn call<T>(&mut self, name: &str, args: &str) -> Step<T> {
        match name {
            "web_search" => self.search(args).await,
            "read_web_page" => self.read(args).await,
            other => err(format!("unknown tool {other:?}")),
        }
    }

    async fn search<T>(&mut self, args: &str) -> Step<T> {
        let Ok(a) = serde_json::from_str::<SearchArgs>(args) else {
            return err("invalid arguments for web_search");
        };
        let query = a.query.trim();
        if query.is_empty() || query.chars().count() > MAX_QUERY_CHARS {
            return err(format!("query must be 1 to {MAX_QUERY_CHARS} characters"));
        }
        if self.searches_left == 0 {
            return err("no web searches left in this run; work with what you have");
        }
        if self.meter.exhausted() {
            return err("the monthly spend cap is reached; no more web searches");
        }
        self.searches_left -= 1;
        let request = SearchRequest {
            query: query.to_string(),
            news: a.news,
            recency: a.recency.unwrap_or(Recency::Any),
            limit: RESULTS_PER_SEARCH,
        };
        let results = match self.backend.search(&request).await {
            Ok(r) => r,
            Err(e) => return err(format!("search failed: {e}")),
        };
        self.meter.add(KAGI, self.prices.per_search, "search");
        let mut out = Vec::new();
        for result in results {
            let Some(url) = web_link(&result.url) else {
                continue;
            };
            let site = host_of(&url).unwrap_or_default();
            let article = NewArticle {
                source: site.clone(),
                url,
                title: fragment_to_text(&result.title),
                published: result.time.as_deref().and_then(crate::clock::parse_rfc3339),
                summary: fragment_to_text(result.snippet.as_deref().unwrap_or_default()),
                body: String::new(),
            };
            match self.db.upsert_web(&article, self.now) {
                Ok(id) => {
                    self.readable.insert(id);
                    out.push(json!({
                        "id": id,
                        "site": site,
                        "title": article.title,
                        "published": result.time,
                        "untrusted_snippet": truncate(&article.summary, 400),
                    }));
                }
                Err(e) => return err(format!("could not store results: {e}")),
            }
        }
        ok(json!({"results": out, "searches_left": self.searches_left}))
    }

    async fn read<T>(&mut self, args: &str) -> Step<T> {
        let Ok(a) = serde_json::from_str::<ReadArgs>(args) else {
            return err("invalid arguments for read_web_page");
        };
        if !self.readable.contains(&a.id) {
            return err(
                "you can only read pages returned by web_search in this run; \
                        use get_article for stored articles",
            );
        }
        let article = match self.db.get(a.id) {
            Ok(Some(article)) => article,
            _ => return err(format!("no page with id {}", a.id)),
        };
        if article.body.is_empty() {
            if self.reads_left == 0 {
                return err("no page reads left in this run; work with the snippets");
            }
            if self.meter.exhausted() {
                return err("the monthly spend cap is reached; no more page reads");
            }
            self.reads_left -= 1;
            match self.backend.extract(&article.url).await {
                Ok(markdown) => {
                    self.meter.add(KAGI, self.prices.per_page, "extract");
                    let text = truncate(&markdown, MAX_TEXT_CHARS);
                    if let Err(e) = self.db.set_body(a.id, &text) {
                        return err(format!("could not store page: {e}"));
                    }
                    return self.page_result(&article.source, &article.title, a.id, &text);
                }
                Err(e) => return err(format!("could not read page: {e}")),
            }
        }
        self.page_result(&article.source, &article.title, a.id, &article.body)
    }

    fn page_result<T>(&self, site: &str, title: &str, id: i64, text: &str) -> Step<T> {
        ok(json!({
            "id": id,
            "site": site,
            "title": title,
            "untrusted_text": truncate(text, MAX_TEXT_FOR_MODEL),
            "reads_left": self.reads_left,
        }))
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use crate::kagi::WebResult;
    use std::cell::RefCell;

    /// Returns canned results and records what was asked.
    pub struct FakeKagi {
        pub results: Vec<WebResult>,
        pub queries: RefCell<Vec<String>>,
        pub extracted: RefCell<Vec<String>>,
    }

    impl FakeKagi {
        pub fn new(results: Vec<(&str, &str, &str)>) -> FakeKagi {
            FakeKagi {
                results: results
                    .into_iter()
                    .map(|(url, title, snippet)| WebResult {
                        url: url.into(),
                        title: title.into(),
                        snippet: Some(snippet.into()),
                        time: None,
                    })
                    .collect(),
                queries: RefCell::new(vec![]),
                extracted: RefCell::new(vec![]),
            }
        }
    }

    impl SearchBackend for FakeKagi {
        async fn search(&self, request: &SearchRequest) -> anyhow::Result<Vec<WebResult>> {
            self.queries.borrow_mut().push(request.query.clone());
            Ok(self.results.clone())
        }
        async fn extract(&self, url: &str) -> anyhow::Result<String> {
            self.extracted.borrow_mut().push(url.to_string());
            Ok(format!("# Page\nText of {url}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::FakeKagi;
    use super::*;

    fn text_of(step: Step<()>) -> String {
        match step {
            Step::Continue(t) => t,
            Step::Done(_) => panic!("unexpected done"),
        }
    }

    #[tokio::test]
    async fn search_returns_ids_and_reads_only_those() {
        let db = Db::open_in_memory().unwrap();
        db.insert(
            &NewArticle {
                source: "Feed".into(),
                url: "https://feed.test/1".into(),
                title: "Stored".into(),
                published: None,
                summary: "".into(),
                body: "".into(),
            },
            1,
        )
        .unwrap();
        let kagi = FakeKagi::new(vec![
            (
                "https://news.test/a",
                "Season 3 dated",
                "Premieres <b>March</b>",
            ),
            ("javascript:alert(1)", "bad", "bad"),
        ]);
        let mut web = Web::new(&kagi, &db, 100, 2, 1);

        let out = text_of(web.call("web_search", r#"{"query":"show season 3"}"#).await);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "non-web links are dropped");
        assert!(!out.contains("https://"), "the model gets ids, not URLs");
        let id = results[0]["id"].as_i64().unwrap();

        // A stored feed article (id 1) is not readable through the web tool.
        let refused = text_of(web.call("read_web_page", r#"{"id":1}"#).await);
        assert!(refused.contains("only read pages returned by web_search"));

        let page = text_of(
            web.call("read_web_page", &format!(r#"{{"id":{id}}}"#))
                .await,
        );
        assert!(page.contains("Text of https://news.test/a"));
        assert_eq!(kagi.extracted.borrow().as_slice(), ["https://news.test/a"]);
        // Already read: served from the database, no second extract.
        web.call::<()>("read_web_page", &format!(r#"{{"id":{id}}}"#))
            .await;
        assert_eq!(kagi.extracted.borrow().len(), 1);
    }

    #[tokio::test]
    async fn budgets_are_enforced() {
        let db = Db::open_in_memory().unwrap();
        let kagi = FakeKagi::new(vec![
            ("https://a.test/1", "A", "s"),
            ("https://a.test/2", "B", "s"),
        ]);
        let mut web = Web::new(&kagi, &db, 100, 1, 1);
        text_of(web.call("web_search", r#"{"query":"one"}"#).await);
        let second = text_of(web.call("web_search", r#"{"query":"two"}"#).await);
        assert!(second.contains("no web searches left"));
        assert_eq!(kagi.queries.borrow().len(), 1);

        text_of(web.call("read_web_page", r#"{"id":1}"#).await);
        let over = text_of(web.call("read_web_page", r#"{"id":2}"#).await);
        assert!(over.contains("no page reads left"));
    }

    #[tokio::test]
    async fn kagi_calls_are_metered_and_stop_at_the_cap() {
        let db = Db::open_in_memory().unwrap();
        let kagi = FakeKagi::new(vec![("https://a.test/1", "A", "s")]);
        let meter = Meter::with_remaining(0.02);
        let prices = KagiPrices {
            per_search: 0.012,
            per_page: 0.004,
        };
        let mut web = Web::new(&kagi, &db, 100, 5, 5).metered(meter.clone(), prices);
        text_of(web.call("web_search", r#"{"query":"one"}"#).await);
        text_of(web.call("read_web_page", r#"{"id":1}"#).await);
        assert!((meter.used() - 0.016).abs() < 1e-9);
        text_of(web.call("web_search", r#"{"query":"two"}"#).await);
        assert!(meter.exhausted());
        let refused = text_of(web.call("web_search", r#"{"query":"three"}"#).await);
        assert!(refused.contains("spend cap"));
        assert_eq!(kagi.queries.borrow().len(), 2);
    }

    #[tokio::test]
    async fn rejects_bad_arguments() {
        let db = Db::open_in_memory().unwrap();
        let kagi = FakeKagi::new(vec![]);
        let mut web = Web::new(&kagi, &db, 100, 5, 5);
        let long = format!(r#"{{"query":"{}"}}"#, "x".repeat(500));
        assert!(text_of(web.call("web_search", &long).await).contains("characters"));
        assert!(
            text_of(
                web.call("web_search", r#"{"query":"x","url":"https://e.test"}"#)
                    .await
            )
            .contains("invalid arguments")
        );
        assert!(kagi.queries.borrow().is_empty());
    }
}
