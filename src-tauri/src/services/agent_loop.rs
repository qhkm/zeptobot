//! The agent loop: send the conversation to the model, run the tools it asks
//! for, repeat until it answers in text.
//!
//! Same behaviour as ZeptoClaw's `ZeptoAgent` facade, with one option it
//! lacks. A model often asks for several steps in one response (connect and
//! navigate; open and activate an app; fill three form fields). The facade
//! runs only the first and asks the model again, one round trip per step.
//! With `batch_tools` on, every step of the response runs, in order; the
//! batch stops at the first error or denied approval, and the steps after it
//! are reported to the model as not run.
//!
//! When the step limit is reached the reply says so, instead of claiming
//! the task was done.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;
use tracing::{info, warn};
use zeptoclaw::providers::{ChatOptions, LLMProvider, ToolDefinition};
use zeptoclaw::session::{Message, Role, ToolCall};
use zeptoclaw::{Result as ZeptoResult, Tool, ToolContext};

pub struct Agent {
    provider: Arc<dyn LLMProvider>,
    model: String,
    tools: Vec<Box<dyn Tool>>,
    system_prompt: String,
    max_iterations: usize,
    batch_tools: bool,
    history: Mutex<Vec<Message>>,
}

/// What one tool run gave back.
struct StepResult {
    text: String,
    failed: bool,
}

impl Agent {
    pub fn new(
        provider: Arc<dyn LLMProvider>,
        model: String,
        tools: Vec<Box<dyn Tool>>,
        system_prompt: &str,
        max_iterations: usize,
        batch_tools: bool,
    ) -> Self {
        Self {
            provider,
            model,
            tools,
            system_prompt: system_prompt.to_string(),
            max_iterations,
            batch_tools,
            history: Mutex::new(Vec::new()),
        }
    }

    pub async fn chat(&self, user_message: &str) -> ZeptoResult<String> {
        self.chat_with_callback(user_message, |_, _| {}).await
    }

    /// Run one user request. `on_step(tool, message)` is called before and
    /// after each tool run, for live progress in the UI.
    pub async fn chat_with_callback<F>(&self, user_message: &str, on_step: F) -> ZeptoResult<String>
    where
        F: Fn(&str, &str),
    {
        let mut history = self.history.lock().await;
        history.push(Message::user(user_message));

        let mut messages = vec![Message::system(&self.system_prompt)];
        messages.extend(history.iter().cloned());

        let tool_defs: Vec<ToolDefinition> = self
            .tools
            .iter()
            .map(|t| ToolDefinition::new(t.name(), t.description(), t.parameters()))
            .collect();
        let ctx = ToolContext::default();
        let mut steps = 0usize;
        let mut last_tool = String::new();

        for _ in 0..self.max_iterations {
            let response = self
                .provider
                .chat(
                    messages.clone(),
                    tool_defs.clone(),
                    Some(&self.model),
                    ChatOptions::new(),
                )
                .await?;

            if !response.has_tool_calls() {
                history.push(Message::assistant(&response.content));
                return Ok(response.content);
            }

            let asked = if self.batch_tools {
                &response.tool_calls[..]
            } else {
                &response.tool_calls[..1]
            };
            let calls: Vec<ToolCall> = asked
                .iter()
                .map(|tc| ToolCall::new(&tc.id, &tc.name, &tc.arguments))
                .collect();

            // Run the steps first and add them to the history together, so a
            // cancelled request never leaves a tool call without its result.
            let mut turn = vec![Message::assistant_with_tools(
                &response.content,
                calls.clone(),
            )];
            let mut stopped = false;
            for call in &calls {
                let text = if stopped {
                    "Not run: an earlier step in this batch failed or was denied.".to_string()
                } else {
                    let r = self.run_tool(call, &ctx, &on_step).await;
                    stopped = r.failed;
                    steps += 1;
                    last_tool.clone_from(&call.name);
                    r.text
                };
                turn.push(Message::tool_result(&call.id, &text));
            }
            messages.extend(turn.iter().cloned());
            history.extend(turn);
        }

        let cap_msg = format!(
            "I stopped after {steps} steps without finishing (the last one was {last_tool}). \
             Tell me if you want me to keep going."
        );
        history.push(Message::assistant(&cap_msg));
        Ok(cap_msg)
    }

    async fn run_tool<F>(&self, call: &ToolCall, ctx: &ToolContext, on_step: &F) -> StepResult
    where
        F: Fn(&str, &str),
    {
        let args: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        info!("[Agent] Running '{}' with {}", call.name, args);
        on_step(&call.name, &format!("Executing: {} {}", call.name, args));

        let result = match self.tools.iter().find(|t| t.name() == call.name) {
            Some(tool) => match tool.execute(args, ctx).await {
                Ok(out) => StepResult {
                    failed: out.is_error,
                    text: out.for_llm,
                },
                Err(e) => {
                    warn!("[Agent] Tool '{}' failed: {e}", call.name);
                    StepResult {
                        text: format!("Tool error: {e}"),
                        failed: true,
                    }
                }
            },
            None => StepResult {
                text: format!("Unknown tool: {}", call.name),
                failed: true,
            },
        };

        let preview = if result.text.chars().count() > 150 {
            format!("{}...", result.text.chars().take(147).collect::<String>())
        } else {
            result.text.clone()
        };
        on_step(&call.name, &format!("Done: {preview}"));
        result
    }

    pub async fn clear_history(&self) {
        self.history.lock().await.clear();
    }

    /// After a cancelled request, drop a trailing assistant turn whose tool
    /// calls have no results, so the next request is valid.
    pub async fn repair_history(&self) {
        let mut history = self.history.lock().await;
        while let Some(last) = history.last() {
            let dangling = matches!(last.role, Role::Assistant)
                && last.tool_calls.as_ref().is_some_and(|tc| !tc.is_empty());
            if dangling {
                history.pop();
            } else {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::json;
    use std::sync::Mutex as StdMutex;
    use zeptoclaw::providers::{LLMResponse, LLMToolCall};
    use zeptoclaw::tools::ToolOutput;

    /// Asks for `a`, `b`, `c` in one response, then answers.
    struct ThreeAtOnce;

    #[async_trait]
    impl LLMProvider for ThreeAtOnce {
        async fn chat(
            &self,
            messages: Vec<Message>,
            _tools: Vec<ToolDefinition>,
            _model: Option<&str>,
            _options: ChatOptions,
        ) -> ZeptoResult<LLMResponse> {
            let results = messages
                .iter()
                .filter(|m| matches!(m.role, Role::Tool))
                .count();
            if results == 0 {
                Ok(LLMResponse {
                    content: String::new(),
                    tool_calls: ["a", "b", "c"]
                        .iter()
                        .map(|n| LLMToolCall::new(&format!("id_{n}"), n, "{}"))
                        .collect(),
                    usage: None,
                })
            } else {
                Ok(LLMResponse::text("done"))
            }
        }
        fn default_model(&self) -> &str {
            "t"
        }
        fn name(&self) -> &str {
            "t"
        }
    }

    struct Step {
        name: &'static str,
        fail: bool,
        ran: Arc<StdMutex<Vec<String>>>,
    }

    #[async_trait]
    impl Tool for Step {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "step"
        }
        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {}})
        }
        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
            self.ran.lock().unwrap().push(self.name.to_string());
            Ok(if self.fail {
                ToolOutput::error("denied")
            } else {
                ToolOutput::llm_only("ok")
            })
        }
    }

    fn agent(batch: bool, fail_b: bool) -> (Agent, Arc<StdMutex<Vec<String>>>) {
        let ran = Arc::new(StdMutex::new(Vec::new()));
        let tools: Vec<Box<dyn Tool>> = ["a", "b", "c"]
            .iter()
            .map(|n| {
                Box::new(Step {
                    name: n,
                    fail: fail_b && *n == "b",
                    ran: ran.clone(),
                }) as Box<dyn Tool>
            })
            .collect();
        let a = Agent::new(Arc::new(ThreeAtOnce), "t".into(), tools, "sys", 10, batch);
        (a, ran)
    }

    #[tokio::test]
    async fn batch_runs_every_step_in_order_with_one_model_call() {
        let (a, ran) = agent(true, false);
        assert_eq!(a.chat("go").await.unwrap(), "done");
        assert_eq!(*ran.lock().unwrap(), ["a", "b", "c"]);
        let h = a.history.lock().await;
        // user, assistant with 3 calls, 3 results, final answer
        assert_eq!(h.len(), 6);
    }

    #[tokio::test]
    async fn batch_stops_at_a_failed_step_and_reports_the_rest() {
        let (a, ran) = agent(true, true);
        a.chat("go").await.unwrap();
        assert_eq!(*ran.lock().unwrap(), ["a", "b"]);
        let h = a.history.lock().await;
        let last_result = &h[4];
        assert!(last_result.content.contains("Not run"));
    }

    #[tokio::test]
    async fn without_batch_only_the_first_step_runs_per_turn() {
        let (a, ran) = agent(false, false);
        a.chat("go").await.unwrap();
        assert_eq!(*ran.lock().unwrap(), ["a"]);
    }

    /// Asks for tool `a` with the same arguments every time, never finishes.
    struct Stuck;

    #[async_trait]
    impl LLMProvider for Stuck {
        async fn chat(
            &self,
            messages: Vec<Message>,
            _tools: Vec<ToolDefinition>,
            _model: Option<&str>,
            _options: ChatOptions,
        ) -> ZeptoResult<LLMResponse> {
            let n = messages.len();
            Ok(LLMResponse {
                content: String::new(),
                tool_calls: vec![LLMToolCall::new(&format!("id_{n}"), "a", r#"{"x": 1}"#)],
                usage: None,
            })
        }
        fn default_model(&self) -> &str {
            "t"
        }
        fn name(&self) -> &str {
            "t"
        }
    }

    fn stuck_agent() -> Agent {
        let ran = Arc::new(StdMutex::new(Vec::new()));
        let tools: Vec<Box<dyn Tool>> = vec![Box::new(Step {
            name: "a",
            fail: false,
            ran,
        })];
        Agent::new(Arc::new(Stuck), "t".into(), tools, "sys", 5, false)
    }

    fn tool_results(h: &[Message]) -> Vec<String> {
        h.iter()
            .filter(|m| matches!(m.role, Role::Tool))
            .map(|m| m.content.clone())
            .collect()
    }

    #[tokio::test]
    async fn hitting_the_step_limit_says_so() {
        let a = stuck_agent();
        let answer = a.chat("go").await.unwrap();
        assert_eq!(tool_results(&a.history.lock().await).len(), 5);
        assert!(answer.starts_with("I stopped after 5 steps without finishing"));
        assert!(answer.contains("the last one was a"));
    }
}
