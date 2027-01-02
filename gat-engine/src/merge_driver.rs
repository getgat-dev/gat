//! Git merge-driver execution over physical stage files and the pure lock merge.

use std::path::{Path, PathBuf};

use gat_core::lock::validated::{ValidatedLockFile, merge_validated_files};
use gat_core::lock::{LockDomainError, MergeConflict};
use gat_io::LockStore;

use crate::RepositoryAccessError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MergeStage {
    Ancestor,
    Ours,
    Theirs,
}

#[derive(Debug, thiserror::Error)]
pub enum MergeDriverError {
    #[error("could not read the {stage:?} merge stage at `{}`", path.display())]
    Read {
        stage: MergeStage,
        path: PathBuf,
        #[source]
        source: Box<RepositoryAccessError>,
    },
    #[error("could not parse the {stage:?} merge stage")]
    Parse {
        stage: MergeStage,
        #[source]
        source: LockDomainError,
    },
    #[error("gat.lock semantic merge conflict: {0}")]
    SemanticConflict(MergeConflict),
    #[error("could not publish the merged lock at `{}`", path.display())]
    Publish {
        path: PathBuf,
        #[source]
        source: Box<RepositoryAccessError>,
    },
}

fn read_stage(
    path: &Path,
    stage: MergeStage,
) -> Result<Option<ValidatedLockFile<'static>>, MergeDriverError> {
    let text = LockStore::read_document(path).map_err(|source| MergeDriverError::Read {
        stage,
        path: path.to_path_buf(),
        source: Box::new(RepositoryAccessError::from_lock(source)),
    })?;
    // Git supplies an empty file for an absent side of an add/delete merge, so
    // a missing one is an error: taking it for an empty lock would delete every
    // entry the other side left unchanged.
    // Whitespace-only files are present but malformed lock documents.
    if text.is_empty() {
        return Ok(None);
    }
    ValidatedLockFile::parse_compact(&text)
        .map(Some)
        .map_err(|source| MergeDriverError::Parse { stage, source })
}

pub fn merge_driver(ancestor: &Path, ours: &Path, theirs: &Path) -> Result<(), MergeDriverError> {
    let merged = merge_validated_files(
        read_stage(ancestor, MergeStage::Ancestor)?,
        read_stage(ours, MergeStage::Ours)?,
        read_stage(theirs, MergeStage::Theirs)?,
    )
    .map_err(MergeDriverError::SemanticConflict)?;
    LockStore::publish_file_atomic(&merged, ours).map_err(|source| MergeDriverError::Publish {
        path: ours.to_path_buf(),
        source: Box::new(RepositoryAccessError::from_lock(source)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lexical_path::GatPath;
    use gat_core::lock::{Entry, Lock};
    use gat_core::oid::Oid;

    const OID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn entry(path: &str, oid: &str) -> Entry {
        Entry {
            path: GatPath::parse_canonical(path).unwrap(),
            oid: Oid::from_hex(oid).unwrap(),
        }
    }

    fn write(path: &Path, lock: &Lock) {
        std::fs::write(path, lock.to_string()).unwrap();
    }

    #[test]
    fn clean_merge_publishes_the_union_to_ours() {
        let tmp = tempfile::tempdir().unwrap();
        let ancestor = tmp.path().join("O");
        let ours = tmp.path().join("A");
        let theirs = tmp.path().join("B");
        write(
            &ancestor,
            &Lock {
                entries: vec![entry("a.bin", OID_A)],
            },
        );
        write(
            &ours,
            &Lock {
                entries: vec![entry("a.bin", OID_A), entry("b.bin", OID_B)],
            },
        );
        write(
            &theirs,
            &Lock {
                entries: vec![entry("a.bin", OID_A), entry("c.bin", &"c".repeat(64))],
            },
        );

        merge_driver(&ancestor, &ours, &theirs).unwrap();

        let merged = Lock::parse(&std::fs::read_to_string(ours).unwrap()).unwrap();
        let paths = merged
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>();
        assert_eq!(paths, ["a.bin", "b.bin", "c.bin"]);
    }

    #[test]
    fn conflict_does_not_publish() {
        let tmp = tempfile::tempdir().unwrap();
        let ancestor = tmp.path().join("O");
        let ours = tmp.path().join("A");
        let theirs = tmp.path().join("B");
        write(
            &ancestor,
            &Lock {
                entries: vec![entry("a.bin", OID_A)],
            },
        );
        write(
            &ours,
            &Lock {
                entries: vec![entry("a.bin", OID_B)],
            },
        );
        write(
            &theirs,
            &Lock {
                entries: vec![entry("a.bin", &"c".repeat(64))],
            },
        );
        let before = std::fs::read_to_string(&ours).unwrap();

        let error = merge_driver(&ancestor, &ours, &theirs).unwrap_err();

        assert!(matches!(error, MergeDriverError::SemanticConflict(_)));
        assert_eq!(std::fs::read_to_string(ours).unwrap(), before);
    }

    #[test]
    fn merged_prefix_conflict_preserves_ours_byte_for_byte() {
        for intervening in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let ancestor = tmp.path().join("O");
            let ours = tmp.path().join("A");
            let theirs = tmp.path().join("B");
            write(&ancestor, &Lock::default());
            let before = Lock {
                entries: vec![entry("foo", OID_A)],
            }
            .to_string()
            .replace('\n', "\r\n");
            std::fs::write(&ours, &before).unwrap();
            let mut entries = Vec::new();
            if intervening {
                entries.push(entry("foo.bar", OID_B));
            }
            entries.push(entry("foo/bar", OID_B));
            write(&theirs, &Lock { entries });

            let error = merge_driver(&ancestor, &ours, &theirs).unwrap_err();
            assert!(
                matches!(error, MergeDriverError::SemanticConflict(MergeConflict::DirectoryPrefix { ancestor, descendant }) if ancestor == "foo" && descendant == "foo/bar")
            );
            assert_eq!(std::fs::read(&ours).unwrap(), before.as_bytes());
            assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 3);
        }
    }

    #[test]
    fn empty_stages_are_empty_locks() {
        let tmp = tempfile::tempdir().unwrap();
        let ancestor = tmp.path().join("O");
        let ours = tmp.path().join("A");
        let theirs = tmp.path().join("B");
        for stage in [&ancestor, &ours, &theirs] {
            std::fs::write(stage, "").unwrap();
        }

        merge_driver(&ancestor, &ours, &theirs).unwrap();

        assert_eq!(
            Lock::parse(&std::fs::read_to_string(ours).unwrap())
                .unwrap()
                .entries,
            []
        );
    }

    #[test]
    fn a_missing_stage_fails_without_publication() {
        for missing in [MergeStage::Ancestor, MergeStage::Ours, MergeStage::Theirs] {
            let tmp = tempfile::tempdir().unwrap();
            let paths = [
                (MergeStage::Ancestor, tmp.path().join("O")),
                (MergeStage::Ours, tmp.path().join("A")),
                (MergeStage::Theirs, tmp.path().join("B")),
            ];
            let lock = Lock {
                entries: vec![entry("a.bin", OID_A)],
            };
            for (stage, path) in &paths {
                if *stage != missing {
                    write(path, &lock);
                }
            }
            let [(_, ancestor), (_, ours), (_, theirs)] = &paths;
            let before = std::fs::read(ours).ok();

            let error = merge_driver(ancestor, ours, theirs).unwrap_err();

            assert!(matches!(error, MergeDriverError::Read { stage, .. } if stage == missing));
            assert_eq!(std::fs::read(ours).ok(), before);
        }
    }

    #[test]
    fn whitespace_only_stages_fail_without_publication() {
        for invalid_stage in [MergeStage::Ancestor, MergeStage::Ours, MergeStage::Theirs] {
            let tmp = tempfile::tempdir().unwrap();
            let ancestor = tmp.path().join("O");
            let ours = tmp.path().join("A");
            let theirs = tmp.path().join("B");
            for (path, stage) in [
                (&ancestor, MergeStage::Ancestor),
                (&ours, MergeStage::Ours),
                (&theirs, MergeStage::Theirs),
            ] {
                if stage == invalid_stage {
                    std::fs::write(path, " \r\n\t").unwrap();
                } else {
                    write(path, &Lock::default());
                }
            }
            let before = std::fs::read(&ours).unwrap();
            let error = merge_driver(&ancestor, &ours, &theirs).unwrap_err();
            assert!(matches!(error, MergeDriverError::Parse {stage, ..} if stage == invalid_stage));
            assert_eq!(std::fs::read(&ours).unwrap(), before);
        }
    }

    #[test]
    fn malformed_stage_fails_closed_with_stage_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let ancestor = tmp.path().join("O");
        let ours = tmp.path().join("A");
        let theirs = tmp.path().join("B");
        std::fs::write(&ancestor, "not a lock\n").unwrap();
        std::fs::write(&ours, "").unwrap();
        std::fs::write(&theirs, "").unwrap();

        let error = merge_driver(&ancestor, &ours, &theirs).unwrap_err();

        assert!(matches!(
            error,
            MergeDriverError::Parse {
                stage: MergeStage::Ancestor,
                ..
            }
        ));
    }
}
