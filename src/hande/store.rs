//! Durable per-conversation state for the Hande adapter (`docs/hande.md`
//! §4, §7): one owner-only JSON file per conversation key under
//! `conversations/`.
//!
//! The record holds what a turn needs to continue a conversation and
//! nothing about where the bot is in the room: the bot owns the relay
//! cursor and the queue, so there is no update id here and no follow-up
//! queue. There is no progress handle either — progress is re-sent for a
//! turn id, not edited into a stored message. Prompts and answers never go
//! in a record; the session pointer is the only link to the journal.

use crate::channel::{
    UsageRecord, conversation::ConversationKey, ensure_private_dir, record_file, turn::TurnRecord,
    validate_usage,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fmt, fs,
    io::Read,
    path::{Path, PathBuf},
};

const CHANNEL_LABEL: &str = "Hande";
const CONVERSATIONS_DIR: &str = "conversations";
const MAX_RECORD_BYTES: u64 = 64 * 1024;
/// How many displaced sessions `/resume` can reach. The same bound as the
/// Telegram adapter's record.
pub(crate) const MAX_PREVIOUS_SESSIONS: usize = 5;

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConversationRecord {
    /// The conversation key; equal to the record's file stem.
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) session_pointer: Option<String>,
    /// Newest-first bounded history of displaced session pointers.
    #[serde(default)]
    pub(crate) previous_sessions: Vec<String>,
    /// Provider the service selected for this conversation's last turn.
    #[serde(default)]
    pub(crate) provider: Option<String>,
    /// Model override. `None` means the service default.
    #[serde(default)]
    pub(crate) model: Option<String>,
    /// Reasoning-effort override. `None` means the service default.
    #[serde(default)]
    pub(crate) effort: Option<String>,
    /// A turn was admitted and has not reached its end. A restart clears
    /// this without replaying the journal.
    #[serde(default)]
    pub(crate) turn_active: bool,
    /// Usage of the most recent completed turn.
    #[serde(default)]
    pub(crate) last_turn_usage: Option<UsageRecord>,
    /// Usage of every completed turn in this conversation.
    #[serde(default)]
    pub(crate) usage: UsageRecord,
}

/// Session pointers lead to journals; keep them out of logs.
impl fmt::Debug for ConversationRecord {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ConversationRecord")
            .field("key", &"[redacted]")
            .field("session_pointer", &self.session_pointer.is_some())
            .field("previous_sessions_len", &self.previous_sessions.len())
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("effort", &self.effort)
            .field("turn_active", &self.turn_active)
            .field("last_turn_usage", &self.last_turn_usage)
            .field("usage", &self.usage)
            .finish()
    }
}

impl ConversationRecord {
    pub(crate) fn new(key: &ConversationKey) -> Self {
        Self {
            key: key.as_str().to_string(),
            session_pointer: None,
            previous_sessions: Vec::new(),
            provider: None,
            model: None,
            effort: None,
            turn_active: false,
            last_turn_usage: None,
            usage: UsageRecord::default(),
        }
    }

    pub(crate) fn effective_model<'a>(&'a self, default: &'a str) -> &'a str {
        self.model.as_deref().unwrap_or(default)
    }

    pub(crate) fn effective_effort<'a>(&'a self, default: Option<&'a str>) -> Option<&'a str> {
        self.effort.as_deref().or(default)
    }

    /// Record a completed turn's counters. Kept apart from the model and
    /// effort so a setting changed while the turn ran is not overwritten.
    pub(crate) fn record_usage(&mut self, usage: UsageRecord) -> Result<()> {
        self.usage.add(&usage)?;
        self.last_turn_usage = Some(usage);
        validate(self)
    }

    pub(crate) fn clear_turn_active(&mut self) {
        self.turn_active = false;
    }

    /// Remember the displaced head before `/new`: newest first, a repeated
    /// pointer moved to the front, bounded.
    pub(crate) fn remember_current_session(&mut self) {
        let Some(current) = self.session_pointer.clone() else {
            return;
        };
        self.previous_sessions.retain(|pointer| pointer != &current);
        self.previous_sessions.insert(0, current);
        self.previous_sessions.truncate(MAX_PREVIOUS_SESSIONS);
    }

    /// Swap the current head with the most recent previous session.
    pub(crate) fn swap_previous_session(&mut self) -> Option<String> {
        let previous = self.previous_sessions.first()?.clone();
        self.previous_sessions.remove(0);
        if let Some(current) = self.session_pointer.replace(previous.clone()) {
            self.previous_sessions.insert(0, current);
            self.previous_sessions.truncate(MAX_PREVIOUS_SESSIONS);
        }
        Some(previous)
    }
}

/// What the shared turn admission (`channel::turn`) reads and writes here.
impl TurnRecord for ConversationRecord {
    fn session_pointer(&self) -> Option<&str> {
        self.session_pointer.as_deref()
    }

    fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }

    fn begin_turn(&mut self, provider: &str, model: &str, session_id: &str) {
        self.provider = Some(provider.to_string());
        self.model = Some(model.to_string());
        self.session_pointer = Some(session_id.to_string());
        self.turn_active = true;
    }

    /// Long tasks are not offered on this channel (`docs/hande.md` §5.2):
    /// a pause cannot arrive while the task runs. Nothing to record.
    fn start_long_task(&mut self, _session_pointer: String, _started_at: String) {}
}

#[derive(Debug, Clone)]
pub(crate) struct ConversationStore {
    records_dir: PathBuf,
}

impl ConversationStore {
    pub(crate) fn new(data_dir: &Path) -> Result<Self> {
        ensure_private_dir(data_dir, CHANNEL_LABEL)?;
        let records_dir = data_dir.join(CONVERSATIONS_DIR);
        ensure_private_dir(&records_dir, CHANNEL_LABEL)?;
        Ok(Self { records_dir })
    }

    fn record_path(&self, key: &ConversationKey) -> PathBuf {
        self.records_dir.join(format!("{}.json", key.as_str()))
    }

    pub(crate) fn load(&self, key: &ConversationKey) -> Result<Option<ConversationRecord>> {
        let path = self.record_path(key);
        let Some(file) = record_file::open(&path, CHANNEL_LABEL)? else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_RECORD_BYTES,
            "Hande conversation record exceeds its size limit"
        );
        let record: ConversationRecord =
            serde_json::from_slice(&bytes).context("decode Hande conversation record")?;
        validate(&record)?;
        ensure!(
            record.key == key.as_str(),
            "Hande conversation record key does not match its path"
        );
        Ok(Some(record))
    }

    /// The stored record, or a fresh one for a conversation seen for the
    /// first time.
    pub(crate) fn load_or_new(&self, key: &ConversationKey) -> Result<ConversationRecord> {
        Ok(self
            .load(key)?
            .unwrap_or_else(|| ConversationRecord::new(key)))
    }

    pub(crate) fn save(&self, record: &ConversationRecord) -> Result<()> {
        validate(record)?;
        let key = ConversationKey::parse(&record.key).context("Hande conversation key")?;
        let payload = serde_json::to_vec(record)?;
        ensure!(
            payload.len() as u64 <= MAX_RECORD_BYTES,
            "Hande conversation record exceeds its size limit"
        );
        record_file::write(&self.record_path(&key), &payload, CHANNEL_LABEL)
    }

    /// Every stored record, for restart recovery. A file whose name is not a
    /// conversation key is not part of this store, and one unreadable record
    /// is skipped rather than taking every conversation with it.
    pub(crate) fn load_all(&self) -> Result<Vec<ConversationRecord>> {
        let mut records = Vec::new();
        for entry in fs::read_dir(&self.records_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let Some(key) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(ConversationKey::parse)
            else {
                continue;
            };
            match self.load(&key) {
                Ok(Some(record)) => records.push(record),
                Ok(None) => {}
                Err(_) => eprintln!("hande conversation record unreadable; skipping"),
            }
        }
        records.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(records)
    }
}

fn validate(record: &ConversationRecord) -> Result<()> {
    ensure!(
        ConversationKey::parse(&record.key).is_some(),
        "Hande conversation key is invalid"
    );
    if let Some(pointer) = &record.session_pointer {
        ensure!(
            !pointer.is_empty() && pointer.len() <= 4096,
            "Hande session pointer must be 1..=4096 bytes"
        );
    }
    ensure!(
        record.previous_sessions.len() <= MAX_PREVIOUS_SESSIONS,
        "Hande session history exceeds its bound"
    );
    for pointer in &record.previous_sessions {
        ensure!(
            !pointer.is_empty() && pointer.len() <= 4096,
            "Hande previous session pointer must be 1..=4096 bytes"
        );
    }
    ensure!(
        record
            .previous_sessions
            .windows(2)
            .all(|window| window[0] != window[1]),
        "Hande session history contains duplicate adjacent pointers"
    );
    for (name, value) in [
        ("provider", record.provider.as_deref()),
        ("model", record.model.as_deref()),
        ("effort", record.effort.as_deref()),
    ] {
        if let Some(value) = value {
            ensure!(!value.trim().is_empty(), "Hande {name} must not be empty");
            ensure!(value.len() <= 4096, "Hande {name} is too long");
            ensure!(
                value.chars().all(|character| !character.is_control()),
                "Hande {name} contains a control character"
            );
        }
    }
    if let Some(effort) = &record.effort {
        ensure!(
            ["none", "minimal", "low", "medium", "high", "xhigh", "max"].contains(&effort.as_str()),
            "Hande effort is invalid"
        );
    }
    if let Some(usage) = &record.last_turn_usage {
        validate_usage(usage)?;
    }
    validate_usage(&record.usage)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(actor: &str, room: &str) -> ConversationKey {
        ConversationKey::for_actor_room(actor, room).expect("key")
    }

    /// An owner-only data directory whatever the umask.
    fn data_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("data dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        }
        dir
    }

    /// A usage record whose total matches its counters, as the store requires.
    fn usage(requests: u64, input_tokens: u64) -> UsageRecord {
        UsageRecord {
            requests,
            input_tokens,
            total_tokens: input_tokens,
            ..UsageRecord::default()
        }
    }

    #[test]
    fn a_record_round_trips_through_an_owner_only_file() {
        let dir = data_dir();
        let store = ConversationStore::new(dir.path()).expect("store");
        let key = key("owner", "owner-room");
        assert_eq!(store.load(&key).expect("load"), None);
        assert_eq!(
            store.load_or_new(&key).expect("fresh"),
            ConversationRecord::new(&key)
        );

        let mut record = ConversationRecord::new(&key);
        record.begin_turn("anthropic", "fixture-model", "session-a");
        record.effort = Some("high".to_string());
        record.record_usage(usage(1, 15)).expect("usage");
        store.save(&record).expect("save");
        assert_eq!(store.load(&key).expect("load"), Some(record.clone()));

        let path = dir.path().join("conversations/owner-owner-room.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path)
                .expect("record file")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Saving again replaces the file and leaves no temporary behind.
        record.clear_turn_active();
        store.save(&record).expect("save again");
        assert!(!store.load(&key).expect("load").expect("record").turn_active);
        let names: Vec<_> = fs::read_dir(dir.path().join("conversations"))
            .expect("list")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["owner-owner-room.json"]);
    }

    #[test]
    fn the_record_holds_no_cursor_queue_or_progress_handle() {
        let key = key("owner", "owner-room");
        let mut record = ConversationRecord::new(&key);
        record.begin_turn("anthropic", "fixture-model", "session-a");
        let stored: serde_json::Value =
            serde_json::from_slice(&serde_json::to_vec(&record).expect("encode")).expect("json");
        let mut fields: Vec<_> = stored
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "effort",
                "key",
                "last_turn_usage",
                "model",
                "previous_sessions",
                "provider",
                "session_pointer",
                "turn_active",
                "usage"
            ]
        );
        // A field this adapter does not know is refused, not carried along.
        let foreign = r#"{"key":"owner-owner-room","last_update_id":7}"#;
        assert!(serde_json::from_str::<ConversationRecord>(foreign).is_err());
    }

    #[test]
    fn admission_writes_the_turn_through_the_shared_trait() {
        let mut record = ConversationRecord::new(&key("owner", "owner-room"));
        assert_eq!(TurnRecord::session_pointer(&record), None);
        record.begin_turn("anthropic", "fixture-model", "session-a");
        assert_eq!(TurnRecord::session_pointer(&record), Some("session-a"));
        assert_eq!(TurnRecord::model(&record), Some("fixture-model"));
        assert_eq!(TurnRecord::effort(&record), None);
        assert_eq!(record.provider.as_deref(), Some("anthropic"));
        assert!(record.turn_active);
        assert_eq!(record.effective_model("default-model"), "fixture-model");
        assert_eq!(record.effective_effort(Some("low")), Some("low"));
        // Long tasks are not offered here; asking leaves the record as it was.
        let before = record.clone();
        record.start_long_task("session-a".to_string(), "2026-12-10T00:00:00Z".to_string());
        assert_eq!(record, before);
    }

    #[test]
    fn usage_accumulates_and_session_history_is_bounded() {
        let mut record = ConversationRecord::new(&key("owner", "owner-room"));
        record.record_usage(usage(1, 10)).expect("first");
        record.record_usage(usage(2, 5)).expect("second");
        assert_eq!(record.last_turn_usage, Some(usage(2, 5)));
        assert_eq!(record.usage, usage(3, 15));

        // `/new` six times: the oldest displaced session falls off.
        for index in 0..=MAX_PREVIOUS_SESSIONS + 1 {
            record.remember_current_session();
            record.session_pointer = Some(format!("session-{index}"));
        }
        assert_eq!(record.previous_sessions.len(), MAX_PREVIOUS_SESSIONS);
        assert_eq!(record.previous_sessions[0], "session-5");
        // `/resume` toggles between the head and the most recent previous one.
        assert_eq!(record.swap_previous_session().as_deref(), Some("session-5"));
        assert_eq!(record.session_pointer.as_deref(), Some("session-5"));
        assert_eq!(record.previous_sessions[0], "session-6");
        assert_eq!(record.swap_previous_session().as_deref(), Some("session-6"));
        assert_eq!(
            ConversationRecord::new(&key("a", "b")).swap_previous_session(),
            None
        );
    }

    #[test]
    fn unsafe_or_foreign_files_are_refused_and_one_bad_record_does_not_hide_the_rest() {
        let dir = data_dir();
        let store = ConversationStore::new(dir.path()).expect("store");
        let good = key("owner", "owner-room");
        let mut record = ConversationRecord::new(&good);
        record.begin_turn("anthropic", "fixture-model", "session-a");
        store.save(&record).expect("save");
        let records_dir = dir.path().join("conversations");

        // A record that claims another conversation's key.
        let other = key("mom", "family");
        let write_private = |name: &str, body: &str| {
            let path = records_dir.join(name);
            fs::write(&path, body).expect("write");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");
            }
            path
        };
        write_private("mom-family.json", r#"{"key":"owner-owner-room"}"#);
        assert!(store.load(&other).is_err());
        // Not JSON, and a name that is not a conversation key.
        write_private("guest-room.json", "not json");
        write_private("not a key.json", r#"{"key":"x"}"#);
        write_private("notes.txt", "ignored");

        let loaded = store.load_all().expect("load all");
        assert_eq!(loaded, [record.clone()], "only the readable record");

        // A record readable by others is refused rather than trusted.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = records_dir.join("owner-owner-room.json");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod");
            assert!(store.load(&good).is_err());
            assert!(store.save(&record).is_err());
        }
    }

    #[test]
    fn ill_formed_records_are_not_saved() {
        let dir = data_dir();
        let store = ConversationStore::new(dir.path()).expect("store");
        let base = ConversationRecord::new(&key("owner", "owner-room"));
        let broken = |change: fn(&mut ConversationRecord)| {
            let mut record = base.clone();
            change(&mut record);
            store.save(&record).is_err()
        };
        assert!(broken(|record| record.key = "../escape".to_string()));
        assert!(broken(|record| record.session_pointer = Some(String::new())));
        assert!(broken(|record| record.effort = Some("turbo".to_string())));
        assert!(broken(
            |record| record.model = Some("line\nbreak".to_string())
        ));
        assert!(broken(|record| {
            record.previous_sessions = vec!["same".to_string(), "same".to_string()];
        }));
        assert!(broken(|record| {
            record.previous_sessions = (0..=MAX_PREVIOUS_SESSIONS)
                .map(|index| format!("session-{index}"))
                .collect();
        }));
        assert!(
            !dir.path()
                .join("conversations/owner-owner-room.json")
                .exists()
        );
    }

    #[test]
    fn debug_output_names_no_conversation_or_session() {
        let mut record = ConversationRecord::new(&key("owner", "owner-room"));
        record.begin_turn("anthropic", "fixture-model", "session-secret");
        let printed = format!("{record:?}");
        assert!(!printed.contains("owner-room") && !printed.contains("session-secret"));
    }
}
