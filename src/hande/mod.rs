//! Hande channel adapter (#213 step 2). The design is `docs/hande.md`.
//!
//! First slice: the wire types of the resident JSON-line port (`port`) and
//! the admission of a turn's sender and room (`access`). Nothing here opens a
//! socket or runs a turn yet — the socket server and the service follow in
//! their own changes, which is why the module is not reachable from a
//! command and allows dead code for now.
#![allow(dead_code)]

pub(crate) mod access;
pub(crate) mod port;
