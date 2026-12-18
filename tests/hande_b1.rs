//! The Hande responder end to end, without a real bot, relay or provider
//! (`docs/hande.md` §10): a client in this file plays the bot over the
//! responder's Unix socket, and a loopback HTTP server plays the provider.
//!
//! Frames are written and read as the JSON the port contract describes, so
//! these tests fail if the service drifts from it.

use danso::hande::{HandeService, SOCKET_FILE_NAME};
use serde_json::{Value, json};
use std::{
    env,
    ffi::OsString,
    fs,
    io::{BufRead, BufReader as StdBufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Notify,
    task::JoinHandle,
};

const OWNER: &str = "@owner-phone-1a2b3c:hande";
const ROOM: &str = "owner-room";
const RECORD: &str = "conversations/owner-owner-room.json";
const WAIT: Duration = Duration::from_secs(15);

// ---------- the provider ----------

/// A loopback stand-in for the Anthropic API. One request at a time.
struct Provider {
    base_url: String,
    bodies: Arc<Mutex<Vec<String>>>,
    /// While false, a request is held open: the turn stays running.
    release: Arc<AtomicBool>,
    /// While true, requests are answered with a server error.
    failing: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
}

impl Provider {
    fn answering(answer: impl Into<String>) -> Self {
        let answer: String = answer.into();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind provider fixture");
        listener.set_nonblocking(true).expect("nonblocking fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let release = Arc::new(AtomicBool::new(true));
        let failing = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (captured, gate, fail, stopping) = (
            Arc::clone(&bodies),
            Arc::clone(&release),
            Arc::clone(&failing),
            Arc::clone(&stop),
        );
        let join = thread::spawn(move || {
            while !stopping.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let Some(body) = read_request(&mut stream) else {
                    continue;
                };
                captured.lock().expect("fixture bodies").push(body);
                while !gate.load(Ordering::Acquire) && !stopping.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(2));
                }
                if fail.load(Ordering::Acquire) {
                    write_response(
                        &mut stream,
                        "500 Internal Server Error",
                        r#"{"type":"error","error":{"type":"api_error","message":"fixture failure"}}"#,
                    );
                    continue;
                }
                let response = format!(
                    r#"{{"model":"fixture-model","content":[{{"type":"text","text":{}}}],"stop_reason":"end_turn","usage":{{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":2,"cache_creation_input_tokens":1}}}}"#,
                    serde_json::to_string(&answer).expect("fixture answer JSON")
                );
                write_response(&mut stream, "200 OK", &response);
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            bodies,
            release,
            failing,
            stop,
            join: Some(join),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.bodies.lock().expect("fixture bodies").clone()
    }

    fn hold(&self) {
        self.release.store(false, Ordering::Release);
    }

    fn release(&self) {
        self.release.store(true, Ordering::Release);
    }

    fn fail(&self, failing: bool) {
        self.failing.store(failing, Ordering::Release);
    }
}

impl Drop for Provider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<String> {
    stream
        .set_nonblocking(false)
        .expect("blocking fixture stream");
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("fixture read timeout");
    let mut reader = StdBufReader::new(stream.try_clone().expect("fixture stream clone"));
    let mut request_line = String::new();
    reader.read_line(&mut request_line).ok()?;
    let mut content_length = 0_usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        if line == "\r\n" || line.is_empty() {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).ok()?;
    Some(String::from_utf8_lossy(&body).into_owned())
}

fn write_response(stream: &mut TcpStream, status: &str, body: &str) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

// ---------- the process environment ----------

/// The service reads its configuration from the process environment, so
/// tests take turns and each starts from a clean one.
struct Environment {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl Environment {
    fn new(data_dir: &Path, provider: &Provider) -> Self {
        const NAMES: &[&str] = &[
            "HOME",
            "DANSO_HOME",
            "DANSO_HANDE_DATA_DIR",
            "DANSO_HANDE_ALLOWED_ACTORS",
            "DANSO_HANDE_ALLOWED_ROOMS",
            "DANSO_WORKSPACE",
            "DANSO_PROVIDER",
            "DANSO_MODEL",
            "DANSO_REASONING_EFFORT",
            "DANSO_TRUST_PROJECT",
            "DANSO_NO_TOOLS",
            "DANSO_MAX_TURNS",
            "DANSO_TIMEOUT_SECONDS",
            "DANSO_PROVIDER_TIMEOUT_SECONDS",
            "DANSO_TOOL_TIMEOUT_SECONDS",
            "DANSO_PROVIDER_RETRIES",
            "DANSO_MAX_OUTPUT_TOKENS",
            "DANSO_COMPACT_AT_BYTES",
            "DANSO_PROVIDER_STREAM",
            "DANSO_MEMORY_DIR",
            "DANSO_BOOTSTRAP_CONTEXT_FILE",
            "PIRI_BOOTSTRAP_CONTEXT_FILE",
            "DANSO_TASK_WALL_SECONDS",
            "DANSO_TASK_TIMEOUT_SECONDS",
            "DANSO_TASK_STAGE_REQUESTS",
            "DANSO_TASK_MAX_REQUESTS",
            "DANSO_TASK_MAX_TOKENS",
            "DANSO_TASK_REPEAT_LIMIT",
            "DANSO_TELEGRAM_WORKSPACE",
            "DANSO_TELEGRAM_PROVIDER",
            "DANSO_TELEGRAM_MODEL",
            "DANSO_TELEGRAM_EFFORT",
            "DANSO_TELEGRAM_NO_TOOLS",
            "DANSO_TELEGRAM_TRUST_PROJECT",
            "DANSO_TELEGRAM_MAX_TURNS",
            "DANSO_TELEGRAM_TIMEOUT_SECONDS",
            "DANSO_TELEGRAM_PROVIDER_TIMEOUT_SECONDS",
            "DANSO_TELEGRAM_TOOL_TIMEOUT_SECONDS",
            "DANSO_TELEGRAM_PROVIDER_RETRIES",
            "DANSO_TELEGRAM_MAX_OUTPUT_TOKENS",
            "DANSO_TELEGRAM_COMPACT_AT_BYTES",
            "DANSO_TELEGRAM_HEARTBEAT_SECONDS",
            "DANSO_TELEGRAM_FOLLOWUP_CAP",
            "DANSO_TELEGRAM_MEMORY_MODE",
            "DANSO_TELEGRAM_MEMORY_SCOPE",
            "DANSO_TELEGRAM_TASK_WALL_SECONDS",
            "DANSO_TELEGRAM_TASK_TIMEOUT_SECONDS",
            "DANSO_TELEGRAM_TASK_STAGE_REQUESTS",
            "DANSO_TELEGRAM_TASK_MAX_REQUESTS",
            "DANSO_TELEGRAM_TASK_MAX_TOKENS",
            "DANSO_TELEGRAM_TASK_REPEAT_LIMIT",
            "DANSO_ANTHROPIC_MODEL",
            "DANSO_ANTHROPIC_BASE_URL",
            "ANTHROPIC_API_KEY",
            "DANSO_OPENAI_MODEL",
            "DANSO_OPENAI_BASE_URL",
            "OPENAI_API_KEY",
            "DANSO_OPENAI_CODEX_MODEL",
            "DANSO_CHATGPT_AUTH_FILE",
            "DANSO_CHATGPT_BASE_URL",
            "DANSO_GLM_MODEL",
            "DANSO_GLM_BASE_URL",
            "DANSO_GLM_ENDPOINT",
            "DANSO_GLM_THINKING",
            "DANSO_GLM_VOLATILE",
            "ZAI_API_KEY",
        ];
        let saved = NAMES
            .iter()
            .map(|name| (*name, env::var_os(name)))
            .collect();
        let environment = Self { saved };
        for name in NAMES {
            unsafe { env::remove_var(name) };
        }
        let workspace = data_dir.join("workspace");
        fs::create_dir_all(&workspace).expect("test workspace");
        unsafe {
            env::set_var("HOME", &workspace);
            env::set_var("DANSO_HANDE_DATA_DIR", data_dir.join("hande"));
            env::set_var("DANSO_HANDE_ALLOWED_ACTORS", "owner");
            env::set_var("DANSO_HANDE_ALLOWED_ROOMS", ROOM);
            env::set_var("DANSO_WORKSPACE", &workspace);
            env::set_var("DANSO_PROVIDER", "anthropic");
            env::set_var("DANSO_MODEL", "fixture-model");
            env::set_var("DANSO_NO_TOOLS", "1");
            env::set_var("DANSO_PROVIDER_RETRIES", "0");
            env::set_var("ANTHROPIC_API_KEY", "fixture-provider-key");
            env::set_var("DANSO_ANTHROPIC_BASE_URL", &provider.base_url);
        }
        environment
    }

    fn set(&self, name: &str, value: impl AsRef<std::ffi::OsStr>) {
        unsafe { env::set_var(name, value) };
    }
}

impl Drop for Environment {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            unsafe {
                match value {
                    Some(value) => env::set_var(name, value),
                    None => env::remove_var(name),
                }
            }
        }
    }
}

async fn environment_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

/// A state root as the service requires it, whatever the umask.
fn state_root() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().expect("test state");
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    root
}

fn hande_dir(root: &Path) -> PathBuf {
    root.join("hande")
}

// ---------- the service and the bot ----------

struct Service {
    shutdown: Arc<Notify>,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Service {
    /// Start the service from the environment and wait for its socket.
    async fn start(root: &Path) -> Self {
        let service = HandeService::from_env().expect("Hande service config");
        let shutdown = Arc::new(Notify::new());
        let task = tokio::spawn(service.run_until(Arc::clone(&shutdown)));
        let socket = hande_dir(root).join(SOCKET_FILE_NAME);
        let deadline = Instant::now() + WAIT;
        while !socket.exists() {
            assert!(Instant::now() < deadline, "the responder socket appeared");
            assert!(!task.is_finished(), "the service is still running");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Self { shutdown, task }
    }

    /// Stop the service and return how it ended.
    async fn stop(self) -> anyhow::Result<()> {
        self.shutdown.notify_one();
        tokio::time::timeout(WAIT, self.task)
            .await
            .expect("the service stopped in time")
            .expect("the service task did not panic")
    }
}

/// The bot's side of the port.
struct Bot {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
}

impl Bot {
    async fn connect(root: &Path) -> Self {
        let stream = UnixStream::connect(hande_dir(root).join(SOCKET_FILE_NAME))
            .await
            .expect("connect to the responder");
        let (read, writer) = stream.into_split();
        Self {
            lines: BufReader::new(read).lines(),
            writer,
        }
    }

    async fn send(&mut self, frame: Value) {
        self.writer
            .write_all(format!("{frame}\n").as_bytes())
            .await
            .expect("write a frame");
    }

    /// The next frame, or `None` when the responder closed the connection.
    async fn read(&mut self) -> Option<Value> {
        let line = tokio::time::timeout(WAIT, self.lines.next_line())
            .await
            .expect("a frame in time")
            .expect("read a frame")?;
        Some(serde_json::from_str(&line).expect("a JSON frame"))
    }

    /// The next frame that is not a status line.
    async fn next(&mut self) -> Value {
        loop {
            let frame = self.read().await.expect("the connection is open");
            if !is_status(&frame) {
                return frame;
            }
        }
    }

    /// Frames up to and including the turn's `result`, status lines included.
    async fn until_result(&mut self) -> Vec<Value> {
        let mut frames = Vec::new();
        loop {
            let frame = self.read().await.expect("the connection is open");
            let done = frame["type"] == "result";
            frames.push(frame);
            if done {
                return frames;
            }
        }
    }

    async fn turn(&mut self, turn_id: &str, prompt: &str) {
        self.send(turn_frame(turn_id, prompt)).await;
    }

    /// Send a turn and return its result, having seen its session first.
    async fn ask(&mut self, turn_id: &str, prompt: &str) -> Value {
        self.turn(turn_id, prompt).await;
        let frames = self.until_result().await;
        frames.last().expect("a result").clone()
    }
}

fn is_status(frame: &Value) -> bool {
    frame["type"] == "interim" && frame["kind"] == "status"
}

fn turn_frame(turn_id: &str, prompt: &str) -> Value {
    json!({
        "type": "turn", "turn_id": turn_id, "prompt": prompt, "session_id": null,
        "sender": OWNER, "room_kind": "family", "room": ROOM,
    })
}

fn record(root: &Path) -> Value {
    let bytes = fs::read(hande_dir(root).join(RECORD)).expect("conversation record");
    serde_json::from_slice(&bytes).expect("record JSON")
}

/// The `outcome`s of the abandoned-turn records (#254) in the conversation's
/// current session journal, in order.
fn abandoned_outcomes(root: &Path) -> Vec<String> {
    let session = record(root)["session_pointer"]
        .as_str()
        .expect("session pointer")
        .to_string();
    let journal = fs::read_to_string(hande_dir(root).join(format!("journals/{session}.jsonl")))
        .expect("session journal");
    journal
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("journal entry"))
        .filter(|entry| entry["customType"] == "danso.turn.abandoned.v1")
        .map(|entry| {
            entry["data"]["outcome"]
                .as_str()
                .expect("outcome")
                .to_string()
        })
        .collect()
}

// ---------- the tests ----------

#[tokio::test]
async fn one_turn_is_a_session_a_status_line_and_one_result() {
    let _lock = environment_lock().await;
    let root = state_root();
    let provider = Provider::answering("fixture answer");
    let _environment = Environment::new(root.path(), &provider);
    let service = Service::start(root.path()).await;
    let mut bot = Bot::connect(root.path()).await;

    bot.turn("t-owner-room-1", "What is due today?").await;
    let frames = bot.until_result().await;
    let kinds: Vec<&str> = frames
        .iter()
        .map(|frame| frame["type"].as_str().expect("type"))
        .collect();
    assert_eq!(kinds.first(), Some(&"session"));
    assert_eq!(kinds.last(), Some(&"result"));
    assert_eq!(kinds.iter().filter(|kind| **kind == "result").count(), 1);
    assert!(frames.iter().any(is_status), "a status line while it ran");
    for frame in &frames {
        assert_eq!(frame["turn_id"], "t-owner-room-1", "{frame}");
    }

    let session = frames[0]["session_id"].as_str().expect("session id");
    let result = frames.last().expect("result");
    assert_eq!(result["status"], "complete");
    assert_eq!(result["text"], "fixture answer");
    assert_eq!(result["session_id"], session);
    assert!(result.get("reason").is_none() && result.get("parts").is_none());

    // The provider saw the prompt once; the record kept the session and the
    // usage and no longer marks a turn as admitted.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].contains("What is due today?"));
    let stored = record(root.path());
    assert_eq!(stored["session_pointer"], session);
    assert_eq!(stored["turn_active"], false);
    assert_eq!(stored["usage"]["requests"], 1);
    assert_eq!(stored["model"], "fixture-model");

    // The next turn continues the same session.
    let second = bot.ask("t-owner-room-2", "And tomorrow?").await;
    assert_eq!(second["status"], "complete");
    assert_eq!(second["session_id"], session);
    assert_eq!(record(root.path())["usage"]["requests"], 2);

    drop(bot);
    service.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_second_turn_is_busy_and_cancel_ends_the_running_one_as_cancelled() {
    let _lock = environment_lock().await;
    let root = state_root();
    let provider = Provider::answering("fixture answer");
    let _environment = Environment::new(root.path(), &provider);
    let service = Service::start(root.path()).await;
    let mut bot = Bot::connect(root.path()).await;

    provider.hold();
    bot.turn("t-1", "a long question").await;
    assert_eq!(bot.next().await["type"], "session");

    // One turn at a time: the bot keeps the queue, not the responder.
    bot.turn("t-2", "another").await;
    let busy = bot.next().await;
    assert_eq!(
        busy,
        json!({"type": "rejected", "turn_id": "t-2", "reason": "busy"})
    );

    // A cancel for some other turn is refused; the running one is untouched.
    bot.send(json!({"type": "cancel", "turn_id": "t-9"})).await;
    assert_eq!(
        bot.next().await,
        json!({"type": "control", "turn_id": "t-9", "accepted": false})
    );

    bot.send(json!({"type": "cancel", "turn_id": "t-1"})).await;
    assert_eq!(
        bot.next().await,
        json!({"type": "control", "turn_id": "t-1", "accepted": true})
    );
    let result = bot.next().await;
    assert_eq!(result["type"], "result");
    assert_eq!(result["turn_id"], "t-1");
    assert_eq!(result["status"], "uncertain");
    assert_eq!(result["reason"], "cancelled");
    assert_eq!(record(root.path())["turn_active"], false);

    // The responder keeps serving after the bot's own cancel.
    provider.release();
    let next = bot.ask("t-3", "after the stop").await;
    assert_eq!(next["status"], "complete");
    assert_eq!(next["text"], "fixture answer");
    // #254: the stopped request stays in the journal but not in the next
    // turn's context, so the model does not take it up again.
    let requests = provider.requests();
    let last = requests.last().expect("the next turn reached the provider");
    assert!(last.contains("after the stop"));
    assert!(
        !last.contains("a long question"),
        "a cancelled request must not come back with the next turn"
    );
    assert_eq!(abandoned_outcomes(root.path()), ["cancelled"]);

    drop(bot);
    service.stop().await.expect("clean stop");
}

#[tokio::test]
async fn turns_from_anyone_or_anywhere_else_are_rejected_without_running() {
    let _lock = environment_lock().await;
    let root = state_root();
    let provider = Provider::answering("fixture answer");
    let _environment = Environment::new(root.path(), &provider);
    let service = Service::start(root.path()).await;
    let mut bot = Bot::connect(root.path()).await;

    let from = |change: fn(&mut Value)| {
        let mut frame = turn_frame("t-1", "hello");
        change(&mut frame);
        frame
    };
    for (frame, reason) in [
        (
            from(|frame| frame["sender"] = json!("@guest-phone:hande")),
            "sender-not-allowed",
        ),
        (
            from(|frame| frame["room"] = json!("family")),
            "room-not-allowed",
        ),
        (
            from(|frame| frame["peer"] = json!(true)),
            "peer-not-supported",
        ),
        (
            from(|frame| frame["via"] = json!("moderator")),
            "room-not-allowed",
        ),
        (
            from(|frame| frame["sender"] = json!("@owner:example")),
            "invalid-turn",
        ),
        (
            json!({"type": "approve", "turn_id": "t-1", "approval_id": "n"}),
            "unknown-command",
        ),
    ] {
        bot.send(frame).await;
        assert_eq!(
            bot.next().await,
            json!({"type": "rejected", "turn_id": "t-1", "reason": reason})
        );
    }
    bot.send(json!({"type": "turn", "turn_id": "bad id", "prompt": "x", "sender": OWNER}))
        .await;
    assert_eq!(
        bot.next().await,
        json!({"type": "rejected", "reason": "invalid-turn-id"})
    );
    bot.send(json!({"type": "cancel", "turn_id": "t-1"})).await;
    assert_eq!(
        bot.next().await,
        json!({"type": "control", "turn_id": "t-1", "accepted": false})
    );

    assert!(
        provider.requests().is_empty(),
        "nothing reached the provider"
    );
    assert!(
        !hande_dir(root.path()).join(RECORD).exists(),
        "no conversation was created"
    );

    // An unreadable line ends the connection; the service keeps accepting.
    bot.writer
        .write_all(b"not json\n")
        .await
        .expect("write garbage");
    assert_eq!(bot.read().await, None, "the connection was closed");
    let mut bot = Bot::connect(root.path()).await;
    assert_eq!(bot.ask("t-2", "hello again").await["status"], "complete");

    drop(bot);
    service.stop().await.expect("clean stop");
}

#[tokio::test]
async fn commands_are_answered_without_a_provider_request() {
    let _lock = environment_lock().await;
    let root = state_root();
    let provider = Provider::answering("fixture answer");
    let _environment = Environment::new(root.path(), &provider);
    let service = Service::start(root.path()).await;
    let mut bot = Bot::connect(root.path()).await;

    let mut answer = async |turn_id: &str, command: &str| -> String {
        bot.turn(turn_id, command).await;
        let result = bot.next().await;
        assert_eq!(result["type"], "result", "{command}: {result}");
        assert_eq!(result["status"], "complete", "{command}");
        assert_eq!(result["turn_id"], turn_id);
        result["text"].as_str().expect("text").to_string()
    };

    assert_eq!(answer("c-1", "/new").await, "Started a new Danso session.");
    assert_eq!(
        answer("c-2", "/model other-model").await,
        "Model set to other-model."
    );
    assert_eq!(answer("c-3", "/model").await, "Current model: other-model");
    // The fixture provider is Anthropic, whose adapter takes no effort: the
    // command says so and leaves the conversation as it was.
    assert_eq!(
        answer("c-4", "/effort high").await,
        "That reasoning effort is not supported by the configured provider."
    );
    assert_eq!(
        answer("c-4", "/effort").await,
        "Current reasoning effort: default."
    );
    assert!(
        answer("c-5", "/usage")
            .await
            .starts_with("Last-turn usage: none")
    );
    assert!(
        answer("c-6", "/history")
            .await
            .starts_with("Session history:")
    );
    assert_eq!(
        answer("c-7", "/resume").await,
        "No previous session is available."
    );
    assert_eq!(answer("c-8", "/new").await, "Started a new Danso session.");
    assert_eq!(
        answer("c-9", "/resume").await,
        "Resumed the previous Danso session."
    );
    assert_eq!(answer("c-10", "/new extra").await, "Usage: /new");
    for command in ["/task inspect the repo", "/task_pause", "/task_resume"] {
        assert_eq!(
            answer("c-11", command).await,
            "Long tasks are not available on this channel."
        );
    }
    assert!(
        answer("c-12", "/nonsense")
            .await
            .starts_with("Unknown command.")
    );
    assert!(answer("c-13", "/start").await.starts_with("Hello!"));

    assert!(provider.requests().is_empty(), "no command ran a turn");
    let stored = record(root.path());
    assert_eq!(stored["model"], "other-model");
    assert_eq!(stored["effort"], Value::Null);
    assert_eq!(stored["turn_active"], false);
    assert_eq!(
        stored["previous_sessions"]
            .as_array()
            .expect("history")
            .len(),
        1
    );

    drop(bot);
    service.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_long_answer_arrives_as_numbered_pages_ending_in_the_result() {
    let _lock = environment_lock().await;
    let root = state_root();
    let line = "0123456789 0123456789 0123456789 0123456789";
    let answer = vec![line; 600].join("\n"); // about 26 KiB
    let provider = Provider::answering(answer);
    let _environment = Environment::new(root.path(), &provider);
    let service = Service::start(root.path()).await;
    let mut bot = Bot::connect(root.path()).await;

    bot.turn("t-1", "write a long report").await;
    let frames = bot.until_result().await;
    let pages: Vec<&Value> = frames
        .iter()
        .filter(|frame| frame["kind"] == "part" || frame["type"] == "result")
        .collect();
    let total = pages.len();
    assert!(total >= 4, "{total} pages");
    for (index, page) in pages.iter().enumerate() {
        let text = page["text"].as_str().expect("page text");
        assert!(text.len() <= 8 * 1024, "page {index} fits one bot message");
        assert!(text.starts_with(&format!("({}/{total})\n", index + 1)));
        assert_eq!(page["parts"], total);
        if index + 1 < total {
            assert_eq!(page["type"], "interim");
            assert_eq!(page["part"], index + 1);
        }
    }
    let result = pages.last().expect("result");
    assert_eq!(result["type"], "result");
    assert_eq!(result["status"], "complete");
    assert_eq!(result["part"], total);
    // Every line arrived, in order, exactly once.
    let lines: Vec<&str> = pages
        .iter()
        .flat_map(|page| page["text"].as_str().expect("page text").lines().skip(1))
        .collect();
    assert_eq!(lines.len(), 600);
    assert!(lines.iter().all(|got| *got == line));

    drop(bot);
    service.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_failed_turn_is_a_normal_answer_and_the_responder_keeps_serving() {
    let _lock = environment_lock().await;
    let root = state_root();
    let provider = Provider::answering("fixture answer");
    let _environment = Environment::new(root.path(), &provider);
    let service = Service::start(root.path()).await;
    let mut bot = Bot::connect(root.path()).await;

    provider.fail(true);
    let failed = bot.ask("t-1", "this one fails").await;
    // Not `uncertain`: that would make the bot give up on this responder
    // and drop what it has queued (docs/hande.md §9, decision 7).
    assert_eq!(failed["status"], "complete");
    assert_eq!(
        failed["text"],
        "Turn failed. The journal was retained and no automatic replay was performed."
    );
    assert!(failed.get("reason").is_none());
    let stored = record(root.path());
    assert_eq!(stored["turn_active"], false);
    assert_eq!(
        stored["usage"]["requests"], 0,
        "a failed turn records no usage"
    );

    provider.fail(false);
    let next = bot.ask("t-2", "this one works").await;
    assert_eq!(next["status"], "complete");
    assert_eq!(next["text"], "fixture answer");
    // #254: "no automatic replay" also holds for the next turn's context.
    let requests = provider.requests();
    let last = requests.last().expect("the next turn reached the provider");
    assert!(last.contains("this one works"));
    assert!(
        !last.contains("this one fails"),
        "a failed request must not come back with the next turn"
    );
    assert_eq!(abandoned_outcomes(root.path()), ["failed"]);

    drop(bot);
    service.stop().await.expect("clean stop");
}

#[tokio::test]
async fn a_turn_whose_bot_went_away_is_stopped_and_the_next_connection_is_served() {
    let _lock = environment_lock().await;
    let root = state_root();
    let provider = Provider::answering("fixture answer");
    let _environment = Environment::new(root.path(), &provider);
    let service = Service::start(root.path()).await;

    let mut bot = Bot::connect(root.path()).await;
    provider.hold();
    bot.turn("t-1", "a long question").await;
    assert_eq!(bot.next().await["type"], "session");
    assert_eq!(record(root.path())["turn_active"], true);
    drop(bot);

    // The reconnecting bot is not told `busy`: the abandoned turn was
    // stopped and its slot given back.
    let mut bot = Bot::connect(root.path()).await;
    provider.release();
    bot.turn("t-2", "after reconnecting").await;
    let frames = bot.until_result().await;
    let result = frames.last().expect("a result");
    assert_eq!(result["status"], "complete");
    assert_eq!(record(root.path())["turn_active"], false);

    // Nothing is replayed: the new connection hears only about the new
    // turn, and the provider was asked at most once for each of the two.
    // (The abandoned prompt may appear in the second request too — it is
    // part of the session's history — so requests are counted, not prompts.)
    for frame in &frames {
        assert_eq!(frame["turn_id"], "t-2", "{frame}");
    }
    let requests = provider.requests();
    assert!(requests.len() <= 2, "{} provider requests", requests.len());
    let last = requests.last().expect("the new turn's request");
    assert!(last.contains("after reconnecting"));
    assert_eq!(
        requests
            .iter()
            .filter(|body| body.contains("after reconnecting"))
            .count(),
        1
    );

    drop(bot);
    service.stop().await.expect("clean stop");
}

#[tokio::test]
async fn stopping_the_service_stops_its_turn_and_a_restart_clears_a_stale_marker() {
    let _lock = environment_lock().await;
    let root = state_root();
    let provider = Provider::answering("fixture answer");
    let _environment = Environment::new(root.path(), &provider);

    let service = Service::start(root.path()).await;
    let mut bot = Bot::connect(root.path()).await;
    provider.hold();
    bot.turn("t-1", "a long question").await;
    let session = bot.next().await["session_id"]
        .as_str()
        .expect("session")
        .to_string();
    service.stop().await.expect("stopped with its turn");
    assert_eq!(record(root.path())["turn_active"], false);
    assert!(
        !hande_dir(root.path()).join(SOCKET_FILE_NAME).exists(),
        "the socket file is removed"
    );
    drop(bot);
    provider.release();

    // A process that died mid-turn leaves the marker behind.
    let path = hande_dir(root.path()).join(RECORD);
    let mut stale = record(root.path());
    stale["turn_active"] = json!(true);
    fs::write(&path, serde_json::to_vec(&stale).expect("encode")).expect("write stale record");

    let service = Service::start(root.path()).await;
    assert_eq!(
        record(root.path())["turn_active"],
        false,
        "cleared at start"
    );
    let mut bot = Bot::connect(root.path()).await;
    let next = bot.ask("t-2", "after the restart").await;
    assert_eq!(next["status"], "complete");
    assert_eq!(next["session_id"], session, "the conversation continues");

    // A second responder on the same directory is refused, and the first
    // one is undisturbed.
    let second = HandeService::from_env().expect("second service config");
    let error = second
        .run_until(Arc::new(Notify::new()))
        .await
        .expect_err("a second responder is refused");
    assert!(format!("{error:#}").contains("already served"), "{error:#}");
    assert_eq!(bot.ask("t-3", "still here").await["status"], "complete");

    drop(bot);
    service.stop().await.expect("clean stop");
}

#[tokio::test]
async fn memory_is_refused_when_more_than_one_actor_would_share_it() {
    let _lock = environment_lock().await;
    let root = state_root();
    let provider = Provider::answering("fixture answer");
    let environment = Environment::new(root.path(), &provider);
    environment.set("DANSO_MEMORY_DIR", root.path().join("memory"));
    environment.set("DANSO_TELEGRAM_MEMORY_MODE", "read");

    environment.set("DANSO_HANDE_ALLOWED_ACTORS", "owner,mom");
    let error = HandeService::from_env()
        .err()
        .expect("two actors and memory");
    assert!(
        format!("{error:#}").contains("exactly one allowed actor"),
        "{error:#}"
    );
    // One actor may have memory; several actors may run without it.
    environment.set("DANSO_HANDE_ALLOWED_ACTORS", "owner");
    assert!(HandeService::from_env().is_ok());
    environment.set("DANSO_HANDE_ALLOWED_ACTORS", "owner,mom");
    environment.set("DANSO_TELEGRAM_MEMORY_MODE", "off");
    assert!(HandeService::from_env().is_ok());

    // A list that is not a list of names stops the service at configuration.
    environment.set("DANSO_HANDE_ALLOWED_ACTORS", "owner,,mom");
    assert!(HandeService::from_env().is_err());
    environment.set("DANSO_HANDE_ALLOWED_ACTORS", "owner-phone");
    assert!(HandeService::from_env().is_err());
    environment.set("DANSO_HANDE_ALLOWED_ACTORS", "owner");
    environment.set("DANSO_HANDE_DATA_DIR", "relative/path");
    assert!(HandeService::from_env().is_err());
}
