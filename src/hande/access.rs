//! Who may start a turn, and in which room (`docs/hande.md` §3 and §6).
//!
//! The port is not an authentication boundary: the bot has already filtered
//! senders and rooms, and this is the responder's own, second check. Both
//! lists fail closed — an empty list allows nothing.

use super::port::{Rejection, Turn};
use crate::channel::conversation::ConversationKey;
use anyhow::{Result, ensure};
use std::collections::BTreeSet;

/// The actors and rooms this responder serves.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Access {
    actors: BTreeSet<String>,
    /// In configuration order: the first room is the one a turn without a
    /// `room` belongs to.
    rooms: Vec<String>,
}

/// The lists name people and rooms; say only whether they are set.
impl std::fmt::Debug for Access {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Access")
            .field("actors", &self.actors.len())
            .field("rooms", &self.rooms.len())
            .finish()
    }
}

/// A turn that may run, and the conversation it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Admitted {
    pub(crate) key: ConversationKey,
    pub(crate) actor: String,
    pub(crate) room: String,
}

impl Access {
    /// Both lists are checked when the configuration is read, so a typo
    /// stops the service from starting instead of silently denying a room.
    pub(crate) fn new<A, R>(actors: A, rooms: R) -> Result<Self>
    where
        A: IntoIterator<Item = String>,
        R: IntoIterator<Item = String>,
    {
        let actors: BTreeSet<String> = actors.into_iter().collect();
        for actor in &actors {
            ensure!(
                valid_actor(actor),
                "Hande allowed actors must be 1..=32 bytes of [A-Za-z0-9_]"
            );
        }
        let mut seen = BTreeSet::new();
        let mut ordered = Vec::new();
        for room in rooms {
            ensure!(
                valid_room(&room),
                "Hande allowed rooms must be 1..=64 bytes of [A-Za-z0-9_-]"
            );
            if seen.insert(room.clone()) {
                ordered.push(room);
            }
        }
        Ok(Self {
            actors,
            rooms: ordered,
        })
    }

    /// How many actors may start a turn.
    pub(crate) fn actor_count(&self) -> usize {
        self.actors.len()
    }

    /// Decide one turn. The order follows the reference responder: a
    /// moderated turn first, then the sender, then the room.
    pub(crate) fn admit(&self, turn: &Turn) -> Result<Admitted, Rejection> {
        // No room is configured as moderated in the first cut, and a
        // moderated turn exists only in such a room.
        if turn.moderated {
            return Err(Rejection::RoomNotAllowed);
        }
        let actor = actor_of_device(&turn.sender_device);
        // A device id whose prefix is not an actor name is a malformed
        // sender, not a disallowed one.
        if !valid_actor(actor) {
            return Err(Rejection::InvalidTurn);
        }
        if !self.actors.contains(actor) {
            return Err(Rejection::SenderNotAllowed);
        }
        let room = match &turn.room {
            Some(room) => room.as_str(),
            None => self.rooms.first().ok_or(Rejection::RoomNotAllowed)?,
        };
        if !self.rooms.iter().any(|allowed| allowed == room) {
            return Err(Rejection::RoomNotAllowed);
        }
        // A peer bot's alert is context, not a request from a person; its
        // answer would not be posted. Not run in the first cut.
        if turn.peer {
            return Err(Rejection::PeerNotSupported);
        }
        let key =
            ConversationKey::for_actor_room(actor, room).map_err(|_| Rejection::RoomNotAllowed)?;
        Ok(Admitted {
            key,
            actor: actor.to_string(),
            room: room.to_string(),
        })
    }
}

/// `owner-phone-1a2b3c` → `owner`: the part of a device id before its first
/// `-` (the whole id when it has none).
pub(crate) fn actor_of_device(device: &str) -> &str {
    device.split_once('-').map_or(device, |(actor, _)| actor)
}

fn valid_actor(actor: &str) -> bool {
    !actor.is_empty()
        && actor.len() <= 32
        && actor
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn valid_room(room: &str) -> bool {
    !room.is_empty()
        && room.len() <= 64
        && room
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hande::port::{Inbound, parse_line};

    fn access(actors: &[&str], rooms: &[&str]) -> Access {
        Access::new(
            actors.iter().map(|actor| actor.to_string()),
            rooms.iter().map(|room| room.to_string()),
        )
        .expect("valid lists")
    }

    fn turn(sender: &str, extra: &str) -> Turn {
        let line =
            format!(r#"{{"type":"turn","turn_id":"t-1","prompt":"x","sender":"{sender}"{extra}}}"#);
        match parse_line(line.as_bytes()).expect("readable line") {
            Inbound::Turn(turn) => turn,
            other => panic!("expected a turn, got {other:?}"),
        }
    }

    #[test]
    fn the_actor_is_the_device_id_up_to_its_first_dash() {
        assert_eq!(actor_of_device("owner-phone-1a2b3c"), "owner");
        assert_eq!(actor_of_device("owner"), "owner");
        assert_eq!(actor_of_device("mom_2-tablet"), "mom_2");
        assert_eq!(actor_of_device("-phone"), "");
    }

    #[test]
    fn an_allowed_actor_in_an_allowed_room_gets_its_own_conversation() {
        let access = access(&["owner", "mom"], &["owner-room", "family"]);
        let admitted = access
            .admit(&turn("@owner-phone-1a2b3c:hande", r#","room":"family""#))
            .expect("admitted");
        assert_eq!(admitted.actor, "owner");
        assert_eq!(admitted.room, "family");
        // Another device of the same actor is the same conversation; another
        // actor or another room is not.
        let same = access
            .admit(&turn("@owner-pc:hande", r#","room":"family""#))
            .expect("admitted");
        assert_eq!(same.key, admitted.key);
        let other_actor = access
            .admit(&turn("@mom-phone:hande", r#","room":"family""#))
            .expect("admitted");
        let other_room = access
            .admit(&turn("@owner-pc:hande", r#","room":"owner-room""#))
            .expect("admitted");
        assert_ne!(other_actor.key, admitted.key);
        assert_ne!(other_room.key, admitted.key);
    }

    #[test]
    fn a_turn_without_a_room_belongs_to_the_first_configured_room() {
        let access = access(&["owner"], &["owner-room", "family"]);
        let admitted = access
            .admit(&turn("@owner-pc:hande", ""))
            .expect("admitted");
        assert_eq!(admitted.room, "owner-room");
    }

    #[test]
    fn everything_else_is_rejected_with_the_contract_reason() {
        let access = access(&["owner"], &["owner-room"]);
        let reason = |sender: &str, extra: &str| {
            access
                .admit(&turn(sender, extra))
                .expect_err("rejected")
                .reason()
        };
        assert_eq!(reason("@guest-phone:hande", ""), "sender-not-allowed");
        assert_eq!(
            reason("@owner-pc:hande", r#","room":"family""#),
            "room-not-allowed"
        );
        assert_eq!(
            reason("@owner-pc:hande", r#","room":"bad room""#),
            "room-not-allowed"
        );
        // A device id with no actor before its first dash.
        assert_eq!(reason("@-phone:hande", ""), "invalid-turn");
        // Moderated turns and peer alerts are not run in the first cut.
        assert_eq!(
            reason("@owner-pc:hande", r#","via":"moderator""#),
            "room-not-allowed"
        );
        assert_eq!(
            reason("@owner-pc:hande", r#","peer":true"#),
            "peer-not-supported"
        );
        // A sender that is not allowed is told so before the room is looked at.
        assert_eq!(
            reason("@guest-phone:hande", r#","room":"family""#),
            "sender-not-allowed"
        );
    }

    #[test]
    fn empty_lists_allow_nothing() {
        let no_actors = access(&[], &["owner-room"]);
        assert_eq!(
            no_actors.admit(&turn("@owner-pc:hande", "")),
            Err(Rejection::SenderNotAllowed)
        );
        let no_rooms = access(&["owner"], &[]);
        assert_eq!(
            no_rooms.admit(&turn("@owner-pc:hande", "")),
            Err(Rejection::RoomNotAllowed)
        );
        assert_eq!(
            no_rooms.admit(&turn("@owner-pc:hande", r#","room":"family""#)),
            Err(Rejection::RoomNotAllowed)
        );
    }

    #[test]
    fn ill_formed_lists_stop_at_configuration() {
        let actors = |actor: &str| Access::new([actor.to_string()], ["room".to_string()]);
        let rooms = |room: &str| Access::new(["owner".to_string()], [room.to_string()]);
        for bad in ["", "owner-phone", "o wner", &"a".repeat(33)] {
            assert!(actors(bad).is_err(), "{bad:?}");
        }
        for bad in ["", "bad room", "a/b", &"r".repeat(65)] {
            assert!(rooms(bad).is_err(), "{bad:?}");
        }
        // A repeated room keeps its first position.
        let access = access(&["owner"], &["b", "a", "b"]);
        assert_eq!(
            access
                .admit(&turn("@owner-pc:hande", ""))
                .expect("admitted")
                .room,
            "b"
        );
    }

    #[test]
    fn debug_output_names_no_actor_or_room() {
        let printed = format!("{:?}", access(&["owner"], &["owner-room"]));
        assert!(!printed.contains("owner"));
    }
}
