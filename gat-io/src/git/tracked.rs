//! Which worktree directories hold Git-tracked paths, read from the index.

use std::collections::BTreeSet;
use std::path::PathBuf;

use crate::RepositoryLayout;

/// Every directory with at least one Git-tracked path anywhere below it.
///
/// The set is closed under ancestry: a directory is present exactly when one
/// of its descendants is tracked. The repository root is never a member.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GitTrackedDirectories {
    directories: BTreeSet<Box<[u8]>>,
}

/// Failure to read the directories Git tracks paths in.
#[derive(Debug, thiserror::Error)]
pub enum GitTrackedDirectoriesError {
    #[error(transparent)]
    OpenRepository(#[from] super::GitOpenError),

    #[error("could not read the git index of `{}`", path.display())]
    ReadIndex {
        path: PathBuf,
        #[source]
        source: super::BoxedSource,
    },
}

impl GitTrackedDirectories {
    /// Reads the directories of every path in the worktree's index.
    ///
    /// # Errors
    ///
    /// Returns [`GitTrackedDirectoriesError`] when the repository cannot be
    /// opened or its index cannot be read.
    pub fn read(layout: &RepositoryLayout) -> Result<Self, GitTrackedDirectoriesError> {
        let repo = super::open_isolated(layout.root_path())?;
        // As Git does, take the index as written: hashing all of it to check
        // its checksum would cost several times what decoding it does.
        let skip_hash = true;
        let index = gix::index::File::at_or_default(
            repo.index_path(),
            repo.object_hash(),
            skip_hash,
            gix::index::decode::Options::default(),
        )
        .map_err(|source| GitTrackedDirectoriesError::ReadIndex {
            path: repo.index_path(),
            source: Box::new(source),
        })?;
        Ok(Self::of(
            index.entries().iter().map(|entry| &**entry.path(&index)),
        ))
    }

    /// The directories of `paths`, each a `/`-separated repository path.
    #[must_use]
    pub fn of<'a>(paths: impl IntoIterator<Item = &'a [u8]>) -> Self {
        let mut directories = BTreeSet::<Box<[u8]>>::new();
        let mut previous_parent: &[u8] = &[];
        for path in paths {
            let mut directory = parent(path);
            // An index lists a directory's paths together.
            if directory == previous_parent {
                continue;
            }
            previous_parent = directory;
            // Ancestry is closed, so a known directory ends the climb.
            while !directory.is_empty() && !directories.contains(directory) {
                directories.insert(directory.into());
                directory = parent(directory);
            }
        }
        Self { directories }
    }

    /// Whether Git tracks any path below `directory`.
    #[must_use]
    pub fn contains(&self, directory: &str) -> bool {
        self.directories.contains(directory.as_bytes())
    }

    /// Fold the set's content identity, independent of the paths that
    /// produced it, into `hasher`.
    pub fn fingerprint_into(&self, hasher: &mut blake3::Hasher) {
        for directory in &self.directories {
            // A directory name can hold any byte, so a length frames each.
            hasher.update(&(directory.len() as u64).to_le_bytes());
            hasher.update(directory);
        }
    }
}

/// The directory holding `path`, empty for a path at the root.
fn parent(path: &[u8]) -> &[u8] {
    let end = path.iter().rposition(|byte| *byte == b'/').unwrap_or(0);
    &path[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracked(paths: &[&str]) -> GitTrackedDirectories {
        GitTrackedDirectories::of(paths.iter().map(|path| path.as_bytes()))
    }

    #[test]
    fn every_ancestor_of_a_tracked_path_is_a_member_and_nothing_else_is() {
        let directories = tracked(&["README.md", "src/a/b/lib.rs", "src/main.rs", "docs/x.md"]);
        for directory in ["src", "src/a", "src/a/b", "docs"] {
            assert!(directories.contains(directory), "{directory}");
        }
        for directory in [
            "",
            "README.md",
            "src/a/b/lib.rs",
            "sr",
            "src/",
            "data",
            "src/b",
        ] {
            assert!(!directories.contains(directory), "{directory}");
        }
    }

    #[test]
    fn sparse_directory_entries_count_as_their_directory() {
        let directories = tracked(&["vendor/lib/"]);
        assert!(directories.contains("vendor"));
        assert!(directories.contains("vendor/lib"));
    }

    fn fingerprint(directories: &GitTrackedDirectories) -> blake3::Hash {
        let mut hasher = blake3::Hasher::new();
        directories.fingerprint_into(&mut hasher);
        hasher.finalize()
    }

    #[test]
    fn fingerprint_identifies_the_directory_set_not_the_paths() {
        let base = tracked(&["src/a/x", "docs/y"]);
        assert_eq!(
            fingerprint(&base),
            fingerprint(&tracked(&["docs/other", "top", "src/a/z", "src/w"]))
        );
        assert_ne!(fingerprint(&base), fingerprint(&tracked(&["src/a/x"])));
        assert_ne!(
            fingerprint(&tracked(&["ab/c/x"])),
            fingerprint(&tracked(&["a/bc/x"]))
        );
        assert_ne!(fingerprint(&base), fingerprint(&tracked(&[])));
    }

    #[test]
    fn paths_out_of_index_order_still_close_the_set_under_ancestry() {
        let directories = tracked(&["a/b/x", "c/y", "a/b/z", "a/w", "c/d/e/v"]);
        for directory in ["a", "a/b", "c", "c/d", "c/d/e"] {
            assert!(directories.contains(directory), "{directory}");
        }
    }

    #[test]
    fn read_reflects_the_worktree_index() {
        let tmp = test_support_git::empty_git_repo();
        let layout = RepositoryLayout::at(tmp.path().to_path_buf());
        assert_eq!(
            GitTrackedDirectories::read(&layout).unwrap(),
            GitTrackedDirectories::default()
        );

        std::fs::create_dir_all(tmp.path().join("src/nested")).unwrap();
        std::fs::write(tmp.path().join("src/nested/lib.rs"), "").unwrap();
        std::fs::write(tmp.path().join("untracked.txt"), "").unwrap();
        test_support_git::run_git(tmp.path(), &["add", "src"]);
        assert_eq!(
            GitTrackedDirectories::read(&layout).unwrap(),
            tracked(&["src/nested/lib.rs"])
        );
    }
}
