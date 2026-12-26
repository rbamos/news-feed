//! news-feed: collects news, has agents read and follow up on it, and sends a digest.
//!
//! See usage.txt for the commands. The systemd timer runs `news-feed run`
//! hourly; each run collects, then does whichever tasks and digest are due.

mod budget;
mod clock;
mod config;
mod db;
mod deliver;
mod fetch;
mod gmail;
mod harness;
mod kagi;
mod llm;
mod render;
mod schedule;
mod sources;
mod tasks;
mod text;
mod tools;

use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::json;

use jiff::tz::TimeZone;

use crate::budget::{Gate, KagiPrices, Meter};
use crate::config::Config;
use crate::config::{Deliver, Task};
use crate::db::Db;
use crate::harness::{Limits, Outcome};
use crate::kagi::KagiClient;
use crate::llm::OpenAiCompatible;
use crate::render::TaskResult;
use crate::tasks::digest::{self, DigestTask};
use crate::tasks::scheduled::{self, TaskReport, TaskRun};
use crate::tools::archive::Archive;
use crate::tools::web::Web;

struct Args {
    command: String,
    /// For `task NAME`.
    argument: Option<String>,
    config: Option<PathBuf>,
    dry_run: bool,
    /// For `gmail-auth`: the loopback port (0 picks a free one).
    port: u16,
}

fn parse_args() -> Result<Args> {
    let mut command = None;
    let mut argument = None;
    let mut config = None;
    let mut dry_run = false;
    let mut port = 0;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                config = Some(PathBuf::from(args.next().context("--config needs a path")?))
            }
            "--dry-run" => dry_run = true,
            "--port" => {
                port = args
                    .next()
                    .and_then(|p| p.parse().ok())
                    .context("--port needs a port number")?
            }
            "-h" | "--help" => {
                println!("{}", include_str!("usage.txt"));
                std::process::exit(0);
            }
            other if command.is_none() && !other.starts_with('-') => {
                command = Some(other.to_string())
            }
            other if argument.is_none() && !other.starts_with('-') => {
                argument = Some(other.to_string())
            }
            other => bail!("unexpected argument {other:?}; see --help"),
        }
    }
    Ok(Args {
        command: command.context("missing command; see --help")?,
        argument,
        config,
        dry_run,
        port,
    })
}

fn now() -> i64 {
    clock::now()
}

fn today(tz: &TimeZone) -> String {
    clock::format_in(now(), "%Y-%m-%d (%A)", tz).unwrap_or_default()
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

/// What agent runs share: the model client, Kagi, the spend meter.
struct Agents {
    model: OpenAiCompatible,
    kagi: Option<KagiClient>,
    meter: Arc<Meter>,
    prices: KagiPrices,
}

impl Agents {
    fn new(config: &Config, meter: Arc<Meter>) -> Result<Agents> {
        Ok(Agents {
            model: OpenAiCompatible::new(&config.llm, meter.clone())?,
            kagi: config.kagi.as_ref().map(KagiClient::new).transpose()?,
            prices: KagiPrices::from_config(config.budget.as_ref()),
            meter,
        })
    }

    fn limits(&self, config: &Config) -> Limits {
        let mut limits = Limits::new(config.llm.max_turns);
        limits.meter = Some(self.meter.clone());
        limits
    }

    /// Whether enough budget is left to start another agent run.
    fn can_start(&self, config: &Config) -> bool {
        match (self.meter.left(), &config.budget) {
            (Some(left), Some(budget)) => left >= budget.reserve_usd,
            _ => true,
        }
    }

    fn web<'a>(
        &'a self,
        config: &Config,
        db: &'a Db,
        now: i64,
        task: Option<&Task>,
    ) -> Option<Web<'a, KagiClient>> {
        let (client, k) = (self.kagi.as_ref()?, config.kagi.as_ref()?);
        let searches = task.and_then(|t| t.max_searches).unwrap_or(k.max_searches);
        let reads = task.and_then(|t| t.max_reads).unwrap_or(k.max_reads);
        Some(Web::new(client, db, now, searches, reads).metered(self.meter.clone(), self.prices))
    }
}

/// Shared by every step of one invocation.
struct Ctx<'a> {
    config: &'a Config,
    db: &'a Db,
    dir: &'a Path,
    tz: TimeZone,
    dry_run: bool,
}

impl Ctx<'_> {
    fn date(&self, seconds: i64) -> String {
        clock::format_in(seconds, "%Y-%m-%d", &self.tz).unwrap_or_default()
    }

    fn due_tasks(&self, t: i64) -> Result<Vec<&Task>> {
        let mut due = Vec::new();
        for task in &self.config.tasks {
            let last = self.db.task_state(&task.name)?.map(|s| s.0);
            if task.schedule.is_due(last, t, &self.tz) {
                due.push(task);
            }
        }
        Ok(due)
    }

    fn digest_due(&self, t: i64) -> Result<bool> {
        let last = self
            .db
            .get_kv(DIGEST_LAST_RUN)?
            .and_then(|v| v.parse().ok());
        Ok(self.config.digest.schedule.is_due(last, t, &self.tz))
    }
}

const DIGEST_LAST_RUN: &str = "digest_last_run";

/// Sends to every configured channel; with none configured, prints instead.
async fn deliver_all(config: &Config, rendered: &render::Rendered) -> Result<()> {
    let channels = &config.delivery;
    if channels.is_empty() {
        eprintln!("no delivery configured; printing instead");
        println!("{}", rendered.text);
        return Ok(());
    }
    let mut delivered = false;
    if let Some(email) = &channels.email {
        match deliver::email(email, rendered).await {
            Ok(()) => delivered = true,
            Err(e) => eprintln!("email delivery failed: {e:#}"),
        }
    }
    if let Some(gmail) = &channels.gmail {
        match deliver::gmail(gmail, rendered).await {
            Ok(()) => delivered = true,
            Err(e) => eprintln!("Gmail delivery failed: {e:#}"),
        }
    }
    if let Some(discord) = &channels.discord {
        match deliver::discord(discord, rendered).await {
            Ok(()) => delivered = true,
            Err(e) => eprintln!("Discord delivery failed: {e:#}"),
        }
    }
    if !delivered {
        bail!("every delivery channel failed");
    }
    Ok(())
}

/// Runs one scheduled task now, and delivers or stores its result.
async fn run_task(ctx: &Ctx<'_>, agents: &Agents, task: &Task) -> Result<()> {
    let (config, db) = (ctx.config, ctx.db);
    let state = db.task_state(&task.name)?;
    let t = now();
    eprintln!("task {:?}: running", task.name);
    let web = agents.web(config, db, t, Some(task));
    let opening =
        scheduled::opening_message(task, state.clone(), &today(&ctx.tz), web.is_some(), |s| {
            ctx.date(s)
        });
    let mut run = TaskRun {
        archive: Archive { db, now: t },
        web,
    };
    let outcome = harness::run(
        &agents.model,
        &mut run,
        scheduled::SYSTEM_PROMPT,
        opening,
        &agents.limits(config),
    )
    .await;
    agents.meter.flush(db, now())?;
    save_transcript(ctx.dir, &format!("task-{}", task.name), &outcome);

    let report = match outcome.result {
        Ok(report) => report,
        Err(e) => {
            // Marked as run anyway (keeping the old notes), so a failing task
            // waits for its next scheduled time instead of retrying hourly.
            if !ctx.dry_run {
                let notes = state.map(|s| s.1).unwrap_or_default();
                db.save_task_state(&task.name, t, &notes)?;
            }
            return Err(e.context(format!("task {:?} failed", task.name)));
        }
    };
    if ctx.dry_run {
        let result = TaskResult {
            task: task.name.clone(),
            report,
        };
        let r = render::render(&format!("{} (dry run)", task.name), None, &[result], db)?;
        println!("{}", r.text);
        return Ok(());
    }
    db.save_task_state(
        &task.name,
        t,
        &scheduled::clean_notes(&report.notes_for_next_time),
    )?;
    if !report.worth_sending(task.mode) {
        eprintln!("task {:?}: nothing new", task.name);
        return Ok(());
    }
    if task.deliver == Deliver::Now {
        let result = TaskResult {
            task: task.name.clone(),
            report: report.clone(),
        };
        let subject = format!("{}: {}", task.name, ctx.date(t));
        let sent = match render::render(&subject, None, &[result], db) {
            Ok(rendered) => deliver_all(config, &rendered).await,
            Err(e) => Err(e),
        };
        match sent {
            Ok(()) => {
                eprintln!("task {:?}: sent", task.name);
                return Ok(());
            }
            Err(e) => eprintln!(
                "task {:?}: sending failed, keeping it for the digest: {e:#}",
                task.name
            ),
        }
    }
    db.add_task_result(&task.name, t, &serde_json::to_string(&report)?)?;
    eprintln!("task {:?}: saved for the next digest", task.name);
    Ok(())
}

async fn run_tasks(ctx: &Ctx<'_>, agents: &Agents, due: &[&Task]) -> Result<()> {
    let mut failed = Vec::new();
    for task in due {
        if !agents.can_start(ctx.config) {
            eprintln!("monthly spend cap nearly reached; skipping the remaining tasks");
            break;
        }
        if let Err(e) = run_task(ctx, agents, task).await {
            eprintln!("{e:#}");
            failed.push(task.name.as_str());
        }
    }
    if !failed.is_empty() {
        bail!("tasks failed: {}", failed.join(", "));
    }
    Ok(())
}

async fn run_digest(ctx: &Ctx<'_>, agents: &Agents) -> Result<()> {
    let (config, db) = (ctx.config, ctx.db);
    let t = now();
    if !ctx.dry_run {
        db.set_kv(DIGEST_LAST_RUN, &t.to_string())?;
    }
    let lookback = t - i64::from(config.digest.lookback_hours) * 3_600;
    let since = db
        .last_digest_time()?
        .map_or(lookback, |last| last.max(lookback));
    let listed = digest::new_articles(db, since)?;

    let mut results = Vec::new();
    let mut result_ids = Vec::new();
    for (id, task, raw) in db.pending_task_results()? {
        result_ids.push(id);
        match serde_json::from_str::<TaskReport>(&raw) {
            Ok(report) => results.push(TaskResult { task, report }),
            Err(e) => eprintln!("skipping unreadable task result {id}: {e}"),
        }
    }

    if listed.is_empty() && results.is_empty() {
        eprintln!("nothing new since the last digest");
        return Ok(());
    }

    let mut digest_result = None;
    if !listed.is_empty() && !agents.can_start(config) {
        eprintln!("monthly spend cap nearly reached; skipping the digest agent");
        if results.is_empty() {
            return Ok(());
        }
    } else if !listed.is_empty() {
        eprintln!("digest: {} new articles", listed.len());
        let web = agents.web(config, db, t, None);
        let opening = digest::opening_message(
            &listed,
            &config.digest.interests,
            config.digest.max_items,
            web.is_some(),
            &today(&ctx.tz),
        );
        let mut task = DigestTask {
            archive: Archive { db, now: t },
            web,
            max_items: config.digest.max_items,
        };
        let outcome = harness::run(
            &agents.model,
            &mut task,
            digest::SYSTEM_PROMPT,
            opening,
            &agents.limits(config),
        )
        .await;
        agents.meter.flush(db, now())?;
        save_transcript(ctx.dir, "digest", &outcome);
        match outcome.result {
            Ok(d) => digest_result = Some(d),
            Err(e) if !results.is_empty() => {
                eprintln!("digest failed, sending task results only: {e:#}")
            }
            Err(e) => return Err(e.context("digest failed")),
        }
    }

    let subject = format!("News digest, {}", today(&ctx.tz));
    let rendered = render::render(&subject, digest_result.as_ref(), &results, db)?;
    if ctx.dry_run {
        println!("{}", rendered.text);
        return Ok(());
    }
    deliver_all(config, &rendered).await?;
    if let Some(d) = &digest_result {
        db.record_digest(&serde_json::to_string(d)?, t)?;
    }
    db.mark_task_results_delivered(&result_ids)?;
    eprintln!("digest sent");
    Ok(())
}

/// Tells the reader, once per month, that agents are paused by the spend cap.
async fn notify_cap_reached(ctx: &Ctx<'_>, status: &budget::Status) -> Result<()> {
    let month = clock::format(now(), "%Y-%m").unwrap_or_default();
    eprintln!(
        "monthly spend cap reached: ${:.2} of ${:.2}; agents paused until next month",
        status.spent(),
        status.cap
    );
    if ctx.dry_run || ctx.db.get_kv("cap_notice_month")?.as_deref() == Some(month.as_str()) {
        return Ok(());
    }
    let text = format!(
        "news-feed has spent ${:.2} of its ${:.2} monthly cap, so digests and scheduled tasks \
         are paused until next month (UTC). Collection continues, and pending task results \
         will be sent with the next digest. To change the cap, edit [budget] in the config.",
        status.spent(),
        status.cap
    );
    let rendered = render::notice("News digest paused: monthly spend cap reached", &text);
    deliver_all(ctx.config, &rendered).await?;
    ctx.db.set_kv("cap_notice_month", &month)?;
    Ok(())
}

async fn print_spend(config: &Config, db: &Db) -> Result<()> {
    let Some(b) = &config.budget else {
        println!("no [budget] set: spending is not capped");
        println!(
            "  recorded this month: DeepInfra ${:.2}, Kagi ${:.2}",
            db.spend_since(budget::DEEPINFRA, budget::month_start(now()))?,
            db.spend_since(budget::KAGI, budget::month_start(now()))?
        );
        return Ok(());
    };
    let status = budget::status(config, b, db, now()).await?;
    println!("spend this month (UTC):");
    match status.deepinfra_api {
        Some(api) => println!(
            "  DeepInfra: ${api:.2} per its billing API, ${:.2} recorded here",
            status.deepinfra_recorded
        ),
        None => println!(
            "  LLM:       ${:.2} recorded here (no billing API for this provider)",
            status.deepinfra_recorded
        ),
    }
    println!("  Kagi:      ${:.2} recorded here", status.kagi_recorded);
    println!(
        "  total:     ${:.2} of ${:.2} cap (agents stop with ${:.2} left)",
        status.spent(),
        status.cap,
        b.reserve_usd
    );
    Ok(())
}

fn print_summary(config: &Config) -> Result<()> {
    let yes_no = |b: bool| if b { "yes" } else { "no" };
    println!("config OK");
    println!(
        "  timezone:   {}",
        config.timezone.as_deref().unwrap_or("UTC")
    );
    println!("  database:   {}", config.database_path()?.display());
    println!(
        "  model:      {} via {}",
        config.llm.model, config.llm.base_url
    );
    println!("  feeds:      {}", config.feeds.len());
    println!("  guardian:   {}", yes_no(config.guardian.is_some()));
    println!(
        "  kagi:       {}",
        if config.kagi.is_some() {
            "yes"
        } else {
            "no (agents cannot search the web)"
        }
    );
    println!("  digest:     {}", config.digest.schedule);
    println!("  interests:  {}", config.digest.interests.len());
    match &config.budget {
        Some(b) => println!("  budget:     ${:.2}/month", b.monthly_usd),
        None => println!("  budget:     none (spending is not capped)"),
    }
    let mut channels = Vec::new();
    if config.delivery.email.is_some() {
        channels.push("email");
    }
    if let Some(g) = &config.delivery.gmail {
        channels.push(if g.refresh_token.is_some() {
            "gmail"
        } else {
            "gmail (not authorized yet: run gmail-auth)"
        });
    }
    if config.delivery.discord.is_some() {
        channels.push("discord");
    }
    println!(
        "  delivery:   {}",
        if channels.is_empty() {
            "none (prints to stdout)".to_string()
        } else {
            channels.join(", ")
        }
    );
    println!("  tasks:      {}", config.tasks.len());
    for t in &config.tasks {
        println!(
            "    {:?}: {:?}, {}, deliver {:?}",
            t.name, t.mode, t.schedule, t.deliver
        );
    }
    Ok(())
}

/// What to do in this invocation.
enum Plan<'a> {
    /// Scheduled: whatever is due.
    Due,
    /// One task now, regardless of its schedule.
    Task(&'a Task),
    /// The digest now.
    Digest,
}

async fn run_agents(ctx: &Ctx<'_>, plan: Plan<'_>) -> Result<()> {
    let t = now();
    let (tasks, digest_now): (Vec<&Task>, bool) = match plan {
        Plan::Due => (ctx.due_tasks(t)?, ctx.digest_due(t)?),
        Plan::Task(task) => (vec![task], false),
        Plan::Digest => (Vec::new(), true),
    };
    // Nothing due: no model calls, and no billing API calls either.
    if tasks.is_empty() && !digest_now {
        eprintln!("nothing due");
        return Ok(());
    }
    let agents = match budget::gate(ctx.config, ctx.db, t).await? {
        Gate::CapReached(status) => return notify_cap_reached(ctx, &status).await,
        Gate::Open(meter) => Agents::new(ctx.config, meter)?,
    };
    // Tasks first, so results meant for the digest make it into this one.
    let tasks_result = run_tasks(ctx, &agents, &tasks).await;
    if digest_now {
        run_digest(ctx, &agents).await?;
    }
    tasks_result
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;
    let config = config::load(args.config)?;
    if args.command == "check-config" {
        return print_summary(&config);
    }
    if args.command == "gmail-auth" {
        let gmail = config.delivery.gmail.as_ref().context(
            "add a [delivery.gmail] section with client_id, client_secret, from and to first",
        )?;
        return gmail::authorize(gmail, args.port).await;
    }
    let (db, dir) = open_db(&config)?;
    let ctx = Ctx {
        config: &config,
        db: &db,
        dir: &dir,
        tz: schedule::timezone(config.timezone.as_deref())?,
        dry_run: args.dry_run,
    };
    match args.command.as_str() {
        "collect" => collect(&config, &db).await,
        "spend" => print_spend(&config, &db).await,
        "tasks" => {
            let due = ctx.due_tasks(now())?;
            if due.is_empty() {
                eprintln!("no tasks due");
                return Ok(());
            }
            run_agents_for(&ctx, due).await
        }
        "task" => {
            let name = args.argument.context("usage: news-feed task NAME")?;
            let task = config
                .tasks
                .iter()
                .find(|t| t.name.eq_ignore_ascii_case(&name))
                .with_context(|| format!("no task named {name:?}; see check-config"))?;
            run_agents(&ctx, Plan::Task(task)).await
        }
        "digest" => run_agents(&ctx, Plan::Digest).await,
        "run" => {
            collect(&config, &db).await?;
            let result = run_agents(&ctx, Plan::Due).await;
            prune_transcripts(&dir, config.storage.retention_days.unwrap_or(30));
            result
        }
        other => bail!("unknown command {other:?}; see --help"),
    }
}

/// `tasks`: the due tasks only, not the digest.
async fn run_agents_for(ctx: &Ctx<'_>, due: Vec<&Task>) -> Result<()> {
    let agents = match budget::gate(ctx.config, ctx.db, now()).await? {
        Gate::CapReached(status) => return notify_cap_reached(ctx, &status).await,
        Gate::Open(meter) => Agents::new(ctx.config, meter)?,
    };
    run_tasks(ctx, &agents, &due).await
}
