//! The port's Unix socket: one bot at a time, one JSON line per frame.
//!
//! The responder is the server and the bot connects to it (`docs/hande.md`
//! §2.1). This module owns the socket file, admits one connection, reads
//! lines within the inbound limit and writes frames within a time limit.
//! What a frame means is `port`'s business and what to do about it is the
//! service's; nothing here runs a turn.

use super::port::{Inbound, LineError, MAX_INBOUND_LINE_BYTES, Outbound, parse_line};
use crate::channel::ensure_private_dir;
use anyhow::{Context, Result, bail, ensure};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{
        UnixListener, UnixStream,
        unix::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::mpsc,
    task::JoinHandle,
};

/// The socket's file name inside the channel's data directory.
pub const SOCKET_FILE_NAME: &str = "responder.sock";
/// How long one frame may take to leave. A bot that has stopped reading must
/// not keep the responder from finishing or shutting down.
pub(crate) const SEND_TIMEOUT: Duration = Duration::from_secs(5);

const CHANNEL_LABEL: &str = "Hande";

/// Marks the port as taken for as long as either half of a connection lives.
struct Occupied(Arc<AtomicBool>);

impl Drop for Occupied {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The listening socket. Dropping it stops accepting and removes the file.
pub(crate) struct Server {
    path: PathBuf,
    incoming: mpsc::Receiver<Connection>,
    accept: JoinHandle<()>,
}

impl Server {
    /// Bind the port inside `data_dir` (owner-only, created if missing).
    ///
    /// A socket file left by a responder that is gone is replaced. One that
    /// still answers means another responder is serving this directory, and
    /// binding is refused rather than taking the bot away from it. Must be
    /// called from within the runtime that will serve the connections.
    pub(crate) fn bind(data_dir: &Path) -> Result<Self> {
        ensure_private_dir(data_dir, CHANNEL_LABEL)?;
        let path = data_dir.join(SOCKET_FILE_NAME);
        clear_stale_socket(&path)?;
        let listener = UnixListener::bind(&path)
            .with_context(|| format!("bind Hande responder socket: {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .context("restrict Hande responder socket to its owner")?;
        }
        let (sender, incoming) = mpsc::channel(1);
        let accept = tokio::spawn(accept_loop(listener, sender));
        Ok(Self {
            path,
            incoming,
            accept,
        })
    }

    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The next bot connection. While one is alive every other connection is
    /// closed as it arrives, so this waits until the current one is dropped.
    pub(crate) async fn next_connection(&mut self) -> Option<Connection> {
        self.incoming.recv().await
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.accept.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Remove a socket file nobody answers on. Anything else at that path — a
/// regular file, a symlink, a socket with a live listener — is an error.
fn clear_stale_socket(path: &Path) -> Result<()> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error).context("inspect Hande responder socket path"),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        ensure!(
            metadata.file_type().is_socket(),
            "Hande responder socket path exists and is not a socket"
        );
    }
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        bail!("Hande responder socket is already served; refusing to start a second responder");
    }
    std::fs::remove_file(path).context("remove stale Hande responder socket")
}

async fn accept_loop(listener: UnixListener, sender: mpsc::Sender<Connection>) {
    let occupied = Arc::new(AtomicBool::new(false));
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(_) => {
                eprintln!("hande: accepting a connection failed; retrying");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        if !same_user(&stream) {
            eprintln!("hande: connection from another user refused");
            continue;
        }
        // One bot per responder. The connection that is already here keeps
        // its turn; the newcomer is closed by dropping it.
        if occupied.swap(true, Ordering::AcqRel) {
            eprintln!("hande: second connection refused while one is connected");
            continue;
        }
        let guard = Arc::new(Occupied(Arc::clone(&occupied)));
        let (read, write) = stream.into_split();
        let connection = Connection {
            reader: FrameReader {
                half: read,
                buffer: Vec::new(),
                over: false,
                _occupied: Arc::clone(&guard),
            },
            writer: FrameWriter {
                half: write,
                broken: false,
                _occupied: guard,
            },
        };
        if sender.send(connection).await.is_err() {
            return;
        }
    }
}

/// The socket's file mode already limits who can connect; this is the
/// second check, on the connected peer itself.
fn same_user(stream: &UnixStream) -> bool {
    stream
        .peer_cred()
        .is_ok_and(|peer| peer.uid() == unsafe { libc::geteuid() })
}

/// One bot connection, as its two halves.
pub(crate) struct Connection {
    pub(crate) reader: FrameReader,
    pub(crate) writer: FrameWriter,
}

/// What reading produced.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Received {
    Frame(Inbound),
    /// A line that cannot be answered. The connection is over: drop it.
    Unreadable(LineError),
    /// The bot went away, or an unreadable line already ended the connection.
    Closed,
}

pub(crate) struct FrameReader {
    half: OwnedReadHalf,
    buffer: Vec<u8>,
    over: bool,
    _occupied: Arc<Occupied>,
}

impl FrameReader {
    /// The next frame. Never buffers more than one line's worth of bytes
    /// while it waits for a newline.
    pub(crate) async fn next(&mut self) -> Received {
        if self.over {
            return Received::Closed;
        }
        loop {
            if let Some(end) = self.buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                return match parse_line(&line) {
                    Ok(frame) => Received::Frame(frame),
                    Err(error) => {
                        self.over = true;
                        Received::Unreadable(error)
                    }
                };
            }
            // No newline within the limit: the line is too long whatever
            // follows.
            if self.buffer.len() >= MAX_INBOUND_LINE_BYTES {
                self.over = true;
                return Received::Unreadable(LineError::TooLong);
            }
            let mut chunk = [0_u8; 8192];
            match self.half.read(&mut chunk).await {
                Ok(0) | Err(_) => {
                    self.over = true;
                    return Received::Closed;
                }
                Ok(read) => self.buffer.extend_from_slice(&chunk[..read]),
            }
        }
    }
}

/// Why a frame was not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SendError {
    /// The frame does not fit one outbound line. Nothing was written and the
    /// connection is still usable.
    TooLong,
    /// The bot is gone or stopped reading. The connection is over: drop it.
    Closed,
}

pub(crate) struct FrameWriter {
    half: OwnedWriteHalf,
    broken: bool,
    _occupied: Arc<Occupied>,
}

impl FrameWriter {
    pub(crate) async fn send(&mut self, frame: &Outbound) -> Result<(), SendError> {
        self.send_within(frame, SEND_TIMEOUT).await
    }

    /// Write one frame, giving up after `limit`. A write that timed out may
    /// have left half a line behind, so the connection is unusable after it.
    pub(crate) async fn send_within(
        &mut self,
        frame: &Outbound,
        limit: Duration,
    ) -> Result<(), SendError> {
        if self.broken {
            return Err(SendError::Closed);
        }
        let line = frame.to_line().map_err(|_| SendError::TooLong)?;
        match tokio::time::timeout(limit, self.half.write_all(line.as_bytes())).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(_)) | Err(_) => {
                self.broken = true;
                Err(SendError::Closed)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hande::port::{Rejection, TurnId};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, BufReader};

    const TURN: &str =
        r#"{"type":"turn","turn_id":"t-1","prompt":"hi","sender":"@owner-pc:hande"}"#;

    fn turn_id(value: &str) -> TurnId {
        TurnId::parse(value).expect("turn id")
    }

    /// A data directory as the service requires it: owner-only. The mode a
    /// fresh temporary directory gets depends on the umask, so set it.
    fn data_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("data dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        dir
    }

    async fn connect(server: &Server) -> UnixStream {
        UnixStream::connect(server.path()).await.expect("connect")
    }

    async fn connection(server: &mut Server) -> Connection {
        tokio::time::timeout(Duration::from_secs(5), server.next_connection())
            .await
            .expect("a connection in time")
            .expect("server alive")
    }

    /// Reading at end-of-stream returns zero bytes: the peer closed.
    async fn closed_by_peer(stream: &mut UnixStream) -> bool {
        let mut byte = [0_u8; 1];
        matches!(
            tokio::time::timeout(Duration::from_secs(5), stream.read(&mut byte)).await,
            Ok(Ok(0)) | Ok(Err(_))
        )
    }

    #[tokio::test]
    async fn frames_flow_both_ways_one_line_each() {
        let dir = data_dir();
        let mut server = Server::bind(dir.path()).expect("bind");
        let mut bot = connect(&server).await;
        let Connection {
            mut reader,
            mut writer,
        } = connection(&mut server).await;

        bot.write_all(format!("{TURN}\n").as_bytes())
            .await
            .expect("write turn");
        let Received::Frame(Inbound::Turn(turn)) = reader.next().await else {
            panic!("a turn");
        };
        assert_eq!(turn.turn_id.as_str(), "t-1");

        writer
            .send(&Outbound::Session {
                turn_id: turn_id("t-1"),
                session_id: "s1".to_string(),
            })
            .await
            .expect("send");
        let mut lines = BufReader::new(&mut bot).lines();
        let line = lines.next_line().await.expect("read").expect("a line");
        assert_eq!(
            serde_json::from_str::<Value>(&line).expect("json"),
            json!({"type": "session", "turn_id": "t-1", "session_id": "s1"})
        );
    }

    #[tokio::test]
    async fn lines_are_split_on_newlines_however_the_bytes_arrive() {
        let dir = data_dir();
        let mut server = Server::bind(dir.path()).expect("bind");
        let mut bot = connect(&server).await;
        let mut reader = connection(&mut server).await.reader;

        // Two frames in one write, then one frame in two writes.
        let cancel = r#"{"type":"cancel","turn_id":"t-1"}"#;
        bot.write_all(format!("{TURN}\n{cancel}\n").as_bytes())
            .await
            .expect("write");
        assert!(matches!(
            reader.next().await,
            Received::Frame(Inbound::Turn(_))
        ));
        assert_eq!(
            reader.next().await,
            Received::Frame(Inbound::Cancel {
                turn_id: Some(turn_id("t-1"))
            })
        );
        let (head, tail) = cancel.split_at(10);
        bot.write_all(head.as_bytes()).await.expect("write head");
        bot.flush().await.expect("flush");
        tokio::time::sleep(Duration::from_millis(20)).await;
        bot.write_all(format!("{tail}\n").as_bytes())
            .await
            .expect("write tail");
        assert!(matches!(
            reader.next().await,
            Received::Frame(Inbound::Cancel { .. })
        ));
        // A frame that is read but not acted on does not end the connection.
        bot.write_all(b"{\"type\":\"mystery\"}\n")
            .await
            .expect("write");
        assert_eq!(
            reader.next().await,
            Received::Frame(Inbound::Rejected {
                turn_id: None,
                rejection: Rejection::UnknownCommand
            })
        );
        drop(bot);
        assert_eq!(reader.next().await, Received::Closed);
    }

    #[tokio::test]
    async fn an_unreadable_line_ends_the_connection() {
        let dir = data_dir();
        let mut server = Server::bind(dir.path()).expect("bind");

        let mut bot = connect(&server).await;
        let mut reader = connection(&mut server).await.reader;
        bot.write_all(b"not json\n").await.expect("write");
        assert_eq!(
            reader.next().await,
            Received::Unreadable(LineError::NotJson)
        );
        // Nothing after it is read, even a well-formed frame.
        bot.write_all(format!("{TURN}\n").as_bytes())
            .await
            .expect("write");
        assert_eq!(reader.next().await, Received::Closed);
        drop(reader);
        drop(bot);

        // A line with no newline inside the limit is too long; the reader
        // stops before buffering the rest.
        let mut bot = connect(&server).await;
        let mut reader = connection(&mut server).await.reader;
        let flood = vec![b'x'; MAX_INBOUND_LINE_BYTES + 4096];
        let writing = tokio::spawn(async move {
            let _ = bot.write_all(&flood).await;
            bot
        });
        assert_eq!(
            reader.next().await,
            Received::Unreadable(LineError::TooLong)
        );
        assert!(reader.buffer.len() <= MAX_INBOUND_LINE_BYTES + 8192);
        drop(reader);
        let _ = writing.await;
    }

    #[tokio::test]
    async fn a_second_connection_is_closed_while_the_first_is_alive() {
        let dir = data_dir();
        let mut server = Server::bind(dir.path()).expect("bind");
        let mut first = connect(&server).await;
        let mut held = connection(&mut server).await;

        let mut second = connect(&server).await;
        assert!(closed_by_peer(&mut second).await, "the newcomer is refused");
        // The first connection is untouched.
        first
            .write_all(format!("{TURN}\n").as_bytes())
            .await
            .expect("write");
        assert!(matches!(
            held.reader.next().await,
            Received::Frame(Inbound::Turn(_))
        ));

        // Once both halves are gone the port is free again.
        drop(held);
        drop(first);
        let mut third = connect(&server).await;
        let mut next = connection(&mut server).await;
        third
            .write_all(format!("{TURN}\n").as_bytes())
            .await
            .expect("write");
        assert!(matches!(
            next.reader.next().await,
            Received::Frame(Inbound::Turn(_))
        ));
    }

    #[tokio::test]
    async fn sending_to_a_bot_that_is_gone_or_not_reading_ends_the_connection() {
        let dir = data_dir();
        let mut server = Server::bind(dir.path()).expect("bind");
        let status = |bytes: usize| Outbound::Status {
            turn_id: turn_id("t-1"),
            text: "x".repeat(bytes),
        };

        // Not reading: the socket buffer fills and the write times out.
        let bot = connect(&server).await;
        let mut writer = connection(&mut server).await.writer;
        let mut outcome = Ok(());
        for _ in 0..64 {
            outcome = writer
                .send_within(&status(256 * 1024), Duration::from_millis(50))
                .await;
            if outcome.is_err() {
                break;
            }
        }
        assert_eq!(outcome, Err(SendError::Closed));
        // A torn line may be on the wire: nothing more is written.
        assert_eq!(writer.send(&status(1)).await, Err(SendError::Closed));
        drop(writer);
        drop(bot);

        // Too long for one line: refused before writing, connection intact.
        let mut bot = connect(&server).await;
        let mut writer = connection(&mut server).await.writer;
        assert_eq!(
            writer.send(&status(600 * 1024)).await,
            Err(SendError::TooLong)
        );
        writer.send(&status(1)).await.expect("still usable");
        let mut lines = BufReader::new(&mut bot).lines();
        assert!(lines.next_line().await.expect("read").is_some());
        drop(lines);

        // Gone: the write fails.
        drop(bot);
        let mut outcome = Ok(());
        for _ in 0..8 {
            outcome = writer.send(&status(1)).await;
            if outcome.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(outcome, Err(SendError::Closed));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_socket_is_owner_only_and_never_shared_between_two_responders() {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let dir = data_dir();
        let server = Server::bind(dir.path()).expect("bind");
        let metadata = std::fs::symlink_metadata(server.path()).expect("socket file");
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);

        // A live responder is not displaced.
        let second = Server::bind(dir.path()).err().expect("refused");
        assert!(second.to_string().contains("already served"), "{second}");
        assert!(server.path().exists(), "the live socket is left alone");

        // Dropping the server removes the file; a stale file is replaced.
        let path = server.path().to_path_buf();
        drop(server);
        assert!(!path.exists());
        drop(std::os::unix::net::UnixListener::bind(&path).expect("leave a stale socket"));
        assert!(path.exists(), "a dead listener leaves its file behind");
        let again = Server::bind(dir.path()).expect("stale socket replaced");
        drop(again);

        // Anything that is not a socket is never removed.
        std::fs::write(&path, b"not a socket").expect("regular file");
        assert!(Server::bind(dir.path()).is_err());
        assert_eq!(std::fs::read(&path).expect("still there"), b"not a socket");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_data_directory_must_be_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("data dir");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755))
            .expect("open up the directory");
        assert!(Server::bind(dir.path()).is_err());
        assert!(!dir.path().join(SOCKET_FILE_NAME).exists());
    }
}
