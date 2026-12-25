//! `--mcp-config`: which stdio MCP servers a run may use. The file holds
//! credentials, so errors carry positions and server names, never values.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

const MAX_SERVERS: usize = 16;
const TIMEOUT_MAX_SECONDS: u64 = 900;

/// The common `mcpServers` document. No `Debug`: `env` holds credentials.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(rename = "mcpServers")]
    pub servers: BTreeMap<String, Server>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    #[serde(rename = "type", default)]
    pub transport: Transport,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Operator text shown to the model beside the server name.
    #[serde(default)]
    pub description: String,
    /// Tool names the run may see and call; omitted means every tool.
    #[serde(default)]
    pub allow: Option<Vec<String>>,
    /// Tool names withheld even when allowed.
    #[serde(default)]
    pub deny: Vec<String>,
    /// Wall time for one describe or call, including server start.
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Stdio,
}

fn default_timeout() -> u64 {
    120
}

impl Config {
    pub fn load(path: &Path, cwd: &Path) -> Result<Self> {
        Self::parse(&crate::context::private_file(path, cwd, "MCP config")?)
    }

    pub fn parse(text: &str) -> Result<Self> {
        // serde quotes offending values, which here can be a credential.
        let config: Self = serde_json::from_str(text).map_err(|error| {
            anyhow::anyhow!(
                "invalid MCP config at line {} column {}",
                error.line(),
                error.column()
            )
        })?;
        ensure!(
            (1..=MAX_SERVERS).contains(&config.servers.len()),
            "MCP config must name 1..={MAX_SERVERS} servers"
        );
        for (name, server) in &config.servers {
            ensure!(
                (1..=64).contains(&name.len())
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
                "MCP server names must be 1..=64 of [A-Za-z0-9_-]"
            );
            server
                .validate()
                .with_context(|| format!("invalid MCP server {name}"))
                .map_err(|error| anyhow::anyhow!("{error:#}"))?;
        }
        Ok(config)
    }

    pub fn server(&self, name: &str) -> Result<&Server> {
        self.servers.get(name).with_context(|| {
            let known = self.servers.keys().cloned().collect::<Vec<_>>().join(", ");
            format!("unknown MCP server; configured: {known}")
        })
    }

    /// The part one call needs, so a worker never receives another server's
    /// credentials. Unknown names keep every entry's name but no secrets.
    pub(crate) fn only(&self, name: &str) -> Self {
        let mut scoped = self.clone();
        for (key, server) in &mut scoped.servers {
            if key != name {
                server.env.clear();
                server.args.clear();
            }
        }
        scoped
    }
}

impl Server {
    fn validate(&self) -> Result<()> {
        ensure!(!self.command.trim().is_empty(), "command must not be empty");
        ensure!(
            !self.command.contains('\0') && self.args.iter().all(|arg| !arg.contains('\0')),
            "command and args must not contain NUL"
        );
        ensure!(
            self.env.iter().all(|(key, value)| !key.is_empty()
                && !key.contains(['=', '\0'])
                && !value.contains('\0')),
            "invalid env entry"
        );
        ensure!(
            self.description.len() <= 512 && !self.description.contains(char::is_control),
            "description must be one line of at most 512 bytes"
        );
        ensure!(
            (1..=TIMEOUT_MAX_SECONDS).contains(&self.timeout_seconds),
            "timeout_seconds must be 1..={TIMEOUT_MAX_SECONDS}"
        );
        Ok(())
    }

    pub fn permits(&self, tool: &str) -> bool {
        self.allow
            .as_ref()
            .is_none_or(|allow| allow.iter().any(|name| name == tool))
            && !self.deny.iter().any(|name| name == tool)
    }

    /// Mask credential-named env values a server echoes back.
    pub(crate) fn redact(&self, text: &str) -> String {
        let mut text = text.to_string();
        for (key, value) in &self.env {
            let key = key.to_ascii_uppercase();
            let secret = ["KEY", "TOKEN", "SECRET", "PASS", "AUTH", "COOKIE"]
                .iter()
                .any(|part| key.contains(part));
            if secret && value.len() >= 8 {
                text = text.replace(value.as_str(), "[REDACTED]");
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "synthetic-credential-0001";

    fn one(server: &str) -> Result<Config> {
        Config::parse(&format!(r#"{{"mcpServers":{{"s":{server}}}}}"#))
    }

    #[test]
    fn accepts_the_common_document_and_filters_tools() {
        let config = one(
            r#"{"type":"stdio","command":"node","args":["x.js"],"env":{"A_KEY":"v"},"allow":["a","b"],"deny":["b"]}"#,
        )
        .unwrap();
        let server = config.server("s").unwrap();
        assert_eq!(server.timeout_seconds, 120);
        assert!(server.permits("a"));
        assert!(!server.permits("b") && !server.permits("c"));
        assert!(
            one(r#"{"command":"node"}"#)
                .unwrap()
                .server("s")
                .unwrap()
                .permits("anything")
        );
        assert!(config.server("other").is_err());
    }

    #[test]
    fn rejects_bad_documents_without_echoing_values() {
        for server in [
            format!(r#"{{"command":"node","env":"{SECRET}"}}"#),
            format!(r#"{{"command":"node","env":{{"K":"{SECRET}\u0000"}}}}"#),
            format!(r#"{{"command":"node","{SECRET}":1}}"#),
            format!(r#"{{"type":"{SECRET}","command":"node"}}"#),
            r#"{"type":"http","command":"node"}"#.into(),
            r#"{"command":" "}"#.into(),
            r#"{"command":"node","timeout_seconds":0}"#.into(),
            r#"{"command":"node","timeout_seconds":901}"#.into(),
            r#"{"command":"node","description":"two\nlines"}"#.into(),
        ] {
            let error = one(&server).err().expect("must be rejected");
            assert!(!format!("{error:#} {error:?}").contains(SECRET));
        }
        assert!(Config::parse(r#"{"mcpServers":{}}"#).is_err());
        assert!(Config::parse(r#"{"mcpServers":{"a b":{"command":"node"}}}"#).is_err());
    }

    #[test]
    fn scoping_and_redaction_keep_credentials_local() {
        let config = Config::parse(&format!(
            r#"{{"mcpServers":{{"a":{{"command":"node","env":{{"A_KEY":"{SECRET}"}}}},"b":{{"command":"node"}}}}}}"#
        ))
        .unwrap();
        let other = serde_json::to_string(&config.only("b")).unwrap();
        assert!(!other.contains(SECRET) && other.contains("\"a\""));
        let server = config.server("a").unwrap();
        assert_eq!(server.redact(&format!("x {SECRET} y")), "x [REDACTED] y");
    }
}
