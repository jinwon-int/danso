//! The command surface every chat channel shares (#213 ① second slice):
//! parsing a `/command`, its usage strings, and the replies that depend only
//! on the runner, the run settings and a conversation's session pointers.
//!
//! Moved out of `telegram/service.rs` without changing what Telegram prints.
//! Nothing here names a conversation. The adapter owns the conversation key,
//! its record and the moment a command is admitted, and hands in the parts of
//! the record a reply needs — a second adapter keys conversations by strings
//! and keeps no update cursor (#213, Hande contract), so neither belongs in
//! this module. Dropping an `@bot` suffix is the Telegram convention; it is
//! inert on a channel that never sends one.

use super::{UsageRecord, runner::InProcessRunner, settings::RunSettings};
use anyhow::Result;

pub(crate) const TASK_USAGE: &str = "Usage: /task <prompt>";
pub(crate) const TASK_PAUSE_USAGE: &str = "Usage: /task_pause";
pub(crate) const TASK_RESUME_USAGE: &str = "Usage: /task_resume";
pub(crate) const DISTILL_USAGE: &str = "Usage: /distill";
pub(crate) const MEMORY_PROMOTE_USAGE: &str = "Usage: /memory_promote <fact-id>";
pub(crate) const RESUME_USAGE: &str = "Usage: /resume";
pub(crate) const HISTORY_USAGE: &str = "Usage: /history";
pub(crate) const TASK_PAUSE_REQUESTED: &str =
    "pause requested; takes effect at the next safe checkpoint";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommandKind {
    Start,
    New,
    Stop,
    Model,
    Effort,
    Usage,
    Task,
    TaskPause,
    TaskResume,
    Distill,
    MemoryPromote,
    Resume,
    History,
    Unknown,
}

#[derive(Debug)]
pub(crate) struct CommandInput {
    pub(crate) kind: CommandKind,
    pub(crate) argument: Option<String>,
    pub(crate) invalid_shape: bool,
}

pub(crate) fn parse_command(text: &str) -> Option<CommandInput> {
    let trimmed = text.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let command_end = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
    let command = trimmed.get(..command_end)?.strip_prefix('/')?;
    let command = command.split('@').next().unwrap_or(command);
    let kind = match command.to_ascii_lowercase().as_str() {
        "start" => CommandKind::Start,
        "new" => CommandKind::New,
        "stop" => CommandKind::Stop,
        "model" => CommandKind::Model,
        "effort" => CommandKind::Effort,
        "usage" => CommandKind::Usage,
        "task" => CommandKind::Task,
        "task_pause" => CommandKind::TaskPause,
        "task_resume" => CommandKind::TaskResume,
        "distill" => CommandKind::Distill,
        "memory_promote" => CommandKind::MemoryPromote,
        "resume" => CommandKind::Resume,
        "history" => CommandKind::History,
        _ => CommandKind::Unknown,
    };
    let rest = trimmed.get(command_end..).unwrap_or_default();
    let argument = if kind == CommandKind::Task {
        let prompt = rest.trim();
        (!prompt.is_empty()).then(|| prompt.to_string())
    } else {
        rest.split_whitespace().next().map(str::to_string)
    };
    let invalid_shape = if kind == CommandKind::Task {
        false
    } else {
        let mut parts = rest.split_whitespace();
        let _ = parts.next();
        parts.next().is_some()
            || (matches!(
                kind,
                CommandKind::Start
                    | CommandKind::New
                    | CommandKind::Stop
                    | CommandKind::Usage
                    | CommandKind::TaskPause
                    | CommandKind::TaskResume
                    | CommandKind::Distill
                    | CommandKind::Resume
                    | CommandKind::History
            ) && argument.is_some())
    };
    Some(CommandInput {
        kind,
        argument,
        invalid_shape,
    })
}

pub(crate) fn valid_distill_id(fact_id: &str) -> bool {
    fact_id.len() == "distill-".len() + 12
        && fact_id.starts_with("distill-")
        && fact_id["distill-".len()..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn short_session_id(session_id: &str) -> String {
    let bytes = session_id.as_bytes();
    if bytes.len() < 8
        || !bytes[..8]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    {
        return "unknown".to_string();
    }
    String::from_utf8(bytes[..8].to_vec()).unwrap_or_else(|_| "unknown".to_string())
}

/// The `/usage` reply: the last completed turn, then the conversation total.
pub(crate) fn format_usage(last_turn: Option<&UsageRecord>, aggregate: &UsageRecord) -> String {
    let last = match last_turn {
        Some(usage) => format_usage_record(usage),
        None => "none".to_string(),
    };
    format!(
        "Last-turn usage: {last}\nPer-chat aggregate usage: {}",
        format_usage_record(aggregate)
    )
}

fn format_usage_record(usage: &UsageRecord) -> String {
    format!(
        "requests={}, input_tokens={}, output_tokens={}, cache_read_tokens={}, \
         cache_write_tokens={}, total_tokens={}",
        usage.requests,
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
        usage.total_tokens
    )
}

fn memory_route(settings: &RunSettings) -> Result<crate::memory::Route> {
    crate::memory::Route::new(&settings.memory_root, &settings.memory_scope)
}

/// The `/distill` reply for the conversation's current session, if it has one.
pub(crate) fn distill_reply(
    runner: &InProcessRunner,
    settings: &RunSettings,
    session_pointer: Option<&str>,
) -> String {
    let Some(session_id) = session_pointer else {
        return "No session journal is available for distillation.".to_string();
    };
    let Ok(session_path) = runner.require_session_file(session_id) else {
        return "No session journal is available for distillation.".to_string();
    };
    let Ok(route) = memory_route(settings) else {
        return "Distillation is unavailable.".to_string();
    };
    match crate::memory::distill::journal::enqueue(
        &route,
        &session_path,
        "explicit",
        danso_ops::clock::now(),
    ) {
        Ok(crate::memory::distill::journal::EnqueueOutcome::Enqueued { job_id }) => {
            format!("Distill enqueued: job_id={job_id}.")
        }
        Ok(crate::memory::distill::journal::EnqueueOutcome::AlreadyPending { job_id }) => {
            format!("Distill already pending: job_id={job_id}.")
        }
        Ok(crate::memory::distill::journal::EnqueueOutcome::Skipped { reason }) => {
            format!("Distill skipped: reason={reason}.")
        }
        Err(_) => "Distillation is unavailable.".to_string(),
    }
}

/// The `/memory_promote <fact-id>` reply. The caller has validated the id and
/// the private-scope rule.
pub(crate) fn memory_promote_reply(settings: &RunSettings, fact_id: &str) -> String {
    let Ok(route) = memory_route(settings) else {
        return "Memory promotion is unavailable.".to_string();
    };
    let result = crate::memory::promote::promote(
        route.root(),
        &settings.memory_scope,
        fact_id,
        danso_ops::clock::now(),
        crate::memory::paths::LOCK_TIMEOUT_DEFAULT_MS,
    );
    match result {
        Ok(result) if result.promoted => format!(
            "Memory fact promoted: destination_fact_id={} promotion_id={}",
            result.destination_fact_id, result.promotion_id
        ),
        Ok(result) => format!(
            "Memory fact already-promoted: destination_fact_id={} promotion_id={}",
            result.destination_fact_id, result.promotion_id
        ),
        Err(_) => "Memory promotion is unavailable.".to_string(),
    }
}

/// The `/history` reply: the current session, then the remembered previous
/// ones, newest first. `running` is whether a turn is in flight in this
/// process; `turn_active` is the conversation record's durable marker.
pub(crate) fn history_reply(
    runner: &InProcessRunner,
    current: Option<&str>,
    previous: &[String],
    running: bool,
    turn_active: bool,
) -> String {
    let Some(current) = current else {
        return "No session history is available.".to_string();
    };
    let mut sessions = Vec::with_capacity(1 + previous.len());
    sessions.push(("current", current.to_string(), running));
    sessions.extend(
        previous
            .iter()
            .cloned()
            .map(|session| ("previous", session, false)),
    );
    let mut lines = vec!["Session history:".to_string()];
    for (position, (which, session_id, active)) in sessions.into_iter().enumerate() {
        let Ok(timestamps) = runner.session_timestamps(&session_id) else {
            return "Session history is unavailable.".to_string();
        };
        let category = if active || (position == 0 && turn_active) {
            "active turn"
        } else if runner
            .session_status(&session_id)
            .ok()
            .is_some_and(|status| status["state"] == "paused")
        {
            "paused task"
        } else {
            "idle"
        };
        lines.push(format!(
            "{which} {} — {category} — created={} updated={}",
            short_session_id(&session_id),
            timestamps.started_at,
            timestamps.updated_at
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_accept_bot_suffix_and_reject_extra_arguments() {
        assert_eq!(
            parse_command("/start@danso").map(|command| command.kind),
            Some(CommandKind::Start)
        );
        let model = parse_command("/model gpt-test").unwrap();
        assert_eq!(model.kind, CommandKind::Model);
        assert_eq!(model.argument.as_deref(), Some("gpt-test"));
        assert!(!model.invalid_shape);
        assert!(parse_command("/usage now").unwrap().invalid_shape);
    }

    #[test]
    fn task_parser_keeps_the_whole_free_form_prompt() {
        let task = parse_command("/task  inspect   src/telegram/service.rs  carefully ").unwrap();
        assert_eq!(task.kind, CommandKind::Task);
        assert_eq!(
            task.argument.as_deref(),
            Some("inspect   src/telegram/service.rs  carefully")
        );
        assert!(!task.invalid_shape);
        assert_eq!(parse_command("/task").unwrap().argument, None);
        assert!(valid_distill_id("distill-0123456789ab"));
        assert!(!valid_distill_id("distill-0123456789aB"));
        assert!(!valid_distill_id("distill-0123456789a"));
    }
}
