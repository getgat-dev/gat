//! `Failure` mapping for `gat_engine::MergeDriverError`.

use super::super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_core::lock::MergeConflict;
use gat_core::oid::Oid;
use gat_engine::MergeDriverError as EngineError;

/// Renders one side of a conflicting entry for the diagnostic detail --
/// `Some(oid)` as its content hash, `None` as an explicit "deleted"
/// marker, mirroring how the merge itself distinguishes an edit from a
/// removal.
fn describe(value: Option<&Oid>) -> UserLine {
    match value {
        Some(oid) => {
            UserLine::compose([UserLine::authored("blake3:"), UserLine::oid_value(oid)]).unbroken()
        }
        None => UserLine::authored("deleted"),
    }
}

/// Names the stage in the summary and the cause in a detail.
fn access_diagnostic(
    kind: gat_engine::RepositoryAccessFailureKind,
    summary: &'static str,
) -> Diagnostic {
    use gat_engine::RepositoryAccessFailureKind;
    match kind {
        RepositoryAccessFailureKind::Filesystem(kind) => {
            super::super::filesystem_diagnostic(kind, summary)
        }
        kind => super::super::repository::repository_access_diagnostic(kind).reframe(summary),
    }
}

impl From<EngineError> for Failure {
    fn from(err: EngineError) -> Self {
        match err {
            EngineError::Read {
                ref path,
                ref source,
                ..
            } => Self::new(
                access_diagnostic(source.kind(),
                    "Could not read a merge input file",
                )
                .with_subject(UserLine::path(path)),
            ),
            EngineError::Parse { source, .. } => source.into(),
            EngineError::SemanticConflict(MergeConflict::Paths(ref conflicts)) => {
                let summary = Diagnostic::new(
                    UserLine::compose([
                        UserLine::authored("gat.lock semantic merge conflict ("),
                        UserLine::counted(conflicts.len(), "path", "paths"),
                        UserLine::authored(" changed incompatibly on both sides)"),
                    ]),
                );
                let diagnostic = conflicts
                    .iter()
                    .map(|conflict| {
                        UserLine::compose([
                            UserLine::gat_path(&conflict.path),
                            UserLine::authored(": ours="),
                            describe(conflict.ours.as_ref()),
                            UserLine::authored(", theirs="),
                            describe(conflict.theirs.as_ref()),
                        ])
                    })
                    .fold(summary, Diagnostic::with_detail)
                    .with_hint(
                        "Resolve the conflicting paths manually in the merged gat.lock, then \
                         stage it.",
                    );
                Self::new(diagnostic)
            }
            EngineError::SemanticConflict(MergeConflict::DirectoryPrefix {
                ancestor,
                descendant,
            }) => Self::new(
                Diagnostic::new(
                    "Merge would track a file and its descendant",
                )
                .with_detail(UserLine::compose([
                    UserLine::path_text(&ancestor),
                    UserLine::authored(" conflicts with "),
                    UserLine::path_text(&descendant),
                ]))
                .with_hint(
                    "Keep either the file or its descendants in the merged gat.lock, then stage it.",
                ),
            ),
            EngineError::Publish {
                ref path,
                ref source,
                ..
            } => Self::new(
                access_diagnostic(source.kind(),
                    "Could not write the merged gat.lock",
                )
                .with_subject(UserLine::path(path)),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::GatPath;
    use gat_core::lock::Conflict;
    use gat_engine::MergeStage;
    use std::path::PathBuf;

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    /// A clean, multi-path semantic conflict still renders exactly one
    /// composed line per conflict in the diagnostic detail.
    #[test]
    fn semantic_conflict_detail_has_one_line_per_conflict() {
        let conflicts = vec![
            Conflict {
                path: gp("src/lib.rs"),
                ancestor: Some(gat_core::oid::Oid::from_hex(&"a".repeat(64)).unwrap()),
                ours: Some(gat_core::oid::Oid::from_hex(&"b".repeat(64)).unwrap()),
                theirs: Some(gat_core::oid::Oid::from_hex(&"c".repeat(64)).unwrap()),
            },
            Conflict {
                path: gp("src/main.rs"),
                ancestor: Some(gat_core::oid::Oid::from_hex(&"a".repeat(64)).unwrap()),
                ours: Some(gat_core::oid::Oid::from_hex(&"d".repeat(64)).unwrap()),
                theirs: Some(gat_core::oid::Oid::from_hex(&"e".repeat(64)).unwrap()),
            },
        ];
        let err = EngineError::SemanticConflict(MergeConflict::Paths(conflicts));
        let failure: Failure = err.into();
        let detail = failure
            .diagnostic()
            .detail()
            .expect("SemanticConflict attaches a detail");
        assert_eq!(detail.lines().count(), 2);
        assert!(detail.contains("src/lib.rs"));
        assert!(detail.contains("src/main.rs"));
    }

    #[test]
    fn prefix_conflict_is_expected_and_escapes_path_controls() {
        let failure: Failure = EngineError::SemanticConflict(MergeConflict::DirectoryPrefix {
            ancestor: "data\nINJECTED".to_owned(),
            descendant: "data\nINJECTED/child".to_owned(),
        })
        .into();
        assert_eq!(
            failure.diagnostic().summary(),
            "Merge would track a file and its descendant"
        );
        let detail = failure.diagnostic().detail().unwrap();
        assert_eq!(detail.lines().count(), 1);
        assert!(detail.contains("INJECTED"));
        assert!(detail.contains("/child"));
    }

    #[test]
    fn parse_failure_uses_the_core_lock_mapping() {
        let source = gat_core::lock::Lock::parse("not-a-lock").unwrap_err();
        let failure: Failure = EngineError::Parse {
            stage: MergeStage::Ours,
            source,
        }
        .into();

        assert_eq!(
            failure.diagnostic().summary(),
            "Unsupported gat.lock format"
        );
    }

    /// Physical read/publish failures keep their filesystem classification
    /// (the generic `Unavailable` included) and never render their source.
    #[test]
    fn physical_stage_failures_classify_and_hide_their_source() {
        const SENTINEL: &str = "SENTINEL_MERGE_STAGE_4be00be1";
        for (kind, cause) in [
            (
                gat_engine::FilesystemFailureKind::PermissionDenied,
                Some("Permission denied."),
            ),
            (
                gat_engine::FilesystemFailureKind::StorageExhausted,
                Some("The storage device is full."),
            ),
            (gat_engine::FilesystemFailureKind::Unavailable, None),
        ] {
            for publish in [false, true] {
                let source = Box::new(gat_engine::RepositoryAccessError::for_test(
                    gat_engine::RepositoryAccessFailureKind::Filesystem(kind),
                    std::io::Error::other(SENTINEL),
                ));
                let error = if publish {
                    EngineError::Publish {
                        path: PathBuf::from("A"),
                        source,
                    }
                } else {
                    EngineError::Read {
                        path: PathBuf::from("O"),
                        stage: MergeStage::Ancestor,
                        source,
                    }
                };
                let failure: Failure = error.into();
                assert_eq!(failure.diagnostic().detail().as_deref(), cause);
                crate::error::map::assert_sentinel_hidden(&failure, SENTINEL);
            }
        }
    }
}
