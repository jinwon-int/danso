//! Journal room policy (issue #262): how full a session journal may get before
//! a turn, a model request or a tool call must not start.
//!
//! The 16 MiB limit itself is enforced by the store on every append. These
//! reserves sit below it so the loop stops at a settled boundary instead of
//! running a tool whose completion can no longer be recorded.
//!
//! The values come from 191 turns and 5,462 request steps in 13 production
//! journals (2026-12-27): a turn appended 112 KB at the median, 1.06 MB at p95
//! and 4.03 MB at p99; a request step with its tools appended 60 KB at p99 and
//! 128 KB at most.
use crate::{
    contracts::{SessionStore, ToolCall},
    failure::{SessionStage, session_capacity},
};
use anyhow::Result;

pub const JOURNAL_LIMIT: u64 = 16 * 1024 * 1024;
/// Warn from here on: what is left still holds a p99 turn.
pub const WARN_AT: u64 = 12 * 1024 * 1024;
/// Room a turn needs beyond its prompt before anything starts (a p95 turn).
pub const TURN_ROOM: u64 = 1024 * 1024;
/// Room needed before each model request. It exceeds [`RESULT_ROOM`] plus
/// [`CLOSING_ROOM`], so the first tool call of a typical response can run.
pub const REQUEST_ROOM: u64 = 512 * 1024;
/// Largest tool result record: 64 KiB of output, six bytes per byte when every
/// one of them is a JSON-escaped control character.
const RESULT_ROOM: u64 = 6 * crate::tools::OUTPUT_LIMIT as u64;
/// Records that close a turn: long-task settlement, batch, checkpoint, pause
/// or interruption (360 bytes at most each) and the abandoned-turn marker.
const CLOSING_ROOM: u64 = 8 * 1024;
/// Envelopes of a call's `started`, result and `settled` records, plus the
/// fixed refusal text.
const CALL_RECORDS: u64 = 1536;

/// Recorded as the result of a call that was not executed for lack of room.
pub const NO_ROOM_FOR_CALL: &str =
    "tool call not executed: the session journal has no room left to record its result";

/// Refuse to go past `stage` unless `needed` more bytes fit in the journal.
/// Stores without a size limit always pass.
fn require<S: SessionStore>(session: &S, needed: u64, stage: SessionStage) -> Result<()> {
    match session.journal_size()? {
        Some(size) if size.room() < needed => Err(session_capacity(stage, size)),
        _ => Ok(()),
    }
}

pub fn require_turn<S: SessionStore>(session: &S, prompt: &str) -> Result<()> {
    require(
        session,
        TURN_ROOM + json_len(prompt)?,
        SessionStage::TurnStart,
    )
}

pub fn require_request<S: SessionStore>(session: &S) -> Result<()> {
    require(session, REQUEST_ROOM, SessionStage::NextRequest)
}

/// Before a response is recorded: once its tool calls are in the journal each
/// of them needs a result, even if none is executed.
pub fn require_response<S: SessionStore>(
    session: &S,
    message: &serde_json::Value,
    calls: &[ToolCall],
) -> Result<()> {
    let message = serde_json::to_vec(message)?.len() as u64 + CALL_RECORDS;
    require(
        session,
        message + unexecuted_bytes(calls)? + CLOSING_ROOM,
        SessionStage::Response,
    )
}

/// Whether `call` can run: its largest possible result and `settled` record
/// must fit and still leave the calls after it room to be refused.
pub fn fits_call<S: SessionStore>(session: &S, call: &ToolCall, rest: &[ToolCall]) -> Result<bool> {
    let needed = RESULT_ROOM
        + unexecuted_bytes(std::slice::from_ref(call))?
        + unexecuted_bytes(rest)?
        + CLOSING_ROOM;
    Ok(session
        .journal_size()?
        .is_none_or(|size| size.room() >= needed))
}

fn unexecuted_bytes(calls: &[ToolCall]) -> Result<u64> {
    calls.iter().try_fold(0, |sum, call| {
        Ok(sum + CALL_RECORDS + 3 * json_len(&call.id)? + json_len(&call.name)?)
    })
}

fn json_len(text: &str) -> Result<u64> {
    Ok(serde_json::to_string(text)?.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserves_nest_below_the_limit() {
        // A turn admitted at the start reaches its first request, and that
        // request's first call can run and be settled.
        const {
            assert!(TURN_ROOM > REQUEST_ROOM);
            assert!(REQUEST_ROOM > RESULT_ROOM + CLOSING_ROOM + 64 * 1024);
            assert!(JOURNAL_LIMIT - WARN_AT > TURN_ROOM);
        }
    }
}
