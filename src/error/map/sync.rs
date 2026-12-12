//! `Failure` mapping for engine-owned reconciliation failures.

use gat_engine::{
    RepositoryAccessFailureKind, SyncCacheFailureKind as CacheFailureKind, SyncError,
    SyncErrorKind, SyncExcludesFailureKind as ExcludesFailureKind,
    SyncFileStateFailureKind as FileStateFailureKind,
    SyncMutationAuthorityFailureKind as MutationAuthorityFailureKind,
    SyncWorktreePathFailureKind as WorktreePathFailureKind,
};

use super::super::{Diagnostic, ErrorCode, Failure};
use super::config::configuration_diagnostic;
use super::repository::repository_access_diagnostic;
use super::{
    CACHE_UNAVAILABLE_SUMMARY, cancelled, config_load_summary, filesystem_code, state_diagnostic,
};
use crate::presentation::UserLine;

const CONCURRENT_WRITER_HINT: &str = "Re-run the command; another process is writing to this file.";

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
        Self::with_source(diagnostic, err)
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
                WorktreePathFailureKind::Internal => super::super::internal_diagnostic(),
            };
            with_optional_path(diagnostic, path.as_deref())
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
        SyncErrorKind::Excludes(kind) => classify_excludes(kind),
        SyncErrorKind::Prune(kind) => Diagnostic::new(
            filesystem_code(*kind),
            "Could not remove an empty directory",
        ),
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
        CacheFailureKind::PermissionDenied
        | CacheFailureKind::StorageExhausted
        | CacheFailureKind::Unavailable => CACHE_UNAVAILABLE_SUMMARY,
        CacheFailureKind::ObjectMissing => "Could not read a cached object",
        CacheFailureKind::StateUnavailable => "Could not read or write Gat's local cache metadata",
        CacheFailureKind::StateIncompatible => {
            "Gat's local cache uses an unsupported format version"
        }
        CacheFailureKind::StateCorrupt => "Gat's local cache metadata is corrupt",
        CacheFailureKind::Materialization(_) => "Could not materialize a cached object",
    };
    let diagnostic = Diagnostic::new(cache_code(kind), summary);
    match kind {
        CacheFailureKind::StateCorrupt => diagnostic.with_hint(UserLine::run_hint(
            "gat system repair cache",
            " to rebuild it.",
        )),
        CacheFailureKind::Materialization(modes) => diagnostic.with_hint(UserLine::compose([
            UserLine::authored("Every configured cache.materialization_strategy mode failed ("),
            UserLine::join(
                modes.iter().map(|mode| UserLine::identifier(mode.as_str())),
                ", ",
            ),
            UserLine::authored("); run "),
            UserLine::command("gat config cache.materialization_strategy <mode> [<mode>...]"),
            UserLine::authored(
                " to change the fallback chain (e.g. `copy` works on the widest range of \
                 filesystems)",
            ),
        ])),
        CacheFailureKind::PermissionDenied
        | CacheFailureKind::ObjectMissing
        | CacheFailureKind::StateUnavailable
        | CacheFailureKind::StateIncompatible
        | CacheFailureKind::StorageExhausted
        | CacheFailureKind::Unavailable => diagnostic,
    }
}

const fn cache_code(kind: &CacheFailureKind) -> ErrorCode {
    match kind {
        CacheFailureKind::PermissionDenied => ErrorCode::PermissionDenied,
        CacheFailureKind::ObjectMissing => ErrorCode::ObjectMissing,
        CacheFailureKind::StateUnavailable => ErrorCode::StateUnavailable,
        CacheFailureKind::StateIncompatible => ErrorCode::StateIncompatible,
        CacheFailureKind::StateCorrupt => ErrorCode::StateCorrupt,
        CacheFailureKind::StorageExhausted => ErrorCode::StorageExhausted,
        CacheFailureKind::Unavailable | CacheFailureKind::Materialization(_) => {
            ErrorCode::CacheUnavailable
        }
    }
}

fn classify_excludes(kind: &ExcludesFailureKind) -> Diagnostic {
    match kind {
        ExcludesFailureKind::Repository => super::history::open_repository_diagnostic(),
        ExcludesFailureKind::Lock(kind) => {
            repository_access_diagnostic(RepositoryAccessFailureKind::Lock(*kind))
        }
        ExcludesFailureKind::Configuration(scope, kind) => {
            configuration_diagnostic(kind, config_load_summary(*scope))
        }
        ExcludesFailureKind::State(kind) => state_diagnostic(*kind),
        ExcludesFailureKind::Filesystem(kind) => Diagnostic::new(
            filesystem_code(*kind),
            "Could not regenerate .git/info/exclude",
        ),
        ExcludesFailureKind::UnsupportedFileType => Diagnostic::new(
            ErrorCode::UnsupportedFileType,
            ".git/info/exclude is not a regular file",
        )
        .with_hint("gat refuses to manage a symlink or other special file here"),
        ExcludesFailureKind::Conflict => Diagnostic::new(
            ErrorCode::Conflict,
            ".git/info/exclude was modified concurrently",
        )
        .with_hint(CONCURRENT_WRITER_HINT),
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
        MutationAuthorityFailureKind::InvalidArgument => Diagnostic::new(
            ErrorCode::InvalidConfig,
            "Repository configuration is invalid",
        ),
        MutationAuthorityFailureKind::Conflict => {
            super::desired_revision::desired_state_changed_diagnostic()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::path::PathBuf;

    use gat_io::AtomicError;
    use gat_io::LockError;
    use gat_io::StateStoreError;

    use super::*;

    #[test]
    fn lock_diagnostic_hides_physical_path_and_retains_sync_error() {
        let marker = "private-lock-path-marker";
        let error = SyncError::from(LockError::Atomic(AtomicError::LockTimedOut {
            path: PathBuf::from(marker),
        }));
        let failure: Failure = error.into();
        let diagnostic = failure.diagnostic();

        assert_eq!(diagnostic.code(), ErrorCode::RepositoryLocked);
        assert_eq!(diagnostic.subject(), None);
        assert!(!diagnostic.summary().contains(marker));
        assert!(
            failure
                .technical_source()
                .and_then(|source| source.downcast_ref::<SyncError>())
                .is_some()
        );
    }

    #[test]
    fn state_diagnostic_hides_raw_persisted_text_and_retains_sync_error() {
        let marker = "private-state-detail-marker";
        let error = SyncError::from(StateStoreError::InvalidRow {
            detail: marker.to_string(),
        });
        let failure: Failure = error.into();
        let diagnostic = failure.diagnostic();

        assert_eq!(diagnostic.code(), ErrorCode::StateCorrupt);
        assert!(!diagnostic.summary().contains(marker));
        assert!(!diagnostic.detail().unwrap_or_default().contains(marker));
        let source = failure
            .technical_source()
            .and_then(|source| source.downcast_ref::<SyncError>())
            .expect("the complete sync error should be retained");
        assert!(
            source
                .source()
                .unwrap()
                .downcast_ref::<StateStoreError>()
                .is_some()
        );
    }

    #[test]
    fn internal_failure_keeps_partial_state_flush_context() {
        let primary: gat_engine::SyncError = gat_io::WorktreePathError::Internal {
            detail: "SENTINEL_PRIMARY".into(),
        }
        .into();
        let flush: gat_engine::SyncError = gat_io::StateStoreError::InvalidRow {
            detail: "SENTINEL_FLUSH".into(),
        }
        .into();
        let failure: Failure = gat_engine::test_support::sync_flush_failure(primary, flush).into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::Internal);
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
            path: "SENTINEL_PATH".into(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "SENTINEL_SOURCE"),
        })
        .into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::PermissionDenied);
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));

        let failure: Failure =
            gat_engine::SyncError::from(gat_engine::DesiredRevisionError::Repository(
                gat_engine::RepoError::Config(Box::new(gat_engine::RepositoryError::ConfigLoad {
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
                })),
            ))
            .into();
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::UnsupportedConfigVersion
        );
        assert_eq!(failure.diagnostic().subject(), Some("repo/gat.yaml"));
    }
}
