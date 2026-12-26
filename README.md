# news-feed

Collects news on a schedule, has LLM agents read it and search the web for
follow-ups, runs research tasks you write in plain words on a schedule, and
sends you a digest by email
and/or Discord. Built to keep its attack surface small.

## What it does

1. **Collect.** Fetches RSS/Atom feeds and the Guardian's content API into a
   local SQLite database with full-text search. Plain code decides what is
   fetched; no model is involved.
2. **Scheduled tasks.** Each `[[tasks]]` entry is a request in plain words
   with a schedule, such as "every Friday, what happened with climbing access
   this week" or "tell me when season 3 of a show gets a release date". When
   one is due, an agent works on it with web search (Kagi) and the collected
   news, and keeps short notes for its next run. In `report` mode it always
   sends what it found; in `watch` mode, only what changed.
3. **Digest.** An agent reads the articles collected since the last digest,
   ranks them against your interests, searches the web for follow-ups on the
   important stories, and writes the digest.
4. **Deliver.** By Gmail (API, send-only token), email (SMTP) and/or a
   Discord webhook. Task results go
   into the next digest, or out right away with `deliver = "now"`.

Example task:

```toml
[[tasks]]
name = "Actively exploited vulnerabilities"
prompt = """
Check for newly disclosed vulnerabilities that are being exploited in the wild
and affect Linux servers, OpenSSH, systemd, or widely used Rust crates."""
schedule = "every 6h"      # or "daily 07:00", "weekdays 08:30", "weekly mon 09:00"
mode = "watch"             # only tell me when something is new
deliver = "now"            # its own message, not the next digest
```

Tasks come only from your config file: nothing the agents read can create or
change one, and they use the same read-only tools and spend cap as the digest.

Agents run on any OpenAI-compatible chat API with tool calling (DeepInfra by
default). Web search and page reading go through the Kagi API.

## Security model

- **No listening services.** Everything is outbound: feeds, APIs, SMTP, the
  Gmail API and the webhook. Nothing on the machine accepts connections. The
  one exception is the one-time `gmail-auth` setup, which listens on
  127.0.0.1 only until Google's redirect arrives (at most five minutes) and
  checks a random state value and PKCE.
- **Agents can only read.** The agent tools are `search_articles`,
  `get_article`, `web_search`, `read_web_page` and a final submit tool. None
  can write files, run commands or contact anyone. Turns, tool calls per turn,
  searches and page reads all have hard limits.
- **The model never handles a URL.** Web search results are stored and
  returned to the model as ids. `read_web_page` takes an id, and only one
  returned by a search in the same run. Pages are fetched and turned into
  markdown by Kagi, not on this machine. An instruction hidden in an article
  cannot make the agent send data to an attacker's address, because the agent
  cannot build one.
- **Links come from our records, not from the model.** The digest cites
  article ids, and links are filled in from the database. Model text has
  anything URL-like removed and is escaped for HTML and Discord markdown.
  Discord mentions and link previews are turned off.
- **Untrusted input is parsed defensively.** Collection fetches only `https`
  URLs on an allowlist built from the config, and checks every redirect
  against it. Responses have a size cap. Feeds are parsed by `feed-rs`
  (quick-xml), which never resolves external entities. HTML is reduced to
  text and never rendered. Search queries from the model are reduced to
  quoted keywords before they reach SQLite.
- **Secrets stay out of the repo and the logs.** The repository is public.
  The config file holds every key and lives outside it: the program refuses a
  config inside a git checkout or readable by other users. Secret values are
  redacted in debug output, and URLs (which can carry keys) are kept out of
  error messages.
- **Every agent run is auditable.** Full transcripts are saved
  (owner-only) in the data directory, under `transcripts/`.
- **Supply chain.** Pure-Rust TLS (rustls) everywhere, with no OpenSSL.
  Dependencies are pinned in `Cargo.lock`. CI runs `cargo deny` for RustSec
  advisories, licenses and sources, weekly as well as on every change. GitHub
  Actions are pinned to commit SHAs.
- **Hardened service.** The systemd unit in `deploy/` runs as a throwaway
  user with no capabilities. It gets the config as a systemd credential, can
  write only its state directory, and is blocked from link-local addresses
  (cloud metadata). `systemd-analyze security` rates it 1.1 on a 0-to-10 scale
  where lower is safer.

Remaining risk is mostly prompt injection that skews what the digest
*says*: an article could try to talk the model into a misleading summary.
Digests cite their sources so you can check them.

## Setup

Requires Rust (stable) and a C compiler (for the bundled SQLite and aws-lc).

```sh
cargo build --release

install -d -m 700 ~/.config/news-feed
install -m 600 config.example.toml ~/.config/news-feed/config.toml
$EDITOR ~/.config/news-feed/config.toml   # keys, interests, tasks, feeds, delivery

./target/release/news-feed check-config
./target/release/news-feed collect
./target/release/news-feed digest --dry-run   # prints instead of sending
```

Keys you need:

- **DeepInfra** API key ([deepinfra.com](https://deepinfra.com)). Pick a model
  that supports tool calling. For the spend cap, the key also needs the
  `billing:read` scope (or set a separate `billing_api_key`). Set a monthly
  spending limit on the key in DeepInfra's dashboard as a backstop.
- **Kagi** API key ([kagi.com/api/keys](https://kagi.com/api/keys)), for web
  search and scheduled tasks. Restrict it to your server's IP if you can.
- Optional: **Guardian** Open Platform key (free), Gmail (see below), SMTP
  credentials for another provider, a Discord webhook URL.

### Gmail

news-feed sends through the Gmail API with a token limited to the
`gmail.send` scope: it can send as the account but cannot read, change or
delete mail. (An app password, or SMTP with OAuth, gives full mailbox
access.) Use a Gmail account made for this, not your personal one.

1. In the [Google Cloud console](https://console.cloud.google.com/), create a
   project and enable the **Gmail API**.
2. Under **Google Auth Platform**: set the audience to **External**, add the
   `gmail.send` scope under Data access, then **publish the app (In
   production)**. Apps left in Testing get refresh tokens that expire after
   7 days. You do not need Google's verification for your own use.
3. Under **Clients**, create an OAuth client of type **Desktop app**, and put
   its ID and secret in `[delivery.gmail]` along with `from` and `to`.
4. Run `news-feed gmail-auth`, open the link, sign in as the sending account
   and continue past the "unverified app" warning (it is your own client).
   Put the printed `refresh_token` line in `[delivery.gmail]`.

On a machine without a browser, forward a port first
(`ssh -L 8765:127.0.0.1:8765 server`) and run `news-feed gmail-auth --port 8765`.
If Google ever revokes the token, sending fails with a message to run
`gmail-auth` again; revoke it yourself at
[myaccount.google.com/permissions](https://myaccount.google.com/permissions).

## Commands

```
news-feed [--config PATH] <command> [--dry-run]

run            Collect, then run whatever tasks and digest are due
collect        Fetch feeds and APIs into the local database
tasks          Run the scheduled tasks that are due
task NAME      Run one task now, whatever its schedule
digest         Write and send the digest now, with pending task results
spend          Show this month's spend against the [budget] cap
check-config   Validate the config and print a summary (no secrets)
```

## Spend cap

With a `[budget]` section, news-feed keeps monthly spend under a cap:

- **DeepInfra:** this month's total comes from its billing API
  (`/payment/usage`, needs the `billing:read` scope), checked against the
  cost DeepInfra reports with each reply. The higher of the two counts, since
  the billing total can lag behind.
- **Kagi:** its API reports no usage, so news-feed counts its own searches
  and page reads at the prices in the config.
- **Before agents run:** if less than `reserve_usd` is left, agents pause
  until next month and you get one notice. Collection keeps running.
- **During a run:** Kagi calls and model replies are counted as they happen,
  and the run stops when the budget is used up.
- **If DeepInfra's billing API can't be read,** agents don't run (fail closed).

`news-feed spend` shows where the month stands. This cap is enforced by
news-feed itself, so also set the limits the providers enforce: a monthly
spending limit on the DeepInfra API key, and a usage limit in Kagi's API
billing settings.

## Running on a schedule

See `deploy/news-feed.service` and `deploy/news-feed.timer` for a hardened
systemd setup. The timer runs `news-feed run` hourly: it collects every time,
and runs tasks and the digest only when their schedules (in the configured
`timezone`) say they are due. When nothing is due, no model or billing calls
are made. The digest goes out at 06:30 and 18:30 unless `[digest] schedule`
says otherwise.

To install or update it (build as yourself first):

```sh
cargo build --release
sudo deploy/install.sh ~/.config/news-feed/config.toml            # install; timer off
sudo systemctl start news-feed.service && journalctl -u news-feed -e   # one test run
sudo deploy/install.sh ~/.config/news-feed/config.toml --enable   # start the hourly timer
```

The script checks the config before installing it as `/etc/news-feed/config.toml`
(root-only), and won't enable the timer while it still has placeholder keys.
Rerun it after rebuilding or editing the config.

## Sources

Some sites block automated access (NYT and Bloomberg pages, the Guardian's
site, ISW). news-feed does not try to get around that: it uses their RSS
feeds, the Guardian's official API, and (planned) their email newsletters.
It identifies itself honestly in its User-Agent.

## Development

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo deny check
```
