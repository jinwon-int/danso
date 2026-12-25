//! One-shot stdio MCP client. It runs inside the tool worker, so the executor
//! still owns resource limits, the outer deadline and descendant cleanup.
use super::config::Server;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{Receiver, RecvTimeoutError, sync_channel},
    thread::JoinHandle,
    time::{Duration, Instant},
};

const PROTOCOLS: [&str; 4] = ["2025-06-18", "2025-11-25", "2025-03-26", "2024-11-05"];
/// Bound on one JSON-RPC line; a longer one ends the call.
const LINE_LIMIT: u64 = 16 * 1024 * 1024;
const STDERR_TAIL: usize = 2048;
const LIST_PAGES: usize = 32;

pub(super) struct Client<'a> {
    server: &'a Server,
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<std::io::Result<Vec<u8>>>,
    stderr: Option<JoinHandle<Vec<u8>>>,
    deadline: Instant,
    next_id: u64,
}

impl<'a> Client<'a> {
    /// Start the server and complete the handshake.
    pub(super) fn connect(server: &'a Server) -> Result<Self> {
        let mut child = Command::new(&server.command)
            .args(&server.args)
            .envs(&server.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("MCP server could not start")?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut errors = child.stderr.take().expect("piped stderr");
        let (send, lines) = sync_channel(16);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = Vec::new();
                let read = (&mut reader).take(LINE_LIMIT).read_until(b'\n', &mut line);
                let item = match read {
                    Ok(0) => return,
                    Ok(_) if line.last() != Some(&b'\n') && line.len() as u64 == LINE_LIMIT => {
                        Err(std::io::Error::other("MCP message exceeds 16 MiB"))
                    }
                    Ok(_) => Ok(line),
                    Err(error) => Err(error),
                };
                let failed = item.is_err();
                if send.send(item).is_err() || failed {
                    return;
                }
            }
        });
        let stderr = std::thread::spawn(move || {
            let (mut tail, mut buffer) = (Vec::new(), [0; 4096]);
            while let Ok(count @ 1..) = errors.read(&mut buffer) {
                tail.extend_from_slice(&buffer[..count]);
                let excess = tail.len().saturating_sub(STDERR_TAIL);
                tail.drain(..excess);
            }
            tail
        });
        let mut client = Self {
            server,
            child,
            stdin,
            lines,
            stderr: Some(stderr),
            deadline: Instant::now() + Duration::from_secs(server.timeout_seconds),
            next_id: 0,
        };
        let hello = client.request(
            "initialize",
            json!({"protocolVersion": PROTOCOLS[0], "capabilities": {},
                   "clientInfo": {"name": "danso", "version": env!("CARGO_PKG_VERSION")}}),
        )?;
        ensure!(
            hello["protocolVersion"]
                .as_str()
                .is_some_and(|version| PROTOCOLS.contains(&version)),
            "MCP server speaks an unsupported protocol version"
        );
        client.write(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(client)
    }

    pub(super) fn list_tools(&mut self) -> Result<Vec<Value>> {
        let (mut tools, mut params) = (Vec::new(), json!({}));
        for _ in 0..LIST_PAGES {
            let mut page = self.request("tools/list", params)?;
            match page["tools"].take() {
                Value::Array(items) => tools.extend(items),
                _ => bail!("MCP server returned an invalid tool list"),
            }
            match page["nextCursor"].take() {
                Value::String(cursor) => params = json!({"cursor": cursor}),
                _ => return Ok(tools),
            }
        }
        bail!("MCP tool list exceeds {LIST_PAGES} pages")
    }

    pub(super) fn call_tool(&mut self, name: &str, arguments: &Value) -> Result<Value> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    fn write(&mut self, message: &Value) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        if self
            .stdin
            .write_all(&line)
            .and_then(|()| self.stdin.flush())
            .is_err()
        {
            return Err(self.exited());
        }
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            let line = match self.lines.recv_timeout(left) {
                Ok(line) => line?,
                Err(RecvTimeoutError::Timeout) => bail!(
                    "MCP {method} timed out after {}s; any remote effect is unknown",
                    self.server.timeout_seconds
                ),
                Err(RecvTimeoutError::Disconnected) => return Err(self.exited()),
            };
            // Some servers print banners on stdout; only JSON objects count.
            let Ok(mut message) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if message.get("method").is_some() {
                self.answer(&message)?;
            } else if message["id"] == id {
                if let Some(error) = message.get("error") {
                    let text = error["message"].as_str().unwrap_or("no message");
                    let text: String = self.server.redact(text).chars().take(2000).collect();
                    bail!("MCP {method} failed: {text}");
                }
                let result = message["result"].take();
                ensure!(
                    result.is_object(),
                    "MCP {method} returned an invalid result"
                );
                return Ok(result);
            }
        }
    }

    /// No client capability is offered, so only `ping` has a real answer.
    fn answer(&mut self, message: &Value) -> Result<()> {
        let Some(id) = message.get("id") else {
            return Ok(());
        };
        let reply = if message["method"] == "ping" {
            json!({"jsonrpc": "2.0", "id": id, "result": {}})
        } else {
            json!({"jsonrpc": "2.0", "id": id,
                   "error": {"code": -32601, "message": "method not supported"}})
        };
        self.write(&reply)
    }

    fn exited(&mut self) -> anyhow::Error {
        self.child.kill().ok();
        self.child.wait().ok();
        // A descendant can hold stderr open; never wait for one.
        let until = Instant::now() + Duration::from_millis(500);
        while self.stderr.as_ref().is_some_and(|tail| !tail.is_finished()) && Instant::now() < until
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let tail = self
            .stderr
            .take()
            .filter(JoinHandle::is_finished)
            .and_then(|tail| tail.join().ok())
            .unwrap_or_default();
        let tail = self.server.redact(&String::from_utf8_lossy(&tail));
        anyhow::anyhow!("MCP server exited early: {}", tail.trim())
    }
}

impl Drop for Client<'_> {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}
