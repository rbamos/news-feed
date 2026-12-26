//! Sends the rendered digest. Outbound only: nothing here listens.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde_json::json;

use crate::config::{Discord, Email, Gmail, SmtpTls};
use crate::render::Rendered;

fn message(from: &str, to: &str, what: &str, rendered: &Rendered) -> Result<Message> {
    let from: Mailbox = from
        .parse()
        .with_context(|| format!("{what}.from is not an address"))?;
    let to: Mailbox = to
        .parse()
        .with_context(|| format!("{what}.to is not an address"))?;
    Ok(Message::builder()
        .from(from)
        .to(to)
        .subject(&rendered.subject)
        .multipart(MultiPart::alternative_plain_html(
            rendered.text.clone(),
            rendered.html.clone(),
        ))?)
}

/// Gmail API, send-only token.
pub async fn gmail(config: &Gmail, rendered: &Rendered) -> Result<()> {
    let message = message(&config.from, &config.to, "delivery.gmail", rendered)?;
    crate::gmail::send(config, message).await
}

pub async fn email(config: &Email, rendered: &Rendered) -> Result<()> {
    let message = message(&config.from, &config.to, "delivery.email", rendered)?;
    let builder = match config.tls {
        SmtpTls::Implicit => AsyncSmtpTransport::<Tokio1Executor>::relay(&config.smtp_host)?,
        SmtpTls::Starttls => {
            AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&config.smtp_host)?
        }
    };
    let mut builder = builder
        .credentials(Credentials::new(
            config.username.clone(),
            config.password.expose().to_string(),
        ))
        .timeout(Some(Duration::from_secs(60)));
    if let Some(port) = config.smtp_port {
        builder = builder.port(port);
    }
    builder
        .build()
        .send(message)
        .await
        .map_err(|e| anyhow!("sending email failed: {e}"))?;
    Ok(())
}

/// Posts to a Discord webhook with mentions disabled and link previews suppressed.
pub async fn discord(config: &Discord, rendered: &Rendered) -> Result<()> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    for (i, content) in rendered.discord.iter().enumerate() {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(1_200)).await;
        }
        let body = json!({
            "content": content,
            "allowed_mentions": {"parse": []},
            "flags": 4, // SUPPRESS_EMBEDS
        });
        // The webhook URL is a credential: keep it out of errors.
        let response = client
            .post(config.webhook_url.expose())
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow!("Discord request failed: {}", e.without_url()))?;
        if !response.status().is_success() {
            bail!("Discord answered HTTP {}", response.status());
        }
    }
    Ok(())
}
