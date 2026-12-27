//! #262: a session journal near its 16 MiB limit stops the run at a settled
//! boundary, under its own machine-readable reason.
use anyhow::Result;
use danso::{
    capacity::{JOURNAL_LIMIT, NO_ROOM_FOR_CALL, REQUEST_ROOM, TURN_ROOM},
    contracts::{Event, EventSink, ToolCall, ToolDefinition, ToolExecutor, ToolOutcome},
    failure::{self, Kind, SessionReason, SessionStage},
    long_task::Limits,
    provider::{ModelRequest, Provider},
    runtime::{self, LongTaskRun, RunInput},
    session::Session,
    tools::OUTPUT_LIMIT,
    usage::Usage,
};
use serde_json::{Value, json};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
};

const CWD: &str = "/fixture";

struct Scripted {
    replies: Vec<Value>,
    requests: usize,
}
impl Provider for Scripted {
    fn validate_history(&self, _: &[Value]) -> Result<()> {
        Ok(())
    }
    async fn complete(&mut self, _: ModelRequest<'_>, _: &mut Usage) -> Result<Value> {
        self.requests += 1;
        Ok(self.replies.remove(0))
    }
}

/// Every call returns the largest record a tool can cause: 64 KiB of control
/// characters, each escaped to six bytes in JSON.
#[derive(Default)]
struct WorstCase {
    preflights: Cell<usize>,
    executed: Cell<usize>,
}
impl ToolExecutor for WorstCase {
    fn definitions(&self) -> Vec<ToolDefinition> {
        vec![]
    }
    async fn preflight(&self) -> Result<()> {
        self.preflights.set(self.preflights.get() + 1);
        Ok(())
    }
    async fn execute(&self, _: &ToolCall) -> Result<ToolOutcome> {
        self.executed.set(self.executed.get() + 1);
        Ok(ToolOutcome {
            output: "\u{1}".repeat(OUTPUT_LIMIT),
            is_error: false,
        })
    }
}

struct Quiet;
impl EventSink for Quiet {
    fn emit(&mut self, _: Event<'_>) -> Result<()> {
        Ok(())
    }
}

fn journal_with_room(dir: &Path, room: u64) -> PathBuf {
    let path = dir.join("session.jsonl");
    let mut session = Session::open(&path, Path::new(CWD)).unwrap();
    let pad = |session: &mut Session, bytes: usize| {
        session
            .append(json!({"type":"custom","customType":"test.padding","data":"x".repeat(bytes)}))
            .unwrap();
    };
    let before = std::fs::metadata(&path).unwrap().len();
    pad(&mut session, 0);
    let after = std::fs::metadata(&path).unwrap().len();
    // The second record names a parent, so it is a few bytes longer.
    pad(&mut session, 0);
    let full = std::fs::metadata(&path).unwrap().len();
    assert!(after > before && full > after);
    pad(
        &mut session,
        (JOURNAL_LIMIT - full - (full - after) - room) as usize,
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        JOURNAL_LIMIT - room
    );
    path
}

fn tool_reply(text: &str, calls: usize) -> Value {
    let mut content = vec![json!({"type":"text","text":text})];
    content.extend((0..calls).map(
        |n| json!({"type":"toolCall","id":format!("call-{n}"),"name":"bash","arguments":{"n":n}}),
    ));
    json!({"role":"assistant","stopReason":"toolUse","content":content})
}

async fn run(
    path: &Path,
    provider: &mut Scripted,
    executor: &WorstCase,
    long_task: bool,
) -> anyhow::Error {
    let mut session = Session::open(path, Path::new(CWD)).unwrap();
    runtime::run(
        RunInput {
            no_tools: false,
            prompt: "do the task",
            context: "",
            execution_context: "",
            max_turns: 4,
            compact_at_bytes: None,
            refresh_context: None,
            long_task: long_task.then(|| LongTaskRun {
                limits: Limits::defaults(),
                explicit_limits: 0,
                resume: false,
                follow_up: false,
                pause_after_stage: None,
            }),
            repeat_limit: 0,
            continuation_limit: 0,
            stream_requests: false,
            report_progress: false,
            pause_requested: None,
            cancellation_reason: None,
        },
        provider,
        executor,
        &mut session,
        &mut Quiet,
        &mut Usage::default(),
    )
    .await
    .unwrap_err()
}

fn assert_capacity(error: &anyhow::Error, stage: SessionStage) {
    assert_eq!(failure::category(error), Some(Kind::Session), "{error:#}");
    let diagnostic = failure::session(error).expect("session diagnostic");
    assert_eq!(diagnostic.reason(), SessionReason::SessionCapacity);
    assert_eq!(diagnostic.stage(), stage);
}

/// The journal reopens without uncertain work, and every call that started
/// was settled.
fn settled_calls(path: &Path) -> usize {
    let session = Session::open(path, Path::new(CWD)).unwrap();
    session.check_recovery().unwrap();
    let count = |state: &str| {
        session
            .entries
            .iter()
            .filter(|e| e["customType"] == "danso.operation.v1" && e["data"]["state"] == state)
            .count()
    };
    assert_eq!(count("started"), count("settled"));
    count("settled")
}

#[tokio::test]
async fn a_nearly_full_journal_stops_before_any_request_or_tool() {
    for room in [196, TURN_ROOM] {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_with_room(dir.path(), room);
        let before = std::fs::read(&path).unwrap();
        let mut provider = Scripted {
            replies: vec![tool_reply("", 1)],
            requests: 0,
        };
        let executor = WorstCase::default();
        let error = run(&path, &mut provider, &executor, false).await;
        assert_capacity(&error, SessionStage::TurnStart);
        assert_eq!(provider.requests, 0);
        assert_eq!((executor.preflights.get(), executor.executed.get()), (0, 0));
        assert!(std::fs::read(&path).unwrap() == before, "journal changed");
    }
}

#[tokio::test]
async fn a_journal_that_fills_up_mid_turn_settles_every_executed_tool() {
    for long_task in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_with_room(dir.path(), TURN_ROOM + 1024);
        let mut provider = Scripted {
            replies: vec![tool_reply("", 4)],
            requests: 0,
        };
        let executor = WorstCase::default();
        let error = run(&path, &mut provider, &executor, long_task).await;
        assert_capacity(&error, SessionStage::NextRequest);
        assert_eq!(provider.requests, 1);
        // Two worst-case results fit in 1 MiB; the third call is not executed.
        assert_eq!(executor.executed.get(), 2);
        assert_eq!(settled_calls(&path), 4);
        let session = Session::open(&path, Path::new(CWD)).unwrap();
        let refused = session
            .entries
            .iter()
            .filter(|e| e["message"]["content"][0]["text"] == NO_ROOM_FOR_CALL)
            .inspect(|e| assert_eq!(e["message"]["isError"], true))
            .count();
        assert_eq!(refused, 2);
        // The turn can still be marked as ended without an answer (#254).
        drop(session);
        if !long_task {
            assert!(Session::mark_abandoned_turn(&path, Path::new(CWD), "failed").unwrap());
        }
    }
}

#[tokio::test]
async fn a_response_that_does_not_fit_runs_none_of_its_tools() {
    for long_task in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = journal_with_room(dir.path(), TURN_ROOM + 1024);
        let mut provider = Scripted {
            replies: vec![tool_reply(&"y".repeat(TURN_ROOM as usize), 1)],
            requests: 0,
        };
        let executor = WorstCase::default();
        let error = run(&path, &mut provider, &executor, long_task).await;
        assert_capacity(&error, SessionStage::Response);
        assert_eq!(executor.executed.get(), 0);
        assert_eq!(settled_calls(&path), 0);
        assert!(std::fs::metadata(&path).unwrap().len() < JOURNAL_LIMIT - REQUEST_ROOM);
    }
}

/// The CLI names the two causes apart beside the unchanged DANSO_ERROR, and
/// reports the journal size without its path.
#[test]
fn the_cli_tells_a_full_journal_from_a_locked_one() {
    let run = |room: u64, locked: bool| -> Vec<String> {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        let path = journal_with_room(root.path(), room);
        let text = std::fs::read_to_string(&path).unwrap();
        // The CLI runs in a real directory, so the header must name it.
        std::fs::write(&path, text.replacen(CWD, repo.to_str().unwrap(), 1)).unwrap();
        let _held = locked.then(|| Session::open(&path, &repo).unwrap());
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_danso"))
            .env_clear()
            .env("HOME", root.path())
            .env("PATH", "/usr/bin:/bin")
            .env("ANTHROPIC_API_KEY", "synthetic")
            // Nothing listens here: a request would fail as a provider error.
            .env("ANTHROPIC_BASE_URL", "http://127.0.0.1:9")
            .args(["--cwd", repo.to_str().unwrap(), "--model", "fixture-model"])
            .arg("--session")
            .arg(&path)
            .arg("do the task")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains(r#"DANSO_ERROR={"category":"session","exit_code":2,"version":1}"#),
            "{stderr}"
        );
        assert_eq!(stderr.contains("start a new session before"), !locked);
        let records: Vec<String> = stderr
            .lines()
            .filter(|l| l.starts_with("DANSO_SESSION=") || l.starts_with("DANSO_JOURNAL="))
            .map(str::to_owned)
            .collect();
        assert!(!records.concat().contains(root.path().to_str().unwrap()));
        records
    };
    let full = run(4096, false);
    assert_eq!(full.len(), 2, "{full:?}");
    assert!(full[0].starts_with(
        r#"DANSO_SESSION={"version":1,"reason":"session_capacity","stage":"turn_start","journal_bytes":167"#
    ));
    assert!(full[1].ends_with(r#""limit":16777216,"warn_at":12582912,"warning":true}"#));
    let locked = run(JOURNAL_LIMIT / 2, true);
    assert_eq!(
        locked[0],
        r#"DANSO_SESSION={"version":1,"reason":"session_in_use","stage":"open","journal_bytes":null,"limit":null}"#
    );
    assert!(locked[1].ends_with(r#""warning":false}"#));
}
