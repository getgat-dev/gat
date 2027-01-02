//! `Failure` mapping for engine-owned reconciliation failures.

use gat_engine::{
    FilesystemFailureKind, GitIgnoreFailureKind, SyncCacheFailureKind as CacheFailureKind,
    SyncError, SyncErrorKind, SyncFileStateFailureKind as FileStateFailureKind,
    SyncMutationAuthorityFailureKind as MutationAuthorityFailureKind,
    SyncWorktreePathFailureKind as WorktreePathFailureKind,
};

use super::super::{Diagnostic, Failure};
use super::config::configuration_diagnostic;
use super::repository::{lock_diagnostic, repository_access_diagnostic};
use super::{
    CACHE_UNAVAILABLE_SUMMARY, cache_in_use_diagnostic, cancelled, config_load_summary,
    filesystem_diagnostic, state_diagnostic,
};
use crate::presentation::UserLine;

const CONCURRENT_WRITER_HINT: &str = "Wait for other writers to finish, then retry the command.";

impl From<SyncError> for Failure {
    fn from(err: SyncError) -> Self {
        Self::new(classify(&err))
    }
}

pub(super) fn classify(err: &SyncError) -> Diagnostic {
    let diagnostic = classify_kind(err.kind());
    match err.flush_error_kind() {
        None => diagnostic,
        Some(SyncErrorKind::WorktreePath {
            kind: WorktreePathFailureKind::RenameRecovery,
            path,
        }) => diagnostic.with_hint(UserLine::compose([
            UserLine::authored("Gat also failed to restore "),
            UserLine::path_text(path),
            UserLine::authored(". Preserve this entry and inspect gat.lock before moving it back."),
        ])),
        Some(_) => diagnostic.with_hint(UserLine::compose([
            UserLine::authored("Gat could not persist some already-applied state changes. Run "),
            UserLine::command("gat sync"),
            UserLine::authored(" after resolving the error."),
        ])),
    }
}

pub(super) fn classify_kind(kind: &SyncErrorKind) -> Diagnostic {
    match kind {
        SyncErrorKind::Filesystem(kind) => {
            filesystem_diagnostic(*kind, "Could not synchronize the working tree")
        }
        SyncErrorKind::Lock(kind) => lock_diagnostic(kind),
        SyncErrorKind::State(kind) => state_diagnostic(*kind),
        SyncErrorKind::Cache(kind) => classify_cache(kind),
        SyncErrorKind::WorktreePath { kind, path } => {
            let diagnostic = match kind {
                WorktreePathFailureKind::NotMaterializable => {
                    super::worktree_path::not_materializable_diagnostic()
                }
                WorktreePathFailureKind::SymlinkAncestor => {
                    super::worktree_path::symlink_ancestor_diagnostic()
                }
                WorktreePathFailureKind::NestedRepository => {
                    super::worktree_path::nested_repository_diagnostic()
                }
                WorktreePathFailureKind::InfrastructurePath => {
                    super::worktree_path::infrastructure_path_diagnostic()
                }
                WorktreePathFailureKind::UnsupportedFileType => {
                    super::worktree_path::symlink_diagnostic()
                }
                WorktreePathFailureKind::RenameRecovery => {
                    super::worktree_path::rename_recovery_diagnostic()
                }
                WorktreePathFailureKind::Filesystem(kind) => {
                    filesystem_diagnostic(*kind, "Could not access this path")
                }
            };
            diagnostic.with_subject(UserLine::path_text(path))
        }
        SyncErrorKind::FileState { kind, path } => {
            let diagnostic = match kind {
                FileStateFailureKind::UnsupportedFileType => {
                    Diagnostic::new("Expected an existing regular file")
                }
                FileStateFailureKind::Conflict => {
                    Diagnostic::new("A file was modified concurrently")
                        .with_hint(CONCURRENT_WRITER_HINT)
                }
            };
            with_optional_path(diagnostic, path.as_deref())
        }
        SyncErrorKind::WorktreeMutation { kind, path } => with_optional_path(
            filesystem_diagnostic(*kind, "Could not synchronize the working tree"),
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
    match kind {
        CacheFailureKind::InUse => cache_in_use_diagnostic(),
        CacheFailureKind::PermissionDenied => filesystem_diagnostic(
            FilesystemFailureKind::PermissionDenied,
            CACHE_UNAVAILABLE_SUMMARY,
        ),
        CacheFailureKind::StorageExhausted => {
            let kind = FilesystemFailureKind::StorageExhausted;
            filesystem_diagnostic(kind, CACHE_UNAVAILABLE_SUMMARY)
                .with_hint(super::problem::cache_write_hint(kind))
        }
        CacheFailureKind::Unavailable => Diagnostic::new(CACHE_UNAVAILABLE_SUMMARY),
        CacheFailureKind::ObjectMissing => Diagnostic::new("Could not read a cached object"),
        CacheFailureKind::Materialization(modes) => {
            Diagnostic::new("Could not materialize a cached object").with_hint(UserLine::compose([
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
            ]))
        }
    }
}

pub(super) fn classify_gitignore(kind: &GitIgnoreFailureKind) -> Diagnostic {
    match kind {
        GitIgnoreFailureKind::Lock(kind) => lock_diagnostic(kind),
        GitIgnoreFailureKind::Configuration(scope, kind) => {
            configuration_diagnostic(kind, config_load_summary(*scope))
        }
        GitIgnoreFailureKind::State(kind) => state_diagnostic(*kind),
        GitIgnoreFailureKind::Filesystem(kind) => {
            filesystem_diagnostic(*kind, "Could not reconcile .gitignore")
        }
        GitIgnoreFailureKind::UnsupportedFileType => Diagnostic::new(
            ".gitignore is not a regular file",
        )
        .with_hint("Use a regular file for `.gitignore`. Gat cannot update a symlink or other special file."),
        GitIgnoreFailureKind::Conflict => {
            Diagnostic::new(".gitignore was modified concurrently")
                .with_hint(CONCURRENT_WRITER_HINT)
        }
    }
}

fn classify_mutation_authority(kind: &MutationAuthorityFailureKind) -> Diagnostic {
    match kind {
        MutationAuthorityFailureKind::Cancelled => cancelled("Operation cancelled"),
        MutationAuthorityFailureKind::Access(kind) => repository_access_diagnostic(kind),
        MutationAuthorityFailureKind::Configuration(scope, kind) => {
            configuration_diagnostic(kind, config_load_summary(*scope))
        }
        MutationAuthorityFailureKind::ConfigurationChanged(scope) => {
            super::repository::configuration_changed_diagnostic(*scope)
        }
        MutationAuthorityFailureKind::MountPending => super::mount::pending_diagnostic(),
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

    /// Sync and the commands that inspect the path themselves state one
    /// refusal in the same words.
    #[test]
    fn a_refused_path_reads_the_same_as_outside_reconciliation() {
        use gat_io::WorktreePathError;
        let path = || "data/a.bin".to_string();
        let refusals = || {
            [
                WorktreePathError::NotMaterializable { path: path() },
                WorktreePathError::SymlinkAncestor {
                    path: path(),
                    ancestor: PathBuf::from("private-ancestor-marker"),
                    verb: "mutate",
                },
                WorktreePathError::NestedRepository { path: path() },
                WorktreePathError::RenameRecovery {
                    path: path(),
                    source: std::io::Error::other("private-marker"),
                },
            ]
        };
        let summaries = [
            "Path cannot be represented on this host",
            "Path traverses a symlinked ancestor directory",
            "This path is inside a nested Git repository",
            "Could not restore a temporarily renamed entry",
        ];
        for ((refusal, same), summary) in refusals().into_iter().zip(refusals()).zip(summaries) {
            let reconciled: Failure = SyncError::from(refusal).into();
            let direct: Failure = same.into();
            let diagnostic = reconciled.diagnostic();
            assert_eq!(diagnostic.summary(), summary);
            assert_eq!(diagnostic.subject(), Some("data/a.bin"));
            assert_eq!(
                format!("{diagnostic:?}"),
                format!("{:?}", direct.diagnostic())
            );
            assert!(!format!("{diagnostic:?}").contains("marker"));
        }
    }

    #[test]
    fn a_repository_lock_failure_reads_the_same_as_outside_reconciliation() {
        for io_kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::StorageFull,
            std::io::ErrorKind::Other,
        ] {
            let failure: Failure = SyncError::from(AtomicError::DirectoryUnavailable {
                path: PathBuf::from("private-lock-path-marker"),
                source: std::io::Error::from(io_kind),
            })
            .into();
            let direct =
                repository_access_diagnostic(&gat_engine::RepositoryAccessFailureKind::Filesystem(
                    FilesystemFailureKind::from(&std::io::Error::from(io_kind)),
                ));
            assert_eq!(format!("{:?}", failure.diagnostic()), format!("{direct:?}"));
        }
    }

    #[test]
    fn lock_diagnostic_hides_physical_path() {
        let marker = "private-lock-path-marker";
        let error = SyncError::from(LockError::Atomic(AtomicError::LockTimedOut {
            path: PathBuf::from(marker),
        }));
        let failure: Failure = error.into();
        let diagnostic = failure.diagnostic();

        assert_eq!(
            diagnostic.summary(),
            "Another Gat process is modifying this repository"
        );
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
        assert_eq!(
            diagnostic.summary(),
            "Another Gat process is using the local object cache"
        );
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

        assert_eq!(diagnostic.summary(), "Gat's local state is corrupted");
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
        assert_eq!(failure.diagnostic().summary(), "Could not access this path");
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
    fn a_secondary_rename_failure_identifies_the_recovery_copy() {
        let primary = gat_io::WorktreePathError::NotMaterializable {
            path: "data/a.bin".into(),
        };
        let saved = "data/.gat-materialize-xyz.rename";
        let flush = gat_io::WorktreePathError::RenameRecovery {
            path: saved.into(),
            source: std::io::Error::other("private-marker"),
        };
        let failure = Failure::from(gat_engine::test_support::sync_flush_failure(
            primary.into(),
            flush.into(),
        ));
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.subject(), Some("data/a.bin"));
        let hints = diagnostic.hints().join(" ");
        assert!(hints.contains(saved));
        assert!(!hints.contains("gat sync"));
        assert!(!format!("{diagnostic:?}").contains("private-marker"));
    }

    #[test]
    fn path_io_and_configuration_causes_survive_reconciliation() {
        let failure: Failure = gat_engine::SyncError::from(gat_io::WorktreePathError::Io {
            operation: "SENTINEL_OPERATION",
            path: gat_core::lexical_path::GatPath::parse_canonical("data/a.bin").unwrap(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "SENTINEL_SOURCE"),
        })
        .into();
        assert_eq!(failure.diagnostic().summary(), "Could not access this path");
        assert!(!format!("{:?}", failure.diagnostic()).contains("SENTINEL"));
        assert_eq!(failure.diagnostic().subject(), Some("data/a.bin"));

        let failure: Failure =
            gat_engine::SyncError::from(gat_engine::RepositoryError::ConfigLoad {
                scope: gat_core::config::ConfigScope::Project,
                source: Box::new(gat_io::ConfigError::Invalid {
                    path: "repo/gat.yaml".into(),
                    problem: gat_core::config::ConfigDocumentProblem::UnsupportedVersion {
                        found: 99,
                        expected: 1,
                    },
                    location: None,
                    source: None,
                }),
            })
            .into();
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not load the project gat.yaml"
        );
        assert_eq!(failure.diagnostic().subject(), Some("repo/gat.yaml"));
    }
}
