//! Hande channel adapter (#213 step 2). The design is `docs/hande.md`.
//!
//! So far: the wire types of the resident JSON-line port (`port`), the
//! admission of a turn's sender and room (`access`), the port's Unix socket
//! (`server`) and the durable per-conversation record (`store`). Nothing
//! here runs a turn yet — the service follows in its own change, which is
//! why the module is not reachable from a command and allows dead code for
//! now.
#![allow(dead_code)]

pub(crate) mod access;
pub(crate) mod port;
pub(crate) mod server;
pub(crate) mod store;
