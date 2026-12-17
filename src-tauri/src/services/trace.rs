//! Per-task timing.
//!
//! Splits a task's wall-clock time into model calls, tool runs and the rest
//! (the gaps in between), so a slow task shows where its seconds went.
//! [`TimedProvider`] wraps the LLM provider and [`TimedTool`] wraps each tool;
//! both report into one [`TraceSink`] per agent. Finished tasks are appended
//! as one JSON line each to `~/Library/Logs/ZeptoBot/timings.jsonl`
//! (`ZEPTOBOT_TIMINGS_LOG` changes the path, `ZEPTOBOT_TIMINGS=0` turns it off).

use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use zeptoclaw::providers::{ChatOptions, LLMProvider, LLMResponse, ToolDefinition};
use zeptoclaw::session::Message;
use zeptoclaw::tools::ToolOutput;
use zeptoclaw::{Result as ZeptoResult, Tool, ToolCategory, ToolContext};

/// One timed step inside a task. Times are milliseconds from the task start.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    Llm {
        start_ms: u64,
        ms: u64,
        messages: usize,
        input_tokens: Option<u32>,
        output_tokens: Option<u32>,
        /// Tool calls the model asked for in this response. The agent runs
        /// only the first one, so anything above 1 costs an extra round trip.
        tool_calls: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Tool {
        start_ms: u64,
        ms: u64,
        name: String,
        ok: bool,
    },
}

/// Totals for one finished task.
#[derive(Clone, Debug, Default, Serialize)]
pub struct TaskTiming {
    pub total_ms: u64,
    pub llm_calls: usize,
    pub llm_ms: u64,
    pub tool_runs: usize,
    pub tool_ms: u64,
    /// Time in neither a model call nor a tool: the agent loop, IPC, locks.
    pub other_ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Tool calls past the first in a model reply. They run only with
    /// batching on; otherwise the agent skips them.
    pub extra_tool_calls: usize,
    pub events: Vec<Event>,
}

impl TaskTiming {
    fn from_events(total_ms: u64, events: Vec<Event>) -> Self {
        let mut t = TaskTiming {
            total_ms,
            ..Default::default()
        };
        for e in &events {
            match e {
                Event::Llm {
                    ms,
                    input_tokens,
                    output_tokens,
                    tool_calls,
                    ..
                } => {
                    t.llm_calls += 1;
                    t.llm_ms += ms;
                    t.input_tokens += u64::from(input_tokens.unwrap_or(0));
                    t.output_tokens += u64::from(output_tokens.unwrap_or(0));
                    t.extra_tool_calls += tool_calls.saturating_sub(1);
                }
                Event::Tool { ms, .. } => {
                    t.tool_runs += 1;
                    t.tool_ms += ms;
                }
            }
        }
        t.other_ms = total_ms.saturating_sub(t.llm_ms + t.tool_ms);
        t.events = events;
        t
    }

    /// One line for a status bar or a terminal.
    pub fn summary_line(&self) -> String {
        format!(
            "{:.1} s · {} model call{} {:.1} s · {} tool run{} {:.1} s · other {:.1} s",
            self.total_ms as f64 / 1000.0,
            self.llm_calls,
            if self.llm_calls == 1 { "" } else { "s" },
            self.llm_ms as f64 / 1000.0,
            self.tool_runs,
            if self.tool_runs == 1 { "" } else { "s" },
            self.tool_ms as f64 / 1000.0,
            self.other_ms as f64 / 1000.0,
        )
    }
}

struct Active {
    started: Instant,
    events: Vec<Event>,
}

/// Collects the events of the task in progress. One per agent.
#[derive(Default)]
pub struct TraceSink {
    active: Mutex<Option<Active>>,
}

impl TraceSink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Start timing a task. Drops anything left from an unfinished one.
    pub fn begin(&self) {
        *self.active.lock().unwrap() = Some(Active {
            started: Instant::now(),
            events: Vec::new(),
        });
    }

    /// Stop timing and return the totals, or `None` if no task was started.
    pub fn finish(&self) -> Option<TaskTiming> {
        let active = self.active.lock().unwrap().take()?;
        let total_ms = active.started.elapsed().as_millis() as u64;
        Some(TaskTiming::from_events(total_ms, active.events))
    }

    fn record(&self, started: Instant, build: impl FnOnce(u64, u64) -> Event) {
        let mut guard = self.active.lock().unwrap();
        let Some(a) = guard.as_mut() else { return };
        let start_ms = started.saturating_duration_since(a.started).as_millis() as u64;
        let ms = started.elapsed().as_millis() as u64;
        a.events.push(build(start_ms, ms));
    }
}

/// Wraps a provider and times every model call.
pub struct TimedProvider {
    inner: Arc<dyn LLMProvider>,
    sink: Arc<TraceSink>,
}

impl TimedProvider {
    pub fn new(inner: Arc<dyn LLMProvider>, sink: Arc<TraceSink>) -> Self {
        Self { inner, sink }
    }
}

#[async_trait]
impl LLMProvider for TimedProvider {
    async fn chat(
        &self,
        messages: Vec<Message>,
        tools: Vec<ToolDefinition>,
        model: Option<&str>,
        options: ChatOptions,
    ) -> ZeptoResult<LLMResponse> {
        let n_messages = messages.len();
        let started = Instant::now();
        let res = self.inner.chat(messages, tools, model, options).await;
        self.sink.record(started, |start_ms, ms| {
            let (usage, tool_calls, error) = match &res {
                Ok(r) => (r.usage.clone(), r.tool_calls.len(), None),
                Err(e) => (None, 0, Some(truncate(&e.to_string(), 300))),
            };
            Event::Llm {
                start_ms,
                ms,
                messages: n_messages,
                input_tokens: usage.as_ref().map(|u| u.prompt_tokens),
                output_tokens: usage.as_ref().map(|u| u.completion_tokens),
                tool_calls,
                error,
            }
        });
        res
    }

    fn default_model(&self) -> &str {
        self.inner.default_model()
    }

    fn name(&self) -> &str {
        self.inner.name()
    }
}

/// Wraps a tool and times every run.
pub struct TimedTool {
    inner: Box<dyn Tool>,
    sink: Arc<TraceSink>,
}

#[async_trait]
impl Tool for TimedTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> Value {
        self.inner.parameters()
    }

    fn compact_description(&self) -> &str {
        self.inner.compact_description()
    }

    fn category(&self) -> ToolCategory {
        self.inner.category()
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        let started = Instant::now();
        let res = self.inner.execute(args, ctx).await;
        let ok = matches!(&res, Ok(o) if !o.is_error);
        let name = self.inner.name().to_string();
        self.sink.record(started, |start_ms, ms| Event::Tool {
            start_ms,
            ms,
            name,
            ok,
        });
        res
    }
}

/// Wrap every tool so its runs are timed.
pub fn time_tools(tools: Vec<Box<dyn Tool>>, sink: &Arc<TraceSink>) -> Vec<Box<dyn Tool>> {
    tools
        .into_iter()
        .map(|inner| {
            Box::new(TimedTool {
                inner,
                sink: sink.clone(),
            }) as Box<dyn Tool>
        })
        .collect()
}

/// One line of the timings log.
#[derive(Serialize)]
struct LogRecord<'a> {
    ts: u64,
    model: &'a str,
    outcome: &'a str,
    #[serde(flatten)]
    timing: &'a TaskTiming,
}

fn log_path() -> Option<PathBuf> {
    if std::env::var("ZEPTOBOT_TIMINGS").as_deref() == Ok("0") {
        return None;
    }
    if let Ok(p) = std::env::var("ZEPTOBOT_TIMINGS_LOG") {
        return Some(PathBuf::from(p));
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Logs/ZeptoBot/timings.jsonl"))
}

/// Append a finished task to the timings log. Errors are reported, not fatal.
pub fn append_log(model: &str, outcome: &str, timing: &TaskTiming) {
    let Some(path) = log_path() else { return };
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let record = LogRecord {
        ts,
        model,
        outcome,
        timing,
    };
    let result = (|| -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        let line = serde_json::to_string(&record).map_err(std::io::Error::other)?;
        writeln!(f, "{line}")
    })();
    if let Err(e) = result {
        tracing::warn!("Could not write timings log {}: {e}", path.display());
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totals_split_model_tool_and_other_time() {
        let events = vec![
            Event::Llm {
                start_ms: 0,
                ms: 900,
                messages: 2,
                input_tokens: Some(5000),
                output_tokens: Some(40),
                tool_calls: 2,
                error: None,
            },
            Event::Tool {
                start_ms: 910,
                ms: 300,
                name: "open_app".into(),
                ok: true,
            },
            Event::Llm {
                start_ms: 1220,
                ms: 700,
                messages: 4,
                input_tokens: Some(5100),
                output_tokens: Some(20),
                tool_calls: 0,
                error: None,
            },
        ];
        let t = TaskTiming::from_events(2000, events);
        assert_eq!(t.llm_calls, 2);
        assert_eq!(t.llm_ms, 1600);
        assert_eq!(t.tool_runs, 1);
        assert_eq!(t.tool_ms, 300);
        assert_eq!(t.other_ms, 100);
        assert_eq!(t.input_tokens, 10100);
        assert_eq!(t.extra_tool_calls, 1);
        assert!(t.summary_line().starts_with("2.0 s · 2 model calls 1.6 s"));
    }

    #[test]
    fn sink_ignores_events_outside_a_task() {
        let sink = TraceSink::new();
        sink.record(Instant::now(), |s, m| Event::Tool {
            start_ms: s,
            ms: m,
            name: "x".into(),
            ok: true,
        });
        assert!(sink.finish().is_none());
        sink.begin();
        sink.record(Instant::now(), |s, m| Event::Tool {
            start_ms: s,
            ms: m,
            name: "x".into(),
            ok: true,
        });
        assert_eq!(sink.finish().unwrap().tool_runs, 1);
    }
}
