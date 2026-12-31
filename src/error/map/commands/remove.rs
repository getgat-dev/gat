//! `Failure` mapping for `gat_command::RemoveError`.

use super::super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_command::RemoveError;
use gat_core::lexical_path::GatPath;
use gat_engine::{LockOutcome, RepositoryMutationError, WorktreeRemoveError};

/// The most edited files a refusal names.
const LISTED_EDITS: usize = 10;

impl From<RemoveError> for Failure {
    fn from(err: RemoveError) -> Self {
        match err {
            RemoveError::NoMatch { path } => Self::new(
                Diagnostic::new("No tracked files matched")
                    .with_subject(UserLine::gat_subpath(&path))
                    .with_hint(UserLine::compose([
                        UserLine::authored("Run "),
                        UserLine::command("gat ls-files"),
                        UserLine::authored(
                            " to list tracked files. Quote glob patterns to let Gat expand them.",
                        ),
                    ])),
            ),
            RemoveError::LocalEdits { paths } => Self::new(local_edits(&paths)),
            RemoveError::MountOwned(source) => source.into(),
            RemoveError::Path(source) => source.into(),
            RemoveError::Lexical(source) => source.into(),
            RemoveError::Glob(source) => source.into(),
            RemoveError::Acquisition(source) => (*source).into(),
            RemoveError::PathPolicy(source) => source.into(),
            RemoveError::RepositoryMutation(source) => mutation_failure(*source),
            RemoveError::Cleanup(source) => after_publication(
                cleanup_failure(*source),
                "Working-tree cleanup failed; some selected files or empty directories may \
                 remain. Materialized ownership and .gitignore have not been updated.",
            ),
            RemoveError::ForgetMaterialized(source) => after_publication(
                (*source).into(),
                "Materialized ownership cleanup failed; .gitignore has not been updated.",
            ),
        }
    }
}

fn mutation_failure(error: RepositoryMutationError) -> Failure {
    let stage = match error.lock_outcome() {
        LockOutcome::Unchanged => return error.into(),
        LockOutcome::Uncertain => {
            return Failure::from(error).map_diagnostic(|diagnostic| {
                diagnostic
                    .without_hints()
                    .with_detail(
                        "gat.lock may still track some of the selected paths. No working-tree \
                         file was deleted.",
                    )
                    .with_hint(UserLine::compose([
                        UserLine::authored("Inspect gat.lock, then use "),
                        UserLine::command("gat rm"),
                        UserLine::authored(" for the paths it still tracks."),
                    ]))
            });
        }
        LockOutcome::Published if matches!(error, RepositoryMutationError::Publish { .. }) => {
            "Working-tree files and .gitignore have not been updated."
        }
        LockOutcome::Published => {
            "Reconciling .gitignore failed; materialized ownership cleanup completed."
        }
    };
    after_publication(error.into(), stage)
}

fn local_edits(paths: &[GatPath]) -> Diagnostic {
    let listed = &paths[..paths.len().min(LISTED_EDITS)];
    let mut diagnostic = listed.iter().map(UserLine::gat_path).fold(
        Diagnostic::new(UserLine::compose([
            UserLine::authored("Local edits would be lost in "),
            UserLine::counted(paths.len(), "file", "files"),
        ])),
        Diagnostic::with_detail,
    );
    let unlisted = paths.len() - listed.len();
    if unlisted > 0 {
        diagnostic = diagnostic.with_detail(UserLine::compose([
            UserLine::authored("and "),
            UserLine::counted(unlisted, "more file", "more files"),
        ]));
    }
    diagnostic.with_hint(
        "Nothing was removed. Use `--cached` to keep the files, or `--force` to delete them \
         with their edits.",
    )
}

fn cleanup_failure(error: WorktreeRemoveError) -> Failure {
    let (path, source, summary) = match error {
        WorktreeRemoveError::Path(source) => return source.into(),
        WorktreeRemoveError::Delete {
            ref path,
            ref source,
        } => (path, source, "Could not delete a working-tree file"),
        WorktreeRemoveError::Changed { path } => {
            return Failure::new(
                Diagnostic::new("A file changed while it was being removed and was kept")
                    .with_subject(UserLine::gat_path(&path)),
            );
        }
    };
    let diagnostic =
        super::super::io_diagnostic(source, summary).with_subject(UserLine::gat_path(path));
    Failure::new(diagnostic)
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

    const SENTINEL: &str = "SENTINEL_LOW_LEVEL_REMOVE_DETAIL";

    fn assert_partial(failure: &Failure, cause: &str) {
        let diagnostic = failure.diagnostic();
        let detail = diagnostic.detail().unwrap();
        assert!(detail.contains(cause) && detail.contains("already published"));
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
    }

    #[test]
    fn an_unmatched_argument_is_an_expected_error_with_a_safe_subject() {
        let path = gat_core::lexical_path::GatPath::parse_canonical("no\n\u{1b}[31m*.bin").unwrap();
        let failure: Failure = RemoveError::NoMatch {
            path: gat_core::lexical_path::GatSubpath::Path(path),
        }
        .into();
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.summary(), "No tracked files matched");
        let subject = diagnostic.subject().unwrap();
        assert!(subject.contains("*.bin"), "{subject}");
        assert!(!subject.contains(['\n', '\u{1b}']), "{subject:?}");
        assert!(diagnostic.hints().join(" ").contains("`gat ls-files`"));
    }

    #[test]
    fn a_refusal_names_the_first_edited_files_and_counts_the_rest() {
        let paths: Vec<_> = (0..LISTED_EDITS + 2)
            .map(|index| GatPath::parse_canonical(&format!("data/{index:02}.bin")).unwrap())
            .collect();
        for (count, summary, rest) in [
            (1, "Local edits would be lost in 1 file", None),
            (LISTED_EDITS, "Local edits would be lost in 10 files", None),
            (
                LISTED_EDITS + 2,
                "Local edits would be lost in 12 files",
                Some("and 2 more files"),
            ),
        ] {
            let failure: Failure = RemoveError::LocalEdits {
                paths: paths[..count].to_vec(),
            }
            .into();
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.summary(), summary);
            let detail = diagnostic.detail().unwrap();
            assert_eq!(detail.matches(".bin").count(), count.min(LISTED_EDITS));
            assert_eq!(detail.contains("more file"), rest.is_some());
            assert!(rest.is_none_or(|rest| detail.contains(rest)), "{detail}");
            let hints = diagnostic.hints().join(" ");
            assert!(hints.contains("`--cached`") && hints.contains("`--force`"));
        }
    }

    #[test]
    fn cleanup_maps_io_kinds_and_sanitizes_paths_without_rendering_sources() {
        for (kind, cause) in [
            (std::io::ErrorKind::PermissionDenied, "Permission denied."),
            (
                std::io::ErrorKind::StorageFull,
                "The storage device is full.",
            ),
            (std::io::ErrorKind::Other, ""),
        ] {
            let path =
                gat_core::lexical_path::GatPath::parse_canonical("unsafe\n\u{1b}[31m.bin").unwrap();
            let source = std::io::Error::new(kind, SENTINEL);
            let failure: Failure =
                RemoveError::Cleanup(Box::new(WorktreeRemoveError::Delete { path, source })).into();
            assert_partial(&failure, cause);
            assert!(!failure.diagnostic().subject().unwrap().contains('\n'));
            assert!(failure.diagnostic().summary().contains("delete"));
        }
    }

    #[test]
    fn metadata_stages_preserve_classification_and_publication_context() {
        let forget = || {
            Box::new(RepositoryMutationError::ForgetMaterialized {
                source: Box::new(
                    gat_io::StateStoreError::InvalidRow {
                        detail: SENTINEL.into(),
                    }
                    .into(),
                ),
            })
        };
        let failure: Failure = RemoveError::ForgetMaterialized(forget()).into();
        assert_partial(&failure, "Gat's local state is corrupted.");
        // `--cached` relinquishes ownership before anything is published.
        let failure: Failure = RemoveError::RepositoryMutation(forget()).into();
        assert_eq!(
            failure.diagnostic().summary(),
            "Gat couldn't relinquish the selected working files"
        );
        assert!(
            !failure
                .diagnostic()
                .detail()
                .unwrap()
                .contains("already published")
        );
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
        assert_partial(&failure, "Could not confirm exclusive access to gat.lock");
        assert!(
            failure
                .diagnostic()
                .detail()
                .unwrap()
                .contains("ownership cleanup completed")
        );
    }

    #[test]
    fn a_failed_publication_says_what_became_of_the_lock_and_the_files() {
        let detail = |lock| {
            let failure: Failure =
                RemoveError::RepositoryMutation(Box::new(RepositoryMutationError::Publish {
                    lock,
                    source: Box::new(
                        gat_io::StateStoreError::InvalidRow {
                            detail: String::new(),
                        }
                        .into(),
                    ),
                }))
                .into();
            failure.diagnostic().detail().unwrap()
        };
        assert!(!detail(LockOutcome::Unchanged).contains("gat.lock"));
        let uncertain = detail(LockOutcome::Uncertain);
        assert!(uncertain.contains("may still track some"));
        assert!(uncertain.contains("No working-tree file was deleted"));
        let published = detail(LockOutcome::Published);
        assert!(published.contains("already published"));
        assert!(published.contains("Working-tree files and .gitignore have not been updated"));
        assert!(!published.contains("ownership cleanup completed"));
    }
}
