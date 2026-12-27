//! Pi JSONL is interchange; custom operation records gate execution on recovery.
use crate::{
    capacity::JOURNAL_LIMIT,
    contracts::{JournalSize, SessionStore},
    failure::{SessionStage, session_capacity, session_in_use},
};
use anyhow::{Context, Result, bail, ensure};
use danso_ops::clock::Rfc3339;
use fs2::FileExt;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::Path,
};

/// #254: a turn that ended without an answer (cancelled, failed or timed
/// out). Its request and the turn's partial records stay in the journal but
/// leave later context, so the next turn does not pick the stopped request
/// up again. Written only between fully settled tool operations.
pub const TURN_ABANDONED: &str = "danso.turn.abandoned.v1";
pub const ABANDONED_OUTCOMES: [&str; 3] = ["cancelled", "failed", "timed_out"];

pub fn now() -> String {
    danso_ops::clock::now().to_rfc3339_opts(danso_ops::clock::SecondsFormat::Millis, true)
}
pub fn millis() -> i64 {
    danso_ops::clock::now().as_millisecond()
}

pub struct Session {
    file: File,
    pub entries: Vec<Value>,
}

impl crate::contracts::SessionStore for Session {
    fn header(&self) -> &Value {
        &self.entries[0]
    }
    fn messages(&self) -> Result<Vec<Value>> {
        Session::messages(self)
    }
    fn check_recovery(&self) -> Result<()> {
        Session::check_recovery(self)
    }
    fn tool_call_ids(&self) -> Result<HashSet<String>> {
        Ok(self.scan()?.1.calls.keys().cloned().collect())
    }
    fn supports_compaction(&self) -> bool {
        true
    }
    fn record_compaction(&mut self, summary: Value) -> Result<Value> {
        self.check_recovery()?;
        self.messages()?;
        crate::compaction::validate_summary(&summary, crate::compaction::MAX_SUMMARY_BYTES)?;
        let user_id = self
            .entries
            .iter()
            .rev()
            .find(|e| e["type"] == "message" && e["message"]["role"] == "user")
            .context("compaction requires a user request")?["id"]
            .clone();
        let through = self.entries.last().context("missing journal head")?["id"].clone();
        self.append(
            json!({"type":"custom","customType":"danso.compaction.v1","data":{
            "version":1,"throughId":through,"userEntryId":user_id,"summary":summary}}),
        )
    }
    fn append_message(&mut self, message: Value) -> Result<Value> {
        self.message(message)
    }
    fn record_operation(
        &mut self,
        id: &str,
        state: crate::contracts::OperationState,
    ) -> Result<()> {
        self.operation(id, state.as_str())
    }
    fn journal_size(&self) -> Result<Option<JournalSize>> {
        Ok(Some(size_of(&self.file)?))
    }
    fn long_task_records(&self) -> Result<Vec<Value>> {
        Ok(self
            .entries
            .iter()
            .filter(|entry| {
                entry["type"] == "custom" && entry["customType"] == crate::long_task::CUSTOM_TYPE
            })
            .map(|entry| entry["data"].clone())
            .collect())
    }
    fn record_long_task(&mut self, data: Value) -> Result<Value> {
        self.append(json!({
            "type":"custom",
            "customType":crate::long_task::CUSTOM_TYPE,
            "data":data
        }))
    }
}

fn size_of(file: &File) -> Result<JournalSize> {
    Ok(JournalSize {
        bytes: file.metadata()?.len(),
        limit: JOURNAL_LIMIT,
    })
}

fn ensure_importable(bytes: u64) -> Result<()> {
    if bytes > JOURNAL_LIMIT {
        return Err(session_capacity(
            SessionStage::Open,
            JournalSize {
                bytes,
                limit: JOURNAL_LIMIT,
            },
        ));
    }
    Ok(())
}

impl Session {
    /// Read-only status inspection. This path never creates/chmods a journal
    /// and uses a shared lock so an active writer is reported as unavailable.
    pub fn read_status(path: &Path) -> Result<Value> {
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(path).context("open session for status")?;
        file.try_lock_shared()
            .context("session is active; status is unavailable")?;
        let metadata = file.metadata()?;
        ensure!(metadata.is_file(), "session must be a regular file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(metadata.uid() == unsafe { libc::geteuid() });
            ensure!(
                metadata.mode() & 0o077 == 0,
                "session permissions are too broad"
            );
        }
        ensure_importable(metadata.len())?;
        let mut data = Vec::new();
        file.take(JOURNAL_LIMIT + 1).read_to_end(&mut data)?;
        ensure_importable(data.len() as u64)?;
        let data = String::from_utf8(data).context("session is not UTF-8")?;
        ensure!(
            data.ends_with('\n'),
            "incomplete session record; manual recovery required"
        );
        let entries = data
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<Vec<Value>, _>>()?;
        crate::long_task::inspect_entries(&entries)
    }

    pub fn open(path: &Path, cwd: &Path) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.read(true).append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = options.open(path).context("open session")?;
        file.try_lock_exclusive().map_err(|error| {
            if error.kind() == fs2::lock_contended_error().kind() {
                session_in_use()
            } else {
                anyhow::Error::new(error).context("lock session")
            }
        })?;
        ensure!(file.metadata()?.is_file(), "session must be a regular file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        ensure_importable(file.metadata()?.len())?;
        let mut data = String::new();
        file.read_to_string(&mut data)?;
        // Never guess whether a torn record described an executed side effect.
        ensure!(
            data.is_empty() || data.ends_with('\n'),
            "incomplete session record; manual recovery required"
        );
        let entries = data
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<Vec<Value>, _>>()?;
        let mut s = Self { file, entries };
        if s.entries.is_empty() {
            s.persist(json!({"type":"session", "version":3, "id":uuid::Uuid::new_v4().to_string(), "timestamp":now(), "cwd":cwd}))?;
            // Persist the new directory entry before any tool can run.
            File::open(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?
            .sync_all()?;
        }
        s.validate()?;
        ensure!(
            s.entries[0]["cwd"].as_str() == cwd.to_str(),
            "session cwd mismatch"
        );
        Ok(s)
    }

    fn validate(&self) -> Result<()> {
        let h = &self.entries[0];
        ensure!(
            h["type"] == "session" && h["version"] == 3,
            "expected Pi session v3"
        );
        ensure!(
            h["id"].is_string() && h["timestamp"].is_string(),
            "invalid session header"
        );
        let mut ids = HashSet::new();
        for e in &self.entries[1..] {
            ensure!(e["type"] != "session", "duplicate session header");
            let id = e["id"].as_str().context("missing entry id")?;
            ensure!(!ids.contains(id), "duplicate entry id");
            ensure!(e.get("parentId").is_some(), "missing parentId");
            if let Some(parent) = e["parentId"].as_str() {
                ensure!(ids.contains(parent), "missing parent entry");
            } else {
                ensure!(e["parentId"].is_null(), "invalid parentId");
            }
            ids.insert(id);
        }
        Ok(())
    }

    fn persist(&mut self, entry: Value) -> Result<Value> {
        let mut bytes = serde_json::to_vec(&entry)?;
        bytes.push(b'\n');
        let size = size_of(&self.file)?;
        if size.room() < bytes.len() as u64 {
            return Err(session_capacity(SessionStage::Append, size));
        }
        self.file.write_all(&bytes)?;
        self.file.sync_all()?;
        self.entries.push(entry.clone());
        Ok(entry)
    }

    pub fn append(&mut self, mut entry: Value) -> Result<Value> {
        let id = loop {
            let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
            if !self.entries.iter().any(|e| e["id"] == id) {
                break id;
            }
        };
        entry["id"] = json!(id);
        entry["parentId"] = if self.entries.len() > 1 {
            self.entries.last().unwrap()["id"].clone()
        } else {
            Value::Null
        };
        entry["timestamp"] = json!(now());
        self.persist(entry)
    }

    pub fn message(&mut self, message: Value) -> Result<Value> {
        self.append(json!({"type":"message", "message":message}))
    }

    pub fn operation(&mut self, id: &str, state: &str) -> Result<()> {
        self.append(json!({"type":"custom", "customType":"danso.operation.v1", "data":{"toolCallId":id, "state":state}}))?;
        Ok(())
    }

    pub fn messages(&self) -> Result<Vec<Value>> {
        let (messages, recovery) = self.scan()?;
        recovery.complete()?;
        Ok(messages)
    }

    /// #254: record that the latest turn request ended without an answer.
    /// Returns whether a record was written. The journal is left as it is
    /// when it has no open request (none yet, already answered or already
    /// marked) or when a tool operation is unresolved: that journal stays
    /// behind the manual recovery gate instead.
    pub fn mark_abandoned_turn(path: &Path, cwd: &Path, outcome: &str) -> Result<bool> {
        ensure!(
            ABANDONED_OUTCOMES.contains(&outcome),
            "invalid abandoned-turn outcome"
        );
        // Never create a journal here: a turn that failed before its
        // session existed has nothing to mark.
        if !std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file()) {
            return Ok(false);
        }
        let mut session = Self::open(path, cwd)?;
        if session.scan()?.1.complete().is_err() {
            return Ok(false);
        }
        let mut open_request: Option<Value> = None;
        for entry in &session.entries[1..] {
            match entry["type"].as_str() {
                Some("message") => {
                    let message = &entry["message"];
                    if is_turn_request(message) {
                        open_request = Some(entry["id"].clone());
                    } else if is_final_answer(message) {
                        open_request = None;
                    }
                }
                Some("custom") if entry["customType"] == TURN_ABANDONED => open_request = None,
                _ => {}
            }
        }
        let Some(request) = open_request else {
            return Ok(false);
        };
        session.append(json!({"type":"custom","customType":TURN_ABANDONED,"data":{
            "version":1,"userEntryId":request,"outcome":outcome}}))?;
        Ok(true)
    }

    pub fn check_recovery(&self) -> Result<()> {
        // Validate the entire journal before attaching advice. A malformed
        // ledger must never be mistaken for a recoverable checkpoint.
        let recovery = self.scan()?.1;
        if let Err(error) = recovery.complete() {
            let ledger = crate::long_task::Ledger::from_records(
                &self.long_task_records()?,
                self.entries[0]["id"].as_str(),
            )?;
            return Err(
                if matches!(
                    ledger.state,
                    crate::long_task::State::PendingTools | crate::long_task::State::FinalPending
                ) {
                    ledger.recovery_error()
                } else {
                    error
                },
            );
        }
        Ok(())
    }

    fn scan(&self) -> Result<(Vec<Value>, Recovery)> {
        Self::scan_entries(&self.entries)
    }

    pub(crate) fn validate_status_history(entries: &[Value]) -> Result<()> {
        Self::scan_entries(entries)?;
        Ok(())
    }

    fn scan_entries(entries: &[Value]) -> Result<(Vec<Value>, Recovery)> {
        let mut prev = Value::Null;
        let mut messages = vec![];
        let mut latest_user: Option<(&Value, &Value)> = None;
        // #254: the latest turn request, its position in `messages` (unknown
        // once a checkpoint rewrote the context) and whether it was answered.
        let mut request: Option<&Value> = None;
        let mut request_index: Option<usize> = None;
        let mut answered = false;
        let mut abandoned: HashSet<&str> = HashSet::new();
        let mut recovery = Recovery::default();
        for e in &entries[1..] {
            ensure!(
                e["parentId"] == prev,
                "branched Pi session is import-only in v0"
            );
            match e["type"].as_str() {
                Some("message") => {
                    let m = &e["message"];
                    recovery.message(m)?;
                    if m["role"] == "user" {
                        latest_user = Some((&e["id"], m));
                    }
                    if is_turn_request(m) {
                        request = Some(&e["id"]);
                        request_index = Some(messages.len());
                        answered = false;
                    } else if is_final_answer(m) {
                        answered = true;
                    }
                    messages.push(m.clone());
                }
                Some("custom") if e["customType"] == TURN_ABANDONED => {
                    recovery.complete()?;
                    let data = &e["data"];
                    let id = request
                        .and_then(Value::as_str)
                        .context("abandoned turn lacks a user request")?;
                    ensure!(
                        data["version"] == 1
                            && data["userEntryId"] == id
                            && data["outcome"]
                                .as_str()
                                .is_some_and(|outcome| ABANDONED_OUTCOMES.contains(&outcome))
                            && !answered,
                        "invalid abandoned-turn record"
                    );
                    ensure!(abandoned.insert(id), "duplicate abandoned-turn record");
                    if let Some(index) = request_index.take() {
                        messages.truncate(index);
                    }
                }
                Some("custom") if e["customType"] == "danso.operation.v1" => {
                    recovery.operation(&e["data"])?
                }
                Some("custom") if e["customType"] == "danso.compaction.v1" => {
                    // Validate the prefix here, not just the journal's final state:
                    // a checkpoint must never hide an in-flight tool batch.
                    recovery.complete()?;
                    let data = &e["data"];
                    let (user_id, _) = latest_user.context("compaction lacks user request")?;
                    ensure!(
                        data["version"] == 1
                            && data["throughId"] == prev
                            && data["userEntryId"] == *user_id,
                        "invalid compaction boundary"
                    );
                    crate::compaction::validate_summary(
                        &data["summary"],
                        crate::compaction::MAX_SUMMARY_BYTES,
                    )?;
                    messages = crate::compaction::checkpoint_messages(&data["summary"], &messages)?;
                    // The checkpoint rewrote the context: the request's old
                    // position no longer points at it.
                    request_index = None;
                }
                Some("custom") if e["customType"] == crate::long_task::CUSTOM_TYPE => {
                    // The complete long-task ledger is validated below. Keeping
                    // this branch explicit prevents long-task data from being
                    // mistaken for arbitrary Pi metadata.
                }
                Some(
                    "custom" | "model_change" | "thinking_level_change" | "session_info" | "label",
                ) => {}
                _ => bail!("unsupported Pi context entry; import-only in v0"),
            }
            prev = e["id"].clone();
        }
        let long_records: Vec<Value> = entries
            .iter()
            .filter(|e| e["type"] == "custom" && e["customType"] == crate::long_task::CUSTOM_TYPE)
            .map(|e| e["data"].clone())
            .collect();
        crate::long_task::validate_bindings(entries)?;
        crate::long_task::Ledger::from_records(&long_records, entries[0]["id"].as_str())?;
        Ok((messages, recovery))
    }
}

/// A user message that starts a turn: not the runtime's own continuation
/// notice, which only extends the turn already running.
fn is_turn_request(message: &Value) -> bool {
    message["role"] == "user" && message["dansoContinuation"] != true
}

/// The assistant message that ends a turn with its answer: the same final
/// text stops the runtime accepts (`stop`, or `length` without continuation).
fn is_final_answer(message: &Value) -> bool {
    message["role"] == "assistant"
        && (message["stopReason"] == "stop" || message["stopReason"] == "length")
}

#[derive(Default)]
struct Recovery {
    calls: std::collections::HashMap<String, String>,
    results: HashSet<String>,
    started: HashSet<String>,
    settled: HashSet<String>,
}
impl Recovery {
    fn message(&mut self, m: &Value) -> Result<()> {
        match m["role"].as_str() {
            Some("user" | "toolResult") => {
                ensure!(
                    m["content"].is_string()
                        || m["content"].as_array().is_some_and(|a| a
                            .iter()
                            .all(|b| b["type"] == "text" && b["text"].is_string())),
                    "unsupported text content in journal"
                );
            }
            Some("assistant") => {
                ensure!(
                    m["content"]
                        .as_array()
                        .is_some_and(|a| a.iter().all(|b| b["type"] == "toolCall"
                            || (b["type"] == "text" && b["text"].is_string()))),
                    "unsupported assistant content in journal"
                );
            }
            _ => bail!("unsupported message role in journal"),
        }
        if m["role"] == "assistant" {
            for c in crate::runtime::tool_calls(m)? {
                ensure!(
                    self.calls.insert(c.id, c.name).is_none(),
                    "duplicate tool call id"
                );
            }
        } else if m["role"] == "toolResult" {
            let id = m["toolCallId"].as_str().context("invalid result id")?;
            ensure!(
                self.calls.contains_key(id) && self.results.insert(id.to_owned()),
                "orphan or duplicate tool result"
            );
            if let Some(name) = m["toolName"].as_str() {
                ensure!(self.calls[id] == name, "tool result name mismatch");
            }
        }
        Ok(())
    }
    fn operation(&mut self, d: &Value) -> Result<()> {
        let id = d["toolCallId"].as_str().context("invalid operation id")?;
        ensure!(self.calls.contains_key(id), "orphan operation record");
        match d["state"].as_str() {
            Some("started") => ensure!(
                !self.results.contains(id)
                    && !self.settled.contains(id)
                    && self.started.insert(id.to_owned()),
                "invalid operation start"
            ),
            Some("settled") => ensure!(
                self.results.contains(id)
                    && self.started.remove(id)
                    && self.settled.insert(id.to_owned()),
                "invalid operation settlement"
            ),
            _ => bail!("invalid operation state"),
        }
        Ok(())
    }
    fn complete(&self) -> Result<()> {
        ensure!(
            self.started.is_empty() && self.calls.keys().all(|id| self.results.contains(id)),
            "unresolved tool operation; manual recovery required (never automatically replayed)"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> Value {
        json!({"role":"user","content":text,"timestamp":0})
    }

    fn answer(text: &str) -> Value {
        json!({"role":"assistant","content":[{"type":"text","text":text}],"stopReason":"stop"})
    }

    fn texts(session: &Session) -> Vec<String> {
        session
            .messages()
            .expect("context")
            .iter()
            .map(|m| match &m["content"] {
                Value::String(text) => text.clone(),
                content => content[0]["text"].as_str().unwrap_or_default().to_string(),
            })
            .collect()
    }

    #[test]
    fn an_abandoned_request_leaves_the_next_turns_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        {
            let mut session = Session::open(&path, dir.path()).unwrap();
            session.message(user("first")).unwrap();
            session.message(answer("first answer")).unwrap();
            session.message(user("stopped request")).unwrap();
        }
        assert!(Session::mark_abandoned_turn(&path, dir.path(), "cancelled").unwrap());
        let mut session = Session::open(&path, dir.path()).unwrap();
        assert_eq!(texts(&session), ["first", "first answer"]);
        session.message(user("next")).unwrap();
        assert_eq!(texts(&session), ["first", "first answer", "next"]);
        // The journal itself keeps every record.
        assert!(
            session
                .entries
                .iter()
                .any(|e| e["message"]["content"] == "stopped request")
        );
    }

    #[test]
    fn an_answered_or_already_marked_request_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        {
            let mut session = Session::open(&path, dir.path()).unwrap();
            session.message(user("asked")).unwrap();
            session.message(answer("answered")).unwrap();
        }
        assert!(!Session::mark_abandoned_turn(&path, dir.path(), "failed").unwrap());
        {
            let mut session = Session::open(&path, dir.path()).unwrap();
            session.message(user("open")).unwrap();
        }
        assert!(Session::mark_abandoned_turn(&path, dir.path(), "failed").unwrap());
        assert!(!Session::mark_abandoned_turn(&path, dir.path(), "timed_out").unwrap());
        let session = Session::open(&path, dir.path()).unwrap();
        let marks = session
            .entries
            .iter()
            .filter(|e| e["customType"] == TURN_ABANDONED)
            .count();
        assert_eq!(marks, 1);
        assert!(Session::mark_abandoned_turn(&path, dir.path(), "paused").is_err());
    }

    #[test]
    fn a_marker_for_an_answered_request_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.jsonl");
        let mut session = Session::open(&path, dir.path()).unwrap();
        let request = session.message(user("asked")).unwrap();
        session.message(answer("answered")).unwrap();
        session
            .append(json!({"type":"custom","customType":TURN_ABANDONED,"data":{
                "version":1,"userEntryId":request["id"],"outcome":"cancelled"}}))
            .unwrap();
        assert!(session.messages().is_err());
    }

    #[test]
    fn a_missing_journal_is_not_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.jsonl");
        assert!(!Session::mark_abandoned_turn(&path, dir.path(), "cancelled").unwrap());
        assert!(!path.exists());
    }
}
