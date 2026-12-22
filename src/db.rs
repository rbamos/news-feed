//! Article storage: SQLite with an FTS5 full-text index.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

pub struct Db {
    conn: Connection,
}

/// An article as collected, before it has an id.
#[derive(Debug, Clone)]
pub struct NewArticle {
    pub source: String,
    pub url: String,
    pub title: String,
    /// Unix seconds.
    pub published: Option<i64>,
    pub summary: String,
    pub body: String,
}

/// What the agent sees in listings and search results.
#[derive(Debug, Clone, Serialize)]
pub struct ArticleMeta {
    pub id: i64,
    pub source: String,
    pub title: String,
    pub published: Option<String>,
    /// "feed" (collected) or "web" (found by a web search).
    pub kind: String,
    pub snippet: String,
}

#[derive(Debug, Clone)]
pub struct Article {
    pub id: i64,
    pub source: String,
    pub url: String,
    pub title: String,
    pub published: Option<i64>,
    pub summary: String,
    pub body: String,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS articles (
    id        INTEGER PRIMARY KEY,
    source    TEXT NOT NULL,
    origin    TEXT NOT NULL DEFAULT 'feed' CHECK (origin IN ('feed', 'web')),
    url       TEXT NOT NULL UNIQUE,
    title     TEXT NOT NULL,
    published INTEGER,
    fetched   INTEGER NOT NULL,
    summary   TEXT NOT NULL DEFAULT '',
    body      TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS articles_fetched ON articles(fetched);

CREATE VIRTUAL TABLE IF NOT EXISTS articles_fts USING fts5(
    title, summary, body, content='articles', content_rowid='id'
);
CREATE TRIGGER IF NOT EXISTS articles_ai AFTER INSERT ON articles BEGIN
    INSERT INTO articles_fts(rowid, title, summary, body)
    VALUES (new.id, new.title, new.summary, new.body);
END;
CREATE TRIGGER IF NOT EXISTS articles_ad AFTER DELETE ON articles BEGIN
    INSERT INTO articles_fts(articles_fts, rowid, title, summary, body)
    VALUES ('delete', old.id, old.title, old.summary, old.body);
END;
CREATE TRIGGER IF NOT EXISTS articles_au AFTER UPDATE ON articles BEGIN
    INSERT INTO articles_fts(articles_fts, rowid, title, summary, body)
    VALUES ('delete', old.id, old.title, old.summary, old.body);
    INSERT INTO articles_fts(rowid, title, summary, body)
    VALUES (new.id, new.title, new.summary, new.body);
END;

CREATE TABLE IF NOT EXISTS digests (
    id      INTEGER PRIMARY KEY,
    created INTEGER NOT NULL,
    json    TEXT NOT NULL
);

-- What the topic tracker knew after its last check of each topic.
CREATE TABLE IF NOT EXISTS topics (
    name         TEXT PRIMARY KEY,
    last_checked INTEGER NOT NULL,
    notes        TEXT NOT NULL DEFAULT ''
);
-- What this program spent, as it recorded it (USD).
CREATE TABLE IF NOT EXISTS spend (
    id       INTEGER PRIMARY KEY,
    ts       INTEGER NOT NULL,
    provider TEXT NOT NULL,
    usd      REAL NOT NULL,
    note     TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS spend_ts ON spend(provider, ts);

CREATE TABLE IF NOT EXISTS kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS topic_updates (
    id        INTEGER PRIMARY KEY,
    topic     TEXT NOT NULL,
    created   INTEGER NOT NULL,
    json      TEXT NOT NULL,
    delivered INTEGER NOT NULL DEFAULT 0
);
"#;

fn format_time(ts: Option<i64>) -> Option<String> {
    ts.and_then(|t| crate::clock::format(t, "%Y-%m-%d %H:%M UTC"))
}

fn snippet(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// Turns free text from the model into a safe FTS5 query: bare words, OR-ed,
/// each quoted, so FTS5 operators and syntax in the input have no effect.
pub fn fts_query(input: &str) -> Option<String> {
    let terms: Vec<String> = input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(16)
        .map(|w| format!("\"{}\"", w.to_lowercase()))
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" OR "))
    }
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("cannot open database {}", path.display()))?;
        Self::init(conn)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> Result<Db> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Db> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.execute_batch(SCHEMA)?;
        Ok(Db { conn })
    }

    pub fn has_url(&self, url: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT 1 FROM articles WHERE url = ?1", [url], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// Inserts the article unless its URL is already stored. Returns whether it was new.
    pub fn insert(&self, article: &NewArticle, now: i64) -> Result<bool> {
        let changed = self.conn.execute(
            "INSERT OR IGNORE INTO articles (source, url, title, published, fetched, summary, body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                article.source,
                article.url,
                article.title,
                article.published,
                now,
                article.summary,
                article.body
            ],
        )?;
        Ok(changed > 0)
    }

    /// Articles first collected at or after `since` (unix seconds), newest first.
    pub fn collected_since(&self, since: i64, limit: u32) -> Result<Vec<ArticleMeta>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, source, title, published, summary, body FROM articles
             WHERE fetched >= ?1 AND origin = 'feed'
             ORDER BY COALESCE(published, fetched) DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since, limit], |row| {
            let summary: String = row.get(4)?;
            let body: String = row.get(5)?;
            let text = if summary.is_empty() { body } else { summary };
            Ok(ArticleMeta {
                id: row.get(0)?,
                source: row.get(1)?,
                title: row.get(2)?,
                published: format_time(row.get(3)?),
                kind: "feed".into(),
                snippet: snippet(&text, 240),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Full-text search over articles collected at or after `since`.
    pub fn search(&self, query: &str, since: i64, limit: u32) -> Result<Vec<ArticleMeta>> {
        let Some(fts) = fts_query(query) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare(
            "SELECT a.id, a.source, a.title, a.published, a.origin,
                    snippet(articles_fts, -1, '', '', '…', 32)
             FROM articles_fts JOIN articles a ON a.id = articles_fts.rowid
             WHERE articles_fts MATCH ?1 AND a.fetched >= ?2
             ORDER BY bm25(articles_fts) LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![fts, since, limit], |row| {
            Ok(ArticleMeta {
                id: row.get(0)?,
                source: row.get(1)?,
                title: row.get(2)?,
                published: format_time(row.get(3)?),
                kind: row.get(4)?,
                snippet: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get(&self, id: i64) -> Result<Option<Article>> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, source, url, title, published, summary, body FROM articles WHERE id = ?1",
                [id],
                |row| {
                    Ok(Article {
                        id: row.get(0)?,
                        source: row.get(1)?,
                        url: row.get(2)?,
                        title: row.get(3)?,
                        published: row.get(4)?,
                        summary: row.get(5)?,
                        body: row.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    /// Stores a web search result (or finds the stored copy of that URL) and returns its id.
    pub fn upsert_web(&self, article: &NewArticle, now: i64) -> Result<i64> {
        self.conn.execute(
            "INSERT OR IGNORE INTO articles (source, origin, url, title, published, fetched, summary, body)
             VALUES (?1, 'web', ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                article.source,
                article.url,
                article.title,
                article.published,
                now,
                article.summary,
                article.body
            ],
        )?;
        Ok(self.conn.query_row(
            "SELECT id FROM articles WHERE url = ?1",
            [&article.url],
            |r| r.get(0),
        )?)
    }

    pub fn set_body(&self, id: i64, body: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE articles SET body = ?2 WHERE id = ?1",
            params![id, body],
        )?;
        Ok(())
    }

    pub fn topic_state(&self, name: &str) -> Result<Option<(i64, String)>> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_checked, notes FROM topics WHERE name = ?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    pub fn save_topic_state(&self, name: &str, now: i64, notes: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO topics (name, last_checked, notes) VALUES (?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET last_checked = excluded.last_checked, notes = excluded.notes",
            params![name, now, notes],
        )?;
        Ok(())
    }

    pub fn add_topic_update(&self, topic: &str, now: i64, json: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO topic_updates (topic, created, json) VALUES (?1, ?2, ?3)",
            params![topic, now, json],
        )?;
        Ok(())
    }

    /// Topic updates not yet delivered: (id, topic, json).
    pub fn pending_topic_updates(&self) -> Result<Vec<(i64, String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, topic, json FROM topic_updates WHERE delivered = 0 ORDER BY created",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_topic_updates_delivered(&self, ids: &[i64]) -> Result<()> {
        for id in ids {
            self.conn
                .execute("UPDATE topic_updates SET delivered = 1 WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    pub fn record_spend(&self, ts: i64, provider: &str, usd: f64, note: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO spend (ts, provider, usd, note) VALUES (?1, ?2, ?3, ?4)",
            params![ts, provider, usd, note],
        )?;
        Ok(())
    }

    /// USD recorded for a provider at or after `since`.
    pub fn spend_since(&self, provider: &str, since: i64) -> Result<f64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(usd), 0.0) FROM spend WHERE provider = ?1 AND ts >= ?2",
            params![provider, since],
            |r| r.get(0),
        )?)
    }

    pub fn get_kv(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_kv(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn last_digest_time(&self) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row("SELECT MAX(created) FROM digests", [], |row| row.get(0))?)
    }

    pub fn record_digest(&self, json: &str, now: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO digests (created, json) VALUES (?1, ?2)",
            params![now, json],
        )?;
        Ok(())
    }

    /// Deletes articles collected before `cutoff`. Returns how many.
    pub fn prune(&self, cutoff: i64) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM articles WHERE fetched < ?1", [cutoff])?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn article(url: &str, title: &str, body: &str) -> NewArticle {
        NewArticle {
            source: "Test".into(),
            url: url.into(),
            title: title.into(),
            published: Some(1_700_000_000),
            summary: String::new(),
            body: body.into(),
        }
    }

    #[test]
    fn insert_dedupes_by_url() {
        let db = Db::open_in_memory().unwrap();
        let a = article(
            "https://x.test/1",
            "Bouldering access",
            "Land managers met.",
        );
        assert!(db.insert(&a, 100).unwrap());
        assert!(!db.insert(&a, 200).unwrap());
        assert!(db.has_url("https://x.test/1").unwrap());
    }

    #[test]
    fn search_finds_body_text_and_respects_window() {
        let db = Db::open_in_memory().unwrap();
        db.insert(
            &article("https://x.test/1", "One", "Drone surveillance contract"),
            100,
        )
        .unwrap();
        db.insert(
            &article("https://x.test/2", "Two", "Unrelated gardening"),
            100,
        )
        .unwrap();
        db.insert(
            &article("https://x.test/3", "Three", "Old surveillance story"),
            10,
        )
        .unwrap();
        let hits = db.search("surveillance", 50, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "One");
    }

    #[test]
    fn fts_syntax_in_queries_is_neutralised() {
        assert_eq!(
            fts_query("title:foo* OR \"bar\" NEAR(baz)").unwrap(),
            "\"title\" OR \"foo\" OR \"or\" OR \"bar\" OR \"near\" OR \"baz\""
        );
        assert!(fts_query("*** ()").is_none());
        let db = Db::open_in_memory().unwrap();
        db.insert(&article("https://x.test/1", "One", "text"), 100)
            .unwrap();
        // Would be an FTS5 syntax error if passed through raw.
        db.search("\"unbalanced AND (", 0, 10).unwrap();
    }

    #[test]
    fn web_results_are_searchable_but_not_listed_as_new() {
        let db = Db::open_in_memory().unwrap();
        let id = db
            .upsert_web(&article("https://w.test/1", "Season 3 date", ""), 100)
            .unwrap();
        assert_eq!(
            db.upsert_web(&article("https://w.test/1", "dup", ""), 100)
                .unwrap(),
            id
        );
        db.set_body(id, "premieres in March").unwrap();
        let hits = db.search("premieres", 0, 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].kind, "web");
        assert!(db.collected_since(0, 10).unwrap().is_empty());
    }

    #[test]
    fn topic_state_round_trips() {
        let db = Db::open_in_memory().unwrap();
        assert!(db.topic_state("t").unwrap().is_none());
        db.save_topic_state("t", 5, "a").unwrap();
        db.save_topic_state("t", 9, "b").unwrap();
        assert_eq!(db.topic_state("t").unwrap(), Some((9, "b".to_string())));
        db.add_topic_update("t", 9, "{}").unwrap();
        let pending = db.pending_topic_updates().unwrap();
        assert_eq!(pending.len(), 1);
        db.mark_topic_updates_delivered(&[pending[0].0]).unwrap();
        assert!(db.pending_topic_updates().unwrap().is_empty());
    }

    #[test]
    fn spend_ledger_sums_by_provider_and_time() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.spend_since("kagi", 0).unwrap(), 0.0);
        db.record_spend(10, "kagi", 0.5, "old").unwrap();
        db.record_spend(100, "kagi", 0.25, "new").unwrap();
        db.record_spend(100, "deepinfra", 2.0, "").unwrap();
        assert_eq!(db.spend_since("kagi", 50).unwrap(), 0.25);
        assert_eq!(db.spend_since("deepinfra", 0).unwrap(), 2.0);
        db.set_kv("k", "a").unwrap();
        db.set_kv("k", "b").unwrap();
        assert_eq!(db.get_kv("k").unwrap().as_deref(), Some("b"));
    }

    #[test]
    fn prune_removes_old_rows_from_index() {
        let db = Db::open_in_memory().unwrap();
        db.insert(&article("https://x.test/1", "One", "ukraine"), 10)
            .unwrap();
        assert_eq!(db.prune(50).unwrap(), 1);
        assert!(db.search("ukraine", 0, 10).unwrap().is_empty());
    }
}
