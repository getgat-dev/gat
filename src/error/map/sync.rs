//! `Failure` mapping for engine-owned reconciliation failures.

use gat_engine::{
    GitIgnoreFailureKind, RepositoryAccessFailureKind, SyncCacheFailureKind as CacheFailureKind,
    SyncError, SyncErrorKind, SyncFileStateFailureKind as FileStateFailureKind,
    SyncMutationAuthorityFailureKind as MutationAuthorityFailureKind,
    SyncWorktreePathFailureKind as WorktreePathFailureKind,
};

use super::super::{Diagnostic, ErrorCode, Failure};
use super::config::configuration_diagnostic;
use super::repository::repository_access_diagnostic;
use super::{
    CACHE_UNAVAILABLE_SUMMARY, cache_in_use_diagnostic, cancelled, config_load_summary,
    filesystem_code, state_diagnostic,
};
use crate::presentation::UserLine;

const CONCURRENT_WRITER_HINT: &str = "Wait for other writers to finish, then retry the command.";

impl From<SyncError> for Failure {
    fn from(err: SyncError) -> Self {
        let mut diagnostic = classify(&err);
        if err.flush_failed() {
            diagnostic = diagnostic.with_hint(UserLine::compose([
                UserLine::authored(
                    "Additionally, Gat could not persist some already-applied state changes; run ",
                ),
                UserLine::command("gat sync"),
                UserLine::authored(" again to retry."),
            ]));
        }
        Self::new(diagnostic)
    }
}

pub(super) fn classify(err: &SyncError) -> Diagnostic {
    classify_kind(err.kind())
}

pub(super) fn classify_kind(kind: &SyncErrorKind) -> Diagnostic {
    match kind {
        SyncErrorKind::Filesystem(kind) => Diagnostic::new(
            filesystem_code(*kind),
            "Could not synchronize the working tree",
        ),
        SyncErrorKind::Lock(kind) => {
            repository_access_diagnostic(RepositoryAccessFailureKind::Lock(*kind))
        }
        SyncErrorKind::State(kind) => state_diagnostic(*kind),
        SyncErrorKind::Cache(kind) => classify_cache(kind),
        SyncErrorKind::WorktreePath { kind, path } => {
            let diagnostic = match kind {
                WorktreePathFailureKind::OutsideRepository => Diagnostic::new(
                    ErrorCode::PathOutsideRepository,
                    "Path escapes the repository root",
                )
                .with_hint(super::worktree_path::STAY_INSIDE_REPOSITORY_HINT),
                WorktreePathFailureKind::InfrastructurePath => {
                    super::worktree_path::infrastructure_path_diagnostic()
                }
                WorktreePathFailureKind::UnsupportedFileType => {
                    super::worktree_path::symlink_diagnostic()
                }
                WorktreePathFailureKind::Filesystem(kind) => {
                    Diagnostic::new(filesystem_code(*kind), "Could not access this path")
                }
            };
            diagnostic.with_subject(UserLine::path_text(path))
        }
        SyncErrorKind::FileState(kind) => match kind {
            FileStateFailureKind::UnsupportedFileType => Diagnostic::new(
                ErrorCode::UnsupportedFileType,
                "Expected an existing regular file",
            ),
            FileStateFailureKind::Conflict => {
                Diagnostic::new(ErrorCode::Conflict, "A file was modified concurrently")
                    .with_hint(CONCURRENT_WRITER_HINT)
            }
        },
        SyncErrorKind::WorktreeMutation { kind, path } => with_optional_path(
            Diagnostic::new(
                filesystem_code(*kind),
                "Could not synchronize the working tree",
            ),
            path.as_deref(),
        ),
        SyncErrorKind::GitIgnore(kind) => classify_gitignore(kind),
        SyncErrorKind::MutationAuthority(kind) => classify_mutation_authority(kind),
    }
}

fn with_optional_path(diagnostic: Diagnostic, path: Option<&str>) -> Diagnostic {
    match path {
        Some(path) => diagnostic.with_subject(UserLine::path_text(path)),
        None => diagnostic,
    }
}

fn classify_cache(kind: &CacheFailureKind) -> Diagnostic {
    let summary = match kind {
        CacheFailureKind::InUse => return cache_in_use_diagnostic(),
        CacheFailureKind::PermissionDenied
        | CacheFailureKind::StorageExhausted
        | CacheFailureKind::Unavailable => CACHE_UNAVAILABLE_SUMMARY,
        CacheFailureKind::ObjectMissing => "Could not read a cached object",
        CacheFailureKind::Materialization(_) => "Could not materialize a cached object",
    };
    let diagnostic = Diagnostic::new(cache_code(kind), summary);
    match kind {
        CacheFailureKind::Materialization(modes) => diagnostic.with_hint(UserLine::compose([
            UserLine::authored("Every configured cache.materialization_strategy mode failed ("),
            UserLine::join(
                modes.iter().map(|mode| UserLine::identifier(mode.as_str())),
                ", ",
            ),
            UserLine::authored("). Run "),
            UserLine::command("gat config cache.materialization_strategy <mode> [<mode>...]"),
            UserLine::authored(
                " to change the fallback order. The `copy` mode works on most filesystems.",
            ),
        ])),
        CacheFailureKind::StorageExhausted => diagnostic.with_hint(
            super::problem::cache_write_hint(gat_engine::FilesystemFailureKind::StorageExhausted),
        ),
        CacheFailureKind::InUse
        | CacheFailureKind::PermissionDenied
        | CacheFailureKind::ObjectMissing
        | CacheFailureKind::Unavailable => diagnostic,
    }
}

const fn cache_code(kind: &CacheFailureKind) -> ErrorCode {
    match kind {
        CacheFailureKind::PermissionDenied => ErrorCode::PermissionDenied,
        CacheFailureKind::ObjectMissing => ErrorCode::ObjectMissing,
        CacheFailureKind::StorageExhausted => ErrorCode::StorageExhausted,
        CacheFailureKind::InUse
        | CacheFailureKind::Unavailable
        | CacheFailureKind::Materialization(_) => ErrorCode::CacheUnavailable,
    }
}

pub(super) fn classify_gitignore(kind: &GitIgnoreFailureKind) -> Diagnostic {
    match kind {
        GitIgnoreFailureKind::Lock(kind) => {
            repository_access_diagnostic(RepositoryAccessFailureKind::Lock(*kind))
        }
        GitIgnoreFailureKind::Configuration(scope, kind) => {
            configuration_diagnostic(kind, config_load_summary(*scope))
        }
        GitIgnoreFailureKind::State(kind) => state_diagnostic(*kind),
        GitIgnoreFailureKind::Filesystem(kind) => {
            Diagnostic::new(filesystem_code(*kind), "Could not reconcile .gitignore")
        }
        GitIgnoreFailureKind::UnsupportedFileType => Diagnostic::new(
            ErrorCode::UnsupportedFileType,
            ".gitignore is not a regular file",
        )
        .with_hint("Use a regular file for `.gitignore`. Gat cannot update a symlink or other special file."),
        GitIgnoreFailureKind::Conflict => {
            Diagnostic::new(ErrorCode::Conflict, ".gitignore was modified concurrently")
                .with_hint(CONCURRENT_WRITER_HINT)
        }
    }
}

fn classify_mutation_authority(kind: &MutationAuthorityFailureKind) -> Diagnostic {
    match kind {
        MutationAuthorityFailureKind::Cancelled => cancelled("Operation cancelled"),
        MutationAuthorityFailureKind::Lock(kind) => {
            repository_access_diagnostic(RepositoryAccessFailureKind::Lock(*kind))
        }
        MutationAuthorityFailureKind::RepositoryLocked => {
            repository_access_diagnostic(RepositoryAccessFailureKind::RepositoryLocked)
        }
        MutationAuthorityFailureKind::Filesystem(kind) => Diagnostic::new(
            filesystem_code(*kind),
            "Could not confirm exclusive access to gat.lock for this sync",
        ),
        MutationAuthorityFailureKind::Configuration(scope, kind) => {
            configuration_diagnostic(kind, config_load_summary(*scope))
        }
        MutationAuthorityFailureKind::Conflict => {
            super::desired_revision::desired_state_changed_diagnostic()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use gat_io::AtomicError;
    use gat_io::LockError;
    use gat_io::StateStoreError;

    use super::*;

    #[test]
    fn lock_diagnostic_hides_physical_path() {
        let marker = "private-lock-path-marker";
        let error = SyncError::from(LockError::Atomic(AtomicError::LockTimedOut {
            path: PathBuf::from(marker),
        }));
        let failure: Failure = error.into();
        let diagnostic = failure.diagnostic();

        assert_eq!(diagnostic.code(), ErrorCode::RepositoryLocked);
        assert_eq!(diagnostic.subject(), None);
        assert!(!diagnostic.summary().contains(marker));
    }

    #[test]
    fn a_cache_in_use_names_the_contention_without_its_path() {
        let error = SyncError::from(gat_io::CacheError::InUse {
            path: PathBuf::from("private-cache-path-marker"),
        });
        let failure: Failure = error.into();
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::CacheUnavailable);
        assert!(diagnostic.summary().contains("Another Gat process"));
        assert!(!format!("{diagnostic:?}").contains("marker"));
    }

    #[test]
    fn state_diagnostic_hides_raw_persisted_text() {
        let marker = "private-state-detail-marker";
        let error = SyncError::from(StateStoreError::InvalidRow {
            detail: marker.to_string(),
        });
        let failure: Failure = error.into();
        let diagnostic = failure.diagnostic();

        assert_eq!(diagnostic.code(), ErrorCode::StateCorrupt);
        assert!(!diagnostic.summary().contains(marker));
        assert!(!diagnostic.detail().unwrap_or_default().contains(marker));
    }

    #[test]
    fn a_primary_failure_keeps_partial_state_flush_context() {
        let primary: gat_engine::SyncError = gat_io::WorktreePathError::Io {
            operation: "SENTINEL_OPERATION",
            path: gat_core::lexical_path::GatPath::parse_canonical("data/a.bin").unwrap(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "SENTINEL_PRIMARY"),
        }
        .into();
        let flush: gat_engine::SyncError = gat_io::StateStoreError::InvalidRow {
            detail: "SENTINEL_FLUSH".into(),
        }
        .into();
        let failure: Failure = gat_engine::test_support::sync_flush_failure(primary, flush).into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::PermissionDenied);
        assert!(
            failure
                .diagnostic()
                .hints()
                .join(" ")
                .contains("already-applied")
        );
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
    }

    #[test]
    fn path_io_and_configuration_causes_survive_reconciliation() {
        let failure: Failure = gat_engine::SyncError::from(gat_io::WorktreePathError::Io {
            operation: "SENTINEL_OPERATION",
            path: gat_core::lexical_path::GatPath::parse_canonical("data/a.bin").unwrap(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "SENTINEL_SOURCE"),
        })
        .into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::PermissionDenied);
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
        assert_eq!(failure.diagnostic().subject(), Some("data/a.bin"));

        let failure: Failure =
            gat_engine::SyncError::from(gat_engine::RepositoryError::ConfigLoad {
                scope: gat_core::config::ConfigScope::Project,
                source: gat_io::ConfigError::Invalid {
                    path: "repo/gat.yaml".into(),
                    problem: gat_core::config::ConfigDocumentProblem::UnsupportedVersion {
                        found: 99,
                        expected: 1,
                    },
                    location: None,
                    source: None,
                },
            })
            .into();
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::UnsupportedConfigVersion
        );
        assert_eq!(failure.diagnostic().subject(), Some("repo/gat.yaml"));
    }
}
