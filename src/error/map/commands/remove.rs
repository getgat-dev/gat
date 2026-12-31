//! `Failure` mapping for `gat_command::RemoveError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::RemoveError;
use gat_core::lexical_path::GatPath;
use gat_engine::WorktreeRemoveError;

/// The most edited files a refusal names.
const LISTED_EDITS: usize = 10;

impl From<RemoveError> for Failure {
    fn from(err: RemoveError) -> Self {
        match err {
            RemoveError::NoMatch { path } => Self::new(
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
            RemoveError::LocalEdits { paths } => Self::new(local_edits(&paths)),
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
            RemoveError::ForgetMaterialized(source) => after_publication(
                (*source).into(),
                "Materialized ownership cleanup failed; .gitignore has not been updated.",
            ),
        }
    }
}

fn local_edits(paths: &[GatPath]) -> Diagnostic {
    let listed = &paths[..paths.len().min(LISTED_EDITS)];
    let mut diagnostic = listed.iter().map(UserLine::gat_path).fold(
        Diagnostic::new(
            ErrorCode::Conflict,
            UserLine::compose([
                UserLine::authored("Local edits would be lost in "),
                UserLine::counted(paths.len(), "file", "files"),
            ]),
        ),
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
                Diagnostic::new(
                    ErrorCode::Conflict,
                    "A file changed while it was being removed and was kept",
                )
                .with_subject(UserLine::gat_path(&path)),
            );
        }
    };
    let diagnostic = Diagnostic::new(super::super::io_code(source), summary)
        .with_subject(UserLine::gat_path(path));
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
            assert_eq!(diagnostic.code(), ErrorCode::Conflict);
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
        for (kind, code) in [
            (
                std::io::ErrorKind::PermissionDenied,
                ErrorCode::PermissionDenied,
            ),
            (std::io::ErrorKind::StorageFull, ErrorCode::StorageExhausted),
            (std::io::ErrorKind::Other, ErrorCode::FilesystemUnavailable),
        ] {
            let path =
                gat_core::lexical_path::GatPath::parse_canonical("unsafe\n\u{1b}[31m.bin").unwrap();
            let source = std::io::Error::new(kind, SENTINEL);
            let failure: Failure =
                RemoveError::Cleanup(Box::new(WorktreeRemoveError::Delete { path, source })).into();
            assert_partial(&failure, code);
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
        assert_partial(&failure, ErrorCode::StateCorrupt);
        // `--cached` relinquishes ownership before anything is published.
        let failure: Failure = RemoveError::RepositoryMutation(forget()).into();
        assert_eq!(failure.diagnostic().code(), ErrorCode::StateCorrupt);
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
