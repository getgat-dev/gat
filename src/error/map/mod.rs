//! Application-level mapping from each subsystem's typed error into a
//! [`crate::error::Failure`]. One file per subsystem, each providing that
//! subsystem's `impl From<SubsystemError> for Failure`.
//!
//! This is the *only* place (besides `crate::error` itself) permitted to
//! construct a `Diagnostic`/`Failure` -- `Diagnostic::new`,
//! `Failure::expected`, `Failure::with_source`, and `Failure::internal`
//! are all `pub(in crate::error)`, so lower layers cannot construct
//! application diagnostics; that boundary is a compiler error, not just a
//! lint finding.

#[cfg(test)]
mod adversarial_injection_tests;
mod app;
mod commands;
mod config;
mod desired_revision;
mod globs;
mod history;
mod interpolate;
mod lexical_path;
mod lock;
mod mount;
mod oid;
mod output;
mod path_policy;
pub mod problem;
mod remote;
mod remote_catalog;
mod remote_session;
mod repository;
mod repository_mutation;
pub mod runtime_bootstrap;
mod sync;
#[cfg(test)]
mod ui_layout_tests;
mod worktree_path;

use super::{Diagnostic, ErrorCode};
use crate::presentation::UserLine;
use gat_core::config::ConfigScope;
use gat_engine::{FilesystemFailureKind, LockFailureKind, StateFailureKind};

/// The summary for a local object cache that could not be accessed.
const CACHE_UNAVAILABLE_SUMMARY: &str = "Could not access the local object cache";

// Classify the typed OS category only; raw messages and source chains are private.
fn io_code(source: &std::io::Error) -> ErrorCode {
    match source.kind() {
        std::io::ErrorKind::PermissionDenied => ErrorCode::PermissionDenied,
        std::io::ErrorKind::StorageFull => ErrorCode::StorageExhausted,
        _ => ErrorCode::FilesystemUnavailable,
    }
}

/// `prefix`, the scope's word, then `suffix`, e.g. "Could not load the project gat.yaml".
fn scoped_summary(prefix: &'static str, scope: ConfigScope, suffix: &'static str) -> UserLine {
    UserLine::compose([
        UserLine::authored(prefix),
        UserLine::authored(scope.as_str()),
        UserLine::authored(suffix),
    ])
}

/// "Could not load the `<scope>` gat.yaml", or the repository-wide wording when
/// the failing scope is unknown: the one summary for a configuration that
/// could not be loaded, whichever workflow hit it.
fn config_load_summary(scope: Option<ConfigScope>) -> UserLine {
    match scope {
        Some(scope) => scoped_summary("Could not load the ", scope, " gat.yaml"),
        None => UserLine::authored("Could not load the repository configuration"),
    }
}

const fn filesystem_code(kind: FilesystemFailureKind) -> ErrorCode {
    match kind {
        FilesystemFailureKind::PermissionDenied => ErrorCode::PermissionDenied,
        FilesystemFailureKind::StorageExhausted => ErrorCode::StorageExhausted,
        FilesystemFailureKind::Unavailable => ErrorCode::FilesystemUnavailable,
    }
}

const fn state_code(kind: StateFailureKind) -> ErrorCode {
    match kind {
        StateFailureKind::Busy => ErrorCode::StateBusy,
        StateFailureKind::Corrupt => ErrorCode::StateCorrupt,
        StateFailureKind::Incompatible => ErrorCode::StateIncompatible,
        StateFailureKind::PermissionDenied => ErrorCode::PermissionDenied,
        StateFailureKind::StorageExhausted => ErrorCode::StorageExhausted,
        StateFailureKind::Unavailable => ErrorCode::StateUnavailable,
    }
}

/// The diagnostic for a failure of Gat's local state, whichever workflow hit it.
fn state_diagnostic(kind: StateFailureKind) -> Diagnostic {
    let summary = match kind {
        StateFailureKind::Busy
        | StateFailureKind::PermissionDenied
        | StateFailureKind::StorageExhausted
        | StateFailureKind::Unavailable => "Could not read or write Gat's local state",
        StateFailureKind::Corrupt => "Gat's local state is corrupted",
        StateFailureKind::Incompatible => "Gat's local state uses an unsupported format version",
    };
    let diagnostic = Diagnostic::new(state_code(kind), summary);
    if kind == StateFailureKind::Incompatible {
        diagnostic.with_hint(crate::presentation::UserLine::run_hint(
            "gat system repair state",
            " to rebuild state from an older Gat. If a newer Gat wrote it, upgrade Gat.",
        ))
    } else {
        diagnostic
    }
}

/// The diagnostic for work stopped by a cancellation request.
fn cancelled(summary: &'static str) -> Diagnostic {
    Diagnostic::new(ErrorCode::Interrupted, summary)
}

const fn lock_code(kind: LockFailureKind) -> ErrorCode {
    match kind {
        LockFailureKind::Corrupt => ErrorCode::StateCorrupt,
        LockFailureKind::Incompatible => ErrorCode::StateIncompatible,
        LockFailureKind::InvalidPath => ErrorCode::InvalidPath,
        LockFailureKind::UnsupportedFileType => ErrorCode::UnsupportedFileType,
        LockFailureKind::PermissionDenied => ErrorCode::PermissionDenied,
        LockFailureKind::StorageExhausted => ErrorCode::StorageExhausted,
        LockFailureKind::Unavailable => ErrorCode::StateUnavailable,
        LockFailureKind::RepairRequired => ErrorCode::RepairRequired,
        LockFailureKind::RepositoryLocked => ErrorCode::RepositoryLocked,
        LockFailureKind::InvalidArgument => ErrorCode::InvalidArgumentValue,
    }
}

const fn repository_access_code(kind: gat_engine::RepositoryAccessFailureKind) -> ErrorCode {
    match kind {
        gat_engine::RepositoryAccessFailureKind::Filesystem(kind) => filesystem_code(kind),
        gat_engine::RepositoryAccessFailureKind::Lock(kind) => lock_code(kind),
        gat_engine::RepositoryAccessFailureKind::RepositoryLocked => ErrorCode::RepositoryLocked,
    }
}

/// Asserts that `sentinel` reaches no rendered diagnostic field (summary,
/// detail, subject, hints).
#[cfg(test)]
#[track_caller]
fn assert_sentinel_hidden(failure: &super::Failure, sentinel: &str) {
    let diagnostic = failure.diagnostic();
    let rendered = format!(
        "{} {:?} {:?} {:?}",
        diagnostic.summary(),
        diagnostic.detail(),
        diagnostic.subject(),
        diagnostic.hints()
    );
    assert!(
        !rendered.contains(sentinel),
        "`{sentinel}` leaked into rendered output: {rendered}"
    );
}

/// Asserts that `sentinel`, planted only in a mapped error's technical
/// source, stays hidden (see [`assert_sentinel_hidden`]) while the retained
/// technical source chain still carries it.
#[cfg(test)]
#[track_caller]
fn assert_sentinel_hidden_but_retained(failure: &super::Failure, sentinel: &str) {
    assert_sentinel_hidden(failure, sentinel);
    let technical = failure
        .technical_source()
        .expect("the mapped failure retains its technical source");
    assert!(
        std::iter::successors(
            Some(technical as &(dyn std::error::Error + 'static)),
            |error| error.source()
        )
        .any(|error| error.to_string().contains(sentinel)),
        "`{sentinel}` is missing from the retained technical source chain"
    );
}
