//! Application-level mapping from each subsystem's typed error into a
//! [`crate::error::Failure`]. One file per subsystem, each providing that
//! subsystem's `impl From<SubsystemError> for Failure`.
//!
//! This is the *only* place (besides `crate::error` itself) permitted to
//! construct a `Diagnostic`/`Failure` -- `Diagnostic::new` and
//! `Failure::new` are `pub(in crate::error)`, so lower layers cannot construct
//! application diagnostics; that boundary is a compiler error, not just a
//! lint finding.

#[cfg(test)]
mod adversarial_injection_tests;
mod commands;
mod config;
mod desired_revision;
mod globs;
mod history;
mod interpolate;
mod lexical_path;
mod lock;
mod mount;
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

use super::Diagnostic;
use crate::presentation::UserLine;
use gat_core::config::ConfigScope;
use gat_engine::{FilesystemFailureKind, StateFailureKind};

/// The summary for a local object cache that could not be accessed.
const CACHE_UNAVAILABLE_SUMMARY: &str = "Could not access the local object cache";

/// The cache is shared, so its user can be working in another repository.
fn cache_in_use_diagnostic() -> Diagnostic {
    Diagnostic::new("Another Gat process is using the local object cache")
        .with_hint("Wait for it to finish, then retry the command.")
}

/// `summary` for a failed local file operation, with the cause as a detail when
/// it is one the user can fix.
fn filesystem_diagnostic(kind: FilesystemFailureKind, summary: impl Into<UserLine>) -> Diagnostic {
    let diagnostic = Diagnostic::new(summary);
    match kind {
        FilesystemFailureKind::PermissionDenied => diagnostic.with_detail("Permission denied."),
        FilesystemFailureKind::StorageExhausted => {
            diagnostic.with_detail("The storage device is full.")
        }
        FilesystemFailureKind::Unavailable => diagnostic,
    }
}

/// [`filesystem_diagnostic`] from the typed OS category alone: the message of
/// `source` stays private.
fn io_diagnostic(source: &std::io::Error, summary: impl Into<UserLine>) -> Diagnostic {
    filesystem_diagnostic(source.into(), summary)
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

/// The diagnostic for a failure of Gat's local state, whichever workflow hit it.
fn state_diagnostic(kind: StateFailureKind) -> Diagnostic {
    const INACCESSIBLE: &str = "Could not read or write Gat's local state";
    match kind {
        StateFailureKind::Busy => Diagnostic::new("Another process is using Gat's local state")
            .with_hint("Run the command again when the other Gat command has finished."),
        StateFailureKind::Corrupt => Diagnostic::new("Gat's local state is corrupted").with_hint(
            UserLine::run_hint("gat system repair state", " to rebuild it."),
        ),
        StateFailureKind::Incompatible => Diagnostic::new(
            "Gat's local state uses an unsupported format version",
        )
        .with_hint(UserLine::run_hint(
            "gat system repair state",
            " to rebuild state from an older Gat. If a newer Gat wrote it, upgrade Gat.",
        )),
        StateFailureKind::PermissionDenied => {
            filesystem_diagnostic(FilesystemFailureKind::PermissionDenied, INACCESSIBLE)
        }
        StateFailureKind::StorageExhausted => {
            filesystem_diagnostic(FilesystemFailureKind::StorageExhausted, INACCESSIBLE)
        }
        StateFailureKind::Unavailable => Diagnostic::new(INACCESSIBLE),
    }
}

/// The diagnostic for work stopped by a cancellation request.
fn cancelled(summary: impl Into<UserLine>) -> Diagnostic {
    let mut diagnostic = Diagnostic::new(summary);
    diagnostic.interrupted = true;
    diagnostic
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixable_causes_are_stated_whichever_kind_of_error_carries_them() {
        use gat_engine::{
            LockFailureKind, RepositoryAccessFailureKind, SyncCacheFailureKind, SyncErrorKind,
        };
        let io = |kind| io_diagnostic(&std::io::Error::new(kind, "SENTINEL"), "summary");
        for (diagnostics, cause) in [
            (
                [
                    io(std::io::ErrorKind::PermissionDenied),
                    state_diagnostic(StateFailureKind::PermissionDenied),
                    repository::repository_access_diagnostic(RepositoryAccessFailureKind::Lock(
                        LockFailureKind::PermissionDenied,
                    )),
                    sync::classify_kind(&SyncErrorKind::Cache(
                        SyncCacheFailureKind::PermissionDenied,
                    )),
                ],
                "Permission denied.",
            ),
            (
                [
                    io(std::io::ErrorKind::StorageFull),
                    state_diagnostic(StateFailureKind::StorageExhausted),
                    repository::repository_access_diagnostic(RepositoryAccessFailureKind::Lock(
                        LockFailureKind::StorageExhausted,
                    )),
                    sync::classify_kind(&SyncErrorKind::Cache(
                        SyncCacheFailureKind::StorageExhausted,
                    )),
                ],
                "The storage device is full.",
            ),
        ] {
            for diagnostic in diagnostics {
                assert_eq!(diagnostic.detail().as_deref(), Some(cause));
            }
        }
        assert_eq!(io(std::io::ErrorKind::Other).detail(), None);
    }

    #[test]
    fn a_busy_or_corrupt_state_database_says_what_to_do() {
        let busy = state_diagnostic(StateFailureKind::Busy);
        assert_eq!(busy.summary(), "Another process is using Gat's local state");
        assert!(busy.hints()[0].contains("again when the other Gat command has finished"));
        let corrupt = state_diagnostic(StateFailureKind::Corrupt);
        assert!(corrupt.hints()[0].contains("gat system repair state"));
    }
}
