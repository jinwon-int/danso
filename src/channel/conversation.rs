//! Per-conversation state every chat channel shares (#213 ① second slice,
//! part b): the opaque conversation key, the slot that holds a
//! conversation's turn in flight, the process-wide map of those slots, and
//! what is derived from them — the shutdown drain, the workload a health
//! document reports, and follow-up queue admission.
//!
//! The key is a string because the second adapter names a conversation by a
//! room name and an actor (#213, Hande contract); Telegram's `chat_id` in
//! decimal is one such string, so its record file names and health keys are
//! unchanged. Durable records stay with the adapter — this module is given
//! the few values it needs from them. Moved out of `telegram/service.rs`
//! without changing what the Telegram service does.

use super::turn::ActiveTurn;
use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

/// Names one conversation of a channel: a string that is safe as a file
/// stem and as a map key in a health document — at most 128 bytes of
/// `[A-Za-z0-9_-]`. Telegram keys a conversation by its chat id; Hande by
/// the actor and the room.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct ConversationKey(String);

impl ConversationKey {
    /// The conversation one actor has in one room: `<actor>-<room>`.
    ///
    /// `actor` is 1..=32 bytes of `[A-Za-z0-9_]` and `room` 1..=64 bytes of
    /// `[A-Za-z0-9_-]`. An actor cannot contain `-`, so the first `-` is the
    /// boundary and two different (actor, room) pairs never share a key.
    pub(crate) fn for_actor_room(actor: &str, room: &str) -> Result<Self> {
        ensure!(
            !actor.is_empty()
                && actor.len() <= 32
                && actor
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "conversation actor must be 1..=32 bytes of [A-Za-z0-9_]"
        );
        ensure!(
            !room.is_empty()
                && room.len() <= 64
                && room
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'),
            "conversation room must be 1..=64 bytes of [A-Za-z0-9_-]"
        );
        Ok(Self(format!("{actor}-{room}")))
    }

    /// A key read back from where one was stored — a record's file stem, a
    /// field of the record itself. `None` unless it is 1..=128 bytes of
    /// `[A-Za-z0-9_-]`.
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

/// An integer id in decimal: digits and, for a negative id, a leading `-`.
impl From<i64> for ConversationKey {
    fn from(id: i64) -> Self {
        Self(id.to_string())
    }
}

/// One conversation's process-local state: a lock serialising reads and
/// writes of its durable record, and the turn in flight, if any. `P` is the
/// adapter's progress handle (see [`ActiveTurn`]).
pub(crate) struct ConversationState<P> {
    pub(crate) record: Mutex<()>,
    pub(crate) active: Mutex<Option<Arc<ActiveTurn<P>>>>,
}

impl<P> ConversationState<P> {
    fn new() -> Self {
        Self {
            record: Mutex::new(()),
            active: Mutex::new(None),
        }
    }

    /// Release the active-turn slot if it still holds `turn`. Every path
    /// that ends or abandons a turn must reach this regardless of whether
    /// the conversation's record could be read or written: a slot that
    /// outlives its turn queues every later prompt forever and refuses
    /// `/new` (#151).
    pub(crate) fn release_if_current(&self, turn: &Arc<ActiveTurn<P>>) {
        let mut active = self.active.lock().expect("active-turn lock");
        if active
            .as_ref()
            .is_some_and(|candidate| Arc::ptr_eq(candidate, turn))
        {
            *active = None;
        }
    }
}

/// What a drain observed: how many turns were running when it began and how
/// many still were when its budget ran out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DrainOutcome {
    pub(crate) started_with: usize,
    pub(crate) still_running: usize,
}

/// The part of a durable conversation record the workload count reads.
pub(crate) struct RecordLoad {
    pub(crate) key: ConversationKey,
    /// The record's durable "a turn was admitted" marker.
    pub(crate) turn_active: bool,
    /// Follow-up prompts waiting behind the turn.
    pub(crate) queued: usize,
}

/// Turn occupancy across a channel's conversations, as a health document
/// reports it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Workload {
    pub(crate) active_turn_count: u64,
    pub(crate) waiting_for_turn: u64,
    pub(crate) oldest_active: Option<Duration>,
    pub(crate) queued_counts: BTreeMap<String, usize>,
}

/// Every conversation this process has touched, by key.
pub(crate) struct Conversations<P> {
    states: Mutex<HashMap<ConversationKey, Arc<ConversationState<P>>>>,
}

impl<P> Conversations<P> {
    pub(crate) fn new() -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
        }
    }

    /// The state for `key`, created on first use.
    pub(crate) fn state(&self, key: ConversationKey) -> Arc<ConversationState<P>> {
        let mut states = self.states.lock().expect("conversation map lock");
        states
            .entry(key)
            .or_insert_with(|| Arc::new(ConversationState::new()))
            .clone()
    }

    /// Interrupt every running turn and wait for them, bounded by `budget`.
    ///
    /// Turns run on their own threads and publish completion through
    /// `ActiveTurn::completed`, so this polls that flag rather than joining:
    /// a turn wedged in a tool call must not make the drain itself unbounded.
    pub(crate) async fn drain(&self, budget: Duration) -> DrainOutcome {
        let active: Vec<Arc<ActiveTurn<P>>> = {
            let states = self.states.lock().expect("conversation map lock");
            states
                .values()
                .filter_map(|state| state.active.lock().ok()?.as_ref().cloned())
                .filter(|turn| turn.is_running())
                .collect()
        };
        let started_with = active.len();
        for turn in &active {
            // One interrupt per turn. `interrupt` records the cancellation
            // reason and notifies; repeating it would not make a wedged tool
            // return any sooner.
            turn.interrupt();
        }
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if active.iter().all(|turn| !turn.is_running()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let still_running = active.iter().filter(|turn| turn.is_running()).count();
        DrainOutcome {
            started_with,
            still_running,
        }
    }

    /// Count turn occupancy over the given durable records. A conversation
    /// counts as active when a turn is running in this process or its record
    /// still carries the admitted-turn marker.
    pub(crate) fn workload(&self, records: impl IntoIterator<Item = RecordLoad>) -> Workload {
        let states = self.states.lock().expect("conversation map lock");
        let mut workload = Workload::default();
        for record in records {
            let active = states
                .get(&record.key)
                .and_then(|state| state.active.lock().ok())
                .and_then(|active| active.as_ref().cloned())
                .filter(|active| !active.completed.load(Ordering::Acquire));
            if let Some(active) = &active {
                let age = active.started_at.elapsed();
                workload.oldest_active = Some(
                    workload
                        .oldest_active
                        .map_or(age, |oldest: Duration| oldest.max(age)),
                );
            }
            if active.is_some() || record.turn_active {
                workload.active_turn_count = workload.active_turn_count.saturating_add(1);
            }
            workload.waiting_for_turn = workload
                .waiting_for_turn
                .saturating_add(record.queued as u64);
            workload.queued_counts.insert(record.key.0, record.queued);
        }
        workload
    }
}

/// Admit `prompt` to a conversation's follow-up queue, bounded by `cap`, and
/// say what happened.
pub(crate) fn queue_follow_up(queue: &mut Vec<String>, prompt: String, cap: usize) -> String {
    if queue.len() >= cap {
        format!("Follow-up queue is full (maximum {cap}).")
    } else {
        queue.push(prompt);
        format!("Follow-up queued ({}/{cap}).", queue.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_ids_key_conversations_by_their_decimal_form() {
        assert_eq!(ConversationKey::from(-1001234_i64).0, "-1001234");
        assert_eq!(ConversationKey::from(42_i64), ConversationKey::from(42_i64));
        assert_ne!(
            ConversationKey::from(42_i64),
            ConversationKey::from(-42_i64)
        );
    }

    #[test]
    fn actor_and_room_key_conversations_without_collisions() {
        fn key(actor: &str, room: &str) -> ConversationKey {
            ConversationKey::for_actor_room(actor, room).expect("valid")
        }
        assert_eq!(key("owner", "family").0, "owner-family");
        // The first dash is the boundary: a dash can only come from the room.
        assert_ne!(key("owner", "a-b"), key("owner_a", "b"));
        assert_ne!(key("a", "b-c"), key("a_b", "c"));
        assert_eq!(key(&"a".repeat(32), &"r".repeat(64)).0.len(), 97);
        for (actor, room) in [
            ("", "room"),
            ("owner-pc", "room"),
            ("o wner", "room"),
            ("owner", ""),
            ("owner", "a/b"),
            ("owner", ".."),
            ("owner", "방"),
        ] {
            assert!(
                ConversationKey::for_actor_room(actor, room).is_err(),
                "{actor:?} {room:?}"
            );
        }
        // What was stored is read back as the same key; anything else is not a key.
        assert_eq!(
            ConversationKey::parse("owner-family"),
            Some(key("owner", "family"))
        );
        assert_eq!(key("owner", "family").as_str(), "owner-family");
        for bad in ["", "a/b", "..", "owner room", "방"] {
            assert_eq!(ConversationKey::parse(bad), None, "{bad:?}");
        }
        assert_eq!(ConversationKey::parse(&"k".repeat(129)), None);
        let long_actor = "a".repeat(33);
        let long_room = "r".repeat(65);
        assert!(ConversationKey::for_actor_room(&long_actor, "room").is_err());
        assert!(ConversationKey::for_actor_room("owner", &long_room).is_err());
    }

    #[test]
    fn state_is_created_once_per_key_and_the_slot_is_released_only_by_its_turn() {
        let conversations = Conversations::<()>::new();
        let first = conversations.state(ConversationKey::from(7_i64));
        let again = conversations.state(ConversationKey::from(7_i64));
        assert!(Arc::ptr_eq(&first, &again));
        assert!(!Arc::ptr_eq(
            &first,
            &conversations.state(ConversationKey::from(8_i64))
        ));

        let turn = ActiveTurn::new("session-a".to_string(), false, ());
        let other = ActiveTurn::new("session-b".to_string(), false, ());
        *first.active.lock().unwrap() = Some(Arc::clone(&turn));
        first.release_if_current(&other);
        assert!(first.active.lock().unwrap().is_some(), "not its turn");
        first.release_if_current(&turn);
        assert!(first.active.lock().unwrap().is_none());
    }

    #[test]
    fn workload_counts_running_turns_durable_markers_and_queues() {
        let conversations = Conversations::<()>::new();
        let running = ActiveTurn::new("session-a".to_string(), false, ());
        *conversations
            .state(ConversationKey::from(1_i64))
            .active
            .lock()
            .unwrap() = Some(Arc::clone(&running));
        let finished = ActiveTurn::new("session-b".to_string(), false, ());
        finished.completed.store(true, Ordering::Release);
        *conversations
            .state(ConversationKey::from(2_i64))
            .active
            .lock()
            .unwrap() = Some(finished);
        let load = |id: i64, turn_active, queued| RecordLoad {
            key: ConversationKey::from(id),
            turn_active,
            queued,
        };
        let workload = conversations.workload([
            load(1, false, 2), // running here, marker not yet written
            load(2, false, 0), // finished turn still in the slot: idle
            load(3, true, 1),  // marker only (another process, or before recovery)
            load(4, false, 0), // idle
        ]);
        assert_eq!(workload.active_turn_count, 2);
        assert_eq!(workload.waiting_for_turn, 3);
        assert!(workload.oldest_active.is_some());
        assert_eq!(
            workload.queued_counts,
            BTreeMap::from([
                ("1".to_string(), 2),
                ("2".to_string(), 0),
                ("3".to_string(), 1),
                ("4".to_string(), 0),
            ])
        );
        assert_eq!(conversations.workload([]), Workload::default());
    }

    #[tokio::test]
    async fn drain_interrupts_running_turns_and_reports_what_is_left() {
        let conversations = Conversations::<()>::new();
        let wedged = ActiveTurn::new("session-a".to_string(), false, ());
        let settles = ActiveTurn::new("session-b".to_string(), false, ());
        *conversations
            .state(ConversationKey::from(1_i64))
            .active
            .lock()
            .unwrap() = Some(Arc::clone(&wedged));
        *conversations
            .state(ConversationKey::from(2_i64))
            .active
            .lock()
            .unwrap() = Some(Arc::clone(&settles));
        settles.completed.store(true, Ordering::Release);

        let outcome = conversations.drain(Duration::from_millis(120)).await;
        assert_eq!(
            outcome,
            DrainOutcome {
                started_with: 1,
                still_running: 1
            }
        );
        assert!(wedged.cancelled.load(Ordering::Acquire), "interrupted once");

        wedged.completed.store(true, Ordering::Release);
        let outcome = conversations.drain(Duration::from_millis(120)).await;
        assert_eq!(
            outcome,
            DrainOutcome {
                started_with: 0,
                still_running: 0
            }
        );
    }

    #[test]
    fn follow_up_admission_is_bounded_and_says_the_position() {
        let mut queue = Vec::new();
        assert_eq!(
            queue_follow_up(&mut queue, "a".to_string(), 2),
            "Follow-up queued (1/2)."
        );
        assert_eq!(
            queue_follow_up(&mut queue, "b".to_string(), 2),
            "Follow-up queued (2/2)."
        );
        assert_eq!(
            queue_follow_up(&mut queue, "c".to_string(), 2),
            "Follow-up queue is full (maximum 2)."
        );
        assert_eq!(queue, ["a", "b"]);
    }
}
