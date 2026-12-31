//! `Failure` mapping for `gat_engine::CompareError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use super::super::history;
use gat_engine::{CompareError, CompareErrorKind};

impl From<CompareError> for Failure {
    fn from(err: CompareError) -> Self {
        match err.kind() {
            CompareErrorKind::Repository => Self::new(history::open_repository_diagnostic()),
            CompareErrorKind::GitIndex => Self::new(Diagnostic::new(
                ErrorCode::GitOperationFailed,
                "Could not read the Git index",
            )),
            CompareErrorKind::UnmergedIndex => Self::new(
                Diagnostic::new(
                    ErrorCode::Conflict,
                    "gat.lock has unresolved merge conflicts",
                )
                .with_hint("Resolve the conflicts and stage the result in Git."),
            ),
            CompareErrorKind::Revision(revision) => {
                Self::new(history::unresolved_revision_diagnostic(revision.as_str()))
            }
            CompareErrorKind::GitObject => Self::new(Diagnostic::new(
                ErrorCode::GitOperationFailed,
                "Could not read a committed gat.lock from Git",
            )),
            CompareErrorKind::InvalidSnapshot { label } => {
                Self::new(history::invalid_lock_snapshot_diagnostic(label))
            }
            CompareErrorKind::Changed => {
                Self::new(super::super::desired_revision::desired_state_changed_diagnostic())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Git-side comparison failures produced through the real snapshot reader.
    #[test]
    fn git_snapshot_failures_classify_and_hide_their_source_text() {
        const SENTINEL: &str = "SENTINEL-compare-root";
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join(SENTINEL);
        std::fs::create_dir_all(&root).unwrap();
        let open = ::test_support::repository(&root)
            .compare_revisions(
                &"HEAD".into(),
                &"HEAD".into(),
                &gat_core::selection::Selection::default(),
                gat_core::lock::Unchanged::Drop,
            )
            .expect_err("a directory without Git has no revisions");
        let failure = Failure::from(open);
        assert_eq!(
            failure.diagnostic().code(),
            ErrorCode::RepositoryUnavailable
        );
        crate::error::map::assert_sentinel_hidden(&failure, SENTINEL);

        let repo = ::test_support::git_repo_with_initial_commit();
        let layout = gat_io::RepositoryLayout::at(repo.path().to_path_buf());
        let revision: CompareError = gat_io::GitReader::open(&layout)
            .unwrap()
            .lock_snapshot_at(&"no-such-revision".into())
            .err()
            .expect("an unknown revision does not resolve")
            .into();
        let failure = Failure::from(revision);
        assert_eq!(failure.diagnostic().code(), ErrorCode::InvalidArgumentValue);
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not resolve that revision"
        );
        assert_eq!(failure.diagnostic().subject(), Some("no-such-revision"));
    }

    /// A Git repository at `root`, committed once with `lock` as its
    /// `gat.lock`.
    fn repository_with_committed_lock(root: &std::path::Path, lock: &[u8]) {
        std::fs::create_dir_all(root).unwrap();
        test_support_git::run_git(root, &["init", "-q", "-b", "main"]);
        std::fs::write(root.join("gat.lock"), lock).unwrap();
        test_support_git::commit_all(root, "lock");
    }

    fn valid_lock() -> Vec<u8> {
        format!("{}\n{}\ta.bin\n", gat_core::lock::VERSION, "1".repeat(64)).into_bytes()
    }

    #[test]
    fn unmerged_lock_reports_a_conflict_and_keeps_index_details_private() {
        let repo = ::test_support::git_repo_with_initial_commit();
        for token in ["a", "b"] {
            repo.write(
                "gat.lock",
                format!("{}\n{}\ta.bin\n", gat_core::lock::VERSION, token.repeat(64)),
            );
            repo.commit_all(token);
        }
        test_support_git::run_git(repo.path(), &["read-tree", "-m", "HEAD~2", "HEAD", "HEAD^"]);
        let layout = gat_io::RepositoryLayout::at(repo.path().to_path_buf());
        let error: CompareError = gat_io::GitReader::open(&layout)
            .unwrap()
            .staged_lock_snapshot()
            .err()
            .expect("an add/add conflict has no staged lock")
            .into();
        assert_eq!(error.kind(), &CompareErrorKind::UnmergedIndex);
        let failure = Failure::from(error);
        assert_eq!(failure.diagnostic().code(), ErrorCode::Conflict);
        assert_eq!(
            failure.diagnostic().summary(),
            "gat.lock has unresolved merge conflicts"
        );
        assert!(failure.diagnostic().hints()[0].contains("stage"));
        crate::error::map::assert_sentinel_hidden(&failure, "unmerged index entry");
    }

    /// An unreadable Git index fails the staged snapshot as a Git index
    /// failure. Gix's index errors carry no caller-controlled text, so the
    /// reader's own technical operation stands in as the hidden marker.
    #[test]
    fn corrupt_git_index_classifies_and_hides_its_source_text() {
        const TECHNICAL: &str = "opening git index failed";
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        repository_with_committed_lock(&root, &valid_lock());
        std::fs::write(root.join(".git/index"), b"not a git index").unwrap();
        let layout = gat_io::RepositoryLayout::at(root);
        let error: CompareError = gat_io::GitReader::open(&layout)
            .unwrap()
            .staged_lock_snapshot()
            .err()
            .expect("a corrupt index cannot be read")
            .into();
        assert_eq!(error.kind(), &CompareErrorKind::GitIndex);
        let failure = Failure::from(error);
        assert_eq!(failure.diagnostic().code(), ErrorCode::GitOperationFailed);
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not read the Git index"
        );
        crate::error::map::assert_sentinel_hidden(&failure, TECHNICAL);
    }

    /// A committed `gat.lock` whose blob is missing from the object store
    /// fails as a Git object failure; the revision the reader names in its
    /// technical text is not rendered.
    #[test]
    fn missing_lock_blob_classifies_and_hides_its_source_text() {
        const SENTINEL: &str = "SENTINEL-compare-object-branch";
        let tmp = tempfile::tempdir().unwrap();
        repository_with_committed_lock(tmp.path(), &valid_lock());
        test_support_git::run_git(tmp.path(), &["branch", SENTINEL]);
        let output = test_support_git::run_git(tmp.path(), &["rev-parse", "HEAD:gat.lock"]);
        let blob = String::from_utf8(output.stdout).unwrap();
        let blob = blob.trim();
        let object = tmp
            .path()
            .join(".git/objects")
            .join(&blob[..2])
            .join(&blob[2..]);
        let mut permissions = std::fs::metadata(&object).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&object, permissions).unwrap();
        std::fs::remove_file(&object).unwrap();
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        let snapshot = gat_io::GitReader::open(&layout)
            .unwrap()
            .lock_snapshot_at(&SENTINEL.into())
            .unwrap();
        let error: CompareError = snapshot.read_lock().unwrap_err().into();
        assert_eq!(error.kind(), &CompareErrorKind::GitObject);
        let failure = Failure::from(error);
        assert_eq!(failure.diagnostic().code(), ErrorCode::GitOperationFailed);
        assert_eq!(
            failure.diagnostic().summary(),
            "Could not read a committed gat.lock from Git"
        );
        crate::error::map::assert_sentinel_hidden(&failure, SENTINEL);
    }

    /// An invalid staged or committed lock names the snapshot,
    /// while the validator's explanation, which quotes the offending path,
    /// stays technical.
    #[test]
    fn invalid_git_lock_names_the_snapshot_and_hides_its_content() {
        const SENTINEL: &str = "SENTINEL-compare-invalid-path";
        let tmp = tempfile::tempdir().unwrap();
        let unsorted = format!(
            "{}\n{}\tz.bin\n{}\ta-{SENTINEL}.bin\n",
            gat_core::lock::VERSION,
            "1".repeat(64),
            "2".repeat(64)
        );
        repository_with_committed_lock(tmp.path(), unsorted.as_bytes());
        let layout = gat_io::RepositoryLayout::at(tmp.path().to_path_buf());
        for (snapshot, label) in [
            (
                gat_io::GitReader::open(&layout)
                    .unwrap()
                    .lock_snapshot_at(&"HEAD".into())
                    .unwrap(),
                "gat.lock at `HEAD`",
            ),
            (
                gat_io::GitReader::open(&layout)
                    .unwrap()
                    .staged_lock_snapshot()
                    .unwrap(),
                "staged gat.lock",
            ),
        ] {
            let error: CompareError = snapshot.read_lock().unwrap_err().into();
            assert!(
                matches!(error.kind(), CompareErrorKind::InvalidSnapshot { .. }),
                "{:?}",
                error.kind()
            );
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().code(), ErrorCode::ObjectCorrupt);
            assert_eq!(
                failure.diagnostic().summary(),
                "A persisted gat.lock is not valid"
            );
            assert_eq!(failure.diagnostic().subject(), Some(label));
            crate::error::map::assert_sentinel_hidden(&failure, SENTINEL);
        }
    }
}
