//! A small agent harness: the model calls tools until it submits a result.
//!
//! Tasks supply a `Toolbox` (tool definitions, dispatch and a submit tool whose
//! input is validated). The harness owns the loop and its limits: turns, tool
//! calls per turn, plain-text replies without a tool call, and repeated calls.
//! It keeps the whole transcript so every run can be audited afterwards.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use serde_json::json;

use crate::budget::Meter;
use crate::llm::{ChatModel, Message, ToolDef};

/// What a tool call produced.
pub enum Step<T> {
    /// A result (JSON text) to hand back to the model.
    Continue(String),
    /// The task's submit tool accepted the model's result.
    Done(T),
}

pub fn ok<T>(value: serde_json::Value) -> Step<T> {
    Step::Continue(value.to_string())
}

pub fn err<T>(text: impl Into<String>) -> Step<T> {
    Step::Continue(json!({"error": text.into()}).to_string())
}

pub trait Toolbox {
    type Output;
    fn tools(&self) -> Vec<ToolDef>;
    /// Name of the tool that ends the run.
    fn submit_tool(&self) -> &'static str;
    fn call(&mut self, name: &str, arguments: &str) -> impl Future<Output = Step<Self::Output>>;
}

#[derive(Debug, Clone)]
pub struct Limits {
    pub max_turns: u32,
    pub max_calls_per_turn: usize,
    /// Replies without a tool call that are answered with a reminder before giving up.
    pub max_nudges: u32,
    /// Stops the run before the next model call once the spend cap is used up.
    pub meter: Option<Arc<Meter>>,
}

impl Limits {
    pub fn new(max_turns: u32) -> Limits {
        Limits {
            max_turns: max_turns.max(2),
            max_calls_per_turn: 8,
            max_nudges: 2,
            meter: None,
        }
    }
}

pub struct Outcome<T> {
    pub result: Result<T>,
    pub transcript: Vec<Message>,
}

pub async fn run<M: ChatModel, B: Toolbox>(
    model: &M,
    toolbox: &mut B,
    system: &str,
    opening: String,
    limits: &Limits,
) -> Outcome<B::Output> {
    let mut transcript = vec![Message::system(system), Message::user(opening)];
    let result = drive(model, toolbox, limits, &mut transcript).await;
    Outcome { result, transcript }
}

async fn drive<M: ChatModel, B: Toolbox>(
    model: &M,
    toolbox: &mut B,
    limits: &Limits,
    messages: &mut Vec<Message>,
) -> Result<B::Output> {
    let tools = toolbox.tools();
    let submit = toolbox.submit_tool();
    let mut nudges = 0;
    let mut seen_calls = HashSet::new();

    for turn in 1..=limits.max_turns {
        if turn == limits.max_turns - 1 {
            messages.push(Message::user(format!(
                "You are nearly out of turns. Call {submit} now with what you have."
            )));
        }
        if limits.meter.as_ref().is_some_and(|m| m.exhausted()) {
            return Err(anyhow!("the monthly spend cap was reached during the run"));
        }
        let reply = model.chat(messages, &tools).await?;
        let mut message = reply.message;
        message.role = "assistant".into();

        if message.tool_calls.is_empty() {
            nudges += 1;
            if nudges > limits.max_nudges {
                return Err(anyhow!("the model stopped without calling {submit}"));
            }
            if message
                .content
                .as_deref()
                .is_some_and(|c| !c.trim().is_empty())
            {
                messages.push(message);
            }
            messages.push(Message::user(format!(
                "Do not answer in plain text. Use the tools, and finish by calling {submit}."
            )));
            continue;
        }

        let calls = message.tool_calls.clone();
        messages.push(message);
        for (index, call) in calls.iter().enumerate() {
            // Every call gets an answer, including the ones that are refused.
            let name = call.function.name.as_str();
            if index >= limits.max_calls_per_turn {
                let refusal = format!("at most {} tool calls per turn", limits.max_calls_per_turn);
                messages.push(Message::tool(
                    &call.id,
                    json!({"error": refusal}).to_string(),
                ));
                continue;
            }
            let fresh = seen_calls.insert((name.to_string(), call.function.arguments.clone()));
            if !fresh && name != submit {
                messages.push(Message::tool(
                    &call.id,
                    json!({"error": "you already made this exact call; use the earlier result"})
                        .to_string(),
                ));
                continue;
            }
            eprintln!("  turn {turn}: {name}");
            match toolbox.call(name, &call.function.arguments).await {
                Step::Done(output) => return Ok(output),
                Step::Continue(text) => messages.push(Message::tool(&call.id, text)),
            }
        }
        if reply.finish_reason.as_deref() == Some("length") {
            messages.push(Message::user(
                "Your last reply was cut off by the length limit. Keep replies shorter.",
            ));
        }
    }
    Err(anyhow!("no result after {} turns", limits.max_turns))
}

#[cfg(test)]
pub mod testing {
    //! A scripted model for tests.
    use super::*;
    use crate::llm::{FunctionCall, Reply, ToolCall};
    use std::cell::RefCell;

    pub struct Script {
        replies: RefCell<Vec<Reply>>,
        pub seen: RefCell<Vec<Vec<Message>>>,
    }

    impl Script {
        pub fn new(mut replies: Vec<Reply>) -> Script {
            replies.reverse();
            Script {
                replies: RefCell::new(replies),
                seen: RefCell::new(Vec::new()),
            }
        }

        /// The last message sent to the model on its `n`th call (0-based).
        pub fn last_sent(&self, n: usize) -> String {
            self.seen.borrow()[n]
                .last()
                .and_then(|m| m.content.clone())
                .unwrap_or_default()
        }
    }

    impl ChatModel for Script {
        async fn chat(&self, messages: &[Message], _tools: &[ToolDef]) -> Result<Reply> {
            self.seen.borrow_mut().push(messages.to_vec());
            self.replies
                .borrow_mut()
                .pop()
                .ok_or_else(|| anyhow!("script exhausted"))
        }
    }

    pub fn call(id: &str, name: &str, args: serde_json::Value) -> Reply {
        Reply {
            message: Message {
                role: "assistant".into(),
                content: None,
                tool_calls: vec![ToolCall {
                    id: id.into(),
                    kind: "function".into(),
                    function: FunctionCall {
                        name: name.into(),
                        arguments: args.to_string(),
                    },
                }],
                tool_call_id: None,
            },
            finish_reason: Some("tool_calls".into()),
        }
    }

    pub fn text(content: &str) -> Reply {
        Reply {
            message: Message {
                role: "assistant".into(),
                content: Some(content.into()),
                tool_calls: vec![],
                tool_call_id: None,
            },
            finish_reason: Some("stop".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::llm::ToolDef;

    /// Echo tool plus a submit tool that accepts only "done".
    struct Echo {
        calls: u32,
    }

    impl Toolbox for Echo {
        type Output = String;
        fn tools(&self) -> Vec<ToolDef> {
            vec![]
        }
        fn submit_tool(&self) -> &'static str {
            "submit"
        }
        async fn call(&mut self, name: &str, args: &str) -> Step<String> {
            self.calls += 1;
            match name {
                "echo" => Step::Continue(args.to_string()),
                "submit" if args.contains("done") => Step::Done(args.to_string()),
                "submit" => err("not accepted"),
                other => err(format!("unknown tool {other}")),
            }
        }
    }

    #[tokio::test]
    async fn runs_until_submit() {
        let script = Script::new(vec![
            call("1", "echo", json!({"x": 1})),
            call("2", "submit", json!({"v": "nope"})),
            call("3", "submit", json!({"v": "done"})),
        ]);
        let mut tb = Echo { calls: 0 };
        let out = run(&script, &mut tb, "sys", "go".into(), &Limits::new(6)).await;
        assert!(out.result.unwrap().contains("done"));
        assert!(script.last_sent(2).contains("not accepted"));
        // system, user, then three assistant/tool pairs minus the final tool result.
        assert_eq!(out.transcript.len(), 2 + 2 + 2 + 1);
    }

    #[tokio::test]
    async fn refuses_repeated_calls_without_running_them() {
        let script = Script::new(vec![
            call("1", "echo", json!({"x": 1})),
            call("2", "echo", json!({"x": 1})),
            call("3", "submit", json!({"v": "done"})),
        ]);
        let mut tb = Echo { calls: 0 };
        run(&script, &mut tb, "sys", "go".into(), &Limits::new(6))
            .await
            .result
            .unwrap();
        assert_eq!(tb.calls, 2);
        assert!(script.last_sent(2).contains("already made this exact call"));
    }

    #[tokio::test]
    async fn gives_up_after_nudges() {
        let script = Script::new(vec![text("a"), text("b"), text("c")]);
        let mut tb = Echo { calls: 0 };
        let out = run(&script, &mut tb, "sys", "go".into(), &Limits::new(6)).await;
        assert!(
            out.result
                .unwrap_err()
                .to_string()
                .contains("without calling submit")
        );
    }

    #[tokio::test]
    async fn enforces_turn_limit_and_warns_before_it() {
        let replies = (0..10)
            .map(|i| call(&i.to_string(), "echo", json!({"i": i})))
            .collect();
        let script = Script::new(replies);
        let mut tb = Echo { calls: 0 };
        let out = run(&script, &mut tb, "sys", "go".into(), &Limits::new(4)).await;
        assert!(
            out.result
                .unwrap_err()
                .to_string()
                .contains("no result after 4 turns")
        );
        assert!(script.last_sent(2).contains("nearly out of turns"));
    }

    #[tokio::test]
    async fn stops_when_the_spend_cap_is_used_up() {
        let meter = crate::budget::Meter::with_remaining(0.01);
        let script = Script::new(vec![
            call("1", "echo", json!({"x": 1})),
            call("2", "echo", json!({"x": 2})),
        ]);
        let mut tb = Echo { calls: 0 };
        let mut limits = Limits::new(6);
        limits.meter = Some(meter.clone());
        // Simulate the first reply costing the whole remaining budget.
        meter.add(crate::budget::DEEPINFRA, 0.02, "reply");
        let out = run(&script, &mut tb, "sys", "go".into(), &limits).await;
        assert!(out.result.unwrap_err().to_string().contains("spend cap"));
        assert!(
            script.seen.borrow().is_empty(),
            "no model call once exhausted"
        );
    }

    #[tokio::test]
    async fn caps_calls_per_turn() {
        let mut many = call("0", "echo", json!({"i": 0}));
        let first = many.message.tool_calls[0].clone();
        many.message.tool_calls = (0..10)
            .map(|i| {
                let mut c = first.clone();
                c.id = i.to_string();
                c.function.arguments = json!({"i": i}).to_string();
                c
            })
            .collect();
        let script = Script::new(vec![many, call("x", "submit", json!({"v": "done"}))]);
        let mut tb = Echo { calls: 0 };
        let mut limits = Limits::new(6);
        limits.max_calls_per_turn = 3;
        run(&script, &mut tb, "sys", "go".into(), &limits)
            .await
            .result
            .unwrap();
        assert_eq!(tb.calls, 3 + 1);
        // All ten calls still got an answer.
        let sent = &script.seen.borrow()[1];
        assert_eq!(sent.iter().filter(|m| m.role == "tool").count(), 10);
    }
}
