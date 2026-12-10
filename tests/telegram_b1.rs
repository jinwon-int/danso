//! Loopback-only Telegram service scenarios. No Telegram or provider network
//! is contacted; both HTTP surfaces are served by the fixtures below.

use danso::{
    session::Session,
    telegram::{Chat, ConversationStore, Message, TelegramService, TokenLock, Update, User},
};
use serde_json::Value;
use std::{
    env,
    ffi::OsString,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::sync::Notify;

/// Updates a redelivering Bot API fixture keeps returning until acknowledged.
type Redeliver = Arc<Mutex<Vec<(i64, String)>>>;

#[derive(Clone, Debug)]
struct Request {
    path: String,
    body: Vec<u8>,
}

enum ServerMode {
    Bot {
        update: Option<String>,
        reconnect_duplicate: bool,
        /// Telegram semantics: every update whose id is at or past the
        /// requested `offset` is delivered again on each poll until the
        /// client acknowledges it by polling with a higher offset.
        redeliver: Redeliver,
    },
    Anthropic {
        release: Option<Arc<AtomicBool>>,
        answer: String,
        tool_first: bool,
    },
}

struct LoopbackServer {
    base_url: String,
    requests: Arc<Mutex<Vec<Request>>>,
    stop: Arc<AtomicBool>,
    join: Option<thread::JoinHandle<()>>,
    redeliver: Option<Redeliver>,
}

impl LoopbackServer {
    fn bot(update: Option<Update>) -> Self {
        Self::new(ServerMode::Bot {
            update: update.map(|update| serde_json::to_string(&update).expect("fixture update")),
            reconnect_duplicate: false,
            redeliver: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn bot_with_reconnect_duplicate(update: Update) -> Self {
        Self::new(ServerMode::Bot {
            update: Some(serde_json::to_string(&update).expect("fixture update")),
            reconnect_duplicate: true,
            redeliver: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// A bot that keeps redelivering unacknowledged updates, as Telegram does.
    /// Updates are handed to it with `deliver`, so a test can change the
    /// service's state between one update and the next.
    fn bot_redelivering() -> Self {
        Self::new(ServerMode::Bot {
            update: None,
            reconnect_duplicate: false,
            redeliver: Arc::new(Mutex::new(Vec::new())),
        })
    }

    fn deliver(&self, update: Update) {
        let redeliver = self
            .redeliver
            .as_ref()
            .expect("deliver needs a redelivering bot fixture");
        redeliver.lock().expect("fixture redeliver lock").push((
            update.update_id,
            serde_json::to_string(&update).expect("fixture update"),
        ));
    }

    /// Final answers ("fixture answer") delivered to one chat.
    fn answers_to(&self, chat_id: i64) -> usize {
        self.requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .filter(|request| request.path.contains("/sendMessage"))
            .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
            .filter(|request| {
                request["chat_id"].as_i64() == Some(chat_id)
                    && request["text"].as_str() == Some("fixture answer")
            })
            .count()
    }

    /// sendMessage calls addressed to one chat.
    fn sent_to(&self, chat_id: i64) -> usize {
        self.requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .filter(|request| request.path.contains("/sendMessage"))
            .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
            .filter(|request| request["chat_id"].as_i64() == Some(chat_id))
            .count()
    }

    fn anthropic(release: Option<Arc<AtomicBool>>) -> Self {
        Self::new(ServerMode::Anthropic {
            release,
            answer: "fixture answer".to_string(),
            tool_first: false,
        })
    }

    fn anthropic_with_answer(answer: impl Into<String>) -> Self {
        Self::new(ServerMode::Anthropic {
            release: None,
            answer: answer.into(),
            tool_first: false,
        })
    }

    fn anthropic_long_task(release: Arc<AtomicBool>) -> Self {
        Self::new(ServerMode::Anthropic {
            release: Some(release),
            answer: "fixture answer".to_string(),
            tool_first: true,
        })
    }

    fn new(mode: ServerMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
        listener
            .set_nonblocking(true)
            .expect("configure loopback fixture");
        let port = listener.local_addr().expect("fixture address").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let redeliver = match &mode {
            ServerMode::Bot { redeliver, .. } => Some(Arc::clone(redeliver)),
            ServerMode::Anthropic { .. } => None,
        };
        let join = thread::spawn(move || {
            let mut delivered_update = false;
            let mut dropped_connection = false;
            let mut delivered_duplicate = false;
            let mut provider_requests = 0usize;
            while !stopping.load(Ordering::Acquire) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let Some((path, body)) = read_request(&mut stream) else {
                    continue;
                };
                captured
                    .lock()
                    .expect("fixture request lock")
                    .push(Request {
                        path: path.clone(),
                        body: body.clone(),
                    });
                let mut drop_connection = false;
                let response = match &mode {
                    ServerMode::Bot { redeliver, .. }
                        if path.contains("/getUpdates")
                            && !redeliver.lock().expect("fixture redeliver lock").is_empty() =>
                    {
                        let offset = path
                            .split_once("offset=")
                            .and_then(|(_, rest)| {
                                rest.split(['&', ' ']).next()?.parse::<i64>().ok()
                            })
                            .unwrap_or(0);
                        let pending = redeliver
                            .lock()
                            .expect("fixture redeliver lock")
                            .iter()
                            .filter(|(id, _)| *id >= offset)
                            .map(|(_, body)| body.as_str())
                            .collect::<Vec<_>>()
                            .join(",");
                        format!(r#"{{"ok":true,"result":[{pending}]}}"#)
                    }
                    ServerMode::Bot {
                        update,
                        reconnect_duplicate,
                        ..
                    } if path.contains("/getUpdates") => {
                        let result = if !delivered_update {
                            delivered_update = true;
                            update
                                .as_deref()
                                .map_or_else(|| "[]".to_string(), |update| format!("[{update}]"))
                        } else if *reconnect_duplicate && !dropped_connection {
                            dropped_connection = true;
                            drop_connection = true;
                            "[]".to_string()
                        } else if *reconnect_duplicate && !delivered_duplicate {
                            delivered_duplicate = true;
                            update
                                .as_deref()
                                .map_or_else(|| "[]".to_string(), |update| format!("[{update}]"))
                        } else {
                            "[]".to_string()
                        };
                        format!(r#"{{"ok":true,"result":{result}}}"#)
                    }
                    ServerMode::Bot { .. } => {
                        r#"{"ok":true,"result":{"message_id":999,"chat":{"id":42},"text":"sent"}}"#
                            .to_string()
                    }
                    ServerMode::Anthropic {
                        release,
                        answer,
                        tool_first,
                    } => {
                        if let Some(release) = release {
                            while !release.load(Ordering::Acquire)
                                && !stopping.load(Ordering::Acquire)
                            {
                                thread::sleep(Duration::from_millis(2));
                            }
                        }
                        let response = if *tool_first && provider_requests == 0 {
                            r#"{"model":"fixture-model","content":[{"type":"tool_use","id":"tool-1","name":"bash","input":{"command":"true"}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":2,"cache_creation_input_tokens":1}}"#
                                .to_string()
                        } else {
                            format!(
                                r#"{{"model":"fixture-model","content":[{{"type":"text","text":{}}}],"stop_reason":"end_turn","usage":{{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":2,"cache_creation_input_tokens":1}}}}"#,
                                serde_json::to_string(answer).expect("fixture answer JSON")
                            )
                        };
                        provider_requests += 1;
                        response
                    }
                };
                if drop_connection {
                    continue;
                }
                write_response(&mut stream, &response);
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            requests,
            stop,
            join: Some(join),
            redeliver,
        }
    }

    fn request_count(&self) -> usize {
        self.requests.lock().expect("fixture request lock").len()
    }

    fn sent_texts(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .filter(|request| request.path.contains("/sendMessage"))
            .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
            .filter_map(|request| request["text"].as_str().map(str::to_owned))
            .collect()
    }

    fn edited_texts(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .filter(|request| request.path.contains("/editMessageText"))
            .filter_map(|request| serde_json::from_slice::<Value>(&request.body).ok())
            .filter_map(|request| request["text"].as_str().map(str::to_owned))
            .collect()
    }
}

impl Drop for LoopbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("fixture read timeout");
    let clone = stream.try_clone().expect("fixture stream clone");
    let mut reader = BufReader::new(clone);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).ok()?;
    let path = request_line.split_whitespace().nth(1)?.to_string();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            content_length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; content_length];
    reader.read_exact(&mut body).ok()?;
    Some((path, body))
}

fn write_response(stream: &mut TcpStream, body: &str) {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

fn update(update_id: i64, user_id: i64, text: &str) -> Update {
    update_in_chat(update_id, user_id, 42, text)
}

fn update_in_chat(update_id: i64, user_id: i64, chat_id: i64, text: &str) -> Update {
    Update {
        update_id,
        message: Some(Message {
            message_id: update_id,
            from: Some(User { id: user_id }),
            chat: Chat { id: chat_id },
            date: None,
            text: Some(text.to_string()),
        }),
    }
}

struct Environment {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl Environment {
    fn new(provider: &str, bot: &LoopbackServer, model: &str, data_dir: &Path) -> Self {
        const NAMES: &[&str] = &[
            "HOME",
            "DANSO_TELEGRAM_BOT_TOKEN",
            "DANSO_TELEGRAM_ALLOWED_USER_IDS",
            "DANSO_TELEGRAM_DATA_DIR",
            "DANSO_TELEGRAM_API_BASE_URL",
            "DANSO_TELEGRAM_POLL_TIMEOUT_SECONDS",
            "DANSO_TELEGRAM_RETRIES",
            "DANSO_TELEGRAM_WORKSPACE",
            "DANSO_TELEGRAM_PROVIDER",
            "DANSO_TELEGRAM_MODEL",
            "DANSO_TELEGRAM_EFFORT",
            "DANSO_TELEGRAM_NO_TOOLS",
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
            "DANSO_MEMORY_DIR",
            "DANSO_TASK_WALL_SECONDS",
            "DANSO_TASK_TIMEOUT_SECONDS",
            "DANSO_TASK_STAGE_REQUESTS",
            "DANSO_TASK_MAX_REQUESTS",
            "DANSO_TASK_MAX_TOKENS",
            "DANSO_TASK_REPEAT_LIMIT",
            "DANSO_TELEGRAM_TASK_WALL_SECONDS",
            "DANSO_TELEGRAM_TASK_TIMEOUT_SECONDS",
            "DANSO_TELEGRAM_TASK_STAGE_REQUESTS",
            "DANSO_TELEGRAM_TASK_MAX_REQUESTS",
            "DANSO_TELEGRAM_TASK_MAX_TOKENS",
            "DANSO_TELEGRAM_TASK_REPEAT_LIMIT",
            "DANSO_PROVIDER",
            "DANSO_MODEL",
            "DANSO_REASONING_EFFORT",
            "DANSO_TRUST_PROJECT",
            "DANSO_NO_TOOLS",
            "DANSO_TIMEOUT_SECONDS",
            "DANSO_PROVIDER_TIMEOUT_SECONDS",
            "DANSO_TOOL_TIMEOUT_SECONDS",
            "DANSO_PROVIDER_RETRIES",
            "DANSO_MAX_OUTPUT_TOKENS",
            "DANSO_COMPACT_AT_BYTES",
            "DANSO_PROVIDER_STREAM",
            "PIRI_BOOTSTRAP_CONTEXT_FILE",
            "DANSO_BOOTSTRAP_CONTEXT_FILE",
            "DANSO_HOME",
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
            env::set_var("DANSO_TELEGRAM_BOT_TOKEN", "TEST_TOKEN");
            env::set_var("DANSO_TELEGRAM_ALLOWED_USER_IDS", "42");
            env::set_var("DANSO_TELEGRAM_DATA_DIR", data_dir);
            env::set_var("DANSO_TELEGRAM_API_BASE_URL", &bot.base_url);
            env::set_var("DANSO_TELEGRAM_POLL_TIMEOUT_SECONDS", "0");
            env::set_var("DANSO_TELEGRAM_RETRIES", "0");
            env::set_var("DANSO_TELEGRAM_WORKSPACE", &workspace);
            env::set_var("DANSO_TELEGRAM_PROVIDER", provider);
            env::set_var("DANSO_TELEGRAM_MODEL", model);
            env::set_var("DANSO_TELEGRAM_NO_TOOLS", "1");
        }
        environment
    }

    fn set(&self, name: &str, value: impl AsRef<std::ffi::OsStr>) {
        unsafe { env::set_var(name, value) };
    }

    fn remove(&self, name: &str) {
        unsafe { env::remove_var(name) };
    }

    fn set_provider_base(&self, provider: &str, server: &LoopbackServer) {
        unsafe {
            match provider {
                "anthropic" => {
                    env::set_var("ANTHROPIC_API_KEY", "fixture-provider-key");
                    env::set_var("DANSO_ANTHROPIC_BASE_URL", &server.base_url);
                }
                "glm" => {
                    env::set_var("ZAI_API_KEY", "fixture-provider-key");
                    env::set_var("DANSO_GLM_BASE_URL", &server.base_url);
                }
                _ => panic!("fixture provider unsupported"),
            }
        }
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

/// tempdir honors the process umask (CI runners use 0002); the telegram
/// data-dir invariant is exactly 0700, so the fixture pins it.
fn pin_private_mode(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).expect("chmod 0700");
}

async fn wait_for<F>(timeout: Duration, mut condition: F)
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "loopback fixture condition timed out"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Wait until no service in this process still holds `data_dir`'s token lock.
///
/// The lock is released when the last service handle is dropped, and the task
/// that delivers a turn's answer keeps a handle until it has finished — which
/// is after the fixture has recorded the answer a test waits for. On this
/// single-threaded test runtime that task cannot run until the test awaits,
/// so `drop(service)` followed directly by a second service on the same
/// directory raced it and met a held lock (#240). Call this between the two.
async fn wait_for_service_release(data_dir: &Path) {
    wait_for(Duration::from_secs(5), || {
        TokenLock::acquire(data_dir).is_ok()
    })
    .await;
}

async fn wait_for_message(server: &LoopbackServer, expected: &str) {
    wait_for(Duration::from_secs(5), || {
        server
            .sent_texts()
            .iter()
            .any(|text| text.contains(expected))
    })
    .await;
}

async fn wait_for_edit(server: &LoopbackServer, expected: &str) {
    wait_for(Duration::from_secs(5), || {
        server
            .edited_texts()
            .iter()
            .any(|text| text.contains(expected))
    })
    .await;
}

async fn wait_for_history(server: &LoopbackServer) -> String {
    wait_for(Duration::from_secs(5), || {
        server
            .sent_texts()
            .iter()
            .any(|text| text.starts_with("Session history:"))
    })
    .await;
    server
        .sent_texts()
        .into_iter()
        .rfind(|text| text.starts_with("Session history:"))
        .expect("history reply")
}

#[tokio::test]
async fn service_loop_answers_one_authorized_message_in_process() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let message = update(1, 42, "hello from Telegram");
    let bot = LoopbackServer::bot(Some(message));
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");
    let shutdown = Arc::new(Notify::new());
    let task = tokio::spawn(service.run_until(Arc::clone(&shutdown)));

    wait_for_message(&bot, "fixture answer").await;
    shutdown.notify_one();
    task.await
        .expect("service task join")
        .expect("service loop");

    let record = ConversationStore::new(root.path())
        .expect("conversation store")
        .load(42)
        .expect("load conversation")
        .expect("conversation record");
    assert_eq!(record.last_update_id, 1);
    assert!(record.session_pointer.is_some());
    assert_eq!(record.provider.as_deref(), Some("anthropic"));
    assert_eq!(record.model.as_deref(), Some("fixture-model"));
    assert_eq!(
        record.last_turn_usage.as_ref().map(|usage| usage.requests),
        Some(1)
    );
    let session = record.session_pointer.expect("session pointer");
    let journal = fs::read_to_string(
        root.path()
            .join("journals")
            .join(format!("{session}.jsonl")),
    )
    .expect("read session journal");
    assert!(journal.contains(r#""role":"assistant""#));
    drop(environment);
}

#[tokio::test]
async fn poll_reconnect_keeps_offset_and_duplicate_update_is_consumed_once() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot_with_reconnect_duplicate(update(1, 42, "once"));
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");
    let shutdown = Arc::new(Notify::new());
    let task = tokio::spawn(service.run_until(Arc::clone(&shutdown)));

    wait_for_message(&bot, "fixture answer").await;
    wait_for(Duration::from_secs(5), || {
        bot.requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .filter(|request| request.path.contains("/getUpdates"))
            .count()
            >= 3
    })
    .await;
    shutdown.notify_one();
    task.await
        .expect("service task join")
        .expect("service loop");

    let requests = bot.requests.lock().expect("fixture request lock").clone();
    let polls = requests
        .iter()
        .filter(|request| request.path.contains("/getUpdates"))
        .collect::<Vec<_>>();
    assert!(
        polls
            .iter()
            .any(|request| request.path.contains("offset=2"))
    );
    assert_eq!(provider.request_count(), 1);
    assert_eq!(
        bot.sent_texts()
            .iter()
            .filter(|text| text.as_str() == "fixture answer")
            .count(),
        1
    );
    drop(environment);
}

#[tokio::test]
async fn new_command_replaces_the_chat_session_pointer() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "/new"))
        .await
        .expect("first /new");
    wait_for_message(&bot, "Started a new Danso session").await;
    let store = ConversationStore::new(root.path()).expect("conversation store");
    let first = store
        .load(42)
        .expect("load first record")
        .expect("first record")
        .session_pointer
        .expect("first pointer");

    service
        .handle_update(update(2, 42, "/new"))
        .await
        .expect("second /new");
    wait_for_sent_count(&bot, 2).await;
    let second = store
        .load(42)
        .expect("load second record")
        .expect("second record")
        .session_pointer
        .expect("second pointer");
    assert_ne!(first, second);
    drop(environment);
}

#[tokio::test]
async fn resume_swaps_bounded_session_history_and_refuses_empty_history() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "/resume"))
        .await
        .expect("empty history refusal");
    wait_for_message(&bot, "No previous session is available.").await;
    service
        .handle_update(update(2, 42, "/new"))
        .await
        .expect("first new session");
    service
        .handle_update(update(3, 42, "/new"))
        .await
        .expect("second new session");
    wait_for_sent_count(&bot, 3).await;
    let store = ConversationStore::new(root.path()).expect("conversation store");
    let record = store
        .load(42)
        .expect("load current record")
        .expect("current record");
    let first = record.previous_sessions[0].clone();
    let second = record.session_pointer.clone().expect("current session");
    assert_eq!(record.previous_sessions.len(), 1);

    service
        .handle_update(update(4, 42, "/history"))
        .await
        .expect("history");
    let history = wait_for_history(&bot).await;
    assert!(history.contains(&first[..8]));
    assert!(history.contains(&second[..8]));
    assert!(!history.contains(first.as_str()));
    assert!(!history.contains(second.as_str()));
    assert!(history.contains("idle"));
    let root_text = root.path().to_string_lossy().into_owned();
    assert!(!history.contains(root_text.as_str()));

    service
        .handle_update(update(5, 42, "/resume"))
        .await
        .expect("resume previous session");
    wait_for_message(&bot, "Resumed the previous Danso session.").await;
    let swapped = store
        .load(42)
        .expect("load swapped record")
        .expect("swapped record");
    assert_eq!(swapped.session_pointer.as_deref(), Some(first.as_str()));
    assert_eq!(swapped.previous_sessions, vec![second]);
    drop(environment);
}

#[tokio::test]
async fn stop_cancels_an_in_flight_turn_without_a_replay_or_final_answer() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let release = Arc::new(AtomicBool::new(false));
    let provider = LoopbackServer::anthropic(Some(Arc::clone(&release)));
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "wait for cancellation"))
        .await
        .expect("prompt update");
    wait_for(Duration::from_secs(5), || {
        provider
            .requests
            .lock()
            .expect("provider request lock")
            .iter()
            .any(|request| request.path.contains("/v1/messages"))
    })
    .await;
    service
        .handle_update(update(2, 42, "/stop"))
        .await
        .expect("stop update");
    wait_for_message(&bot, "Stopping the active turn").await;
    release.store(true, Ordering::Release);

    wait_for(Duration::from_secs(5), || {
        ConversationStore::new(root.path())
            .ok()
            .and_then(|store| store.load(42).ok().flatten())
            .is_some_and(|record| record.last_update_id == 2)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let texts = bot.sent_texts();
    assert_eq!(
        texts
            .iter()
            .filter(|text| text.contains("fixture answer"))
            .count(),
        0
    );
    let record = ConversationStore::new(root.path())
        .expect("conversation store")
        .load(42)
        .expect("load conversation")
        .expect("conversation record");
    let session = record.session_pointer.expect("session pointer");
    let journal = fs::read_to_string(
        root.path()
            .join("journals")
            .join(format!("{session}.jsonl")),
    )
    .expect("read session journal");
    assert!(journal.contains("wait for cancellation"));
    assert!(!journal.contains(r#""role":"assistant""#));
    drop(environment);
}

#[tokio::test]
async fn long_task_pause_and_resume_preserve_the_journal_without_a_new_prompt() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let release = Arc::new(AtomicBool::new(false));
    let provider = LoopbackServer::anthropic_long_task(Arc::clone(&release));
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    environment.set("DANSO_TELEGRAM_NO_TOOLS", "0");
    environment.set("DANSO_TASK_WALL_SECONDS", "60");
    environment.set("DANSO_TASK_STAGE_REQUESTS", "1");
    environment.set("DANSO_TASK_MAX_REQUESTS", "4");
    environment.set("DANSO_TASK_MAX_TOKENS", "500");
    environment.set("DANSO_TASK_REPEAT_LIMIT", "2");
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "/task inspect the fixture workspace"))
        .await
        .expect("start long task");
    wait_for(Duration::from_secs(5), || provider.request_count() >= 1).await;
    service
        .handle_update(update(2, 42, "/task_pause"))
        .await
        .expect("request task pause");
    wait_for_message(
        &bot,
        "pause requested; takes effect at the next safe checkpoint",
    )
    .await;
    release.store(true, Ordering::Release);
    wait_for_edit(&bot, "⏸ Long task paused.").await;
    tokio::time::sleep(Duration::from_millis(20)).await;

    let store = ConversationStore::new(root.path()).expect("conversation store");
    let paused = store
        .load(42)
        .expect("load paused conversation")
        .expect("paused conversation");
    let task = paused.active_task.clone().expect("paused task metadata");
    assert_eq!(task.kind, "long_task");
    assert_eq!(
        task.session_pointer,
        paused.session_pointer.clone().unwrap()
    );
    assert!(!paused.turn_active);
    let journal_path = root
        .path()
        .join("journals")
        .join(format!("{}.jsonl", task.session_pointer));
    let journal = fs::read_to_string(&journal_path).expect("read paused task journal");
    assert_eq!(journal.matches("inspect the fixture workspace").count(), 1);
    let status = Session::read_status(&journal_path).expect("read paused task status");
    assert_eq!(status["state"], "paused");
    assert_eq!(status["limits"]["wall_seconds"], 60);
    assert_eq!(status["limits"]["stage_requests"], 1);

    service
        .handle_update(update(3, 42, "/history"))
        .await
        .expect("history while task is paused");
    wait_for_message(&bot, "paused task").await;
    let history = bot
        .sent_texts()
        .into_iter()
        .find(|text| text.starts_with("Session history:"))
        .expect("history reply");
    assert!(!history.contains("inspect the fixture workspace"));
    let root_text = root.path().to_string_lossy().into_owned();
    assert!(!history.contains(root_text.as_str()));
    assert!(history.contains(&task.session_pointer[..8]));

    // Reload the live record instead of saving the stale `paused` snapshot:
    // the /history update above already advanced `last_update_id`, and the
    // store refuses monotonicity violations by design.
    let mut persisted = store
        .load(42)
        .expect("load restart record")
        .expect("restart record");
    persisted.follow_up_queue = vec!["queued after restart".to_string()];
    store.save(&persisted).expect("persist paused queue");
    drop(service);
    wait_for_service_release(root.path()).await;

    let after_restart_bot = LoopbackServer::bot(None);
    let after_restart_provider = LoopbackServer::anthropic(None);
    environment.set("DANSO_TELEGRAM_API_BASE_URL", &after_restart_bot.base_url);
    environment.set_provider_base("anthropic", &after_restart_provider);
    let restarted = TelegramService::from_env().expect("restarted Telegram service config");
    restarted
        .handle_update(update(4, 42, "/history"))
        .await
        .expect("history after restart");
    wait_for_message(&after_restart_bot, "paused task").await;
    let recovered = store
        .load(42)
        .expect("load restart record")
        .expect("restart record");
    assert!(recovered.active_task.is_some());
    assert_eq!(recovered.follow_up_queue, vec!["queued after restart"]);
    restarted
        .handle_update(update(5, 42, "/task_resume"))
        .await
        .expect("resume with queue refusal");
    wait_for_message(
        &after_restart_bot,
        "Cannot resume a long task while a turn or follow-up queue is active.",
    )
    .await;
    restarted
        .handle_update(update(6, 42, "/stop"))
        .await
        .expect("clear restart queue");
    restarted
        .handle_update(update(7, 42, "/task_resume"))
        .await
        .expect("resume long task after queue clear");
    wait_for_message(&after_restart_bot, "fixture answer").await;
    wait_for_edit(&after_restart_bot, "✅ Turn complete.").await;
    assert_eq!(after_restart_provider.request_count(), 1);
    let completed = store
        .load(42)
        .expect("load completed conversation")
        .expect("completed conversation");
    assert!(completed.active_task.is_none());
    assert!(!completed.turn_active);
    let journal = fs::read_to_string(journal_path).expect("read resumed journal");
    assert_eq!(journal.matches("inspect the fixture workspace").count(), 1);
    drop(environment);
}

#[tokio::test]
async fn task_and_resume_refuse_active_and_queued_turns_and_missing_pauses() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let release = Arc::new(AtomicBool::new(false));
    let provider = LoopbackServer::anthropic(Some(Arc::clone(&release)));
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "/task_resume"))
        .await
        .expect("missing resume refusal");
    service
        .handle_update(update(2, 42, "active turn"))
        .await
        .expect("start active turn");
    wait_for(Duration::from_secs(5), || provider.request_count() >= 1).await;
    service
        .handle_update(update(3, 42, "/task_pause"))
        .await
        .expect("non-long-task pause refusal");
    service
        .handle_update(update(4, 42, "/task a new task"))
        .await
        .expect("active task refusal");
    service
        .handle_update(update(5, 42, "/task_resume"))
        .await
        .expect("active resume refusal");
    service
        .handle_update(update(6, 42, "queued follow-up"))
        .await
        .expect("queue follow-up");
    service
        .handle_update(update(7, 42, "/task queued task"))
        .await
        .expect("queued task refusal");
    service
        .handle_update(update(8, 42, "/task_resume"))
        .await
        .expect("queued resume refusal");
    wait_for_message(&bot, "No active long-task turn to pause.").await;
    wait_for_message(&bot, "No paused long task is available to resume.").await;
    wait_for_message(
        &bot,
        "Cannot start a long task while a turn or follow-up queue is active.",
    )
    .await;
    wait_for_message(
        &bot,
        "Cannot resume a long task while a turn or follow-up queue is active.",
    )
    .await;
    release.store(true, Ordering::Release);
    wait_for_message(&bot, "fixture answer").await;
    drop(environment);
}

#[tokio::test]
async fn distill_reports_enqueue_and_already_pending_without_transcript_content() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let memory_root = root.path().join("memory");
    environment.set("DANSO_MEMORY_DIR", memory_root.as_os_str());
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "/distill"))
        .await
        .expect("missing journal distillation refusal");
    wait_for_message(&bot, "No session journal is available for distillation.").await;
    service
        .handle_update(update(2, 42, "first private exchange"))
        .await
        .expect("first turn");
    wait_for_message(&bot, "fixture answer").await;
    service
        .handle_update(update(3, 42, "second private exchange"))
        .await
        .expect("second turn");
    wait_for(Duration::from_secs(5), || {
        bot.sent_texts()
            .iter()
            .filter(|text| text.as_str() == "fixture answer")
            .count()
            >= 2
    })
    .await;

    service
        .handle_update(update(4, 42, "/distill"))
        .await
        .expect("enqueue distillation");
    wait_for_message(&bot, "Distill enqueued: job_id=").await;
    service
        .handle_update(update(5, 42, "/distill"))
        .await
        .expect("repeat distillation");
    wait_for_message(&bot, "Distill already pending: job_id=").await;
    let outcomes = bot
        .sent_texts()
        .into_iter()
        .filter(|text| text.starts_with("Distill "))
        .collect::<Vec<_>>();
    assert_eq!(outcomes.len(), 2);
    assert!(
        !outcomes
            .iter()
            .any(|text| text.contains("private exchange"))
    );
    let memory_root_text = memory_root.to_string_lossy().into_owned();
    assert!(
        !outcomes
            .iter()
            .any(|text| text.contains(memory_root_text.as_str()))
    );
    drop(environment);
}

/// #209: `memory.mode` reaches the service turn. With `read` the provider
/// request carries the managed block and the stored fact; left unset (`off`)
/// the same turn on the same store carries neither.
#[tokio::test]
async fn memory_mode_read_injects_the_managed_block_into_service_turns() {
    const MARKER: &str = "ccc-node:codex-memory:begin";
    const FACT: &str = "Release notes on this node are bilingual (telegrammemorycanary).";
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let memory_root = root.path().join("memory");
    let memory = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_danso"))
            .arg("memory")
            .args(args)
            .env("DANSO_MEMORY_DIR", &memory_root)
            .output()
            .expect("run danso memory");
        assert!(
            output.status.success(),
            "danso memory {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    memory(&["init", "--scope", "global"]);
    memory(&["add", "--kind", "constraint", "--text", FACT]);

    let bodies = |provider: &LoopbackServer| -> Vec<String> {
        provider
            .requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .collect()
    };

    for (mode, injected) in [(None, false), (Some("read"), true)] {
        let bot = LoopbackServer::bot(None);
        let provider = LoopbackServer::anthropic(None);
        let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
        environment.set_provider_base("anthropic", &provider);
        environment.set("DANSO_MEMORY_DIR", memory_root.as_os_str());
        if let Some(mode) = mode {
            environment.set("DANSO_TELEGRAM_MEMORY_MODE", mode);
        }
        let service = TelegramService::from_env().expect("Telegram service config");
        service
            .handle_update(update(1, 42, "What should I keep in mind?"))
            .await
            .expect("turn");
        wait_for_message(&bot, "fixture answer").await;
        let bodies = bodies(&provider);
        assert_eq!(bodies.len(), 1, "mode {mode:?}: one provider request");
        assert_eq!(
            bodies[0].contains(MARKER) && bodies[0].contains("telegrammemorycanary"),
            injected,
            "mode {mode:?}: managed block present must be {injected}"
        );
        drop(service);
        // The answer has been sent, but the task that sent it may still be
        // writing this chat's record: let it finish before the record is
        // removed and the next mode starts a service here.
        wait_for_service_release(root.path()).await;
        drop(environment);
        fs::remove_dir_all(root.path().join("conversations")).ok();
    }
}

#[tokio::test]
async fn memory_promote_is_private_scoped_audited_and_idempotent() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let memory_root = root.path().join("memory");
    let scope = format!("private-{}", "a".repeat(32));
    environment.set("DANSO_MEMORY_DIR", memory_root.as_os_str());
    environment.set("DANSO_TELEGRAM_MEMORY_SCOPE", &scope);
    install_private_fact(&memory_root, &scope, "distill-0123456789ab");
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "/memory_promote distill-0123456789ab"))
        .await
        .expect("promote fact");
    wait_for_message(&bot, "Memory fact promoted: destination_fact_id=").await;
    service
        .handle_update(update(2, 42, "/memory_promote distill-0123456789ab"))
        .await
        .expect("repeat promotion");
    wait_for_message(&bot, "Memory fact already-promoted: destination_fact_id=").await;
    service
        .handle_update(update(3, 42, "/memory_promote malformed"))
        .await
        .expect("malformed promotion id");
    wait_for_message(&bot, "Usage: /memory_promote <fact-id>").await;
    let replies = bot.sent_texts();
    assert!(replies.iter().any(|text| {
        text.starts_with("Memory fact promoted: destination_fact_id=")
            && text.contains("promotion_id=")
            && !text.contains(&scope)
    }));
    assert!(replies.iter().any(|text| {
        text.starts_with("Memory fact already-promoted: destination_fact_id=")
            && text.contains("promotion_id=")
            && !text.contains(&scope)
    }));
    drop(environment);
}

#[tokio::test]
async fn memory_promote_refuses_non_private_scope() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    environment.set("DANSO_MEMORY_DIR", root.path().join("memory").as_os_str());
    let service = TelegramService::from_env().expect("Telegram service config");
    service
        .handle_update(update(1, 42, "/memory_promote distill-0123456789ab"))
        .await
        .expect("non-private promotion refusal");
    wait_for_message(&bot, "Memory promotion requires a private memory scope.").await;
    drop(environment);
}

#[tokio::test]
async fn unauthorized_users_are_not_answered() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 999, "private message"))
        .await
        .expect("unauthorized update");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(bot.request_count(), 0);
    assert!(!root.path().join("conversations").join("42.json").exists());
    drop(environment);
}

#[tokio::test]
async fn model_and_effort_overrides_survive_a_service_restart() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("glm", &bot, "fixture-model", root.path());
    environment.set_provider_base("glm", &provider);
    let service = TelegramService::from_env().expect("first Telegram service config");
    service
        .handle_update(update(1, 42, "/model per-chat-model"))
        .await
        .expect("set model");
    service
        .handle_update(update(2, 42, "/effort high"))
        .await
        .expect("set effort");
    wait_for_sent_count(&bot, 2).await;
    drop(service);
    wait_for_service_release(root.path()).await;

    let bot_after_restart = LoopbackServer::bot(None);
    environment.set("DANSO_TELEGRAM_API_BASE_URL", &bot_after_restart.base_url);
    let restarted = TelegramService::from_env().expect("restarted Telegram service config");
    restarted
        .handle_update(update(3, 42, "/model"))
        .await
        .expect("show model");
    restarted
        .handle_update(update(4, 42, "/effort"))
        .await
        .expect("show effort");
    wait_for_message(&bot_after_restart, "per-chat-model").await;
    wait_for_message(&bot_after_restart, "high").await;
    let record = ConversationStore::new(root.path())
        .expect("conversation store")
        .load(42)
        .expect("load conversation")
        .expect("conversation record");
    assert_eq!(record.model.as_deref(), Some("per-chat-model"));
    assert_eq!(record.effort.as_deref(), Some("high"));
    drop(environment);
}

#[tokio::test]
async fn progress_is_one_editable_message_and_long_replies_stay_in_order() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic_with_answer("x".repeat(9000));
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    environment.set("DANSO_TELEGRAM_HEARTBEAT_SECONDS", "0");
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "long answer"))
        .await
        .expect("start long turn");
    wait_for(Duration::from_secs(5), || {
        bot.sent_texts()
            .iter()
            .filter(|text| text.chars().count() == 4096)
            .count()
            == 2
    })
    .await;
    wait_for(Duration::from_secs(5), || {
        bot.sent_texts()
            .iter()
            .filter(|text| text.chars().count() == 808)
            .count()
            == 1
    })
    .await;

    let sent = bot.sent_texts();
    assert_eq!(sent.iter().filter(|text| text.starts_with('⏳')).count(), 1);
    let answer_parts = sent
        .iter()
        .filter(|text| text.chars().count() == 4096 || text.chars().count() == 808)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(answer_parts.concat(), "x".repeat(9000));
    assert!(
        bot.edited_texts()
            .iter()
            .any(|text| text == "✅ Turn complete.")
    );
    let record = ConversationStore::new(root.path())
        .expect("conversation store")
        .load(42)
        .expect("load conversation")
        .expect("conversation record");
    assert!(!record.turn_active);
    assert_eq!(record.progress_message_id, None);
    let health: Value =
        serde_json::from_slice(&fs::read(root.path().join("health.json")).expect("health file"))
            .expect("health JSON");
    assert_eq!(health["schema_version"], 1);
    assert_eq!(health["active_turn_count"], 0);
    assert_eq!(health["queued_counts"]["42"], 0);
    assert_eq!(
        health["service_pid"].as_u64(),
        Some(std::process::id() as u64)
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(root.path().join("health.json"))
            .expect("health metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    drop(environment);
}

#[tokio::test]
async fn followups_are_durable_and_run_sequentially_with_a_cap() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let release = Arc::new(AtomicBool::new(false));
    let provider = LoopbackServer::anthropic(Some(Arc::clone(&release)));
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    environment.set("DANSO_TELEGRAM_FOLLOWUP_CAP", "1");
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "first"))
        .await
        .expect("start first turn");
    wait_for(Duration::from_secs(5), || provider.request_count() >= 1).await;
    service
        .handle_update(update(2, 42, "second"))
        .await
        .expect("queue second turn");
    service
        .handle_update(update(3, 42, "third"))
        .await
        .expect("reject over-cap follow-up");
    wait_for_message(&bot, "Follow-up queued (1/1)").await;
    wait_for_message(&bot, "Follow-up queue is full").await;
    let queued = ConversationStore::new(root.path())
        .expect("conversation store")
        .load(42)
        .expect("load conversation")
        .expect("conversation record");
    assert_eq!(queued.follow_up_queue, vec!["second"]);
    assert!(queued.turn_active);

    release.store(true, Ordering::Release);
    wait_for(Duration::from_secs(5), || {
        bot.sent_texts()
            .iter()
            .filter(|text| text.as_str() == "fixture answer")
            .count()
            >= 2
    })
    .await;
    let completed = ConversationStore::new(root.path())
        .expect("conversation store")
        .load(42)
        .expect("load conversation")
        .expect("conversation record");
    assert!(completed.follow_up_queue.is_empty());
    assert!(!completed.turn_active);
    assert_eq!(completed.last_update_id, 3);
    drop(environment);
}

#[tokio::test]
async fn restart_edits_orphan_progress_and_recovers_persisted_queue_and_session() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("first Telegram service config");
    service
        .handle_update(update(1, 42, "/new"))
        .await
        .expect("create session");
    let store = ConversationStore::new(root.path()).expect("conversation store");
    let mut record = store
        .load(42)
        .expect("load conversation")
        .expect("conversation record");
    let session = record.session_pointer.clone().expect("session pointer");
    record.turn_active = true;
    record.progress_message_id = Some(777);
    record.follow_up_queue = vec!["after restart".to_string()];
    store.save(&record).expect("save simulated restart state");
    drop(service);
    wait_for_service_release(root.path()).await;

    let after_restart_bot = LoopbackServer::bot(None);
    let after_restart_provider = LoopbackServer::anthropic(None);
    environment.set("DANSO_TELEGRAM_API_BASE_URL", &after_restart_bot.base_url);
    environment.set_provider_base("anthropic", &after_restart_provider);
    let restarted = TelegramService::from_env().expect("restarted Telegram service config");
    let shutdown = Arc::new(Notify::new());
    let task = tokio::spawn(restarted.clone().run_until(Arc::clone(&shutdown)));
    wait_for(Duration::from_secs(5), || {
        after_restart_bot.edited_texts().iter().any(|text| {
            text.contains("Service restarted") && text.contains("journal was preserved")
        })
    })
    .await;
    assert!(
        after_restart_bot
            .requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .any(|request| {
                request.path.contains("/editMessageText")
                    && String::from_utf8_lossy(&request.body).contains("\"message_id\":777")
            })
    );
    wait_for_message(&after_restart_bot, "fixture answer").await;
    shutdown.notify_one();
    task.await
        .expect("service task join")
        .expect("service loop");

    let recovered = ConversationStore::new(root.path())
        .expect("conversation store")
        .load(42)
        .expect("load recovered conversation")
        .expect("recovered conversation");
    assert_eq!(recovered.session_pointer.as_deref(), Some(session.as_str()));
    assert!(!recovered.turn_active);
    assert!(recovered.follow_up_queue.is_empty());
    drop(environment);
}

async fn wait_for_sent_count(server: &LoopbackServer, count: usize) {
    wait_for(Duration::from_secs(5), || {
        server.sent_texts().len() >= count
    })
    .await;
}

fn install_private_fact(root: &Path, scope: &str, fact_id: &str) {
    let route = danso::memory::Route::new(root, scope).expect("memory route");
    danso::memory::paths::require_private_dir(&route.state_dir()).expect("memory state dir");
    let facts = route.facts_file();
    fs::write(
        &facts,
        format!(
            r#"{{"id":"{fact_id}","kind":"preference","text":"fixture private fact","privacy":"private","audience":"private"}}
"#
        ),
    )
    .expect("private fact");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&facts, fs::Permissions::from_mode(0o600))
            .expect("private fact permissions");
    }
}

/// One update that fails permanently (here: its chat's record path is a
/// directory, so `load_record` and `save_record` both fail) must not pin the
/// poll loop (#152). The loop retries it a bounded number of times, then
/// skips past it, and the chat queued behind it is answered.
#[tokio::test]
async fn a_permanently_failing_update_is_skipped_and_the_next_chat_is_answered() {
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot_redelivering();
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");
    let shutdown = Arc::new(Notify::new());
    let task = tokio::spawn(service.run_until(Arc::clone(&shutdown)));

    // A healthy turn in chat 43 first: startup recovery completes while chat
    // 42 has no record, so breaking chat 42 afterwards affects only chat 42.
    bot.deliver(update_in_chat(1, 42, 43, "first"));
    wait_for_message(&bot, "fixture answer").await;
    let records = root.path().join("conversations");
    wait_for(Duration::from_secs(5), || records.is_dir()).await;
    fs::create_dir(records.join("42.json")).expect("break chat 42's record path");

    bot.deliver(update_in_chat(2, 42, 42, "second"));
    bot.deliver(update_in_chat(3, 42, 43, "third"));

    // Chat 43 is answered again: the loop moved past update 2, and the
    // service itself survived the unreadable record (#160).
    wait_for(Duration::from_secs(10), || bot.answers_to(43) >= 2).await;
    // ...and acknowledged update 3 to the Bot API.
    wait_for(Duration::from_secs(5), || {
        bot.requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .any(|request| {
                request.path.contains("/getUpdates") && request.path.contains("offset=4")
            })
    })
    .await;
    shutdown.notify_one();
    task.await
        .expect("service task join")
        .expect("service loop");

    assert_eq!(bot.answers_to(43), 2, "both healthy prompts answered");
    assert_eq!(
        bot.sent_to(42),
        0,
        "the broken chat was skipped, not answered"
    );
    assert_eq!(provider.request_count(), 2);
    drop(environment);
}

/// A turn whose record cannot be read or written when it finishes must still
/// release the process-local active-turn slot (#151). Before, the slot kept
/// the finished turn, every later prompt was queued behind it, and only a
/// restart could free the chat.
#[tokio::test]
async fn a_finished_turn_releases_the_slot_even_when_its_record_is_unreadable() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(None);
    let release = Arc::new(AtomicBool::new(false));
    let provider = LoopbackServer::anthropic(Some(Arc::clone(&release)));
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let service = TelegramService::from_env().expect("Telegram service config");

    service
        .handle_update(update(1, 42, "first"))
        .await
        .expect("first prompt");
    wait_for(Duration::from_secs(5), || provider.request_count() >= 1).await;
    // While the turn is in flight, make its record unreadable: the store
    // refuses any mode but 0600, so both load and save fail from here on.
    let record = root.path().join("conversations/42.json");
    wait_for(Duration::from_secs(5), || record.is_file()).await;
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).expect("loosen record");
    release.store(true, Ordering::Release);
    wait_for_message(&bot, "fixture answer").await;
    // The finish path has passed once the progress message is finalised.
    wait_for_edit(&bot, "✅ Turn complete.").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).expect("restore record");

    // The chat must be free: this prompt starts a turn instead of queueing.
    service
        .handle_update(update(2, 42, "second"))
        .await
        .expect("second prompt");
    wait_for(Duration::from_secs(5), || provider.request_count() >= 2).await;
    wait_for(Duration::from_secs(5), || {
        bot.sent_texts()
            .iter()
            .filter(|text| text.as_str() == "fixture answer")
            .count()
            >= 2
    })
    .await;
    assert!(
        !bot.sent_texts()
            .iter()
            .any(|text| text.starts_with("Follow-up queued")),
        "the second prompt was queued behind a finished turn: {:?}",
        bot.sent_texts()
    );
    drop(environment);
}

/// The service resolves environment, then `config.toml`, then defaults
/// (#136). With the token, model and allowlist variables absent, the file
/// alone must start the service and authorise a user.
#[tokio::test]
async fn config_file_supplies_token_model_and_allowlist_when_the_environment_is_absent() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(Some(update(1, 7, "hello from a file-authorised user")));
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);

    // HOME is the workspace; the file lives at $HOME/.danso/config.toml.
    let danso_home = root.path().join("workspace").join(".danso");
    fs::create_dir_all(&danso_home).expect("danso home");
    let token_file = danso_home.join("telegram.token");
    fs::write(&token_file, "TEST_TOKEN\n").expect("token file");
    fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).expect("token mode");
    fs::write(
        danso_home.join("config.toml"),
        format!(
            "[telegram]\ntoken_file = \"{}\"\nallowed_user_ids = [7]\n[provider]\nmodel = \"fixture-model\"\n",
            token_file.display()
        ),
    )
    .expect("config");
    environment.remove("DANSO_TELEGRAM_BOT_TOKEN");
    environment.remove("DANSO_TELEGRAM_ALLOWED_USER_IDS");
    environment.remove("DANSO_TELEGRAM_MODEL");

    let service = TelegramService::from_env().expect("service from config.toml");
    let shutdown = Arc::new(Notify::new());
    let task = tokio::spawn(service.run_until(Arc::clone(&shutdown)));
    wait_for_message(&bot, "fixture answer").await;
    shutdown.notify_one();
    task.await
        .expect("service task join")
        .expect("service loop");
    // The token reached the Bot API path: the fixture saw /botTEST_TOKEN/…
    assert!(
        bot.requests
            .lock()
            .expect("fixture request lock")
            .iter()
            .all(|request| request.path.starts_with("/botTEST_TOKEN/"))
    );
    drop(environment);
}

/// A set-but-empty allowlist variable is deny-all even when the file names
/// users: clearing the variable is an operator's explicit choice.
#[tokio::test]
async fn an_empty_allowlist_variable_denies_despite_the_file() {
    use std::os::unix::fs::PermissionsExt;
    let _lock = environment_lock().await;
    let root = tempfile::tempdir().expect("test state");
    pin_private_mode(root.path());
    let bot = LoopbackServer::bot(Some(update(1, 7, "should be denied")));
    let provider = LoopbackServer::anthropic(None);
    let environment = Environment::new("anthropic", &bot, "fixture-model", root.path());
    environment.set_provider_base("anthropic", &provider);
    let danso_home = root.path().join("workspace").join(".danso");
    fs::create_dir_all(&danso_home).expect("danso home");
    fs::set_permissions(&danso_home, fs::Permissions::from_mode(0o700)).expect("home mode");
    fs::write(
        danso_home.join("config.toml"),
        "[telegram]\nallowed_user_ids = [7]\n",
    )
    .expect("config");
    environment.set("DANSO_TELEGRAM_ALLOWED_USER_IDS", "");

    let service = TelegramService::from_env().expect("service");
    service
        .handle_update(update(1, 7, "should be denied"))
        .await
        .expect("update handled");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(provider.request_count(), 0);
    assert!(bot.sent_texts().is_empty());
    drop(environment);
}
