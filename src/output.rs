use crate::{
    contracts::{Event, EventSink},
    usage::Usage,
};
use anyhow::{Result, ensure};
use serde_json::json;
use std::io::Write;

/// Opt-in notifications. They carry no model IDs, arguments or tool output.
pub struct ProgressSink<S> {
    inner: S,
    enabled: bool,
    task_enabled: bool,
    requests_enabled: bool,
    sequence: u64,
    active: Option<&'static str>,
}

impl<S> ProgressSink<S> {
    pub fn new(inner: S, enabled: bool) -> Self {
        Self {
            inner,
            enabled,
            task_enabled: false,
            requests_enabled: false,
            sequence: 0,
            active: None,
        }
    }

    pub fn with_request_progress(mut self, enabled: bool) -> Self {
        self.requests_enabled = enabled;
        self
    }

    pub fn with_task_progress(mut self, enabled: bool) -> Self {
        self.task_enabled = enabled;
        self
    }
}

impl<S: EventSink> EventSink for ProgressSink<S> {
    fn emit(&mut self, event: Event<'_>) -> Result<()> {
        if self.enabled {
            let record = match &event {
                Event::ToolStarted(tool) => {
                    ensure!(self.active.is_none(), "overlapping tool progress");
                    let tool = match *tool {
                        "read" => "read",
                        "write" => "write",
                        "edit" => "edit",
                        "bash" => "bash",
                        _ => "other",
                    };
                    self.sequence += 1;
                    self.active = Some(tool);
                    Some(json!({"type":"danso_progress", "version":1,
                        "sequence":self.sequence,"phase":"started","tool":tool}))
                }
                Event::ToolSettled { is_error } => {
                    let tool = self
                        .active
                        .take()
                        .ok_or_else(|| anyhow::anyhow!("tool progress without start"))?;
                    Some(json!({"type":"danso_progress", "version":1,
                        "sequence":self.sequence,"phase":"settled","tool":tool,"success":!is_error}))
                }
                Event::Request {
                    sequence,
                    remaining,
                    elapsed_ms,
                } => {
                    if !self.requests_enabled {
                        return Ok(());
                    }
                    Some(request_frame(*sequence, *remaining, *elapsed_ms))
                }
                _ => None,
            };
            if let Some(record) = record {
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "{record}")?;
                stdout.flush()?;
            }
        }
        if self.task_enabled
            && let Event::Task(progress) = &event
        {
            let mut stderr = std::io::stderr().lock();
            writeln!(stderr, "DANSO_TASK={progress}")?;
            stderr.flush()?;
        }
        self.inner.emit(event)
    }
}

/// The `danso_request` progress frame (issue #69 F) plus the body-free
/// run-clock `elapsed_ms` dispatch stamp (issue #98 e). Split out so the
/// field set stays pinned by a test.
fn request_frame(sequence: u32, remaining: u32, elapsed_ms: u64) -> serde_json::Value {
    json!({"type":"danso_request", "version":1,
        "sequence":sequence, "remaining":remaining, "elapsed_ms":elapsed_ms})
}

#[derive(Clone, Copy)]
pub enum Mode {
    Json,
    Text,
}

pub struct PrintSink {
    mode: Mode,
    /// A text delta arrived since the last message boundary. When the final
    /// answer itself was streamed, its FinalAnswer rendering is suppressed so
    /// the text is never written twice (issue #98 b).
    delta_since_boundary: bool,
}
impl PrintSink {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            delta_since_boundary: false,
        }
    }
}
impl EventSink for PrintSink {
    fn emit(&mut self, event: Event<'_>) -> Result<()> {
        let mut stdout = std::io::stdout().lock();
        match (self.mode, event) {
            (
                Mode::Json,
                Event::Session(entry) | Event::Message(entry) | Event::Compaction(entry),
            ) => writeln!(stdout, "{entry}")?,
            (Mode::Text, Event::FinalAnswer(message)) => {
                if self.delta_since_boundary {
                    // The streamed deltas already carried this text.
                    self.delta_since_boundary = false;
                    return Ok(());
                }
                if let Some(blocks) = message["content"].as_array() {
                    for block in blocks {
                        if let Some(text) = block["text"].as_str() {
                            writeln!(stdout, "{text}")?;
                        }
                    }
                }
            }
            // Issue #98 (item a): interim assistant text streams as framed
            // records a process consumer can parse incrementally. JSON mode
            // ignores them; the transcript frames are unchanged. The records
            // are hand-written so the key order stays stable for adapters
            // (serde_json maps serialize alphabetically).
            (Mode::Text, Event::TextDelta(text)) => {
                self.delta_since_boundary = true;
                writeln!(
                    stdout,
                    "{{\"type\":\"danso_text_delta\",\"version\":1,\"text\":{}}}",
                    serde_json::to_string(text)?
                )?
            }
            (Mode::Text, Event::MessageCompleted) => {
                self.delta_since_boundary = false;
                writeln!(
                    stdout,
                    "{{\"type\":\"danso_message_completed\",\"version\":1}}"
                )?
            }
            _ => {}
        }
        stdout.flush()?;
        Ok(())
    }
}

pub fn report_usage(usage: &Usage) {
    let summary = usage.summary();
    eprintln!("DANSO_USAGE={summary}");
    eprintln!("PIRI_USAGE={summary}");
}

/// Body-free run-budget receipt (issue #69 F): ignored or validated by the
/// ccc adapter; never includes prompt or response content.
pub fn report_budget(config: &crate::app::RunConfig, usage: &Usage) {
    let requests_total = match &config.long_task {
        Some(task) => u32::try_from(task.limits.max_requests).unwrap_or(u32::MAX),
        None => config.max_turns,
    };
    let cap = crate::provider::resolve_max_output_tokens(config.max_output_tokens).unwrap_or(0);
    eprintln!("DANSO_BUDGET={}", budget_record(usage, requests_total, cap));
}

/// The DANSO_BUDGET payload as a string, split out from the side-effecting
/// printer and from `RunConfig` so the field set can be pinned by a test.
/// Hand-written rather than `json!` so the key order stays stable for
/// existing adapters.
pub fn budget_record(usage: &Usage, requests_total: u32, cap: u32) -> String {
    let (summary_requests, length_stops, continuations) = usage.budget_counts();
    let compaction = usage.compaction_stats();
    // danso#217 P5 keys are appended after the original fields so their order
    // and meaning stay unchanged for existing readers.
    format!(
        "{{\"version\":1,\"requests_used\":{},\"requests_total\":{},\"summary_requests\":{},\"memory_requests\":{},\"output_tokens_max\":{},\"length_stops\":{},\"continuations\":{},\"compactions\":{},\"compaction_failures\":{},\"summary_input_tokens\":{},\"summary_output_tokens\":{},\"summary_evidence_bytes\":{},\"summary_elided_bytes\":{}}}",
        usage.snapshot().requests,
        requests_total,
        summary_requests,
        usage.memory_requests(),
        cap,
        length_stops,
        continuations,
        compaction.compactions,
        compaction.failures,
        compaction.summary_input_tokens,
        compaction.summary_output_tokens,
        compaction.evidence_bytes,
        compaction.elided_bytes
    )
}

/// Body-free run timing receipt (issue #98 e): printed once on stderr at run
/// end. Durations and counts only — never prompt text, file paths or response
/// bodies. Hand-written rather than `json!` so the key order stays stable for
/// existing adapters.
pub fn timing_record(usage: &Usage) -> String {
    let timing = usage.timing();
    let (summary_requests, _, _) = usage.budget_counts();
    format!(
        "{{\"version\":1,\"provider_ms\":{},\"provider_requests\":{},\"retry_wait_ms\":{},\"tool_ms\":{},\"tool_calls\":{},\"journal_ms\":{},\"summary_requests\":{},\"startup_ms\":{}}}",
        timing.provider_ms,
        timing.provider_requests,
        timing.retry_wait_ms,
        timing.tool_ms,
        timing.tool_calls,
        timing.journal_ms,
        summary_requests,
        timing.startup_ms
    )
}

/// Size-only journal record for the caller (issue #262), emitted after every
/// run whose session journal exists, whether the run succeeded or not. The
/// extra line for people appears only once the warning threshold is passed.
pub fn report_journal(path: &std::path::Path) {
    // Session::open refuses symlinks, so a link is never this run's journal.
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.is_file() {
        return;
    }
    let bytes = metadata.len();
    if bytes >= crate::capacity::WARN_AT {
        eprintln!(
            "session journal is at {}% of its 16 MiB limit; start a new session before it fills up",
            bytes * 100 / crate::capacity::JOURNAL_LIMIT
        );
    }
    eprintln!("DANSO_JOURNAL={}", journal_record(bytes));
}

fn journal_record(bytes: u64) -> String {
    format!(
        "{{\"version\":1,\"bytes\":{bytes},\"limit\":{},\"warn_at\":{},\"warning\":{}}}",
        crate::capacity::JOURNAL_LIMIT,
        crate::capacity::WARN_AT,
        bytes >= crate::capacity::WARN_AT,
    )
}

/// One `DANSO_TIMING=` line at run end (issue #98 e); the record itself is
/// pinned by tests via `timing_record`.
pub fn report_timing(usage: &Usage) {
    eprintln!("DANSO_TIMING={}", timing_record(usage));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_frame_has_the_exact_documented_field_set() {
        assert_eq!(
            request_frame(2, 46, 1234),
            serde_json::json!({"type":"danso_request","version":1,
                "sequence":2,"remaining":46,"elapsed_ms":1234})
        );
    }

    #[test]
    fn journal_record_warns_from_the_threshold_on() {
        assert_eq!(
            journal_record(crate::capacity::WARN_AT - 1),
            "{\"version\":1,\"bytes\":12582911,\"limit\":16777216,\"warn_at\":12582912,\"warning\":false}"
        );
        assert!(journal_record(crate::capacity::WARN_AT).ends_with("\"warning\":true}"));
    }

    #[test]
    fn timing_record_has_the_exact_key_set_and_order() {
        let mut usage = Usage::default();
        usage.record_startup(5);
        usage.record_provider_request(17);
        usage.record_provider_request(3);
        usage.record_retry_wait(875);
        usage.record_tool_execution(41);
        usage.record_journal_append(2);
        assert_eq!(
            timing_record(&usage),
            "{\"version\":1,\"provider_ms\":20,\"provider_requests\":2,\"retry_wait_ms\":875,\"tool_ms\":41,\"tool_calls\":1,\"journal_ms\":2,\"summary_requests\":0,\"startup_ms\":5}"
        );
    }
}
