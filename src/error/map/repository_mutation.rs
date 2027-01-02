//! Root-owned presentation for engine repository-state workflow errors.

use crate::error::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_engine::{RepositoryMutationError, RepositoryStateError};

impl From<RepositoryStateError> for Failure {
    fn from(err: RepositoryStateError) -> Self {
        let diagnostic = match &err {
            RepositoryStateError::Cancelled => super::cancelled("Operation cancelled"),
            RepositoryStateError::Open { source } => {
                stage_diagnostic(source, "Gat couldn't open this repository's local state")
            }
            RepositoryStateError::Refresh { source } => stage_diagnostic(
                source,
                "Gat couldn't refresh this repository's tracked state",
            ),
            RepositoryStateError::Read { source } => {
                stage_diagnostic(source, "Gat couldn't read this repository's tracked state")
            }
            RepositoryStateError::Verify { source } => {
                stage_diagnostic(source, "Gat couldn't verify the selected working files")
            }
            RepositoryStateError::Discover { .. } => {
                Diagnostic::new("Gat couldn't discover files in this repository")
            }
            RepositoryStateError::UnrepresentablePath { path, .. } => {
                Diagnostic::new("Gat cannot track a file with this name")
                    .with_subject(UserLine::path(std::path::Path::new(path)))
                    .with_detail(
                        "Tracked names must be valid UTF-8 and cannot contain a backslash.",
                    )
                    .with_hint("Rename the file, or exclude it in `.gatignore`.")
            }
            RepositoryStateError::GatIgnore { source } => {
                super::io_diagnostic(source, "Gat couldn't read this repository's .gatignore")
            }
            RepositoryStateError::Ingest { source } => {
                stage_diagnostic(source, "Gat couldn't store the selected file content")
            }
        };
        Self::new(diagnostic)
    }
}

impl From<RepositoryMutationError> for Failure {
    fn from(err: RepositoryMutationError) -> Self {
        let diagnostic = match &err {
            RepositoryMutationError::Stale => Diagnostic::new(
                "Repository state changed during preparation",
            )
            .with_hint(super::desired_revision::RERUN_HINT),
            RepositoryMutationError::DirectoryConflict { ancestor, descendant } => Diagnostic::new(
                "Gat cannot track a path as both a file and a directory",
            )
            .with_subject(UserLine::path_text(ancestor))
            .with_detail(UserLine::compose([
                UserLine::path_text(descendant),
                UserLine::authored(" requires this path to be a directory."),
            ]))
            .with_hint("Choose a different path, or use `gat rm --cached` to stop tracking the conflicting path first."),
            RepositoryMutationError::Acquire { source } => {
                stage_diagnostic(source, "Gat couldn't start the repository update")
            }
            RepositoryMutationError::Read { source } => stage_diagnostic(
                source,
                "Gat couldn't read the repository state being updated",
            ),
            RepositoryMutationError::CheckEdits { source } => {
                stage_diagnostic(source, "Gat couldn't check the selected files for local edits")
            }
            RepositoryMutationError::Publish { source, .. } => {
                stage_diagnostic(source, "Gat couldn't publish the updated tracked state")
            }
            RepositoryMutationError::ForgetMaterialized { source } => {
                stage_diagnostic(source, "Gat couldn't relinquish the selected working files")
            }
            RepositoryMutationError::ReconcileGitIgnore { source } => {
                stage_diagnostic(source, "Gat couldn't reconcile .gitignore")
            }
        };
        Self::new(diagnostic)
    }
}

/// Names the workflow stage in the summary and demotes the classified cause to a detail.
fn stage_diagnostic(source: &gat_engine::SyncError, summary: &'static str) -> Diagnostic {
    super::sync::classify(source).reframe(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, thiserror::Error)]
    #[error("SENTINEL_LOW_LEVEL_MUTATION_DETAIL")]
    struct Sentinel;

    #[test]
    fn proposed_directory_conflict_is_a_single_line_path_conflict() {
        let failure = Failure::from(RepositoryMutationError::DirectoryConflict {
            ancestor: "src".into(),
            descendant: "src/child\nSENTINEL_INJECTED_LINE".into(),
        });
        assert_eq!(
            failure.diagnostic().summary(),
            "Gat cannot track a path as both a file and a directory"
        );
        let detail = failure.diagnostic().detail().unwrap();
        assert!(detail.contains("src/child"));
        assert_eq!(detail.lines().count(), 1);
    }

    #[test]
    fn engine_mutation_sources_are_never_rendered() {
        let failure: Failure = RepositoryMutationError::Publish {
            lock: gat_engine::LockOutcome::Unchanged,
            source: Box::new(
                gat_io::AtomicError::PublishFailed {
                    path: "gat.lock".into(),
                    source: std::io::Error::other(Sentinel),
                }
                .into(),
            ),
        }
        .into();

        assert!(
            !failure
                .diagnostic()
                .summary()
                .contains("SENTINEL_LOW_LEVEL_MUTATION_DETAIL")
        );
    }

    #[test]
    fn engine_preparation_sources_are_never_rendered() {
        let failure: Failure = RepositoryStateError::Discover {
            source: Box::new(Sentinel),
        }
        .into();

        assert!(
            !failure
                .diagnostic()
                .summary()
                .contains("SENTINEL_LOW_LEVEL_MUTATION_DETAIL")
        );
    }

    #[test]
    fn gatignore_physical_path_is_never_rendered() {
        const SENTINEL_PATH: &str = "/SENTINEL/physical/repository/.gatignore";

        let failure: Failure = RepositoryStateError::GatIgnore {
            source: std::io::Error::other(SENTINEL_PATH),
        }
        .into();

        assert_eq!(
            failure.diagnostic().summary(),
            "Gat couldn't read this repository's .gatignore"
        );
        assert_eq!(failure.diagnostic().subject(), None);
        assert!(!failure.diagnostic().summary().contains(SENTINEL_PATH));
    }

    #[test]
    fn a_stage_failure_states_its_cause_before_the_details_about_it() {
        let failure = Failure::from(RepositoryMutationError::Acquire {
            source: Box::new(
                gat_io::AtomicError::LockTimedOut {
                    path: "SENTINEL".into(),
                }
                .into(),
            ),
        });
        assert_eq!(
            failure.diagnostic().summary(),
            "Gat couldn't start the repository update"
        );
        assert_eq!(
            failure.diagnostic().detail().as_deref(),
            Some(
                "Another Gat process is modifying this repository.\n\
                 It will release the lock automatically when it finishes or exits."
            )
        );
    }

    #[test]
    fn mutation_stages_preserve_state_lock_and_filesystem_classifications() {
        fn causes() -> Vec<(gat_engine::SyncError, &'static str)> {
            vec![
                (
                    gat_io::StateStoreError::OpenFailed {
                        path: "SENTINEL".into(),
                        source: gat_io::StateSqlError::for_test(gat_io::StateSqlErrorKind::Busy),
                    }
                    .into(),
                    "Another process is using Gat's local state.",
                ),
                (
                    gat_io::StateStoreError::InvalidRow {
                        detail: "SENTINEL".into(),
                    }
                    .into(),
                    "Gat's local state is corrupted.",
                ),
                (
                    gat_io::StateStoreError::UnsupportedSchemaVersion {
                        path: "SENTINEL".into(),
                        found: 99,
                        expected: 1,
                    }
                    .into(),
                    "Gat's local state uses an unsupported format version.",
                ),
                (
                    gat_io::AtomicError::LockTimedOut {
                        path: "SENTINEL".into(),
                    }
                    .into(),
                    "Another Gat process is modifying this repository.",
                ),
                (
                    gat_io::AtomicError::PublishFailed {
                        path: "SENTINEL".into(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::PermissionDenied,
                            "SENTINEL",
                        ),
                    }
                    .into(),
                    "Permission denied.",
                ),
                (
                    gat_io::AtomicError::WriteFailed {
                        path: "SENTINEL".into(),
                        source: std::io::Error::new(std::io::ErrorKind::StorageFull, "SENTINEL"),
                    }
                    .into(),
                    "The storage device is full.",
                ),
            ]
        }
        for stage in 0..5 {
            for (source, cause) in causes() {
                let source = Box::new(source);
                let error = match stage {
                    0 => RepositoryMutationError::Acquire { source },
                    1 => RepositoryMutationError::Read { source },
                    2 => RepositoryMutationError::Publish {
                        lock: gat_engine::LockOutcome::Unchanged,
                        source,
                    },
                    3 => RepositoryMutationError::ForgetMaterialized { source },
                    _ => RepositoryMutationError::ReconcileGitIgnore { source },
                };
                let failure: Failure = error.into();
                let diagnostic = failure.diagnostic();
                assert!(diagnostic.detail().unwrap().contains(cause));
                let rendered = format!(
                    "{} {:?} {:?} {:?}",
                    diagnostic.summary(),
                    diagnostic.detail(),
                    diagnostic.subject(),
                    diagnostic.hints()
                );
                assert!(!rendered.contains("SENTINEL"));
            }
        }
    }

    #[test]
    fn preparation_preserves_underlying_state_and_cache_failures() {
        for stage in 0..5 {
            let source = Box::new(
                gat_io::StateStoreError::InvalidRow {
                    detail: "SENTINEL".into(),
                }
                .into(),
            );
            let error = match stage {
                0 => RepositoryStateError::Open { source },
                1 => RepositoryStateError::Refresh { source },
                2 => RepositoryStateError::Read { source },
                3 => RepositoryStateError::Verify { source },
                _ => RepositoryStateError::Ingest { source },
            };
            let failure: Failure = error.into();
            assert_eq!(
                failure.diagnostic().detail().as_deref(),
                Some("Gat's local state is corrupted.")
            );
            crate::error::map::assert_sentinel_hidden(&failure, "SENTINEL");
        }
    }

    #[test]
    fn a_selected_file_that_cannot_be_read_is_named() {
        let path = || gat_core::lexical_path::GatPath::parse_canonical("data/a.bin").unwrap();
        let unreadable = || gat_io::WorktreePathError::Io {
            operation: "SENTINEL_OPERATION",
            path: path(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "SENTINEL_SOURCE"),
        };
        let changed = || gat_io::WorktreeMutationError::WorkingFileState {
            path: path(),
            source: gat_io::FileStateError::Observed {
                path: "SENTINEL_PHYSICAL_PATH".into(),
            },
        };
        for (source, cause) in [
            (
                gat_engine::SyncError::from(unreadable()),
                "Could not access this path.",
            ),
            (changed().into(), "A file was modified concurrently."),
        ] {
            let failure: Failure = RepositoryStateError::Ingest {
                source: Box::new(source),
            }
            .into();
            let diagnostic = failure.diagnostic();
            assert_eq!(
                diagnostic.summary(),
                "Gat couldn't store the selected file content"
            );
            assert_eq!(diagnostic.subject(), Some("data/a.bin"));
            assert!(diagnostic.detail().unwrap().contains(cause));
            crate::error::map::assert_sentinel_hidden(&failure, "SENTINEL");
        }
    }
}
