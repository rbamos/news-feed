//! Minimal client for an OpenAI-compatible chat completions API (DeepInfra by default).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::budget::{DEEPINFRA, Meter};
use crate::config::Llm;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Message {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl Message {
    pub fn system(text: impl Into<String>) -> Message {
        Message::plain("system", text)
    }
    pub fn user(text: impl Into<String>) -> Message {
        Message::plain("user", text)
    }
    pub fn tool(call_id: &str, content: impl Into<String>) -> Message {
        Message {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
        }
    }
    fn plain(role: &str, text: impl Into<String>) -> Message {
        Message {
            role: role.into(),
            content: Some(text.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type", default = "function_type")]
    pub kind: String,
    pub function: FunctionCall,
}

fn function_type() -> String {
    "function".into()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FunctionCall {
    pub name: String,
    /// A JSON document, as a string. Untrusted: parse and validate before use.
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolDef {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub function: FunctionDef,
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionDef {
    pub name: &'static str,
    pub description: &'static str,
    pub parameters: Value,
}

impl ToolDef {
    pub fn function(name: &'static str, description: &'static str, parameters: Value) -> ToolDef {
        ToolDef {
            kind: "function",
            function: FunctionDef {
                name,
                description,
                parameters,
            },
        }
    }
}

/// One assistant turn.
#[derive(Debug, Clone)]
pub struct Reply {
    pub message: Message,
    pub finish_reason: Option<String>,
}

/// Anything that can answer a chat request. The real client, or a script in tests.
pub trait ChatModel {
    fn chat(
        &self,
        messages: &[Message],
        tools: &[ToolDef],
    ) -> impl std::future::Future<Output = Result<Reply>>;
}

pub struct OpenAiCompatible {
    client: reqwest::Client,
    endpoint: String,
    model: String,
    max_tokens: u32,
    temperature: Option<f32>,
    meter: Arc<Meter>,
}

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    messages: &'a [Message],
    #[serde(skip_serializing_if = "<[ToolDef]>::is_empty")]
    tools: &'a [ToolDef],
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

#[derive(Deserialize)]
struct Response {
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
}

#[derive(Deserialize, Default)]
struct Usage {
    /// USD. DeepInfra reports this per response; other providers may not.
    #[serde(default)]
    estimated_cost: Option<f64>,
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
}

#[derive(Deserialize)]
struct Choice {
    message: Message,
    finish_reason: Option<String>,
}

impl OpenAiCompatible {
    pub fn new(config: &Llm, meter: Arc<Meter>) -> Result<OpenAiCompatible> {
        let mut auth = HeaderValue::from_str(&format!("Bearer {}", config.api_key.expose()))
            .map_err(|_| anyhow!("llm.api_key contains characters not allowed in a header"))?;
        auth.set_sensitive(true);
        let mut headers = HeaderMap::new();
        headers.insert(AUTHORIZATION, auth);
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(300))
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(OpenAiCompatible {
            client,
            endpoint: format!("{}/chat/completions", config.base_url.trim_end_matches('/')),
            model: config.model.clone(),
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            meter,
        })
    }
}

impl ChatModel for OpenAiCompatible {
    async fn chat(&self, messages: &[Message], tools: &[ToolDef]) -> Result<Reply> {
        let request = Request {
            model: &self.model,
            messages,
            tools,
            tool_choice: (!tools.is_empty()).then_some("auto"),
            max_tokens: self.max_tokens,
            temperature: self.temperature,
        };
        let mut delay = Duration::from_secs(2);
        for attempt in 1..=4 {
            let result = self.client.post(&self.endpoint).json(&request).send().await;
            let retryable = match result {
                Ok(response) if response.status().is_success() => {
                    let body: Response = response
                        .json()
                        .await
                        .map_err(|e| anyhow!("unreadable LLM response: {}", e.without_url()))?;
                    let usage = body.usage.unwrap_or_default();
                    if let Some(cost) = usage.estimated_cost {
                        self.meter.add(
                            DEEPINFRA,
                            cost,
                            format!(
                                "{} in/{} out tokens",
                                usage.prompt_tokens, usage.completion_tokens
                            ),
                        );
                    }
                    let choice = body
                        .choices
                        .into_iter()
                        .next()
                        .context("LLM response had no choices")?;
                    return Ok(Reply {
                        message: choice.message,
                        finish_reason: choice.finish_reason,
                    });
                }
                Ok(response) => {
                    let status = response.status();
                    if !(status.as_u16() == 429 || status.is_server_error()) {
                        // Error bodies may echo the request; keep only a short prefix.
                        let text = response.text().await.unwrap_or_default();
                        let text: String = text.chars().take(300).collect();
                        bail!("LLM API answered HTTP {status}: {text}");
                    }
                    format!("HTTP {status}")
                }
                Err(e) => e.without_url().to_string(),
            };
            if attempt == 4 {
                bail!("LLM API failed after {attempt} attempts: {retryable}");
            }
            eprintln!("LLM API: {retryable}; retrying in {}s", delay.as_secs());
            tokio::time::sleep(delay).await;
            delay *= 2;
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_reported_cost() {
        let raw = r#"{"choices":[{"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,"estimated_cost":0.0021}}"#;
        let r: Response = serde_json::from_str(raw).unwrap();
        assert_eq!(r.usage.unwrap().estimated_cost, Some(0.0021));
        let bare = r#"{"choices":[]}"#;
        assert!(
            serde_json::from_str::<Response>(bare)
                .unwrap()
                .usage
                .is_none()
        );
    }

    #[test]
    fn deserializes_tool_call_reply() {
        let raw = r#"{"role":"assistant","content":null,"reasoning_content":"hmm",
            "tool_calls":[{"id":"c1","type":"function","function":{"name":"get_article","arguments":"{\"id\":3}"}}]}"#;
        let msg: Message = serde_json::from_str(raw).unwrap();
        assert_eq!(msg.tool_calls.len(), 1);
        assert_eq!(msg.tool_calls[0].function.name, "get_article");
        // Round-trips without the unknown field and without nulls.
        let back = serde_json::to_string(&msg).unwrap();
        assert!(!back.contains("reasoning_content"));
        assert!(!back.contains("null"));
    }
}
