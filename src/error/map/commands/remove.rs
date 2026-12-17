//! `Failure` mapping for `gat_command::RemoveError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::RemoveError;
use gat_engine::WorktreeRemoveError;

impl From<RemoveError> for Failure {
    fn from(err: RemoveError) -> Self {
        match err {
            RemoveError::NoMatch { path } => Self::expected(
                Diagnostic::new(ErrorCode::InvalidArgumentValue, "No tracked files matched")
                    .with_subject(UserLine::gat_subpath(&path))
                    .with_hint(UserLine::compose([
                        UserLine::authored("Run "),
                        UserLine::command("gat ls-files"),
                        UserLine::authored(
                            " to list tracked files. Quote glob patterns to let Gat expand them.",
                        ),
                    ])),
            ),
            RemoveError::MountOwned(source) => source.into(),
            RemoveError::Path(source) => source.into(),
            RemoveError::Lexical(source) => source.into(),
            RemoveError::Glob(source) => source.into(),
            RemoveError::Acquisition(source) => (*source).into(),
            RemoveError::PathPolicy(source) => source.into(),
            RemoveError::RepositoryMutation(source) if source.is_after_publication() => {
                after_publication(
                    (*source).into(),
                    "Reconciling .gitignore failed; materialized ownership cleanup completed.",
                )
            }
            RemoveError::RepositoryMutation(source) => (*source).into(),
            RemoveError::Cleanup(source) => after_publication(
                cleanup_failure(*source),
                "Working-tree cleanup failed; some selected files or empty directories may \
                 remain. Materialized ownership and .gitignore have not been updated.",
            ),
            RemoveError::ForgetMaterialized { cached, source } => {
                let failure = after_publication(
                    (*source).into(),
                    "Materialized ownership cleanup failed; .gitignore has not been updated.",
                );
                if !cached {
                    return failure;
                }
                failure.map_diagnostic(|diagnostic| {
                    diagnostic.with_hint(UserLine::compose([
                        UserLine::authored("Preserve the retained files before running "),
                        UserLine::command("gat sync"),
                        UserLine::authored(": stale ownership may cause sync to delete them."),
                    ]))
                })
            }
        }
    }
}

fn cleanup_failure(error: WorktreeRemoveError) -> Failure {
    let (path, source, summary) = match error {
        WorktreeRemoveError::Path(source) => return source.into(),
        WorktreeRemoveError::Delete {
            ref path,
            ref source,
        } => (path, source, "Could not delete a working-tree file"),
        WorktreeRemoveError::Prune {
            ref path,
            ref source,
        } => (
            path,
            source,
            "Could not prune an empty working-tree directory",
        ),
    };
    let diagnostic = Diagnostic::new(super::super::io_code(source), summary)
        .with_subject(UserLine::gat_path(path));
    Failure::with_source(diagnostic, error)
}

/// Rewords a failure that happened after removals were published: earlier
/// hints may suggest retrying, which cannot resume `gat rm`.
fn after_publication(failure: Failure, stage: &'static str) -> Failure {
    failure.map_diagnostic(|diagnostic| {
        diagnostic
            .without_hints()
            .with_detail(
                "Removals were already published to gat.lock; the selected paths are no longer \
                 tracked.",
            )
            .with_detail(stage)
            .with_hint(UserLine::compose([
                UserLine::authored("Repeating the same "),
                UserLine::command("gat rm"),
                UserLine::authored(
                    " does not resume cleanup for these paths. Inspect the remaining files and \
                     metadata before further cleanup.",
                ),
            ]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_engine::RepositoryMutationError;

    const SENTINEL: &str = "SENTINEL_LOW_LEVEL_REMOVE_DETAIL";

    fn assert_partial(failure: &Failure, code: ErrorCode) {
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), code);
        assert!(diagnostic.detail().unwrap().contains("already published"));
        assert!(diagnostic.hints().join(" ").contains("does not resume"));
        let rendered = format!(
            "{} {:?} {:?} {:?}",
            diagnostic.summary(),
            diagnostic.subject(),
            diagnostic.detail(),
            diagnostic.hints()
        );
        assert!(!rendered.contains(SENTINEL));
        assert!(!rendered.contains('\u{1b}'));
        assert!(failure.technical_source().is_some());
    }

    #[test]
    fn an_unmatched_argument_is_an_expected_error_with_a_safe_subject() {
        let path = gat_core::lexical_path::GatPath::parse_canonical("no\n\u{1b}[31m*.bin").unwrap();
        let failure: Failure = RemoveError::NoMatch {
            path: gat_core::lexical_path::GatSubpath::Path(path),
        }
        .into();
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::InvalidArgumentValue);
        let subject = diagnostic.subject().unwrap();
        assert!(subject.contains("*.bin"), "{subject}");
        assert!(!subject.contains(['\n', '\u{1b}']), "{subject:?}");
        assert!(diagnostic.hints().join(" ").contains("`gat ls-files`"));
    }

    #[test]
    fn cleanup_maps_io_kinds_and_sanitizes_paths_without_rendering_sources() {
        for (kind, code) in [
            (
                std::io::ErrorKind::PermissionDenied,
                ErrorCode::PermissionDenied,
            ),
            (std::io::ErrorKind::StorageFull, ErrorCode::StorageExhausted),
            (std::io::ErrorKind::Other, ErrorCode::FilesystemUnavailable),
        ] {
            for prune in [false, true] {
                let path =
                    gat_core::lexical_path::GatPath::parse_canonical("unsafe\n\u{1b}[31m.bin")
                        .unwrap();
                let source = std::io::Error::new(kind, SENTINEL);
                let error = if prune {
                    WorktreeRemoveError::Prune { path, source }
                } else {
                    WorktreeRemoveError::Delete { path, source }
                };
                let failure: Failure = RemoveError::Cleanup(Box::new(error)).into();
                assert_partial(&failure, code);
                assert!(!failure.diagnostic().subject().unwrap().contains('\n'));
                assert!(failure.diagnostic().summary().contains(if prune {
                    "prune"
                } else {
                    "delete"
                }));
            }
        }
    }

    #[test]
    fn metadata_stages_preserve_classification_and_cached_recovery_context() {
        for cached in [false, true] {
            let failure: Failure = RemoveError::ForgetMaterialized {
                cached,
                source: Box::new(RepositoryMutationError::ForgetMaterialized {
                    source: Box::new(
                        gat_io::StateStoreError::InvalidRow {
                            detail: SENTINEL.into(),
                        }
                        .into(),
                    ),
                }),
            }
            .into();
            assert_partial(&failure, ErrorCode::StateCorrupt);
            assert_eq!(
                failure
                    .diagnostic()
                    .hints()
                    .join(" ")
                    .contains("stale ownership"),
                cached
            );
        }
        let failure: Failure = RemoveError::RepositoryMutation(Box::new(
            RepositoryMutationError::ReconcileGitIgnore {
                source: Box::new(
                    gat_io::AtomicError::PublishFailed {
                        path: ".gitignore".into(),
                        source: std::io::Error::other(SENTINEL),
                    }
                    .into(),
                ),
            },
        ))
        .into();
        assert_partial(&failure, ErrorCode::FilesystemUnavailable);
        assert!(
            failure
                .diagnostic()
                .detail()
                .unwrap()
                .contains("ownership cleanup completed")
        );
    }
}
