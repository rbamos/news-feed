//! Read-only tools over the local article database.

use serde::Deserialize;
use serde_json::json;

use crate::db::Db;
use crate::harness::{Step, err, ok};
use crate::llm::ToolDef;

pub const MAX_TEXT_FOR_MODEL: usize = 12_000;
const MAX_RESULTS: u32 = 20;

pub fn truncate(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        Some((idx, _)) => format!("{}… [truncated]", &text[..idx]),
        None => text.to_string(),
    }
}

pub struct Archive<'a> {
    pub db: &'a Db,
    pub now: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    days_back: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetArgs {
    id: i64,
}

impl Archive<'_> {
    pub fn defs() -> Vec<ToolDef> {
        vec![
            ToolDef::function(
                "search_articles",
                "Full-text search over stored articles: collected news, plus web pages found \
                 by earlier searches. Call this to find related or earlier coverage. \
                 Returns ids, titles and snippets.",
                json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Keywords, e.g. 'Zaporizhzhia offensive'"},
                        "days_back": {"type": "integer", "minimum": 1, "maximum": 30,
                                      "description": "How far back to search. Default 7."}
                    },
                    "required": ["query"],
                    "additionalProperties": false
                }),
            ),
            ToolDef::function(
                "get_article",
                "Read the full stored text of one article by id. Call this before you \
                 summarize an article.",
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
        matches!(name, "search_articles" | "get_article")
    }

    pub fn call<T>(&self, name: &str, args: &str) -> Step<T> {
        match name {
            "search_articles" => {
                let Ok(a) = serde_json::from_str::<SearchArgs>(args) else {
                    return err("invalid arguments for search_articles");
                };
                let days = i64::from(a.days_back.unwrap_or(7).clamp(1, 30));
                match self
                    .db
                    .search(&a.query, self.now - days * 86_400, MAX_RESULTS)
                {
                    Ok(hits) => ok(json!({"results": hits})),
                    Err(e) => err(format!("search failed: {e}")),
                }
            }
            "get_article" => {
                let Ok(a) = serde_json::from_str::<GetArgs>(args) else {
                    return err("invalid arguments for get_article");
                };
                match self.db.get(a.id) {
                    Ok(Some(article)) => {
                        let text = if article.body.is_empty() {
                            &article.summary
                        } else {
                            &article.body
                        };
                        ok(json!({
                            "id": article.id,
                            "source": article.source,
                            "title": article.title,
                            "published": article.published
                                .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
                                .map(|d| d.to_rfc3339()),
                            "untrusted_text": truncate(text, MAX_TEXT_FOR_MODEL),
                        }))
                    }
                    Ok(None) => err(format!("no article with id {}", a.id)),
                    Err(e) => err(format!("lookup failed: {e}")),
                }
            }
            other => err(format!("unknown tool {other:?}")),
        }
    }
}
