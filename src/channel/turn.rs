//! The channel-neutral part of a turn in flight (#213 ① second slice): the
//! handles that stop, pause and observe it, and the progress line built from
//! them.
//!
//! How progress reaches the user is the adapter's business, so the adapter
//! supplies `P`. Telegram edits one message and keeps that message's id here;
//! a channel with no editable messages (Hande re-sends a status line for the
//! turn id it was given) keeps what it needs instead. Moved out of
//! `telegram/service.rs` without changing behaviour.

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
