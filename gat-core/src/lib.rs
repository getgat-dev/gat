//! `gat-core`: pure domain value types shared by every
//! other `gat` crate -- lexical paths/glob patterns, path scopes,
//! semantic remote/route/mount names, content OIDs, Gix-independent Git
//! revision/commit identity, and Gix-independent history-selection
//! requests.
//!
//! Nothing in this crate touches the filesystem, `SQLite`, Gix, `OpenDAL`, or
//! any other I/O boundary, and it has zero dependencies on any other
//! workspace crate. Persistence and Git integration live in
//! `gat-io`, stateful workflows in `gat-engine`, use-case orchestration in
//! `gat-command`, and the root `gat` crate owns only application and
//! presentation concerns.
//!
//! Consumers import these semantic modules directly from `gat-core`; the
//! root application crate does not mirror them through a compatibility API.

pub mod newline;
mod serde_text;

pub mod cache_location;
pub mod config;
pub mod config_keys;
pub mod endpoint;
#[cfg(any(test, feature = "test-support"))]
pub mod fault;
pub mod git;
pub mod git_ignore;
pub mod git_location;
pub mod globs;
pub mod hex;
pub mod history;
pub mod lexical_path;
pub mod lifecycle;
pub mod lock;
pub mod managed_block;
pub mod name;
pub mod oid;
pub mod pathspec;
pub mod progress;
pub mod selection;
pub mod settings;
