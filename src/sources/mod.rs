//! Collection: plain code decides what is fetched; the model never chooses a URL.

pub mod guardian;
pub mod rss;

use anyhow::Result;

use crate::config::Config;
use crate::db::Db;
use crate::fetch::{Fetcher, host_of};

/// Every host collection may contact, derived from the config.
pub fn allowed_hosts(config: &Config) -> Vec<String> {
    let mut hosts: Vec<String> = config
        .feeds
        .iter()
        .flat_map(|f| {
            let mut h = f.article_hosts.clone();
            h.extend(host_of(&f.url));
            h
        })
        .collect();
    if config.guardian.is_some() {
        hosts.push(guardian::HOST.to_string());
    }
    hosts
}

pub struct Summary {
    pub new_articles: usize,
    pub failed_sources: Vec<String>,
}

/// Collects from every source. One source failing does not stop the others.
pub async fn collect_all(config: &Config, db: &Db, now: i64) -> Result<Summary> {
    let fetcher = Fetcher::new(&config.http, allowed_hosts(config))?;
    let mut summary = Summary {
        new_articles: 0,
        failed_sources: Vec::new(),
    };

    let mut batches = Vec::new();
    for feed in &config.feeds {
        let known = |url: &str| db.has_url(url).unwrap_or(false);
        batches.push((feed.name.clone(), rss::collect(&fetcher, feed, known).await));
    }
    if let Some(g) = &config.guardian {
        batches.push((
            "The Guardian".to_string(),
            guardian::collect(&fetcher, g).await,
        ));
    }

    for (name, result) in batches {
        match result {
            Ok(articles) => {
                let mut added = 0;
                for article in &articles {
                    if db.insert(article, now)? {
                        added += 1;
                    }
                }
                eprintln!("{name}: {added} new");
                summary.new_articles += added;
            }
            Err(e) => {
                eprintln!("{name}: failed: {e:#}");
                summary.failed_sources.push(name);
            }
        }
    }

    let retention = i64::from(config.storage.retention_days.unwrap_or(30));
    let pruned = db.prune(now - retention * 86_400)?;
    if pruned > 0 {
        eprintln!("pruned {pruned} old articles");
    }
    Ok(summary)
}
