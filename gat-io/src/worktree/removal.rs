//! Removal of managed files and pruning of the directories this empties.

use super::{
    Access, Ancestry, EntryKind, PathResult, WorktreeGuard, WorktreeMutationError,
    WorktreePathError, check_ancestors, resolve_worktree_path, spelling_key,
};
use gat_core::lexical_path::GatPath;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Evidence that one worktree path was actually removed.
///
/// Its path is intentionally private and can only be consumed by
/// [`super::WorktreeClient::prune`].
pub struct RemovalReceipt {
    pub(super) path: GatPath,
}

/// A working file to delete.
#[derive(Clone, Debug)]
pub struct FileRemoval {
    path: GatPath,
    guard: Option<WorktreeGuard>,
}

impl FileRemoval {
    /// Delete whatever file is at `path`, with any local edits.
    #[must_use]
    pub const fn unchecked(path: GatPath) -> Self {
        Self { path, guard: None }
    }

    /// Delete the file at `path` only while it is the one `guard` observed.
    pub(crate) const fn checked(path: GatPath, guard: WorktreeGuard) -> Self {
        Self {
            path,
            guard: Some(guard),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemovePathError {
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error("could not remove `{path}` from the working tree")]
    Delete {
        path: GatPath,
        #[source]
        source: std::io::Error,
    },
    /// The file changed after it was checked, so it was left in place.
    #[error("`{path}` changed before it could be removed")]
    Changed { path: GatPath },
}

pub(super) fn remove_and_prune(
    root: &Path,
    objects: &Path,
    working_directory: Option<&GatPath>,
    files: &[FileRemoval],
    progress: &gat_core::progress::ProgressHandle,
) -> Result<(), RemovePathError> {
    use rayon::prelude::*;

    // Complete physical work before pruning; retain input-order error selection.
    let results: Vec<_> = files
        .par_iter()
        .map(|file| {
            let removed = remove_managed_file(root, objects, file);
            progress.inc(1);
            removed.map(|removed| removed.then_some(&file.path))
        })
        .collect();
    let mut deleted = Vec::new();
    for result in results {
        deleted.extend(result?);
    }
    prune_touched_ancestor_dirs(root, working_directory, deleted);
    Ok(())
}

/// Removes the now-empty ancestor directories of `deleted` paths, deepest
/// first, below `root`. A directory that cannot be removed, because it is
/// not empty, in use, a mount point or write-protected, blocks its own
/// ancestors and is no failure: leaving an empty directory is harmless.
/// `working_directory` is never removed and blocks them as well.
pub(super) fn prune_touched_ancestor_dirs<'path>(
    root: &Path,
    working_directory: Option<&GatPath>,
    deleted: impl IntoIterator<Item = &'path GatPath>,
) {
    let mut candidates = HashSet::new();
    for path in deleted {
        let mut current = path.as_str();
        while let Some(parent) = canonical_parent(current) {
            if !candidates.insert(parent) {
                break;
            }
            current = parent;
        }
    }
    let mut ordered: Vec<&str> = candidates.into_iter().collect();
    ordered.sort_by_cached_key(|dir| std::cmp::Reverse(dir.matches('/').count()));

    let kept = keeps_directory(working_directory);
    let mut blocked = HashSet::new();
    for dir in ordered {
        if blocked.contains(dir) || kept(dir) {
            blocked.extend(canonical_parent(dir));
            continue;
        }
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_remove_dir_attempt();
        match std::fs::remove_dir(root.join(dir)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => blocked.extend(canonical_parent(dir)),
        }
    }
}

/// Whether pruning keeps a directory because the invocation runs in it.
/// Paths are matched by [`spelling_key`]: the filesystem may accept a spelling
/// that differs from the tracked path's in case or normalization. Where the two
/// spellings name distinct directories, the worst outcome is an empty one left
/// behind.
pub(super) fn keeps_directory(working_directory: Option<&GatPath>) -> impl Fn(&str) -> bool {
    let kept = working_directory.map(|kept| spelling_key(kept.as_str()));
    move |dir| kept.as_ref().is_some_and(|kept| *kept == spelling_key(dir))
}

/// The parent of a canonical repository-relative path, or `None` at the
/// top level (whose parent is the repository root itself).
fn canonical_parent(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

/// A missing or obstructed parent already rules out a managed leaf.
/// Both bulk removal and guarded retirement use this confinement check.
pub(super) fn removal_destination(root: &Path, path: &GatPath) -> PathResult<Option<PathBuf>> {
    let dest = resolve_worktree_path(root, path)?;
    let ancestry = check_ancestors(root, path, Access::Mutate)?;
    Ok((ancestry == Ancestry::Directories).then_some(dest))
}

fn remove_managed_file(
    root: &Path,
    objects: &Path,
    FileRemoval { path, guard }: &FileRemoval,
) -> Result<bool, RemovePathError> {
    let Some(dest) = removal_destination(root, path)? else {
        return Ok(false);
    };
    if guard.is_some_and(|guard| !guard.matches(&dest, objects)) {
        return match super::entry_kind(&dest, path)? {
            EntryKind::Missing | EntryKind::Directory => Ok(false),
            _ => Err(RemovePathError::Changed { path: path.clone() }),
        };
    }
    unlink(&dest).map_err(|source| RemovePathError::Delete {
        path: path.clone(),
        source,
    })
}

pub(super) fn unlink_with_receipt(
    dest: &Path,
    path: &GatPath,
) -> Result<Option<RemovalReceipt>, WorktreeMutationError> {
    let removed = unlink(dest).map_err(|source| WorktreeMutationError::Io {
        operation: "removing",
        path: path.to_string(),
        source,
    })?;
    Ok(removed.then(|| RemovalReceipt { path: path.clone() }))
}

fn unlink(dest: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(dest) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        // Checked only after a failure, keeping the common removal one call.
        #[cfg(windows)]
        Err(_)
            if std::fs::symlink_metadata(dest).is_ok_and(|metadata| {
                use std::os::windows::fs::FileTypeExt;
                metadata.file_type().is_symlink_dir()
            }) =>
        {
            std::fs::remove_dir(dest).map(|()| true)
        }
        Err(_) if std::fs::symlink_metadata(dest).is_ok_and(|metadata| metadata.is_dir()) => {
            Ok(false)
        }
        Err(source) => Err(source),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::super::test_fixture::names;
    use super::super::test_fixture::path;
    use super::super::{EntryKind, Retirement, WorktreeCheckout, WorktreeClient};
    use super::*;
    use gat_core::lexical_path::GatSubpath;

    /// Unlink one managed file as a checkout does.
    fn retire(root: &Path, file: &str) -> Option<RemovalReceipt> {
        let cache = crate::CacheClient::open(root.join(".gat/objects"));
        match WorktreeCheckout::new(root).retire(&cache, &path(file), None) {
            Ok(Retirement::Retired(receipt)) => receipt,
            _ => panic!("an unguarded removal retires `{file}`"),
        }
    }

    fn remove(client: WorktreeClient<'_>, files: &[&str]) -> Result<(), RemovePathError> {
        let files: Vec<_> = files
            .iter()
            .map(|file| FileRemoval::unchecked(path(file)))
            .collect();
        remove_files(client, &files)
    }

    fn remove_files(
        client: WorktreeClient<'_>,
        files: &[FileRemoval],
    ) -> Result<(), RemovePathError> {
        client.remove_and_prune(
            &crate::CacheClient::open(client.root.join(".gat/objects")),
            files,
            &gat_core::progress::ProgressHandle::default(),
        )
    }

    #[test]
    fn a_checked_removal_keeps_a_file_that_changed_since_the_check() {
        let root = tempfile::tempdir().unwrap();
        let client = WorktreeClient::new(root.path());
        let files = ["changed", "gone", "same"].map(|file| {
            let full = root.path().join(file);
            std::fs::write(&full, b"managed").unwrap();
            let proof = crate::file_state::observe_regular_file_no_follow(&full).unwrap();
            FileRemoval::checked(
                path(file),
                WorktreeGuard(super::super::Destination::Regular(proof)),
            )
        });
        std::fs::write(root.path().join("changed"), b"new user data").unwrap();
        std::fs::remove_file(root.path().join("gone")).unwrap();

        let error = remove_files(client, &files).unwrap_err();

        assert!(matches!(error, RemovePathError::Changed { path } if path == "changed"));
        assert_eq!(
            std::fs::read(root.path().join("changed")).unwrap(),
            b"new user data"
        );
        assert!(!root.path().join("same").exists());
    }

    #[test]
    fn capability_classifies_paths_and_consumes_removal_receipts() {
        let root = tempfile::tempdir().unwrap();
        let client = WorktreeClient::new(root.path());
        std::fs::create_dir_all(root.path().join("nested")).unwrap();
        std::fs::write(root.path().join("nested/file.bin"), b"payload").unwrap();

        assert_eq!(
            client.inspect(&path("nested/file.bin")).unwrap(),
            EntryKind::File
        );
        assert_eq!(
            client.inspect(&path("missing.bin")).unwrap(),
            EntryKind::Missing
        );

        let removed = retire(root.path(), "nested/file.bin").unwrap();
        client.prune(&[removed]);
        assert!(!root.path().join("nested").exists());
    }

    /// The parent may be write-protected, a mount point or in use elsewhere.
    #[test]
    #[cfg(unix)]
    fn a_directory_that_cannot_be_pruned_stays_behind_without_failing() {
        use std::os::unix::fs::PermissionsExt;

        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let protected = root.path().join("protected");
        for directory in [protected.join("emptied"), root.path().join("other")] {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("file"), b"managed").unwrap();
        }
        std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o555)).unwrap();

        let result = WorktreeClient::new(root.path()).remove_and_prune(
            &crate::CacheClient::open(root.path().join(".gat/objects")),
            &["protected/emptied/file", "other/file"]
                .map(|file| FileRemoval::unchecked(path(file))),
            &gat_core::progress::ProgressHandle::default(),
        );
        std::fs::set_permissions(&protected, std::fs::Permissions::from_mode(0o755)).unwrap();

        result.unwrap();
        assert_eq!(names(&protected), ["emptied"]);
        assert!(names(&protected.join("emptied")).is_empty());
        assert_eq!(names(root.path()), ["protected"]);
    }

    #[test]
    fn removal_leaves_whatever_replaced_the_managed_file_in_place() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("directory")).unwrap();
        std::fs::write(root.path().join("directory/user"), b"user data").unwrap();
        std::fs::write(root.path().join("file"), b"user data").unwrap();

        for gone in ["directory", "file/nested", "missing"] {
            assert!(retire(root.path(), gone).is_none(), "{gone}");
        }
        assert_eq!(
            std::fs::read(root.path().join("directory/user")).unwrap(),
            b"user data"
        );
        assert_eq!(
            std::fs::read(root.path().join("file")).unwrap(),
            b"user data"
        );
        assert!(retire(root.path(), "file").is_some());
        assert!(!root.path().join("file").exists());
    }

    #[test]
    fn batch_removal_leaves_whatever_replaced_a_managed_file_in_place() {
        let root = tempfile::tempdir().unwrap();
        let client = WorktreeClient::new(root.path());
        std::fs::create_dir_all(root.path().join("directory/nested")).unwrap();
        std::fs::write(root.path().join("directory/user"), b"user data").unwrap();
        std::fs::write(root.path().join("blocker"), b"user data").unwrap();
        std::fs::create_dir(root.path().join("vacated")).unwrap();
        std::fs::write(root.path().join("vacated/file"), b"managed").unwrap();

        remove(
            client,
            &[
                "directory",
                "directory/nested",
                "blocker/nested",
                "missing",
                "vacated/file",
            ],
        )
        .unwrap();

        assert_eq!(
            std::fs::read(root.path().join("directory/user")).unwrap(),
            b"user data"
        );
        assert!(root.path().join("directory/nested").is_dir());
        assert_eq!(
            std::fs::read(root.path().join("blocker")).unwrap(),
            b"user data"
        );
        assert!(!root.path().join("vacated").exists());
    }

    #[test]
    fn pruning_keeps_the_current_directory_and_removes_emptied_siblings() {
        let root = tempfile::tempdir().unwrap();
        let working_directory = GatSubpath::Path(path("data/here"));
        let client = WorktreeClient::new(root.path()).in_directory(&working_directory);
        for file in ["data/here/file", "data/here/nested/file", "data/gone/file"] {
            let file = root.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"managed").unwrap();
        }

        remove(
            client,
            &["data/here/file", "data/here/nested/file", "data/gone/file"],
        )
        .unwrap();

        assert!(root.path().join("data/here").is_dir());
        assert!(!root.path().join("data/here/nested").exists());
        assert!(!root.path().join("data/gone").exists());
    }

    /// A filesystem that ignores case or normalization lets the invocation
    /// spell its directory differently from the tracked path.
    #[test]
    fn pruning_keeps_a_current_directory_under_an_equivalent_spelling() {
        for (current, tracked) in [
            ("Data/Here", "data/here"),
            ("donne\u{301}es", "donn\u{e9}es"),
        ] {
            let root = tempfile::tempdir().unwrap();
            let working_directory = GatSubpath::Path(path(current));
            let client = WorktreeClient::new(root.path()).in_directory(&working_directory);
            let file = format!("{tracked}/file");
            std::fs::create_dir_all(root.path().join(tracked)).unwrap();
            std::fs::write(root.path().join(&file), b"managed").unwrap();

            remove(client, &[&file]).unwrap();

            assert!(root.path().join(tracked).is_dir(), "{current:?}");
        }
    }

    #[test]
    fn receipt_pruning_keeps_the_current_directory() {
        let root = tempfile::tempdir().unwrap();
        let working_directory = GatSubpath::Path(path("here"));
        let client = WorktreeClient::new(root.path()).in_directory(&working_directory);
        std::fs::create_dir_all(root.path().join("here/nested")).unwrap();
        std::fs::write(root.path().join("here/nested/file"), b"managed").unwrap();

        let removed = retire(root.path(), "here/nested/file").unwrap();
        client.prune(&[removed]);

        assert!(root.path().join("here").is_dir());
        assert!(!root.path().join("here/nested").exists());
    }
}
