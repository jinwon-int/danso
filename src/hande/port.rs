//! The resident JSON-line port, responder side: what a line from the bot
//! means and how the responder's frames are written.
//!
//! The contract lives outside this repository (`docs/hande.md` §2 names the
//! sources). This module mirrors it and adds nothing: one UTF-8 JSON object
//! per line, 64 KiB in and 512 KiB out. A line the responder cannot read at
//! all ends the connection; a frame it reads but will not act on is answered
//! with `rejected`. No I/O here — bytes in, frames out.

use serde_json::{Value, json};
use std::fmt;

/// The longest line the bot may send, newline included.
pub(crate) const MAX_INBOUND_LINE_BYTES: usize = 64 * 1024;
/// The longest line the responder may send, newline included.
pub(crate) const MAX_OUTBOUND_LINE_BYTES: usize = 512 * 1024;

const SENDER_SERVER: &str = ":hande";

/// A line that cannot be answered. The connection is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineError {
    TooLong,
    NotJson,
    NotAnObject,
}

/// Why a frame was read but not acted on; the `reason` of a `rejected` frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rejection {
    /// A turn is already running.
    Busy,
    /// `turn_id` is present but is not 1..=128 bytes of `[A-Za-z0-9_-]`.
    InvalidTurnId,
    /// A `turn` without a usable id, prompt or sender.
    InvalidTurn,
    /// A frame type this responder does not handle.
    UnknownCommand,
    SenderNotAllowed,
    RoomNotAllowed,
    /// A peer bot's alert offered as a turn. Not run in the first cut.
    PeerNotSupported,
}

impl Rejection {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Busy => "busy",
            Self::InvalidTurnId => "invalid-turn-id",
            Self::InvalidTurn => "invalid-turn",
            Self::UnknownCommand => "unknown-command",
            Self::SenderNotAllowed => "sender-not-allowed",
            Self::RoomNotAllowed => "room-not-allowed",
            Self::PeerNotSupported => "peer-not-supported",
        }
    }
}

/// The bot's id for one turn: 1..=128 bytes of `[A-Za-z0-9_-]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TurnId(String);

impl TurnId {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        let valid = !value.is_empty()
            && value.len() <= 128
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
        valid.then(|| Self(value.to_string()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// One `turn` frame, shape-checked. Whether its sender and room are allowed
/// is `access`'s question.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Turn {
    pub(crate) turn_id: TurnId,
    pub(crate) prompt: String,
    /// The device id from `sender` (`@<device>:hande`): 1..=128 bytes of
    /// `[A-Za-z0-9_-]`.
    pub(crate) sender_device: String,
    /// The room, when the bot sends room frames.
    pub(crate) room: Option<String>,
    /// A peer bot's alert rather than a person's message.
    pub(crate) peer: bool,
    /// Offered through a room moderator (`via: "moderator"`).
    pub(crate) moderated: bool,
}

/// Prompts and device ids stay out of logs and panic messages.
impl fmt::Debug for Turn {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Turn")
            .field("turn_id", &self.turn_id)
            .field("prompt_bytes", &self.prompt.len())
            .field("sender_device", &"[redacted]")
            .field("room", &self.room)
            .field("peer", &self.peer)
            .field("moderated", &self.moderated)
            .finish()
    }
}

/// What one line from the bot asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Inbound {
    Turn(Turn),
    /// Stop the turn with this id. The id may be absent; the service answers
    /// `control{accepted:false}` unless it names the running turn.
    Cancel {
        turn_id: Option<TurnId>,
    },
    /// Read, but not acted on: answer with [`Outbound::Rejected`].
    Rejected {
        /// The frame's turn id as sent, when it carried a well-formed one.
        turn_id: Option<TurnId>,
        rejection: Rejection,
    },
}

/// Read one line (with or without its trailing newline).
pub(crate) fn parse_line(line: &[u8]) -> Result<Inbound, LineError> {
    if line.len() > MAX_INBOUND_LINE_BYTES {
        return Err(LineError::TooLong);
    }
    let value: Value = serde_json::from_slice(line).map_err(|_| LineError::NotJson)?;
    let Value::Object(frame) = value else {
        return Err(LineError::NotAnObject);
    };
    // A turn id that is present must be well formed whatever the frame is.
    let turn_id = match frame.get("turn_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match TurnId::parse(raw) {
            Some(turn_id) => Some(turn_id),
            None => {
                return Ok(Inbound::Rejected {
                    turn_id: None,
                    rejection: Rejection::InvalidTurnId,
                });
            }
        },
        Some(_) => {
            return Ok(Inbound::Rejected {
                turn_id: None,
                rejection: Rejection::InvalidTurnId,
            });
        }
    };
    let reject = |turn_id: Option<TurnId>, rejection| Ok(Inbound::Rejected { turn_id, rejection });
    match frame.get("type").and_then(Value::as_str) {
        Some("turn") => {
            let (Some(id), Some(prompt)) =
                (turn_id.clone(), frame.get("prompt").and_then(Value::as_str))
            else {
                return reject(turn_id, Rejection::InvalidTurn);
            };
            let Some(sender_device) = frame
                .get("sender")
                .and_then(Value::as_str)
                .and_then(sender_device)
            else {
                return reject(turn_id, Rejection::InvalidTurn);
            };
            let moderated = match frame.get("via") {
                None | Some(Value::Null) => false,
                Some(Value::String(via)) if via == "moderator" => true,
                Some(_) => return reject(turn_id, Rejection::InvalidTurn),
            };
            let room = match frame.get("room") {
                None | Some(Value::Null) => None,
                Some(Value::String(room)) => Some(room.clone()),
                // Not a string: no such room can be allowed.
                Some(_) => return reject(turn_id, Rejection::RoomNotAllowed),
            };
            Ok(Inbound::Turn(Turn {
                turn_id: id,
                prompt: prompt.to_string(),
                sender_device: sender_device.to_string(),
                room,
                peer: frame.get("peer").and_then(Value::as_bool).unwrap_or(false),
                moderated,
            }))
        }
        Some("cancel") => Ok(Inbound::Cancel { turn_id }),
        _ => reject(turn_id, Rejection::UnknownCommand),
    }
}

/// `@<device>:hande` → `<device>`, when the device id is 1..=128 bytes of
/// `[A-Za-z0-9_-]`.
fn sender_device(sender: &str) -> Option<&str> {
    let device = sender.strip_prefix('@')?.strip_suffix(SENDER_SERVER)?;
    let valid = !device.is_empty()
        && device.len() <= 128
        && device
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    valid.then_some(device)
}

/// Why a turn ended without an answer; the `reason` of an uncertain result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Uncertain {
    /// The bot's own `cancel` landed. The bot keeps the responder.
    Cancelled,
    /// The turn failed. The bot treats the responder as gone after this.
    Error,
}

impl Uncertain {
    fn reason(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Error => "error",
        }
    }
}

/// A frame the responder writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outbound {
    Rejected {
        turn_id: Option<TurnId>,
        rejection: Rejection,
    },
    Session {
        turn_id: TurnId,
        session_id: String,
    },
    /// The live status line for the running turn (`kind: "status"`).
    Status {
        turn_id: TurnId,
        text: String,
    },
    Control {
        /// Echoed as sent; empty when the `cancel` carried none.
        turn_id: Option<TurnId>,
        accepted: bool,
    },
    /// One page of a long answer that is not the last (`kind: "part"`).
    Part {
        turn_id: TurnId,
        text: String,
        part: usize,
        parts: usize,
    },
    Complete {
        turn_id: TurnId,
        text: String,
        session_id: String,
        /// How many pages the answer was split into, when it was split;
        /// this frame carries the last one.
        parts: Option<usize>,
    },
    Uncertain {
        turn_id: TurnId,
        reason: Uncertain,
        session_id: Option<String>,
    },
}

/// The frame does not fit one outbound line. Nothing was written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OutboundTooLong;

impl Outbound {
    /// The frame as one line, newline included.
    pub(crate) fn to_line(&self) -> Result<String, OutboundTooLong> {
        let id = |turn_id: &Option<TurnId>| turn_id.as_ref().map_or("", TurnId::as_str).to_string();
        let frame = match self {
            // An ill-formed turn id is not echoed back.
            Self::Rejected {
                turn_id: None,
                rejection: Rejection::InvalidTurnId,
            } => json!({"type": "rejected", "reason": Rejection::InvalidTurnId.reason()}),
            Self::Rejected { turn_id, rejection } => {
                json!({"type": "rejected", "turn_id": id(turn_id), "reason": rejection.reason()})
            }
            Self::Session {
                turn_id,
                session_id,
            } => json!({"type": "session", "turn_id": turn_id.as_str(), "session_id": session_id}),
            Self::Status { turn_id, text } => {
                json!({"type": "interim", "turn_id": turn_id.as_str(), "kind": "status", "text": text})
            }
            Self::Control { turn_id, accepted } => {
                json!({"type": "control", "turn_id": id(turn_id), "accepted": accepted})
            }
            Self::Part {
                turn_id,
                text,
                part,
                parts,
            } => json!({
                "type": "interim", "turn_id": turn_id.as_str(), "kind": "part",
                "part": part, "parts": parts, "text": text,
            }),
            Self::Complete {
                turn_id,
                text,
                session_id,
                parts: None,
            } => json!({
                "type": "result", "turn_id": turn_id.as_str(), "status": "complete",
                "text": text, "session_id": session_id,
            }),
            Self::Complete {
                turn_id,
                text,
                session_id,
                parts: Some(parts),
            } => json!({
                "type": "result", "turn_id": turn_id.as_str(), "status": "complete",
                "text": text, "session_id": session_id, "part": parts, "parts": parts,
            }),
            Self::Uncertain {
                turn_id,
                reason,
                session_id,
            } => json!({
                "type": "result", "turn_id": turn_id.as_str(), "status": "uncertain",
                "reason": reason.reason(), "session_id": session_id,
            }),
        };
        let mut line = frame.to_string();
        line.push('\n');
        if line.len() > MAX_OUTBOUND_LINE_BYTES {
            return Err(OutboundTooLong);
        }
        Ok(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn_id(value: &str) -> TurnId {
        TurnId::parse(value).expect("turn id")
    }

    fn parsed(line: &str) -> Inbound {
        parse_line(line.as_bytes()).expect("readable line")
    }

    fn written(frame: Outbound) -> Value {
        let line = frame.to_line().expect("fits one line");
        assert!(line.ends_with('\n') && !line[..line.len() - 1].contains('\n'));
        serde_json::from_str(&line).expect("a JSON line")
    }

    /// The `turn` the bot builds: fixed `room_kind`, `session_id: null`, and
    /// the device id in the sender's localpart.
    #[test]
    fn the_bots_turn_frame_is_read_field_by_field() {
        let line = r#"{"type":"turn","turn_id":"t-family-12","prompt":"What is due today?","session_id":null,"sender":"@owner-phone-1a2b3c:hande","room_kind":"family","room":"family"}"#;
        assert_eq!(
            parsed(line),
            Inbound::Turn(Turn {
                turn_id: turn_id("t-family-12"),
                prompt: "What is due today?".to_string(),
                sender_device: "owner-phone-1a2b3c".to_string(),
                room: Some("family".to_string()),
                peer: false,
                moderated: false,
            })
        );
        // Without room frames there is no `room`; a trailing newline is fine.
        let Inbound::Turn(turn) = parsed(
            "{\"type\":\"turn\",\"turn_id\":\"t-12\",\"prompt\":\"hi\",\"sender\":\"@owner-pc:hande\"}\n",
        ) else {
            panic!("a turn");
        };
        assert_eq!(turn.room, None);
        assert_eq!(turn.turn_id.as_str(), "t-12");
        // The optional flags.
        let Inbound::Turn(turn) = parsed(
            r#"{"type":"turn","turn_id":"t-1","prompt":"x","sender":"@owner-pc:hande","peer":true,"via":"moderator"}"#,
        ) else {
            panic!("a turn");
        };
        assert!(turn.peer && turn.moderated);
    }

    #[test]
    fn a_line_that_cannot_be_read_ends_the_connection() {
        assert_eq!(parse_line(b"not json"), Err(LineError::NotJson));
        assert_eq!(parse_line(b""), Err(LineError::NotJson));
        assert_eq!(parse_line(b"[1,2]"), Err(LineError::NotAnObject));
        assert_eq!(parse_line(b"\"turn\""), Err(LineError::NotAnObject));
        let long = format!(
            r#"{{"type":"turn","turn_id":"t-1","prompt":"{}","sender":"@owner-pc:hande"}}"#,
            "x".repeat(MAX_INBOUND_LINE_BYTES)
        );
        assert_eq!(parse_line(long.as_bytes()), Err(LineError::TooLong));
        // Exactly at the limit is still read.
        let padding = MAX_INBOUND_LINE_BYTES
            - r#"{"type":"turn","turn_id":"t-1","prompt":"","sender":"@owner-pc:hande"}"#.len();
        let at_limit = format!(
            r#"{{"type":"turn","turn_id":"t-1","prompt":"{}","sender":"@owner-pc:hande"}}"#,
            "x".repeat(padding)
        );
        assert_eq!(at_limit.len(), MAX_INBOUND_LINE_BYTES);
        assert!(matches!(
            parse_line(at_limit.as_bytes()),
            Ok(Inbound::Turn(_))
        ));
    }

    #[test]
    fn frames_read_but_not_acted_on_are_rejected_with_the_contract_reasons() {
        let rejected = |line: &str| match parsed(line) {
            Inbound::Rejected { turn_id, rejection } => (
                turn_id.map(|id| id.as_str().to_string()),
                rejection.reason(),
            ),
            other => panic!("expected a rejection, got {other:?}"),
        };
        // An ill-formed turn id is rejected before the type is looked at,
        // and is not echoed.
        for line in [
            r#"{"type":"turn","turn_id":"bad id","prompt":"x","sender":"@owner-pc:hande"}"#,
            r#"{"type":"cancel","turn_id":""}"#,
            r#"{"type":"cancel","turn_id":7}"#,
            &format!(r#"{{"type":"cancel","turn_id":"{}"}}"#, "a".repeat(129)),
        ] {
            assert_eq!(rejected(line), (None, "invalid-turn-id"), "{line}");
        }
        // A turn needs an id, a string prompt and a `@<device>:hande` sender.
        for line in [
            r#"{"type":"turn","prompt":"x","sender":"@owner-pc:hande"}"#,
            r#"{"type":"turn","turn_id":"t-1","sender":"@owner-pc:hande"}"#,
            r#"{"type":"turn","turn_id":"t-1","prompt":7,"sender":"@owner-pc:hande"}"#,
            r#"{"type":"turn","turn_id":"t-1","prompt":"x"}"#,
            r#"{"type":"turn","turn_id":"t-1","prompt":"x","sender":"@owner:example"}"#,
            r#"{"type":"turn","turn_id":"t-1","prompt":"x","sender":"owner-pc:hande"}"#,
            r#"{"type":"turn","turn_id":"t-1","prompt":"x","sender":"@:hande"}"#,
            r#"{"type":"turn","turn_id":"t-1","prompt":"x","sender":"@owner pc:hande"}"#,
            r#"{"type":"turn","turn_id":"t-1","prompt":"x","sender":"@owner-pc:hande","via":"someone"}"#,
        ] {
            let (_, reason) = rejected(line);
            assert_eq!(reason, "invalid-turn", "{line}");
        }
        assert_eq!(
            rejected(
                r#"{"type":"turn","turn_id":"t-1","prompt":"x","sender":"@owner-pc:hande","room":7}"#
            ),
            (Some("t-1".to_string()), "room-not-allowed")
        );
        // Frames of the deferred features, and anything unknown.
        for line in [
            r#"{"type":"approve","turn_id":"job-1","approval_id":"worker-generated-nonce"}"#,
            r#"{"type":"tool-result","turn_id":"job-1","tool_id":"n","ok":true,"result":{}}"#,
            r#"{"type":"attachment_ack","turn_id":"job-1","sha256":"0123456789ab"}"#,
            r#"{"turn_id":"job-1"}"#,
            r#"{"type":7,"turn_id":"job-1"}"#,
        ] {
            assert_eq!(
                rejected(line),
                (Some("job-1".to_string()), "unknown-command"),
                "{line}"
            );
        }
        assert_eq!(rejected(r#"{"type":"mystery"}"#), (None, "unknown-command"));
    }

    #[test]
    fn cancel_names_the_turn_it_stops() {
        assert_eq!(
            parsed(r#"{"type":"cancel","turn_id":"job-1"}"#),
            Inbound::Cancel {
                turn_id: Some(turn_id("job-1"))
            }
        );
        assert_eq!(
            parsed(r#"{"type":"cancel"}"#),
            Inbound::Cancel { turn_id: None }
        );
    }

    #[test]
    fn outbound_frames_have_the_contract_shape() {
        let id = || turn_id("t-12");
        assert_eq!(
            written(Outbound::Session {
                turn_id: id(),
                session_id: "s1".to_string()
            }),
            json!({"type": "session", "turn_id": "t-12", "session_id": "s1"})
        );
        assert_eq!(
            written(Outbound::Status {
                turn_id: id(),
                text: "⏳ Turn in progress — 10s".to_string()
            }),
            json!({"type": "interim", "turn_id": "t-12", "kind": "status", "text": "⏳ Turn in progress — 10s"})
        );
        assert_eq!(
            written(Outbound::Control {
                turn_id: Some(id()),
                accepted: true
            }),
            json!({"type": "control", "turn_id": "t-12", "accepted": true})
        );
        assert_eq!(
            written(Outbound::Control {
                turn_id: None,
                accepted: false
            }),
            json!({"type": "control", "turn_id": "", "accepted": false})
        );
        assert_eq!(
            written(Outbound::Complete {
                turn_id: id(),
                text: "line one\nline two".to_string(),
                session_id: "s1".to_string(),
                parts: None,
            }),
            json!({"type": "result", "turn_id": "t-12", "status": "complete", "session_id": "s1", "text": "line one\nline two"})
        );
        // A long answer: the earlier pages as `part` interims, the last page
        // as the result carrying the page count.
        assert_eq!(
            written(Outbound::Part {
                turn_id: id(),
                text: "(1/3)\nfirst".to_string(),
                part: 1,
                parts: 3,
            }),
            json!({"type": "interim", "turn_id": "t-12", "kind": "part", "part": 1, "parts": 3, "text": "(1/3)\nfirst"})
        );
        assert_eq!(
            written(Outbound::Complete {
                turn_id: id(),
                text: "(3/3)\nlast".to_string(),
                session_id: "s1".to_string(),
                parts: Some(3),
            }),
            json!({"type": "result", "turn_id": "t-12", "status": "complete", "session_id": "s1", "text": "(3/3)\nlast", "part": 3, "parts": 3})
        );
        assert_eq!(
            written(Outbound::Uncertain {
                turn_id: id(),
                reason: Uncertain::Cancelled,
                session_id: Some("s1".to_string())
            }),
            json!({"type": "result", "turn_id": "t-12", "status": "uncertain", "reason": "cancelled", "session_id": "s1"})
        );
        assert_eq!(
            written(Outbound::Uncertain {
                turn_id: id(),
                reason: Uncertain::Error,
                session_id: None
            }),
            json!({"type": "result", "turn_id": "t-12", "status": "uncertain", "reason": "error", "session_id": null})
        );
        assert_eq!(
            written(Outbound::Rejected {
                turn_id: Some(id()),
                rejection: Rejection::Busy
            }),
            json!({"type": "rejected", "turn_id": "t-12", "reason": "busy"})
        );
        assert_eq!(
            written(Outbound::Rejected {
                turn_id: None,
                rejection: Rejection::UnknownCommand
            }),
            json!({"type": "rejected", "turn_id": "", "reason": "unknown-command"})
        );
        assert_eq!(
            written(Outbound::Rejected {
                turn_id: None,
                rejection: Rejection::InvalidTurnId
            }),
            json!({"type": "rejected", "reason": "invalid-turn-id"})
        );
    }

    #[test]
    fn an_answer_that_does_not_fit_one_line_is_not_written() {
        let frame = |bytes: usize| Outbound::Complete {
            turn_id: turn_id("t-12"),
            text: "x".repeat(bytes),
            session_id: "s1".to_string(),
            parts: None,
        };
        assert!(frame(MAX_OUTBOUND_LINE_BYTES - 1024).to_line().is_ok());
        assert_eq!(
            frame(MAX_OUTBOUND_LINE_BYTES).to_line(),
            Err(OutboundTooLong)
        );
    }

    #[test]
    fn a_turn_is_debug_printed_without_its_prompt_or_sender() {
        let Inbound::Turn(turn) = parsed(
            r#"{"type":"turn","turn_id":"t-1","prompt":"secretprompt","sender":"@owner-phone-1a2b3c:hande"}"#,
        ) else {
            panic!("a turn");
        };
        let printed = format!("{turn:?}");
        assert!(!printed.contains("secretprompt") && !printed.contains("owner-phone"));
        assert!(printed.contains("t-1") && printed.contains("prompt_bytes"));
    }
}
