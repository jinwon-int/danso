//! The Hande service: one bot connection at a time, one turn at a time
//! (`docs/hande.md` §4, §5).
//!
//! A `turn` is admitted, answered at once if it is a command, and otherwise
//! run on the shared channel runner. While it runs the bot gets a status
//! line; when it ends it gets exactly one `result`. The bot owns the room
//! cursor and the queue of waiting messages, so there is neither here: a
//! second `turn` while one runs is `rejected busy`.
//!
//! How a failure is reported is decision 7 of the design. An ordinary
//! failure — the provider erred, the turn could not start — is a normal
//! answer saying so, because the responder is fine and the bot's queue
//! should carry on. `uncertain` is kept for the two cases the contract means
//! by it: the bot's own `cancel` landed, or a turn would not stop when told
//! to, after which this responder cannot be trusted and the service ends.

use super::{
    HandeConfig,
    access::Access,
    port::{Inbound, Outbound, Rejection, Turn, TurnId, Uncertain},
    reply::split_reply,
    server::{Connection, FrameWriter, Received, SendError, Server},
    store::{ConversationRecord, ConversationStore},
};
use crate::{
    channel::{
        commands::{
            CommandInput, CommandKind, DISTILL_USAGE, HISTORY_USAGE, MEMORY_PROMOTE_USAGE,
            RESUME_USAGE, distill_reply, format_usage, history_reply, memory_promote_reply,
            parse_command, valid_distill_id,
        },
        conversation::{ConversationKey, ConversationState, Conversations},
        ensure_private_dir,
        runner::{InProcessRunner, ProgressEvent, TurnControls, TurnOutcome},
        settings::{RunSettings, validate_effort, validate_model},
        turn::{self, ActiveTurn, format_progress},
    },
    memory::MemoryMode,
    settings::Layered,
};
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use std::{
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::sync::{Notify, mpsc, oneshot};

const CHANNEL_LABEL: &str = "Hande";
const JOURNALS_DIR: &str = "journals";
/// How long a turn may take to stop once it has been told to.
const STOP_GRACE: Duration = Duration::from_secs(30);

const TURN_FAILED: &str =
    "Turn failed. The journal was retained and no automatic replay was performed.";
const TURN_NOT_STARTED: &str = "Turn could not start. Nothing was run.";
const LONG_TASKS_UNAVAILABLE: &str = "Long tasks are not available on this channel.";

/// `danso hande` takes no flags. Everything comes from the environment and
/// the shared run settings, so the service cannot drift from a normal run.
#[derive(Debug, Parser)]
#[command(
    name = "danso hande",
    about = "Serve the Hande responder port using environment configuration"
)]
pub struct HandeArgs {}

type HandeTurn = ActiveTurn<TurnId>;
type HandeState = ConversationState<TurnId>;
type PreparedTurn = turn::PreparedTurn<TurnId>;

struct ServiceInner {
    data_dir: PathBuf,
    access: Access,
    store: ConversationStore,
    settings: RunSettings,
    runner: Arc<InProcessRunner>,
    conversations: Conversations<TurnId>,
}

/// One responder for one data directory.
#[derive(Clone)]
pub struct HandeService {
    inner: Arc<ServiceInner>,
}

/// The turn that is running on the current connection.
struct Running {
    turn_id: TurnId,
    key: ConversationKey,
    state: Arc<HandeState>,
    active: Arc<HandeTurn>,
    session_id: String,
    receiver: oneshot::Receiver<Result<TurnOutcome>>,
    progress: mpsc::UnboundedReceiver<ProgressEvent>,
    progress_closed: bool,
    last_tool: Option<(String, u64)>,
    heartbeat: Option<tokio::time::Interval>,
    /// Set when the turn was told to stop: it must have settled by then.
    stop_deadline: Option<tokio::time::Instant>,
}

/// What admitting a `turn` led to.
enum Admission {
    /// A command: answered without running a turn.
    Reply {
        text: String,
        session_id: String,
    },
    Start(PreparedTurn),
}

/// How a turn ended, for the bot.
enum Settled {
    Answer(String),
    Failed,
    Cancelled,
}

enum TurnEvent {
    Finished(Result<TurnOutcome>),
    Tool(String, u64),
    ProgressClosed,
    Heartbeat,
    StopOverdue,
}

/// Why serving a connection ended.
enum Served {
    Disconnected,
    Shutdown,
}

impl HandeService {
    pub fn from_env() -> Result<Self> {
        let layered = Layered::load()?;
        let config = HandeConfig::from_env()?;
        let settings = RunSettings::resolve(&layered, CHANNEL_LABEL)?;
        Self::from_config(config, settings)
    }

    fn from_config(config: HandeConfig, settings: RunSettings) -> Result<Self> {
        // Every conversation of this service shares the one memory scope of
        // the run settings. With memory on, a second actor would read and
        // write the first one's memory, so there must be exactly one.
        ensure!(
            matches!(settings.memory_mode, MemoryMode::Off) || config.access.actor_count() == 1,
            "Hande memory needs exactly one allowed actor: all conversations share one memory scope"
        );
        let store = ConversationStore::new(&config.data_dir)?;
        let journals = config.data_dir.join(JOURNALS_DIR);
        ensure_private_dir(&journals, CHANNEL_LABEL)?;
        let runner = Arc::new(InProcessRunner::new(
            journals,
            settings.clone(),
            CHANNEL_LABEL,
        )?);
        let service = Self {
            inner: Arc::new(ServiceInner {
                data_dir: config.data_dir,
                access: config.access,
                store,
                settings,
                runner,
                conversations: Conversations::new(),
            }),
        };
        service.recover()?;
        Ok(service)
    }

    /// A turn that was admitted when the previous process ended did not
    /// finish. Its journal stays and is not replayed; the bot has already
    /// told the room, so only the marker is cleared here.
    fn recover(&self) -> Result<()> {
        for mut record in self.inner.store.load_all()? {
            if record.turn_active {
                record.clear_turn_active();
                self.inner.store.save(&record)?;
            }
        }
        Ok(())
    }

    /// Serve until the process is stopped.
    pub async fn run(self) -> Result<()> {
        self.run_loop(None).await
    }

    /// Serve until `shutdown` is notified. A turn in flight is told to stop
    /// and waited for before this returns.
    pub async fn run_until(self, shutdown: Arc<Notify>) -> Result<()> {
        self.run_loop(Some(shutdown)).await
    }

    async fn run_loop(self, shutdown: Option<Arc<Notify>>) -> Result<()> {
        let mut server = Server::bind(&self.inner.data_dir)?;
        loop {
            let connection = tokio::select! {
                _ = wait_for_shutdown(&shutdown) => return Ok(()),
                connection = server.next_connection() => {
                    connection.context("Hande responder socket stopped accepting")?
                }
            };
            if let Served::Shutdown = self.serve(connection, &shutdown).await? {
                return Ok(());
            }
        }
    }

    /// Serve one bot connection until it ends. An error means this
    /// responder can no longer be trusted and the service must end.
    async fn serve(
        &self,
        connection: Connection,
        shutdown: &Option<Arc<Notify>>,
    ) -> Result<Served> {
        let Connection {
            mut reader,
            mut writer,
        } = connection;
        let mut running: Option<Running> = None;
        let served = loop {
            tokio::select! {
                _ = wait_for_shutdown(shutdown) => break Served::Shutdown,
                received = reader.next() => {
                    let frame = match received {
                        Received::Frame(frame) => frame,
                        Received::Unreadable(_) => {
                            eprintln!("hande: unreadable frame; closing the connection");
                            break Served::Disconnected;
                        }
                        Received::Closed => break Served::Disconnected,
                    };
                    let sent = match frame {
                        Inbound::Turn(turn) => self.on_turn(turn, &mut running, &mut writer).await,
                        Inbound::Cancel { turn_id } => {
                            on_cancel(turn_id, &mut running, &mut writer).await
                        }
                        Inbound::Rejected { turn_id, rejection } => {
                            writer.send(&Outbound::Rejected { turn_id, rejection }).await
                        }
                    };
                    if sent.is_err() {
                        break Served::Disconnected;
                    }
                }
                event = next_turn_event(&mut running) => {
                    let sent = match event {
                        TurnEvent::Tool(name, seconds) => {
                            let turn = running.as_mut().expect("a tool event has a turn");
                            turn.last_tool = Some((name, seconds));
                            writer.send(&status(turn)).await
                        }
                        TurnEvent::Heartbeat => {
                            writer.send(&status(running.as_ref().expect("a heartbeat has a turn"))).await
                        }
                        TurnEvent::ProgressClosed => {
                            running.as_mut().expect("progress has a turn").progress_closed = true;
                            Ok(())
                        }
                        TurnEvent::Finished(result) => {
                            let turn = running.take().expect("a result has a turn");
                            let settled = self.settle(&turn, result);
                            send_settled(&mut writer, &turn, settled).await
                        }
                        TurnEvent::StopOverdue => {
                            let turn = running.take().expect("a deadline has a turn");
                            let _ = writer
                                .send(&Outbound::Uncertain {
                                    turn_id: turn.turn_id.clone(),
                                    reason: Uncertain::Error,
                                    session_id: Some(turn.session_id.clone()),
                                })
                                .await;
                            bail!("Hande turn did not stop when told to");
                        }
                    };
                    if sent.is_err() {
                        break Served::Disconnected;
                    }
                }
            }
        };
        // The bot is gone (or the service is stopping): nobody is left to
        // answer, so the turn is stopped. Its journal stays; no replay.
        // The connection is let go first, so a bot that reconnects while the
        // turn is still stopping is taken, not refused; its frames wait
        // until this one has been cleaned up.
        drop(reader);
        drop(writer);
        if let Some(mut turn) = running.take() {
            turn.active.interrupt();
            match tokio::time::timeout(STOP_GRACE, &mut turn.receiver).await {
                Ok(result) => {
                    let result =
                        result.unwrap_or_else(|_| Err(anyhow::anyhow!("turn result unavailable")));
                    let _ = self.settle(&turn, result);
                }
                Err(_) => bail!("Hande turn did not stop when its connection ended"),
            }
        }
        Ok(served)
    }

    async fn on_turn(
        &self,
        turn: Turn,
        running: &mut Option<Running>,
        writer: &mut FrameWriter,
    ) -> Result<(), SendError> {
        let turn_id = turn.turn_id.clone();
        let rejected = |rejection| Outbound::Rejected {
            turn_id: Some(turn_id.clone()),
            rejection,
        };
        if running.is_some() {
            return writer.send(&rejected(Rejection::Busy)).await;
        }
        let admitted = match self.inner.access.admit(&turn) {
            Ok(admitted) => admitted,
            Err(rejection) => return writer.send(&rejected(rejection)).await,
        };
        let state = self.inner.conversations.state(admitted.key.clone());
        let prepared = match self.admit(&state, &admitted.key, &turn) {
            Ok(Admission::Reply { text, session_id }) => {
                return send_answer(writer, &turn_id, &session_id, &text).await;
            }
            Ok(Admission::Start(prepared)) => prepared,
            Err(_) => {
                eprintln!("hande: turn admission failed");
                return send_answer(writer, &turn_id, "", TURN_NOT_STARTED).await;
            }
        };
        let session_id = prepared.session_id.clone();
        let active = Arc::clone(&prepared.active);
        let settled = Arc::clone(&prepared.active);
        let controls = TurnControls {
            cancel: Arc::clone(&prepared.active.cancel),
            pause_requested: Arc::clone(&prepared.active.pause_requested),
            cancellation_reason: Arc::clone(&prepared.active.cancellation_reason),
            on_settled: Box::new(move || settled.completed.store(true, Ordering::Release)),
        };
        let handle = match self.inner.runner.start_turn(
            controls,
            prepared.session_id,
            prepared.model,
            prepared.effort,
            prepared.prompt,
            None,
        ) {
            Ok(handle) => handle,
            Err(_) => {
                eprintln!("hande: turn could not start");
                self.abandon(&state, &admitted.key, &active);
                return send_answer(writer, &turn_id, &session_id, TURN_NOT_STARTED).await;
            }
        };
        let heartbeat = self.inner.settings.heartbeat_seconds;
        let turn = running.insert(Running {
            turn_id: turn_id.clone(),
            key: admitted.key,
            state,
            active,
            session_id: session_id.clone(),
            receiver: handle.receiver,
            progress: handle.progress,
            progress_closed: false,
            last_tool: None,
            heartbeat: (heartbeat > 0).then(|| {
                tokio::time::interval_at(
                    tokio::time::Instant::now() + Duration::from_secs(heartbeat),
                    Duration::from_secs(heartbeat),
                )
            }),
            stop_deadline: None,
        });
        writer
            .send(&Outbound::Session {
                turn_id,
                session_id,
            })
            .await?;
        writer.send(&status(turn)).await
    }

    /// Read the conversation's record and either answer a command or take
    /// the conversation's slot for a turn. Runs under the record lock and
    /// never awaits.
    fn admit(
        &self,
        state: &Arc<HandeState>,
        key: &ConversationKey,
        turn: &Turn,
    ) -> Result<Admission> {
        let _record = state.record.lock().expect("Hande record lock");
        let mut record = self.inner.store.load_or_new(key)?;
        if let Some(command) = parse_command(&turn.prompt) {
            let text = self.command_reply(&mut record, command)?;
            self.inner.store.save(&record)?;
            return Ok(Admission::Reply {
                text,
                session_id: record.session_pointer.unwrap_or_default(),
            });
        }
        let prepared = turn::prepare_turn(
            &self.inner.runner,
            &self.inner.settings,
            state,
            &mut record,
            turn.prompt.clone(),
            None,
            turn.turn_id.clone(),
        )?;
        if let Err(error) = self.inner.store.save(&record) {
            // The turn will never run: it must not keep the slot.
            state.release_if_current(&prepared.active);
            return Err(error);
        }
        Ok(Admission::Start(prepared))
    }

    /// A prepared turn that never started: give the slot back and clear the
    /// record's marker.
    fn abandon(&self, state: &Arc<HandeState>, key: &ConversationKey, active: &Arc<HandeTurn>) {
        let _record = state.record.lock().expect("Hande record lock");
        state.release_if_current(active);
        match self.inner.store.load_or_new(key) {
            Ok(mut record) => {
                record.clear_turn_active();
                if self.inner.store.save(&record).is_err() {
                    eprintln!("hande: conversation record could not be saved");
                }
            }
            Err(_) => eprintln!("hande: conversation record could not be read"),
        }
    }

    /// Record how the turn ended and give its slot back. Bookkeeping that
    /// fails is reported and does not change what the bot is told.
    fn settle(&self, turn: &Running, result: Result<TurnOutcome>) -> Settled {
        let cancelled = turn.active.cancelled.load(Ordering::Acquire);
        let (settled, usage) = match result {
            _ if cancelled => (Settled::Cancelled, None),
            Ok(TurnOutcome {
                text: Some(text),
                usage,
                ..
            }) => (Settled::Answer(text), Some(usage)),
            Ok(_) | Err(_) => (Settled::Failed, None),
        };
        let _record = turn.state.record.lock().expect("Hande record lock");
        match self.inner.store.load_or_new(&turn.key) {
            Ok(mut record) => {
                // Usage belongs to the session the turn ran on; `/new`
                // cannot run meanwhile, but a record replaced on disk could
                // point elsewhere.
                if let Some(usage) = usage
                    && record.session_pointer.as_deref() == Some(turn.session_id.as_str())
                    && record.record_usage(usage).is_err()
                {
                    eprintln!("hande: usage could not be recorded");
                }
                record.clear_turn_active();
                if self.inner.store.save(&record).is_err() {
                    eprintln!("hande: conversation record could not be saved");
                }
            }
            Err(_) => eprintln!("hande: conversation record could not be read"),
        }
        turn.state.release_if_current(&turn.active);
        settled
    }

    /// Answer a command against the conversation's record. Commands arrive
    /// as ordinary turns, so none is running when one is read.
    fn command_reply(
        &self,
        record: &mut ConversationRecord,
        command: CommandInput,
    ) -> Result<String> {
        let settings = &self.inner.settings;
        let runner = &self.inner.runner;
        let reply = match command.kind {
            CommandKind::Start => {
                if command.invalid_shape {
                    "Usage: /start".to_string()
                } else {
                    "Hello! You are authorized to use this Danso responder. \
                     Send text for one turn, or use /new, /model, /effort, /usage, \
                     /distill, /memory_promote, /resume, and /history."
                        .to_string()
                }
            }
            CommandKind::New => {
                if command.invalid_shape {
                    "Usage: /new".to_string()
                } else {
                    record.remember_current_session();
                    record.session_pointer = Some(runner.new_session()?);
                    "Started a new Danso session.".to_string()
                }
            }
            // The bot turns `/stop` into a `cancel` frame; as text it can
            // only arrive when nothing is running.
            CommandKind::Stop => {
                if command.invalid_shape {
                    "Usage: /stop".to_string()
                } else {
                    "No turn is currently running.".to_string()
                }
            }
            CommandKind::Model => {
                if command.invalid_shape {
                    "Usage: /model [model-name]".to_string()
                } else if let Some(model) = command.argument {
                    match validate_model(&model, CHANNEL_LABEL) {
                        Ok(()) => {
                            record.provider = Some(settings.provider.clone());
                            record.model = Some(model.clone());
                            format!("Model set to {model}.")
                        }
                        Err(_) => "Model must be one non-whitespace token of at most 4096 bytes."
                            .to_string(),
                    }
                } else {
                    format!(
                        "Current model: {}",
                        record.effective_model(&settings.default_model)
                    )
                }
            }
            CommandKind::Effort => {
                if command.invalid_shape {
                    "Usage: /effort [none|minimal|low|medium|high|xhigh|max|default]".to_string()
                } else if let Some(argument) = command.argument {
                    let effort = argument.to_ascii_lowercase();
                    if effort == "default" {
                        record.provider = Some(settings.provider.clone());
                        record.effort = None;
                        "Reasoning effort reset to the service default.".to_string()
                    } else {
                        match validate_effort(Some(&effort), &settings.provider, CHANNEL_LABEL) {
                            Ok(()) => {
                                record.provider = Some(settings.provider.clone());
                                record.effort = Some(effort.clone());
                                format!("Reasoning effort set to {effort}.")
                            }
                            Err(_) => {
                                "That reasoning effort is not supported by the configured provider."
                                    .to_string()
                            }
                        }
                    }
                } else {
                    let effort = record
                        .effective_effort(settings.default_effort.as_deref())
                        .unwrap_or("default");
                    format!("Current reasoning effort: {effort}.")
                }
            }
            CommandKind::Usage => {
                if command.invalid_shape {
                    "Usage: /usage".to_string()
                } else {
                    format_usage(record.last_turn_usage.as_ref(), &record.usage)
                }
            }
            // A pause could not reach a running task: the bot holds messages
            // until the turn ends (`docs/hande.md` §5.2).
            CommandKind::Task | CommandKind::TaskPause | CommandKind::TaskResume => {
                LONG_TASKS_UNAVAILABLE.to_string()
            }
            CommandKind::Distill => {
                if command.invalid_shape {
                    DISTILL_USAGE.to_string()
                } else {
                    distill_reply(runner, settings, record.session_pointer.as_deref())
                }
            }
            CommandKind::MemoryPromote => {
                if command.invalid_shape
                    || command
                        .argument
                        .as_deref()
                        .is_none_or(|fact| !valid_distill_id(fact))
                {
                    MEMORY_PROMOTE_USAGE.to_string()
                } else if !settings.memory_scope.starts_with("private-") {
                    "Memory promotion requires a private memory scope.".to_string()
                } else {
                    memory_promote_reply(
                        settings,
                        command.argument.as_deref().expect("validated fact id"),
                    )
                }
            }
            CommandKind::Resume => {
                if command.invalid_shape {
                    RESUME_USAGE.to_string()
                } else if record.previous_sessions.is_empty() {
                    "No previous session is available.".to_string()
                } else if runner
                    .require_session_file(&record.previous_sessions[0])
                    .is_err()
                {
                    "The previous session is unavailable.".to_string()
                } else {
                    let _ = record.swap_previous_session();
                    "Resumed the previous Danso session.".to_string()
                }
            }
            CommandKind::History => {
                if command.invalid_shape {
                    HISTORY_USAGE.to_string()
                } else {
                    history_reply(
                        runner,
                        record.session_pointer.as_deref(),
                        &record.previous_sessions,
                        false,
                        record.turn_active,
                    )
                }
            }
            CommandKind::Unknown => "Unknown command. Use /start, /new, /model, /effort, /usage, \
                 /distill, /memory_promote, /resume, or /history."
                .to_string(),
        };
        Ok(reply)
    }
}

/// `cancel`: stop the running turn if the frame names it. The turn's
/// `result` follows when it has actually stopped.
async fn on_cancel(
    turn_id: Option<TurnId>,
    running: &mut Option<Running>,
    writer: &mut FrameWriter,
) -> Result<(), SendError> {
    let accepted = match running.as_mut() {
        Some(turn) if turn_id.as_ref() == Some(&turn.turn_id) => {
            turn.active.interrupt();
            turn.stop_deadline
                .get_or_insert_with(|| tokio::time::Instant::now() + STOP_GRACE);
            true
        }
        _ => false,
    };
    writer.send(&Outbound::Control { turn_id, accepted }).await
}

/// The next thing the running turn does. Pending forever when none runs.
async fn next_turn_event(running: &mut Option<Running>) -> TurnEvent {
    let Some(turn) = running.as_mut() else {
        return std::future::pending().await;
    };
    tokio::select! {
        result = &mut turn.receiver => TurnEvent::Finished(
            result.unwrap_or_else(|_| Err(anyhow::anyhow!("turn result unavailable"))),
        ),
        event = turn.progress.recv(), if !turn.progress_closed => match event {
            Some(ProgressEvent::ToolFinished { name, elapsed_seconds }) => {
                TurnEvent::Tool(name, elapsed_seconds)
            }
            None => TurnEvent::ProgressClosed,
        },
        _ = wait_for_heartbeat(&mut turn.heartbeat) => TurnEvent::Heartbeat,
        _ = wait_for_deadline(turn.stop_deadline) => TurnEvent::StopOverdue,
    }
}

fn status(turn: &Running) -> Outbound {
    Outbound::Status {
        turn_id: turn.turn_id.clone(),
        text: format_progress(&turn.active, turn.last_tool.as_ref()),
    }
}

async fn send_settled(
    writer: &mut FrameWriter,
    turn: &Running,
    settled: Settled,
) -> Result<(), SendError> {
    match settled {
        Settled::Answer(text) => send_answer(writer, &turn.turn_id, &turn.session_id, &text).await,
        Settled::Failed => send_answer(writer, &turn.turn_id, &turn.session_id, TURN_FAILED).await,
        Settled::Cancelled => {
            writer
                .send(&Outbound::Uncertain {
                    turn_id: turn.turn_id.clone(),
                    reason: Uncertain::Cancelled,
                    session_id: Some(turn.session_id.clone()),
                })
                .await
        }
    }
}

/// One answer as the `result` that ends the turn, paged when it is longer
/// than one of the bot's messages.
async fn send_answer(
    writer: &mut FrameWriter,
    turn_id: &TurnId,
    session_id: &str,
    text: &str,
) -> Result<(), SendError> {
    let mut pages = split_reply(text);
    let total = pages.len();
    let last = pages.pop().unwrap_or_default();
    for (index, page) in pages.into_iter().enumerate() {
        writer
            .send(&Outbound::Part {
                turn_id: turn_id.clone(),
                text: page,
                part: index + 1,
                parts: total,
            })
            .await?;
    }
    writer
        .send(&Outbound::Complete {
            turn_id: turn_id.clone(),
            text: last,
            session_id: session_id.to_string(),
            parts: (total > 1).then_some(total),
        })
        .await
}

async fn wait_for_shutdown(shutdown: &Option<Arc<Notify>>) {
    match shutdown {
        Some(shutdown) => shutdown.notified().await,
        None => std::future::pending().await,
    }
}

async fn wait_for_heartbeat(interval: &mut Option<tokio::time::Interval>) {
    match interval.as_mut() {
        Some(interval) => {
            interval.tick().await;
        }
        None => std::future::pending().await,
    }
}

async fn wait_for_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Build the service from the environment and serve in this process.
pub fn run() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("could not start Hande service runtime")?;
    runtime.block_on(async {
        // Binding needs the runtime, so the service is built inside it.
        HandeService::from_env()?.run().await
    })
}
