//! news-feed: collects news, has agents read and follow up on it, and sends a digest.
//!
//! Commands:
//!   collect             fetch feeds and APIs into the local database
//!   topics              check tracked topics that are due
//!   digest [--dry-run]  write and send the digest (with pending topic updates)
//!   run [--dry-run]     collect, topics, digest
//!   check-config        validate the config and print a summary (no secrets)
//!
//! Options: --config PATH (default ~/.config/news-feed/config.toml)

mod clock;
mod config;
mod db;
mod deliver;
mod fetch;
mod harness;
mod kagi;
mod llm;
mod render;
mod sources;
mod tasks;
mod text;
mod tools;

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::json;

use crate::config::Config;
use crate::db::Db;
use crate::harness::{Limits, Outcome};
use crate::kagi::KagiClient;
use crate::llm::OpenAiCompatible;
use crate::render::TopicUpdate;
use crate::tasks::digest::{self, DigestTask};
use crate::tasks::topics::{self, Status, TopicReport, TopicTask};
use crate::tools::archive::Archive;
use crate::tools::web::Web;

struct Args {
    command: String,
    config: Option<PathBuf>,
    dry_run: bool,
}

fn parse_args() -> Result<Args> {
    let mut command = None;
    let mut config = None;
    let mut dry_run = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                config = Some(PathBuf::from(args.next().context("--config needs a path")?))
            }
            "--dry-run" => dry_run = true,
            "-h" | "--help" => {
                println!("{}", include_str!("usage.txt"));
                std::process::exit(0);
            }
            other if command.is_none() && !other.starts_with('-') => {
                command = Some(other.to_string())
            }
            other => bail!("unexpected argument {other:?}; see --help"),
        }
    }
    Ok(Args {
        command: command.context("missing command; see --help")?,
        config,
        dry_run,
    })
}

fn now() -> i64 {
    clock::now()
}

fn today() -> String {
    clock::format(now(), "%Y-%m-%d (%A)").unwrap_or_default()
}

/// The data directory holds article text and agent transcripts: owner-only.
fn open_db(config: &Config) -> Result<(Db, PathBuf)> {
    let path = config.database_path()?;
    let dir = path
        .parent()
        .context("database path has no directory")?
        .to_path_buf();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    Ok((Db::open(&path)?, dir))
}

/// Saves an agent run's full transcript, for auditing what it read and did.
fn save_transcript<T>(dir: &Path, task: &str, outcome: &Outcome<T>) {
    let transcripts = dir.join("transcripts");
    let result = (|| -> Result<()> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&transcripts)?;
        let safe: String = task
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .take(60)
            .collect();
        let name = format!(
            "{}-{safe}.json",
            clock::format(now(), "%Y%m%dT%H%M%S").unwrap_or_default()
        );
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(transcripts.join(name))?;
        let record = json!({
            "task": task,
            "ok": outcome.result.is_ok(),
            "error": outcome.result.as_ref().err().map(|e| format!("{e:#}")),
            "messages": outcome.transcript,
        });
        file.write_all(serde_json::to_string_pretty(&record)?.as_bytes())?;
        Ok(())
    })();
    if let Err(e) = result {
        eprintln!("could not save transcript: {e:#}");
    }
}

fn prune_transcripts(dir: &Path, days: u32) {
    let Ok(entries) = std::fs::read_dir(dir.join("transcripts")) else {
        return;
    };
    let cutoff =
        std::time::SystemTime::now() - std::time::Duration::from_secs(u64::from(days) * 86_400);
    for entry in entries.flatten() {
        if entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

async fn collect(config: &Config, db: &Db) -> Result<()> {
    let summary = sources::collect_all(config, db, now()).await?;
    eprintln!("collected {} new articles", summary.new_articles);
    if !summary.failed_sources.is_empty() {
        eprintln!("failed sources: {}", summary.failed_sources.join(", "));
    }
    Ok(())
}

async fn check_topics(
    config: &Config,
    db: &Db,
    dir: &Path,
    model: &OpenAiCompatible,
) -> Result<()> {
    let Some(kagi_config) = &config.kagi else {
        return Ok(());
    };
    let kagi = KagiClient::new(kagi_config)?;
    let limits = Limits::new(config.llm.max_turns);
    for topic in &config.topics {
        let state = db.topic_state(&topic.name)?;
        let t = now();
        if !topics::is_due(topic, state.as_ref().map(|s| s.0), t) {
            continue;
        }
        eprintln!("topic {:?}: checking", topic.name);
        let mut task = TopicTask {
            archive: Archive { db, now: t },
            web: Web::new(
                &kagi,
                db,
                t,
                kagi_config.max_searches,
                kagi_config.max_reads,
            ),
        };
        let opening = topics::opening_message(topic, state, &today());
        let outcome = harness::run(model, &mut task, topics::SYSTEM_PROMPT, opening, &limits).await;
        save_transcript(dir, &format!("topic-{}", topic.name), &outcome);
        match outcome.result {
            Ok(report) => {
                // Notes are fed back next time inside <notes> tags; keep them from closing the tag.
                let notes = report
                    .notes_for_next_time
                    .replace("<notes>", "")
                    .replace("</notes>", "");
                db.save_topic_state(&topic.name, t, &notes)?;
                if report.status == Status::Update {
                    eprintln!("topic {:?}: update found", topic.name);
                    db.add_topic_update(&topic.name, t, &serde_json::to_string(&report)?)?;
                } else {
                    eprintln!("topic {:?}: no change", topic.name);
                }
            }
            // Not marked as checked, so it is retried on the next run.
            Err(e) => eprintln!("topic {:?}: failed: {e:#}", topic.name),
        }
    }
    Ok(())
}

async fn run_digest(
    config: &Config,
    db: &Db,
    dir: &Path,
    model: &OpenAiCompatible,
    dry_run: bool,
) -> Result<()> {
    let t = now();
    let lookback = t - i64::from(config.digest.lookback_hours) * 3_600;
    let since = db
        .last_digest_time()?
        .map_or(lookback, |last| last.max(lookback));
    let listed = digest::new_articles(db, since)?;

    let pending = db.pending_topic_updates()?;
    let mut updates = Vec::new();
    let mut update_ids = Vec::new();
    for (id, topic, raw) in pending {
        update_ids.push(id);
        match serde_json::from_str::<TopicReport>(&raw) {
            Ok(report) => updates.push(TopicUpdate { topic, report }),
            Err(e) => eprintln!("skipping unreadable topic update {id}: {e}"),
        }
    }

    if listed.is_empty() && updates.is_empty() {
        eprintln!("nothing new since the last digest");
        return Ok(());
    }

    let mut digest_result = None;
    if !listed.is_empty() {
        eprintln!("digest: {} new articles", listed.len());
        let kagi = config.kagi.as_ref().map(KagiClient::new).transpose()?;
        let web = match (&kagi, &config.kagi) {
            (Some(client), Some(k)) => Some(Web::new(client, db, t, k.max_searches, k.max_reads)),
            _ => None,
        };
        let has_web = web.is_some();
        let mut task = DigestTask {
            archive: Archive { db, now: t },
            web,
            max_items: config.digest.max_items,
        };
        let opening = digest::opening_message(
            &listed,
            &config.digest.interests,
            config.digest.max_items,
            has_web,
            &today(),
        );
        let limits = Limits::new(config.llm.max_turns);
        let outcome = harness::run(model, &mut task, digest::SYSTEM_PROMPT, opening, &limits).await;
        save_transcript(dir, "digest", &outcome);
        match outcome.result {
            Ok(d) => digest_result = Some(d),
            Err(e) if !updates.is_empty() => {
                eprintln!("digest failed, sending topic updates only: {e:#}")
            }
            Err(e) => return Err(e.context("digest failed")),
        }
    }

    let rendered = render::render(digest_result.as_ref(), &updates, db, &today())?;
    let channels = &config.delivery;
    if dry_run || (channels.email.is_none() && channels.discord.is_none()) {
        if !dry_run {
            eprintln!("no delivery configured; printing instead");
        }
        println!("{}", rendered.text);
        if dry_run {
            return Ok(());
        }
    }
    let mut delivered = false;
    if let Some(email) = &channels.email {
        match deliver::email(email, &rendered).await {
            Ok(()) => delivered = true,
            Err(e) => eprintln!("email delivery failed: {e:#}"),
        }
    }
    if let Some(discord) = &channels.discord {
        match deliver::discord(discord, &rendered).await {
            Ok(()) => delivered = true,
            Err(e) => eprintln!("Discord delivery failed: {e:#}"),
        }
    }
    let printed_only = channels.email.is_none() && channels.discord.is_none();
    if !delivered && !printed_only {
        bail!("every delivery channel failed");
    }
    if let Some(d) = &digest_result {
        db.record_digest(&serde_json::to_string(d)?, t)?;
    }
    db.mark_topic_updates_delivered(&update_ids)?;
    eprintln!("digest sent");
    Ok(())
}

fn print_summary(config: &Config) -> Result<()> {
    println!("config OK");
    println!("  database:   {}", config.database_path()?.display());
    println!(
        "  model:      {} via {}",
        config.llm.model, config.llm.base_url
    );
    println!("  feeds:      {}", config.feeds.len());
    println!(
        "  guardian:   {}",
        if config.guardian.is_some() {
            "yes"
        } else {
            "no"
        }
    );
    println!(
        "  kagi:       {}",
        if config.kagi.is_some() {
            "yes"
        } else {
            "no (agents cannot search the web)"
        }
    );
    println!("  topics:     {}", config.topics.len());
    println!("  interests:  {}", config.digest.interests.len());
    println!(
        "  delivery:   {}{}",
        if config.delivery.email.is_some() {
            "email "
        } else {
            ""
        },
        if config.delivery.discord.is_some() {
            "discord"
        } else {
            ""
        }
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;
    let config = config::load(args.config)?;
    if args.command == "check-config" {
        return print_summary(&config);
    }
    let (db, dir) = open_db(&config)?;
    let model = OpenAiCompatible::new(&config.llm)?;
    match args.command.as_str() {
        "collect" => collect(&config, &db).await,
        "topics" => check_topics(&config, &db, &dir, &model).await,
        "digest" => run_digest(&config, &db, &dir, &model, args.dry_run).await,
        "run" => {
            collect(&config, &db).await?;
            check_topics(&config, &db, &dir, &model).await?;
            let result = run_digest(&config, &db, &dir, &model, args.dry_run).await;
            prune_transcripts(&dir, config.storage.retention_days.unwrap_or(30));
            result
        }
        other => bail!("unknown command {other:?}; see --help"),
    }
}
