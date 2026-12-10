//! The channel-neutral part of a turn in flight (#213 ① second slice): the
//! handles that stop, pause and observe it, and the progress line built from
//! them.
//!
//! How progress reaches the user is the adapter's business, so the adapter
//! supplies `P`. Telegram edits one message and keeps that message's id here;
//! a channel with no editable messages (Hande re-sends a status line for the
//! turn id it was given) keeps what it needs instead. Moved out of
//! `telegram/service.rs` without changing behaviour.
//!
//! Admitting a turn is shared too (part b): [`prepare_turn`] and its two
//! long-task forms pick the session and model, write them through
//! [`TurnRecord`] into the adapter's durable record, and occupy the
//! conversation's slot. Launching the turn and delivering its progress and
//! answer stay with the adapter.

use super::{conversation::ConversationState, runner::InProcessRunner, settings::RunSettings};
use crate::runtime::LongTaskRun;
use anyhow::Result;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::Instant,
};
use tokio::sync::Notify;

pub(crate) struct ActiveTurn<P> {
    pub(crate) cancel: Arc<Notify>,
    pub(crate) pause_requested: Arc<AtomicBool>,
    pub(crate) cancellation_reason: Arc<AtomicU8>,
    pub(crate) cancelled: AtomicBool,
    pub(crate) completed: AtomicBool,
    /// The adapter's handle for showing this turn's progress.
    pub(crate) progress: P,
    pub(crate) session_id: String,
    pub(crate) long_task: bool,
    pub(crate) started_at: Instant,
}

impl<P> ActiveTurn<P> {
    pub(crate) fn new(session_id: String, long_task: bool, progress: P) -> Arc<Self> {
        Arc::new(Self {
            cancel: Arc::new(Notify::new()),
            pause_requested: Arc::new(AtomicBool::new(false)),
            cancellation_reason: Arc::new(AtomicU8::new(0)),
            cancelled: AtomicBool::new(false),
            completed: AtomicBool::new(false),
            progress,
            session_id,
            long_task,
            started_at: Instant::now(),
        })
    }

    pub(crate) fn interrupt(&self) {
        if !self.completed.load(Ordering::Acquire) {
            self.cancelled.store(true, Ordering::Release);
            self.cancellation_reason.store(1, Ordering::Release);
        }
        // notify_one retains a permit if the turn thread has not reached its
        // select yet; notify_waiters would lose an early /stop notification.
        self.cancel.notify_one();
    }

    pub(crate) fn request_pause(&self) {
        if !self.completed.load(Ordering::Acquire) {
            self.pause_requested.store(true, Ordering::Release);
        }
    }

    pub(crate) fn clear_pause_request(&self) {
        self.pause_requested.store(false, Ordering::Release);
    }

    pub(crate) fn is_running(&self) -> bool {
        !self.completed.load(Ordering::Acquire)
    }
}

/// What admitting a turn reads from and writes to an adapter's durable
/// conversation record. The record's layout and storage stay the adapter's.
pub(crate) trait TurnRecord {
    fn session_pointer(&self) -> Option<&str>;
    /// The conversation's model override, if it has one.
    fn model(&self) -> Option<&str>;
    /// The conversation's reasoning-effort override, if it has one.
    fn effort(&self) -> Option<&str>;
    /// Record the provider, model and session the turn runs on, then mark
    /// the turn admitted.
    fn begin_turn(&mut self, provider: &str, model: &str, session_id: &str);
    /// Record that the admitted turn is the conversation's resumable long
    /// task.
    fn start_long_task(&mut self, session_pointer: String, started_at: String);
}

/// A turn that holds its conversation's slot and is ready to launch.
pub(crate) struct PreparedTurn<P> {
    pub(crate) active: Arc<ActiveTurn<P>>,
    pub(crate) session_id: String,
    pub(crate) model: String,
    pub(crate) effort: Option<String>,
    pub(crate) prompt: String,
    pub(crate) long_task: Option<LongTaskRun>,
}

/// Admit one turn on the conversation's current session, starting a session
/// if it has none.
pub(crate) fn prepare_turn<P, R: TurnRecord>(
    runner: &InProcessRunner,
    settings: &RunSettings,
    state: &ConversationState<P>,
    record: &mut R,
    prompt: String,
    long_task: Option<LongTaskRun>,
    progress: P,
) -> Result<PreparedTurn<P>> {
    let session_id = match record.session_pointer() {
        Some(session_id) => session_id.to_string(),
        None => runner.new_session()?,
    };
    Ok(admit(
        settings, state, record, session_id, prompt, long_task, progress,
    ))
}

/// Admit the first turn of a new long task and record it as resumable.
pub(crate) fn prepare_long_task_turn<P, R: TurnRecord>(
    runner: &InProcessRunner,
    settings: &RunSettings,
    state: &ConversationState<P>,
    record: &mut R,
    prompt: String,
    progress: P,
) -> Result<PreparedTurn<P>> {
    let task = long_task_run(settings, false);
    let prepared = prepare_turn(
        runner,
        settings,
        state,
        record,
        prompt,
        Some(task),
        progress,
    )?;
    let started_at = crate::session::now();
    record.start_long_task(prepared.session_id.clone(), started_at);
    Ok(prepared)
}

/// Admit the turn that resumes the paused long task on `task_session`.
pub(crate) fn prepare_resume_turn<P, R: TurnRecord>(
    settings: &RunSettings,
    state: &ConversationState<P>,
    record: &mut R,
    task_session: String,
    progress: P,
) -> PreparedTurn<P> {
    admit(
        settings,
        state,
        record,
        task_session,
        String::new(),
        Some(long_task_run(settings, true)),
        progress,
    )
}

fn long_task_run(settings: &RunSettings, resume: bool) -> LongTaskRun {
    LongTaskRun {
        limits: settings.task_limits,
        explicit_limits: 0,
        resume,
        follow_up: false,
        pause_after_stage: None,
    }
}

fn admit<P, R: TurnRecord>(
    settings: &RunSettings,
    state: &ConversationState<P>,
    record: &mut R,
    session_id: String,
    prompt: String,
    long_task: Option<LongTaskRun>,
    progress: P,
) -> PreparedTurn<P> {
    let model = record
        .model()
        .map(str::to_string)
        .unwrap_or_else(|| settings.default_model.clone());
    let effort = record.effort().map(str::to_string);
    record.begin_turn(&settings.provider, &model, &session_id);
    let active = ActiveTurn::new(session_id.clone(), long_task.is_some(), progress);
    *state.active.lock().expect("active-turn lock") = Some(Arc::clone(&active));
    PreparedTurn {
        active,
        session_id,
        model,
        effort,
        prompt,
        long_task,
    }
}

pub(crate) fn format_progress<P>(
    active: &ActiveTurn<P>,
    last_tool: Option<&(String, u64)>,
) -> String {
    let elapsed_seconds = active.started_at.elapsed().as_secs();
    match last_tool {
        Some((name, tool_seconds)) => {
            format!("⏳ Turn in progress — {elapsed_seconds}s\nTool {name} — {tool_seconds}s")
        }
        None => format!("⏳ Turn in progress — {elapsed_seconds}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::runner::safe_tool_name;

    #[test]
    fn progress_labels_are_body_free() {
        let active = ActiveTurn::new("session-id".to_string(), false, ());
        let tool = safe_tool_name("bash /private/user/file.txt");
        let text = format_progress(&active, Some(&(tool, 4)));
        assert!(text.contains("4s"));
        assert!(!text.contains('/'));
        assert!(!text.contains("file.txt"));
    }
}
