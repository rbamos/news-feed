//! Gmail delivery through the Gmail API with an OAuth token limited to the
//! gmail.send scope: it can send mail as the account, but not read, change
//! or delete any. (SMTP with OAuth would need full mailbox access.)
//!
//! `news-feed gmail-auth` gets the refresh token once, with Google's
//! loopback flow for desktop apps: it listens on 127.0.0.1 only, only until
//! the browser comes back (at most five minutes), and checks a random state
//! value and a PKCE verifier.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lettre::Message;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::config::Gmail;

pub const SCOPE: &str = "https://www.googleapis.com/auth/gmail.send";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const SEND_URL: &str = "https://gmail.googleapis.com/gmail/v1/users/me/messages/send";
const AUTH_TIMEOUT: Duration = Duration::from_secs(300);

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    scope: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Refuses tokens that can do more than send. Google may add scopes the
/// user granted this client before ("include_granted_scopes").
fn check_scope(scope: Option<&str>) -> Result<()> {
    let scopes: Vec<&str> = scope.unwrap_or_default().split_whitespace().collect();
    if scopes != [SCOPE] {
        bail!(
            "Google granted scopes {scopes:?}, not just {SCOPE}; refusing a token that can do more \
             than send. Revoke this app's access at https://myaccount.google.com/permissions \
             and run `news-feed gmail-auth` again"
        );
    }
    Ok(())
}

async fn token_request(form: &[(&str, &str)]) -> Result<TokenResponse> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let response = client()?
        .post(TOKEN_URL)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        .map_err(|e| anyhow!("Google token request failed: {}", e.without_url()))?;
    let status = response.status();
    let token: TokenResponse = response.json().await.map_err(|e| {
        anyhow!(
            "Google token response unreadable (HTTP {status}): {}",
            e.without_url()
        )
    })?;
    if let Some(error) = &token.error {
        let detail = token.error_description.as_deref().unwrap_or("");
        if error == "invalid_grant" {
            bail!(
                "Google rejected the Gmail refresh token (revoked or expired: {detail}); \
                 run `news-feed gmail-auth` again"
            );
        }
        bail!("Google token error {error}: {detail}");
    }
    Ok(token)
}

async fn access_token(config: &Gmail) -> Result<String> {
    let refresh = config
        .refresh_token
        .as_ref()
        .context("delivery.gmail has no refresh_token yet; run `news-feed gmail-auth`")?;
    let token = token_request(&[
        ("client_id", &config.client_id),
        ("client_secret", config.client_secret.expose()),
        ("refresh_token", refresh.expose()),
        ("grant_type", "refresh_token"),
    ])
    .await?;
    check_scope(token.scope.as_deref())?;
    token
        .access_token
        .context("Google returned no access token")
}

pub async fn send(config: &Gmail, message: Message) -> Result<()> {
    let token = access_token(config).await?;
    let raw = URL_SAFE_NO_PAD.encode(message.formatted());
    let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))?;
    auth.set_sensitive(true);
    let response = client()?
        .post(SEND_URL)
        .header(reqwest::header::AUTHORIZATION, auth)
        .json(&json!({ "raw": raw }))
        .send()
        .await
        .map_err(|e| anyhow!("Gmail send failed: {}", e.without_url()))?;
    if !response.status().is_success() {
        let status = response.status();
        let body: String = response
            .text()
            .await
            .unwrap_or_default()
            .chars()
            .take(300)
            .collect();
        bail!("Gmail refused the message (HTTP {status}): {body}");
    }
    Ok(())
}

// ---- one-time authorization ----

fn random_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    aws_lc_rs::rand::fill(&mut bytes).map_err(|_| anyhow!("no system randomness"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest.as_ref())
}

fn auth_url(client_id: &str, redirect: &str, state: &str, challenge: &str) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("client_id", client_id),
            ("redirect_uri", redirect),
            ("response_type", "code"),
            ("scope", SCOPE),
            ("access_type", "offline"),
            // Always ask, so Google always returns a refresh token.
            ("prompt", "consent"),
            ("state", state),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
        ])
        .finish();
    format!("{AUTH_URL}?{query}")
}

/// What the browser brought back to the loopback listener.
#[derive(Debug, PartialEq)]
enum Callback {
    Code(String),
    Denied(String),
    /// Something else (a favicon request, a stray connection): keep waiting.
    Ignore,
}

/// Parses "GET /?code=...&state=... HTTP/1.1". A wrong state is an error:
/// someone other than Google's redirect is talking to us.
fn parse_callback(request_line: &str, state: &str) -> Result<Callback> {
    let mut parts = request_line.split(' ');
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(Callback::Ignore);
    };
    let Some(query) = target.strip_prefix("/?") else {
        return Ok(Callback::Ignore);
    };
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    let get = |k: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.as_str())
    };
    if get("state") != Some(state) {
        bail!("the authorization response had the wrong state; start again");
    }
    if let Some(error) = get("error") {
        return Ok(Callback::Denied(error.to_string()));
    }
    match get("code") {
        Some(code) if !code.is_empty() => Ok(Callback::Code(code.to_string())),
        _ => bail!("the authorization response had no code"),
    }
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8 * 1024];
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf))
            .await
            .unwrap_or(Ok(0))
            .unwrap_or(0);
        let request = String::from_utf8_lossy(&buf[..n]);
        let line = request.lines().next().unwrap_or("");
        let outcome = parse_callback(line, state);
        let page = match &outcome {
            Ok(Callback::Code(_)) => {
                "news-feed received the authorization. You can close this tab; the terminal shows the result."
            }
            Ok(Callback::Denied(_)) => "Authorization was declined. You can close this tab.",
            Ok(Callback::Ignore) => "Not found.",
            Err(_) => "Authorization failed. Check the terminal.",
        };
        let status = if matches!(outcome, Ok(Callback::Ignore)) {
            "404 Not Found"
        } else {
            "200 OK"
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\n\
             Content-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{page}",
            page.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        let _ = stream.shutdown().await;
        match outcome? {
            Callback::Code(code) => return Ok(code),
            Callback::Denied(error) => bail!("authorization was declined ({error})"),
            Callback::Ignore => continue,
        }
    }
}

/// Runs the browser consent flow and prints the refresh token to put in the config.
pub async fn authorize(config: &Gmail, port: u16) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .with_context(|| format!("cannot listen on 127.0.0.1:{port}"))?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://127.0.0.1:{port}");
    let state = random_token()?;
    let verifier = random_token()?;
    let url = auth_url(
        &config.client_id,
        &redirect,
        &state,
        &pkce_challenge(&verifier),
    );

    eprintln!(
        "Open this link in a browser and sign in as the Gmail account news-feed sends from:\n"
    );
    eprintln!("{url}\n");
    eprintln!(
        "Google will warn that the app is unverified: that is your own OAuth client; continue.\n\
         Waiting up to five minutes on 127.0.0.1:{port} for the browser to come back.\n\
         (On a remote machine, first forward the port: ssh -L {port}:127.0.0.1:{port} HOST,\n\
         and pass --port {port} so it stays the same.)"
    );

    let code = tokio::time::timeout(AUTH_TIMEOUT, wait_for_code(&listener, &state))
        .await
        .map_err(|_| anyhow!("timed out waiting for the browser"))??;
    drop(listener);

    let token = token_request(&[
        ("client_id", &config.client_id),
        ("client_secret", config.client_secret.expose()),
        ("code", &code),
        ("code_verifier", &verifier),
        ("redirect_uri", &redirect),
        ("grant_type", "authorization_code"),
    ])
    .await?;
    check_scope(token.scope.as_deref())?;
    let refresh = token
        .refresh_token
        .context("Google returned no refresh token; revoke the app's access and try again")?;

    eprintln!(
        "\nAuthorized, with the gmail.send scope only. Add this line to [delivery.gmail] in your\n\
         config (it is a credential: keep it out of chat, notes and the repo):\n"
    );
    println!("refresh_token = \"{refresh}\"");
    eprintln!("\nThen test with: news-feed digest");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_example() {
        // RFC 7636, appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn random_tokens_differ_and_are_long() {
        let (a, b) = (random_token().unwrap(), random_token().unwrap());
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
    }

    #[test]
    fn auth_url_asks_for_send_only_with_pkce() {
        let url = url::Url::parse(&auth_url("id", "http://127.0.0.1:9", "st", "ch")).unwrap();
        let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(url.host_str(), Some("accounts.google.com"));
        assert_eq!(q["scope"], SCOPE);
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["state"], "st");
        assert_eq!(q["access_type"], "offline");
    }

    #[test]
    fn callback_checks_state() {
        assert_eq!(
            parse_callback("GET /?state=s1&code=abc&scope=x HTTP/1.1", "s1").unwrap(),
            Callback::Code("abc".into())
        );
        assert!(parse_callback("GET /?state=evil&code=abc HTTP/1.1", "s1").is_err());
        assert!(parse_callback("GET /?code=abc HTTP/1.1", "s1").is_err());
        assert_eq!(
            parse_callback("GET /?state=s1&error=access_denied HTTP/1.1", "s1").unwrap(),
            Callback::Denied("access_denied".into())
        );
        assert_eq!(
            parse_callback("GET /favicon.ico HTTP/1.1", "s1").unwrap(),
            Callback::Ignore
        );
        assert_eq!(
            parse_callback("POST /?state=s1&code=a HTTP/1.1", "s1").unwrap(),
            Callback::Ignore
        );
    }

    #[test]
    fn refuses_broader_scopes() {
        assert!(check_scope(Some(SCOPE)).is_ok());
        assert!(check_scope(Some(&format!("{SCOPE} https://mail.google.com/"))).is_err());
        assert!(check_scope(Some("https://mail.google.com/")).is_err());
        assert!(check_scope(None).is_err());
    }
}
