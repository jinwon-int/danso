//! Hande channel adapter (#213 step 2). The design is `docs/hande.md`.
//!
//! `danso hande` serves the resident JSON-line port a Hande bot connects
//! to: `server` owns the Unix socket, `port` the frames, `access` the
//! admission of a turn's sender and room, `store` the durable
//! per-conversation record, `reply` the paging of long answers and
//! `service` the turn itself, which runs on the shared channel runner.

mod access;
mod port;
mod reply;
mod server;
mod service;
mod store;

pub use server::SOCKET_FILE_NAME;
pub use service::{HandeArgs, HandeService, run};

use access::Access;
use anyhow::{Context, Result, ensure};
use std::path::PathBuf;

/// The absolute state directory: the socket, the conversation records and
/// the session journals live under it. Default `$DANSO_HOME/hande`.
pub const DATA_DIR_ENV: &str = "DANSO_HANDE_DATA_DIR";
/// Comma-separated actors that may start a turn. Unset or empty allows none.
pub const ALLOWED_ACTORS_ENV: &str = "DANSO_HANDE_ALLOWED_ACTORS";
/// Comma-separated rooms served, in order: a turn without a room belongs to
/// the first. Unset or empty allows none.
pub const ALLOWED_ROOMS_ENV: &str = "DANSO_HANDE_ALLOWED_ROOMS";
/// The default state directory's name under the Danso home.
pub const DEFAULT_DATA_DIR_NAME: &str = "hande";

/// What the adapter itself is configured with. Environment only in this
/// first cut; the run settings (provider, model, workspace, memory) come
/// from the shared `RunSettings`.
pub(crate) struct HandeConfig {
    pub(crate) data_dir: PathBuf,
    pub(crate) access: Access,
}

impl HandeConfig {
    pub(crate) fn from_env() -> Result<Self> {
        let data_dir = match std::env::var_os(DATA_DIR_ENV) {
            Some(raw) => {
                ensure!(!raw.is_empty(), "{DATA_DIR_ENV} must not be empty");
                let path = PathBuf::from(raw);
                ensure!(
                    path.is_absolute(),
                    "{DATA_DIR_ENV} must be an absolute path"
                );
                path
            }
            None => crate::config::home()
                .context("Hande state root")?
                .join(DEFAULT_DATA_DIR_NAME),
        };
        let access = Access::new(
            list_from_env(ALLOWED_ACTORS_ENV)?,
            list_from_env(ALLOWED_ROOMS_ENV)?,
        )
        .with_context(|| format!("{ALLOWED_ACTORS_ENV} / {ALLOWED_ROOMS_ENV}"))?;
        Ok(Self { data_dir, access })
    }
}

/// A comma-separated list. Unset or blank is the empty list; an empty item
/// between commas is a mistake, not a name.
fn list_from_env(name: &str) -> Result<Vec<String>> {
    let raw = match std::env::var(name) {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Ok(Vec::new()),
        Err(error) => return Err(error).context(name.to_string()),
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    raw.split(',')
        .map(|item| {
            let item = item.trim();
            ensure!(!item.is_empty(), "{name} contains an empty item");
            Ok(item.to_string())
        })
        .collect()
}
