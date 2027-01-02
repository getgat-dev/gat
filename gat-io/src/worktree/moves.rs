//! Working-tree moves that can be rolled back until they are published.

use super::{
    EntryKind, MOVE_BACKUP_PREFIX, WorktreeCheckout, WorktreePathError, confine_mutation,
    entry_kind,
};
use gat_core::lexical_path::GatPath;
use std::path::{Path, PathBuf};

/// Rename two confirmed spellings of a single directory entry.
pub(super) fn rename_spelling(from: &Path, to: &Path, original: &GatPath) -> super::PathResult<()> {
    let failed = |source| WorktreePathError::Io {
        operation: "renaming",
        path: original.clone(),
        source,
    };
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    return crate::atomic::rename(from, to).map_err(failed);

    // Linux treats a rename to the same inode as a successful no-op, even
    // when a case-folded directory still lists the old name. Stage a sibling
    // so even a read-only directory can be renamed within its parent.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let parent = from.parent().expect("worktree entries have parents");
        // The staged name may hold the only copy. Never unlink it on drop.
        let staged = tempfile::Builder::new()
            .prefix(super::STAGED_PREFIX)
            .suffix(".rename")
            .disable_cleanup(true)
            .make_in(parent, |path| move_new(from, path))
            .map_err(failed)?;
        if let Err(error) = move_new(staged.path(), to) {
            restore_spelling(staged.path(), from, original)?;
            return Err(failed(error));
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn move_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn restore_spelling(staged: &Path, from: &Path, original: &GatPath) -> super::PathResult<()> {
    move_new(staged, from).map_err(|source| WorktreePathError::RenameRecovery {
        path: Path::new(original.as_str())
            .with_file_name(staged.file_name().expect("staged name"))
            .to_string_lossy()
            .into_owned(),
        source,
    })
}

#[derive(Debug, thiserror::Error)]
pub enum MovePathError {
    #[error(
        "moving `{src}` to `{dst}` would change the spelling of a parent directory. Rename the directory separately"
    )]
    ParentSpelling { src: GatPath, dst: GatPath },
    #[error("`{dst}` is an existing directory")]
    DestinationIsDirectory { dst: GatPath },
    #[error("`{dst}` already exists")]
    DestinationExists { dst: GatPath },
    #[error(transparent)]
    RestoreDestination(#[from] RestoreMoveDestinationError),
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error("creating parent directory for {path}")]
    CreateParent {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("moving {src} to {dst}")]
    Rename {
        src: String,
        dst: String,
        #[source]
        source: std::io::Error,
    },
}

/// A completed rename whose replaced destination is retained until commit.
/// Dropping an unresolved receipt preserves the backup for manual recovery.
#[must_use = "commit the move after publication or roll it back"]
pub struct PendingMove {
    root: PathBuf,
    src: GatPath,
    dst: GatPath,
    backup: Option<PathBuf>,
}

impl PendingMove {
    /// The replaced destination, for telling the user where an incomplete
    /// rollback left it.
    #[must_use]
    pub fn backup(&self) -> Option<&Path> {
        self.backup.as_deref()
    }

    /// Finalize publication. Backup cleanup is best effort; failure leaves an
    /// extra recovery copy and never invalidates the published move.
    pub fn commit(self) {
        if let Some(backup) = self.backup {
            let _ = std::fs::remove_file(&backup);
            if let Some(parent) = backup.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }

    /// Rename the entry back and restore the destination it replaced.
    ///
    /// # Errors
    ///
    /// Leaves both the moved entry and any backup in place when something
    /// else has appeared at the source. Like [`super::WorktreeClient::move_path`],
    /// this cannot detect a file created during the rename itself.
    pub fn rollback(self) -> Result<(), RollbackMoveError> {
        let full_src = confine_mutation(&self.root, &self.src)?;
        let full_dst = confine_mutation(&self.root, &self.dst)?;
        let failed = |source| RollbackMoveError::Rename {
            src: self.src.to_string(),
            dst: self.dst.to_string(),
            source,
        };
        if self.src != self.dst && entry_kind(&full_src, &self.src)? != EntryKind::Missing {
            if !WorktreeCheckout::new(&self.root).respells(&self.src, &self.dst)? {
                return Err(failed(std::io::ErrorKind::AlreadyExists.into()));
            }
            rename_spelling(&full_dst, &full_src, &self.dst)?;
        } else {
            crate::atomic::rename(&full_dst, &full_src).map_err(failed)?;
        }
        if let Some(backup) = self.backup {
            restore_move_destination(backup, &full_dst)?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("restoring the move destination from {}", backup.display())]
pub struct RestoreMoveDestinationError {
    pub backup: PathBuf,
    #[source]
    pub source: std::io::Error,
}

fn restore_move_destination(
    backup: PathBuf,
    destination: &Path,
) -> Result<(), RestoreMoveDestinationError> {
    crate::atomic::rename(&backup, destination).map_err(|source| RestoreMoveDestinationError {
        backup: backup.clone(),
        source,
    })?;
    let _ = std::fs::remove_dir(backup.parent().expect("backup directory"));
    Ok(())
}

pub(super) fn move_path(
    root: &Path,
    src: &GatPath,
    dst: &GatPath,
    replace: bool,
) -> Result<PendingMove, MovePathError> {
    let full_src = confine_mutation(root, src)?;
    let full_dst = confine_mutation(root, dst)?;
    let failed = |source| MovePathError::Rename {
        src: src.to_string(),
        dst: dst.to_string(),
        source,
    };
    let mut pending = PendingMove {
        root: root.to_path_buf(),
        src: src.clone(),
        dst: dst.clone(),
        backup: None,
    };
    let checkout = WorktreeCheckout::new(root);
    if checkout.changes_parent_spelling(src, dst)? {
        return Err(MovePathError::ParentSpelling {
            src: src.clone(),
            dst: dst.clone(),
        });
    }
    if checkout.respells(src, dst)? {
        rename_spelling(&full_src, &full_dst, src)?;
        return Ok(pending);
    }
    let occupied = match entry_kind(&full_dst, dst)? {
        EntryKind::Missing => false,
        EntryKind::Directory => {
            return Err(MovePathError::DestinationIsDirectory { dst: dst.clone() });
        }
        _ if !replace => return Err(MovePathError::DestinationExists { dst: dst.clone() }),
        // Replacing a file with itself needs no backup.
        _ => src != dst,
    };
    // Without a source, neither create directories nor disturb the destination.
    if entry_kind(&full_src, src)? == EntryKind::Missing {
        return Err(failed(std::io::ErrorKind::NotFound.into()));
    }
    let parent = full_dst.parent().expect("repository-relative destination");
    std::fs::create_dir_all(parent).map_err(|source| MovePathError::CreateParent {
        path: dst.to_string(),
        source,
    })?;
    if occupied {
        let directory = tempfile::Builder::new()
            .prefix(MOVE_BACKUP_PREFIX)
            .tempdir_in(parent)
            .map_err(|source| WorktreePathError::Io {
                operation: "preparing move backup",
                path: dst.clone(),
                source,
            })?;
        let backup = directory.path().join("destination");
        crate::atomic::rename(&full_dst, &backup).map_err(|source| WorktreePathError::Io {
            operation: "backing up move destination",
            path: dst.clone(),
            source,
        })?;
        // Persist before any subsequent fallible step: unwinding or rollback
        // failure must never delete the only remaining destination copy.
        let _ = directory.keep();
        pending.backup = Some(backup);
    }
    if let Err(source) = crate::atomic::rename(&full_src, &full_dst) {
        if let Some(backup) = pending.backup.take() {
            restore_move_destination(backup, &full_dst)?;
        }
        return Err(failed(source));
    }
    Ok(pending)
}

#[derive(Debug, thiserror::Error)]
pub enum RollbackMoveError {
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error(transparent)]
    RestoreDestination(#[from] RestoreMoveDestinationError),
    #[error("moving {dst} back to {src}")]
    Rename {
        src: String,
        dst: String,
        #[source]
        source: std::io::Error,
    },
}

#[cfg(test)]
mod tests {
    use super::super::test_fixture::{names, path};
    use super::*;

    fn move_fixture() -> (tempfile::TempDir, GatPath, GatPath) {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("source"), b"source bytes").unwrap();
        std::fs::write(temp.path().join("destination"), b"destination bytes").unwrap();
        (
            temp,
            GatPath::parse_canonical("source").unwrap(),
            GatPath::parse_canonical("destination").unwrap(),
        )
    }

    #[test]
    fn move_receipt_restores_both_files_or_discards_backup_on_commit() {
        for commit in [false, true] {
            let (temp, src, dst) = move_fixture();
            let pending = move_path(temp.path(), &src, &dst, true).unwrap();
            let backup = pending.backup.clone().unwrap();
            assert_eq!(std::fs::read(&backup).unwrap(), b"destination bytes");
            assert_eq!(
                std::fs::read(temp.path().join("destination")).unwrap(),
                b"source bytes"
            );
            if commit {
                pending.commit();
                assert!(!temp.path().join("source").exists());
                assert_eq!(
                    std::fs::read(temp.path().join("destination")).unwrap(),
                    b"source bytes"
                );
            } else {
                pending.rollback().unwrap();
                assert_eq!(
                    std::fs::read(temp.path().join("source")).unwrap(),
                    b"source bytes"
                );
                assert_eq!(
                    std::fs::read(temp.path().join("destination")).unwrap(),
                    b"destination bytes"
                );
            }
            assert!(!backup.parent().unwrap().exists());
        }
    }

    /// Runs wherever the test volume ignores case, as on Windows and macOS.
    #[test]
    fn case_only_move_neither_needs_replacement_nor_backs_up_its_own_source() {
        for kind in ["file", "directory", "symlink"] {
            for (commit, replace) in [(false, false), (true, false), (false, true), (true, true)] {
                let temp = tempfile::tempdir().unwrap();
                let source = temp.path().join("Original");
                match kind {
                    "directory" => {
                        std::fs::create_dir(&source).unwrap();
                        std::fs::write(source.join("child"), b"payload").unwrap();
                    }
                    #[cfg(unix)]
                    "symlink" => std::os::unix::fs::symlink("missing-target", &source).unwrap(),
                    // Creating a symlink may need a privilege on Windows.
                    _ => std::fs::write(&source, b"payload").unwrap(),
                }
                if std::fs::symlink_metadata(temp.path().join("original")).is_err() {
                    return; // The volume distinguishes the two spellings.
                }
                let pending =
                    move_path(temp.path(), &path("Original"), &path("original"), replace).unwrap();
                assert!(pending.backup.is_none());
                if commit {
                    pending.commit();
                } else {
                    pending.rollback().unwrap();
                }
                assert_eq!(
                    names(temp.path()),
                    [if commit { "original" } else { "Original" }],
                    "{kind}"
                );
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn respelling_never_replaces_a_competing_entry() {
        let (temp, src, dst) = move_fixture();
        let from = temp.path().join(src.as_str());
        let to = temp.path().join(dst.as_str());
        // Simulate a distinct destination appearing after alias detection.
        assert!(matches!(
            rename_spelling(&from, &to, &src),
            Err(WorktreePathError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(std::fs::read(from).unwrap(), b"source bytes");
        assert_eq!(std::fs::read(to).unwrap(), b"destination bytes");
        assert_eq!(names(temp.path()), ["destination", "source"]);
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn respelling_a_directory_does_not_require_write_access_inside_it() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let from = temp.path().join("Data");
        let to = temp.path().join("data");
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("child"), b"content").unwrap();
        std::fs::set_permissions(&from, std::fs::Permissions::from_mode(0o555)).unwrap();
        rename_spelling(&from, &to, &path("Data")).unwrap();
        std::fs::set_permissions(&to, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(names(temp.path()), ["data"]);
        assert_eq!(std::fs::read(to.join("child")).unwrap(), b"content");
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn a_blocked_restore_reports_the_staged_name_and_keeps_both_entries() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("data");
        std::fs::create_dir(&parent).unwrap();
        let from = parent.join("file");
        let staged = parent.join(".gat-materialize-xyz.rename");
        std::fs::write(&from, b"competing writer").unwrap();
        std::fs::write(&staged, b"original").unwrap();
        assert!(matches!(
            restore_spelling(&staged, &from, &path("data/file")),
            Err(WorktreePathError::RenameRecovery { path, .. })
                if path == "data/.gat-materialize-xyz.rename"
        ));
        assert_eq!(std::fs::read(from).unwrap(), b"competing writer");
        assert_eq!(std::fs::read(staged).unwrap(), b"original");
    }

    #[test]
    fn moving_one_child_cannot_respell_its_parent() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("Data");
        std::fs::create_dir(&parent).unwrap();
        std::fs::write(parent.join("file"), b"content").unwrap();
        std::fs::write(parent.join("other"), b"unrelated").unwrap();
        if !temp.path().join("data").exists() {
            return; // A different directory on this volume.
        }
        for dst in [
            "data/file",
            "data/FILE",
            "data/renamed",
            "data/new/deep/file",
        ] {
            assert!(matches!(
                move_path(temp.path(), &path("Data/file"), &path(dst), true),
                Err(MovePathError::ParentSpelling { .. })
            ));
        }
        assert_eq!(names(temp.path()), ["Data"]);
        assert_eq!(names(&parent), ["file", "other"]);
    }

    #[test]
    fn a_move_accepts_the_existing_physical_parent_spelling() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("data")).unwrap();
        // On a case-folding volume the parent has already been renamed
        // outside Gat. On a case-sensitive one these are separate parents.
        std::fs::create_dir_all(root.join("Data")).unwrap();
        std::fs::write(root.join("Data/file"), b"content").unwrap();
        let pending = move_path(root, &path("Data/file"), &path("data/renamed"), false).unwrap();
        pending.commit();
        assert_eq!(names(&root.join("data")), ["renamed"]);
        assert_eq!(
            std::fs::read(root.join("data/renamed")).unwrap(),
            b"content"
        );
    }

    #[test]
    fn a_move_checks_shared_ancestors_before_the_parent_paths_diverge() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir_all(root.join("data/Models/a")).unwrap();
        if !root.join("Data/models").exists() {
            return; // Cannot alias both ancestors on this volume.
        }
        std::fs::write(root.join("data/Models/a/file"), b"content").unwrap();
        assert!(matches!(
            move_path(
                root,
                &path("Data/Models/a/file"),
                &path("data/models/b/renamed"),
                false
            ),
            Err(MovePathError::ParentSpelling { .. })
        ));
        assert_eq!(names(&root.join("data/Models")), ["a"]);
        assert_eq!(names(&root.join("data/Models/a")), ["file"]);
    }

    #[test]
    fn move_without_replacement_leaves_an_existing_destination_alone() {
        let (temp, src, dst) = move_fixture();
        assert!(matches!(
            move_path(temp.path(), &src, &dst, false),
            Err(MovePathError::DestinationExists { dst: refused }) if refused == dst
        ));
        assert_eq!(names(temp.path()), ["destination", "source"]);
        std::fs::remove_file(temp.path().join("destination")).unwrap();
        std::fs::create_dir(temp.path().join("destination")).unwrap();
        for replace in [false, true] {
            assert!(matches!(
                move_path(temp.path(), &src, &dst, replace),
                Err(MovePathError::DestinationIsDirectory { .. })
            ));
        }
        assert_eq!(
            std::fs::read(temp.path().join("source")).unwrap(),
            b"source bytes"
        );
    }

    /// Two materialized copies of one object share an inode, yet each name is
    /// an entry of its own.
    #[test]
    fn moving_over_another_hard_link_replaces_it() {
        for (src, dst) in [("source", "destination"), ("NAME", "name")] {
            for commit in [false, true] {
                let temp = tempfile::tempdir().unwrap();
                std::fs::write(temp.path().join(src), b"shared").unwrap();
                if temp.path().join(dst).exists() {
                    continue; // The volume cannot hold both spellings.
                }
                std::fs::hard_link(temp.path().join(src), temp.path().join(dst)).unwrap();
                assert!(matches!(
                    move_path(temp.path(), &path(src), &path(dst), false),
                    Err(MovePathError::DestinationExists { .. })
                ));
                let pending = move_path(temp.path(), &path(src), &path(dst), true).unwrap();
                assert!(pending.backup.is_some());
                if commit {
                    pending.commit();
                    assert_eq!(names(temp.path()), [dst]);
                } else {
                    pending.rollback().unwrap();
                    let mut both = [src, dst];
                    both.sort_unstable();
                    assert_eq!(names(temp.path()), both);
                }
            }
        }
    }

    #[test]
    fn rollback_never_overwrites_a_recreated_source() {
        for replaced in [false, true] {
            let (temp, src, dst) = move_fixture();
            if !replaced {
                std::fs::remove_file(temp.path().join("destination")).unwrap();
            }
            let pending = move_path(temp.path(), &src, &dst, replaced).unwrap();
            let backup = pending.backup.clone();
            std::fs::write(temp.path().join("source"), b"new user data").unwrap();
            assert!(matches!(
                pending.rollback(),
                Err(RollbackMoveError::Rename { source, .. })
                    if source.kind() == std::io::ErrorKind::AlreadyExists
            ));
            assert_eq!(
                std::fs::read(temp.path().join("source")).unwrap(),
                b"new user data"
            );
            assert_eq!(
                std::fs::read(temp.path().join("destination")).unwrap(),
                b"source bytes"
            );
            assert_eq!(backup.is_some(), replaced);
            if let Some(backup) = backup {
                assert_eq!(std::fs::read(backup).unwrap(), b"destination bytes");
            }
        }
    }

    #[test]
    fn failed_move_restores_destination_before_returning() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir(temp.path().join("source")).unwrap();
        std::fs::write(temp.path().join("source/inner"), b"destination bytes").unwrap();
        // A directory cannot move into itself, which only the rename detects.
        assert!(matches!(
            move_path(temp.path(), &path("source"), &path("source/inner"), true),
            Err(MovePathError::Rename { .. })
        ));
        assert_eq!(names(temp.path()), ["source"]);
        assert_eq!(names(&temp.path().join("source")), ["inner"]);
        assert_eq!(
            std::fs::read(temp.path().join("source/inner")).unwrap(),
            b"destination bytes"
        );
    }

    #[test]
    fn moving_a_missing_source_creates_no_directories() {
        let temp = tempfile::tempdir().unwrap();
        assert!(matches!(
            move_path(temp.path(), &path("gone"), &path("new/deep/gone"), false),
            Err(MovePathError::Rename { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound
        ));
        assert!(names(temp.path()).is_empty());
    }

    #[test]
    fn failed_rollback_and_unresolved_receipt_preserve_backup() {
        for rollback in [false, true] {
            let (temp, src, dst) = move_fixture();
            let pending = move_path(temp.path(), &src, &dst, true).unwrap();
            let backup = pending.backup.clone().unwrap();
            if rollback {
                std::fs::create_dir(temp.path().join("source")).unwrap();
                assert!(matches!(
                    pending.rollback(),
                    Err(RollbackMoveError::Rename { .. })
                ));
            } else {
                drop(pending);
            }
            assert_eq!(std::fs::read(&backup).unwrap(), b"destination bytes");
            assert_eq!(
                std::fs::read(temp.path().join("destination")).unwrap(),
                b"source bytes"
            );
        }
    }

    #[test]
    fn failed_destination_restore_reports_the_retained_backup() {
        let temp = tempfile::tempdir().unwrap();
        let backup = temp.path().join("backup");
        let destination = temp.path().join("blocked");
        std::fs::write(&backup, b"original destination").unwrap();
        std::fs::create_dir(&destination).unwrap();
        let error = restore_move_destination(backup.clone(), &destination).unwrap_err();
        assert_eq!(error.backup, backup);
        assert_eq!(std::fs::read(&backup).unwrap(), b"original destination");
    }

    #[test]
    #[cfg(unix)]
    fn move_rollback_restores_dangling_destination_symlink_without_following_it() {
        let (temp, src, dst) = move_fixture();
        std::fs::remove_file(temp.path().join("destination")).unwrap();
        std::os::unix::fs::symlink("missing-target", temp.path().join("destination")).unwrap();
        move_path(temp.path(), &src, &dst, true)
            .unwrap()
            .rollback()
            .unwrap();
        assert_eq!(
            std::fs::read_link(temp.path().join("destination")).unwrap(),
            PathBuf::from("missing-target")
        );
        assert!(!temp.path().join("missing-target").exists());
        assert_eq!(
            std::fs::read(temp.path().join("source")).unwrap(),
            b"source bytes"
        );
    }
}
