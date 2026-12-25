//! Compile-time tool registry. Definitions and dispatch share the same entries.
//! Tool implementations execute only inside the worker chosen by the executor.
mod bash;
mod edit;
mod files;
pub mod mcp;
mod read;
mod runner;
pub mod supervisor;
mod write;

use crate::contracts::ToolDefinition;
use anyhow::{Context, Result, ensure};
pub(crate) use runner::SYSTEM_MOUNTS;
pub use runner::{
    BUBBLEWRAP_TOOL_TIMEOUT_DEFAULT_SECONDS, BUBBLEWRAP_TOOL_TIMEOUT_MAX_SECONDS,
    HOST_TOOL_TIMEOUT_DEFAULT_SECONDS, HOST_TOOL_TIMEOUT_MAX_SECONDS, ResourceLimits, Runner,
    resolve_tool_home, resource_limits, tool_timeout_default, tool_timeout_max,
};
use serde_json::Value;

pub const OUTPUT_LIMIT: usize = 64 * 1024;

pub trait Tool {
    fn definition(&self) -> ToolDefinition;
    fn execute(&self, arguments: &Value) -> Result<()>;
}

struct Registration {
    definition: ToolDefinition,
    implementation: Box<dyn Tool>,
}

#[derive(Default)]
pub struct Registry {
    entries: Vec<Registration>,
}
impl Registry {
    pub fn register(&mut self, tool: impl Tool + 'static) -> Result<()> {
        let definition = tool.definition();
        ensure!(!definition.name.is_empty(), "tool name must not be empty");
        ensure!(
            !self
                .entries
                .iter()
                .any(|e| e.definition.name == definition.name),
            "duplicate tool name: {}",
            definition.name
        );
        self.entries.push(Registration {
            definition,
            implementation: Box::new(tool),
        });
        Ok(())
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.entries.iter().map(|e| e.definition.clone()).collect()
    }

    pub fn execute(&self, name: &str, arguments: &Value) -> Result<()> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.definition.name == name)
            .context("unknown tool")?;
        entry.implementation.execute(arguments)
    }
}

/// The only production registration site, shared by parent advertisement and
/// child dispatch. v0 deliberately keeps exactly four builtins enabled; the
/// MCP pair joins them only for a run given `--mcp-config` (issue #260).
pub fn builtins() -> Registry {
    let mut registry = Registry::default();
    registry.register(read::ReadTool).expect("unique builtin");
    registry.register(bash::BashTool).expect("unique builtin");
    registry.register(edit::EditTool).expect("unique builtin");
    registry.register(write::WriteTool).expect("unique builtin");
    registry
}

pub fn registry(mcp: Option<&mcp::Config>) -> Result<Registry> {
    let mut registry = builtins();
    if let Some(config) = mcp {
        mcp::register(&mut registry, config)?;
    }
    Ok(registry)
}

pub fn worker(mut call: Value) -> Result<()> {
    // Attached by the executor beside the model's call, never part of it.
    let mcp = match call["mcp"].take() {
        Value::Null => None,
        config => Some(serde_json::from_value(config).context("invalid worker MCP config")?),
    };
    let name = call["name"].as_str().context("missing tool name")?;
    registry(mcp.as_ref())?.execute(name, &call["arguments"])
}
