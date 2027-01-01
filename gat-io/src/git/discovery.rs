mod tracked;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use gat_core::globs::GatGlobPattern;
use gat_core::lexical_path::{GatPath, LexicalPathError};

use gix::bstr::{BStr, ByteSlice as _};

use self::tracked::TrackedIndex;
use super::BoxedSource;
use crate::worktree::{EntryKind, WorktreeClient, WorktreePathError};
use crate::{GatIgnore, RepositoryLayout};

/// Semantic stage at which path discovery failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitDiscoveryErrorKind {
    OpenRepository,
    ReadIndex,
    Walk,
    /// Gat cannot represent the name of a file it would add. Bytes that are
    /// not UTF-8 are replaced in `path`.
    InvalidPath {
        path: String,
    },
}

/// Failure to discover or classify worktree paths.
#[derive(Debug)]
pub struct GitDiscoveryError {
    kind: GitDiscoveryErrorKind,
    operation: String,
    source: BoxedSource,
}

impl GitDiscoveryError {
    #[must_use]
    pub const fn kind(&self) -> &GitDiscoveryErrorKind {
        &self.kind
    }

    fn new(
        kind: GitDiscoveryErrorKind,
        operation: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            operation: operation.into(),
            source: Box::new(source),
        }
    }
}

impl std::fmt::Display for GitDiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if matches!(self.kind, GitDiscoveryErrorKind::InvalidPath { .. }) {
            write!(f, "{} failed: {}", self.operation, self.source)
        } else {
            write!(f, "{} failed", self.operation)
        }
    }
}

impl std::error::Error for GitDiscoveryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Why an observed add input was excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AddExclusionReason {
    GatIgnore,
    GitTracked,
    /// The backup of an interrupted move, which may hold the only copy of
    /// a file.
    MoveBackup,
}

/// Counts describe observed entries only; pruned directory contents are unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddExclusion {
    pub reason: AddExclusionReason,
    pub files: usize,
    pub directories: usize,
}

impl AddExclusion {
    fn record(summary: &mut Vec<Self>, reason: AddExclusionReason, directory: bool) {
        Self {
            reason,
            files: usize::from(!directory),
            directories: usize::from(directory),
        }
        .merge_into(summary);
    }

    fn merge_into(self, summary: &mut Vec<Self>) {
        if let Some(item) = summary.iter_mut().find(|item| item.reason == self.reason) {
            item.files += self.files;
            item.directories += self.directories;
        } else {
            summary.push(self);
        }
    }
}

/// Discovery of the worktree files Gat may add: every regular file that is
/// neither Gat's or Git's own, nor tracked by Git, nor ignored by
/// `.gatignore`.
///
/// Git's ignore rules are deliberately not consulted. They say what Git
/// leaves alone, which is exactly what Gat is for, and Gat's own managed
/// `.gitignore` block is among them.
pub struct GitDiscovery {
    root: PathBuf,
    tracked: TrackedIndex,
}

impl std::fmt::Debug for GitDiscovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitDiscovery")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl GitDiscovery {
    /// Opens a repository's index for repeated discovery queries.
    ///
    /// # Errors
    ///
    /// Returns an error if the repository, index or case policy cannot be read.
    pub fn open(layout: &RepositoryLayout) -> Result<Self, GitDiscoveryError> {
        let root = layout.root_path();
        Ok(Self {
            root: root.to_path_buf(),
            tracked: TrackedIndex::open(root)?,
        })
    }

    /// Whether Git tracks `path` at any stage, including unresolved merges.
    ///
    /// # Errors
    ///
    /// Returns an error if a sparse index tree needed for `path` cannot be read.
    pub fn is_tracked(&self, path: &GatPath) -> Result<bool, GitDiscoveryError> {
        self.tracked.contains(BStr::new(path.as_str()))
    }

    // Checks the ancestors that a walk starting at `dir` would never see.
    fn can_enter(&self, dir: &GatPath) -> Result<bool, GitDiscoveryError> {
        match WorktreeClient::new(&self.root).inspect(dir) {
            Ok(kind) => Ok(kind == EntryKind::Directory),
            Err(
                WorktreePathError::SymlinkAncestor { .. }
                | WorktreePathError::NestedRepository { .. }
                | WorktreePathError::ForbiddenInfrastructurePath { .. },
            ) => Ok(false),
            Err(source) => Err(GitDiscoveryError::new(
                GitDiscoveryErrorKind::Walk,
                "inspecting discovery directory",
                source,
            )),
        }
    }

    /// Visits, in path order, the addable regular files below the
    /// directory `dir`, or below the root, that `selector` matches; all of
    /// them without one. Pass an empty `gatignore` for a forced add.
    ///
    /// Each entry that is excluded although the selector reaches it is
    /// recorded in `exclusions`. No excluded directory is entered, nor one
    /// the selector cannot match below.
    /// Gat's and Git's own files, including what an interrupted publication
    /// left staged, symbolic links and nested repositories are passed over
    /// in silence. They are never candidates.
    ///
    /// # Errors
    ///
    /// Stops on the first inspection, traversal, path or visitor error.
    pub fn visit_files<E: From<GitDiscoveryError>>(
        &self,
        dir: Option<&GatPath>,
        selector: Option<&GatGlobPattern>,
        gatignore: &GatIgnore,
        cache: &crate::CacheRoot,
        exclusions: &mut Vec<AddExclusion>,
        visit: impl FnMut(GatPath) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut walk = Walk {
            discovery: self,
            selector,
            gatignore,
            cache,
            exclusions,
            visit,
        };
        match dir {
            Some(dir) if !self.can_enter(dir)? || cache.owns_path(&self.root, dir) => {}
            Some(dir) if gatignore.is_ignored_directory(dir) => {
                AddExclusion::record(walk.exclusions, AddExclusionReason::GatIgnore, true);
            }
            dir => {
                let full =
                    dir.map_or_else(|| self.root.clone(), |dir| self.root.join(dir.as_str()));
                let mut path = dir.map_or_else(Vec::new, |dir| dir.as_str().as_bytes().to_vec());
                walk.directory(&full, &mut path)?;
            }
        }
        Ok(())
    }
}

struct Walk<'a, F> {
    discovery: &'a GitDiscovery,
    selector: Option<&'a GatGlobPattern>,
    gatignore: &'a GatIgnore,
    cache: &'a crate::CacheRoot,
    exclusions: &'a mut Vec<AddExclusion>,
    visit: F,
}

/// Keep the relative path in one buffer for the whole traversal. Sibling
/// visits always restore their parent's prefix, even after deep recursion.
fn set_child(path: &mut Vec<u8>, parent_len: usize, name: &OsStr) {
    path.truncate(parent_len);
    if parent_len != 0 {
        path.push(b'/');
    }
    path.extend_from_slice(name.as_encoded_bytes());
}

fn representable(path: &BStr) -> Result<GatPath, GitDiscoveryError> {
    let display = || path.to_str_lossy().into_owned();
    path.to_str()
        .map_err(|_| LexicalPathError::NonUtf8 { display: display() })
        .and_then(GatPath::parse_canonical)
        .map_err(|source| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::InvalidPath { path: display() },
                "validating discovered path",
                source,
            )
        })
}

impl<E: From<GitDiscoveryError>, F: FnMut(GatPath) -> Result<(), E>> Walk<'_, F> {
    fn directory(&mut self, full: &Path, path: &mut Vec<u8>) -> Result<(), E> {
        let parent_len = path.len();
        let mut entries = self.candidates(full, path)?;
        // Sort a directory as "name/" so depth-first traversal yields
        // canonical path order, including siblings such as "name.bin".
        entries.sort_unstable_by(|(a, a_dir), (b, b_dir)| {
            gix::objs::tree::name_order(a.as_encoded_bytes(), *a_dir, b.as_encoded_bytes(), *b_dir)
        });
        for (name, directory) in entries {
            set_child(path, parent_len, &name);
            if directory {
                self.directory(&full.join(name), path)?;
            } else {
                let file = representable(path.as_bstr())?;
                (self.visit)(file)?;
            }
        }
        Ok(())
    }

    /// Only retain names that will be visited. Defer both visits and exclusion
    /// counts until a late .git marker can no longer disqualify this directory.
    fn candidates(
        &mut self,
        full: &Path,
        path: &mut Vec<u8>,
    ) -> Result<Vec<(OsString, bool)>, GitDiscoveryError> {
        let root = &self.discovery.root;
        let parent_len = path.len();
        let failed = |source: std::io::Error| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::Walk,
                format!(
                    "walking directory {}",
                    full.strip_prefix(root).unwrap_or(full).display()
                ),
                source,
            )
        };
        let listing = match full.read_dir() {
            Ok(listing) => listing,
            // A selector can name a directory that is not there.
            Err(source)
                if parent_len != 0
                    && matches!(
                        source.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
            {
                return Ok(Vec::new());
            }
            Err(source) => return Err(failed(source)),
        };
        let mut entries = Vec::new();
        let mut excluded = Vec::new();
        let mut tracking_error = None;
        for entry in listing {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name();
            // A directory with its own `.git` is another repository's worktree.
            if parent_len != 0 && name.eq_ignore_ascii_case(".git") {
                return Ok(Vec::new());
            }
            // An unreadable sparse tree only matters if this directory
            // belongs to the outer repository. Still look for a late .git.
            if tracking_error.is_some() {
                continue;
            }
            let kind = entry.file_type().map_err(failed)?;
            let directory = kind.is_dir();
            if !directory && !kind.is_file() {
                continue;
            }
            // Preserve invalid UTF-8 until selection. A lossy conversion here
            // could redirect a Windows name with an unpaired surrogate to
            // a different file containing the replacement character.
            set_child(path, parent_len, &name);
            let path = path.as_bstr();
            let text = path.to_str_lossy();
            let reserved = if parent_len == 0 {
                crate::worktree::is_infrastructure_path(&text)
            } else {
                name.to_str()
                    .is_some_and(crate::worktree::is_git_directory_name)
            };
            if reserved {
                continue;
            }
            if name.to_str().is_some_and(crate::worktree::is_staged_name) {
                continue;
            }
            if !self.reaches(&text, directory) || self.cache.owns_entry(full, &name) {
                continue;
            }
            let backup = directory
                && name
                    .to_str()
                    .is_some_and(crate::worktree::is_move_backup_name);
            let reason = if backup {
                Some(AddExclusionReason::MoveBackup)
            } else {
                match self.exclusion(path, &text, directory) {
                    Ok(reason) => reason,
                    Err(error) => {
                        tracking_error = Some(error);
                        continue;
                    }
                }
            };
            if let Some(reason) = reason {
                AddExclusion::record(&mut excluded, reason, directory);
            } else {
                entries.push((name, directory));
            }
        }
        if let Some(error) = tracking_error {
            return Err(error);
        }
        for item in excluded {
            item.merge_into(self.exclusions);
        }
        Ok(entries)
    }

    /// Whether the selector matches this entry or something below it.
    fn reaches(&self, path: &str, directory: bool) -> bool {
        self.selector.is_none_or(|glob| {
            if directory {
                glob.can_match_descendant(path)
            } else {
                glob.matches(path)
            }
        })
    }

    /// `text` is `path` for display and patterns.
    fn exclusion(
        &self,
        path: &BStr,
        text: &str,
        directory: bool,
    ) -> Result<Option<AddExclusionReason>, GitDiscoveryError> {
        if self.gatignore.matches(text, directory) {
            Ok(Some(AddExclusionReason::GatIgnore))
        } else if !directory && self.discovery.tracked.contains(path)? {
            Ok(Some(AddExclusionReason::GitTracked))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(raw: &str) -> GatPath {
        GatPath::parse_canonical(raw).unwrap()
    }

    /// A repository holding `files`, each created with its parents.
    fn worktree(files: &[&str]) -> (tempfile::TempDir, RepositoryLayout) {
        let temp = test_support_git::empty_git_repo();
        for file in files {
            let full = temp.path().join(file);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, b"x").unwrap();
        }
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        (temp, layout)
    }

    /// The files discovered below `dir`, and the exclusions observed.
    fn discover(
        layout: &RepositoryLayout,
        dir: Option<&str>,
        respect_gatignore: bool,
    ) -> (Vec<String>, Vec<AddExclusion>) {
        discover_selecting(layout, dir, None, respect_gatignore)
    }

    fn discover_selecting(
        layout: &RepositoryLayout,
        dir: Option<&str>,
        selector: Option<&str>,
        respect_gatignore: bool,
    ) -> (Vec<String>, Vec<AddExclusion>) {
        let selector = selector.map(|glob| GatGlobPattern::parse(glob).unwrap());
        let gatignore = if respect_gatignore {
            GatIgnore::load(layout).unwrap()
        } else {
            GatIgnore::default()
        };
        let mut excluded = Vec::new();
        let mut files = Vec::new();
        GitDiscovery::open(layout)
            .unwrap()
            .visit_files::<GitDiscoveryError>(
                dir.map(path).as_ref(),
                selector.as_ref(),
                &gatignore,
                &layout.resolve_cache_root(None),
                &mut excluded,
                |path| {
                    files.push(path.to_string());
                    Ok(())
                },
            )
            .unwrap();
        (files, excluded)
    }

    /// The summary of `files` files and `directories` directories ignored
    /// by `.gatignore`.
    const fn gatignored(files: usize, directories: usize) -> AddExclusion {
        AddExclusion {
            reason: AddExclusionReason::GatIgnore,
            files,
            directories,
        }
    }

    #[test]
    fn files_below_a_collapsed_sparse_index_directory_stay_tracked() {
        let (temp, layout) = worktree(&["kept/a", "dropped/b", "dropped/deep/c", "root"]);
        let git = |args: &[&str]| test_support_git::run_git(temp.path(), args);
        test_support_git::commit_all(temp.path(), "initial");
        git(&["sparse-checkout", "set", "--cone", "--sparse-index", "kept"]);
        let index = gix::open(temp.path()).unwrap().open_index().unwrap();
        assert!(index.entries().iter().any(|entry| entry.mode.is_sparse()));

        std::fs::create_dir_all(temp.path().join("dropped/deep")).unwrap();
        for path in ["dropped/b", "dropped/deep/c", "dropped/new"] {
            std::fs::write(temp.path().join(path), "restored").unwrap();
        }
        for ignore_case in ["false", "true"] {
            git(&["config", "core.ignoreCase", ignore_case]);
            let (files, _) = discover(&layout, None, true);
            assert_eq!(files, ["dropped/new"]);
            let discovery = GitDiscovery::open(&layout).unwrap();
            let tracks = |name| discovery.is_tracked(&path(name)).unwrap();
            assert!(tracks("root") && tracks("kept/a"));
            assert!(tracks("dropped/b") && tracks("dropped/deep/c"));
            for name in ["Dropped/deep/c", "dropped/Deep/c", "dropped/deep/C"] {
                assert_eq!(tracks(name), ignore_case == "true", "{name}");
            }
            assert!(!tracks("dropped") && !tracks("dropped/deep"));
            assert!(!tracks("dropped/deep/new") && !tracks("dropped/b/child"));
        }
    }

    #[test]
    fn folded_sparse_lookups_consider_all_matching_directories() {
        let (temp, layout) = worktree(&["kept/a"]);
        let git = |args: &[&str]| test_support_git::run_git(temp.path(), args);
        git(&["config", "core.ignoreCase", "false"]);
        git(&["add", "kept/a"]);
        let blob = git(&["rev-parse", ":kept/a"]).stdout;
        let id = std::str::from_utf8(&blob).unwrap().trim();
        // Build the collisions in the index so case-insensitive filesystems
        // never have to represent these directories in the worktree.
        for name in ["Dropped/branch/a", "dropped/Branch/b", "dropped/branch/c"] {
            git(&["update-index", "--add", "--cacheinfo", "100644", id, name]);
        }
        git(&["commit", "-qm", "case variants"]);
        git(&["sparse-checkout", "set", "--cone", "--sparse-index", "kept"]);
        git(&["config", "core.ignoreCase", "true"]);

        let discovery = GitDiscovery::open(&layout).unwrap();
        assert!(
            gix::open(temp.path())
                .unwrap()
                .open_index()
                .unwrap()
                .is_sparse()
        );
        for name in ["DROPPED/BRANCH/A", "DROPPED/BRANCH/B", "DROPPED/BRANCH/C"] {
            assert!(discovery.is_tracked(&path(name)).unwrap(), "{name}");
        }
        assert!(!discovery.is_tracked(&path("DROPPED/BRANCH/D")).unwrap());
    }

    #[test]
    fn discovery_only_reads_sparse_trees_on_the_candidate_path() {
        let (temp, layout) = worktree(&["kept/a", "dropped/b", "dropped/deep/c", "other/d"]);
        let root = temp.path();
        test_support_git::commit_all(root, "initial");
        test_support_git::run_git(
            root,
            &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
        );
        let repo = gix::open(root).unwrap();
        let head = repo.head_tree().unwrap();
        let objects = gix::odb::loose::Store::at(root.join(".git/objects"), repo.object_hash());
        for dir in ["other", "dropped/deep"] {
            let tree = head.lookup_entry_by_path(dir).unwrap().unwrap().object_id();
            let file = objects.object_path(&tree);
            std::fs::rename(&file, file.with_extension("hidden")).unwrap();
        }
        std::fs::write(root.join("kept/new"), "new").unwrap();
        std::fs::create_dir(root.join("other")).unwrap();
        std::fs::write(root.join("other/d"), "restored").unwrap();

        for ignore_case in ["false", "true"] {
            test_support_git::run_git(root, &["config", "core.ignoreCase", ignore_case]);
            let discovery = GitDiscovery::open(&layout).unwrap();
            assert!(!discovery.is_tracked(&path("kept/new")).unwrap());
            assert!(!discovery.is_tracked(&path("other2/d")).unwrap());
            assert!(discovery.is_tracked(&path("dropped/b")).unwrap());
            assert!(!discovery.is_tracked(&path("dropped/deep")).unwrap());
            assert_eq!(
                discover_selecting(&layout, None, Some("kept/*"), false).0,
                ["kept/new"]
            );
            for name in ["other/d", "dropped/deep/c"] {
                let error = discovery.is_tracked(&path(name)).unwrap_err();
                assert_eq!(error.kind(), &GitDiscoveryErrorKind::ReadIndex);
            }
            let error = discovery
                .visit_files::<GitDiscoveryError>(
                    Some(&path("other")),
                    None,
                    &GatIgnore::default(),
                    &layout.resolve_cache_root(None),
                    &mut Vec::new(),
                    |_| panic!("cannot add a file whose Git tracking status is unknown"),
                )
                .unwrap_err();
            assert_eq!(error.kind(), &GitDiscoveryErrorKind::ReadIndex);
        }
    }

    #[test]
    fn ignored_and_nested_files_need_no_sparse_tree() {
        let (temp, layout) = worktree(&["kept/a", "dropped/b"]);
        let root = temp.path();
        test_support_git::commit_all(root, "initial");
        test_support_git::run_git(
            root,
            &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
        );
        let repo = gix::open(root).unwrap();
        let head = repo.head_tree().unwrap();
        let tree = head
            .lookup_entry_by_path("dropped")
            .unwrap()
            .unwrap()
            .object_id();
        let objects = gix::odb::loose::Store::at(root.join(".git/objects"), repo.object_hash());
        let file = objects.object_path(&tree);
        std::fs::rename(&file, file.with_extension("hidden")).unwrap();

        std::fs::create_dir(root.join("dropped")).unwrap();
        std::fs::write(root.join("dropped/b"), "restored").unwrap();
        std::fs::write(root.join(".gatignore"), "dropped/b\n").unwrap();
        std::fs::write(root.join("kept/new"), "new").unwrap();
        assert_eq!(discover(&layout, None, true).0, ["kept/new"]);
        std::fs::create_dir(root.join("dropped/.git")).unwrap();
        assert_eq!(discover(&layout, None, false).0, ["kept/new"]);
    }

    #[test]
    fn visitors_receive_files_in_path_order_before_later_directories_are_opened() {
        let (temp, layout) = worktree(&["a/one", "a.bin", "a0", "b/two"]);
        let mut files = Vec::new();
        GitDiscovery::open(&layout)
            .unwrap()
            .visit_files::<GitDiscoveryError>(
                None,
                None,
                &GatIgnore::default(),
                &layout.resolve_cache_root(None),
                &mut Vec::new(),
                |path| {
                    if path == "a/one" {
                        std::fs::write(temp.path().join("b/three"), b"new").unwrap();
                    }
                    files.push(path.to_string());
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(files, ["a.bin", "a/one", "a0", "b/three", "b/two"]);
    }

    #[test]
    fn discovery_ignores_git_ignore_rules_everywhere_git_reads_them() {
        let (temp, layout) = worktree(&["data/a.bin", "data/sub/b.bin", "c.log", "d.txt"]);
        std::fs::write(temp.path().join(".gitignore"), "/data/\n*.log\n").unwrap();
        std::fs::write(temp.path().join("data/.gitignore"), "*\n").unwrap();
        std::fs::write(temp.path().join(".git/info/exclude"), "d.txt\n").unwrap();

        let (files, excluded) = discover(&layout, None, true);

        assert_eq!(
            files,
            [
                "c.log",
                "d.txt",
                "data/.gitignore",
                "data/a.bin",
                "data/sub/b.bin"
            ]
        );
        // `.git` and the root `.gitignore` are no candidates, and no news.
        assert!(excluded.is_empty());
    }

    #[test]
    fn discovery_prunes_what_gatignore_ignores_unless_forced() {
        let (temp, layout) = worktree(&[
            "node_modules/pkg/index.js",
            "data/keep/a.bin",
            "data/drop/b.bin",
            "data/c.tmp",
            "e.bin",
        ]);
        std::fs::write(
            temp.path().join(".gatignore"),
            "node_modules/\ndata/*\n!data/keep/\n",
        )
        .unwrap();

        let (files, excluded) = discover(&layout, None, true);
        assert_eq!(files, ["data/keep/a.bin", "e.bin"]);
        assert_eq!(excluded, [gatignored(1, 2)]);

        let (files, _) = discover(&layout, None, false);
        assert_eq!(
            files,
            [
                "data/c.tmp",
                "data/drop/b.bin",
                "data/keep/a.bin",
                "e.bin",
                "node_modules/pkg/index.js"
            ]
        );
    }

    #[test]
    fn discovery_passes_over_what_an_interrupted_publication_or_move_left() {
        let (_temp, layout) = worktree(&[
            ".gat-materialize-Ab12Cd",
            ".gat-materialize-Ef34Gh/.tmp-staged",
            "data/.gat-materialize-Ab12Cd",
            "data/.gat-move-Ab12Cd/destination",
            "data/.gatekeeper",
            "data/a.bin",
        ]);
        let (files, excluded) = discover(&layout, None, false);
        assert_eq!(files, ["data/.gatekeeper", "data/a.bin"]);
        // A move backup can hold the only copy of a file, so it is reported.
        assert_eq!(
            excluded,
            [AddExclusion {
                reason: AddExclusionReason::MoveBackup,
                files: 0,
                directories: 1,
            }]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_name_gat_cannot_represent_fails_only_where_it_would_be_added() {
        use std::os::unix::ffi::OsStrExt as _;
        let raw = std::ffi::OsStr::from_bytes(b"bad\xff.swap");
        let (temp, layout) = worktree(&["a.bin", "dev\\x2d.swap", "sub\\dir/c.swap"]);
        // Some filesystems only accept UTF-8 names.
        let non_utf8 = std::fs::write(temp.path().join(raw), b"x").is_ok();

        // Not selected.
        assert_eq!(
            discover_selecting(&layout, None, Some("*.bin"), true).0,
            ["a.bin"]
        );
        // Selected.
        let error = GitDiscovery::open(&layout)
            .unwrap()
            .visit_files::<GitDiscoveryError>(
                None,
                None,
                &GatIgnore::default(),
                &layout.resolve_cache_root(None),
                &mut Vec::new(),
                |_| Ok(()),
            )
            .unwrap_err();
        assert!(matches!(
            error.kind(),
            GitDiscoveryErrorKind::InvalidPath { path } if path.contains(".swap")
        ));
        // Ignored.
        std::fs::write(temp.path().join(".gatignore"), "*.swap\n").unwrap();
        assert_eq!(discover(&layout, None, true).0, ["a.bin"]);
        // Tracked by Git.
        let mut add = test_support_git::GitCommand::new(
            temp.path(),
            &["add", "--", "dev\\x2d.swap", "sub\\dir/c.swap"],
        );
        if non_utf8 {
            add = add.arg(raw);
        }
        add.run();
        assert_eq!(discover(&layout, None, false).0, ["a.bin"]);
    }

    #[test]
    fn a_directory_that_is_not_there_holds_nothing() {
        let (_temp, layout) = worktree(&["file"]);
        for dir in ["missing/deep", "file", "file/deep"] {
            let (files, excluded) = discover(&layout, Some(dir), true);
            assert!(files.is_empty() && excluded.is_empty(), "{dir}");
        }
    }

    #[test]
    fn discovery_below_an_ignored_directory_finds_nothing() {
        let (temp, layout) = worktree(&["node_modules/pkg/index.js"]);
        std::fs::write(temp.path().join(".gatignore"), "node_modules/\n").unwrap();

        for dir in ["node_modules", "node_modules/pkg"] {
            let (files, excluded) = discover(&layout, Some(dir), true);
            assert!(files.is_empty(), "{dir}");
            assert_eq!(excluded, [gatignored(0, 1)]);
        }
        let (files, _) = discover(&layout, Some("node_modules"), false);
        assert_eq!(files, ["node_modules/pkg/index.js"]);
    }

    #[test]
    fn discovery_uses_the_index_case_policy_for_files_and_directories() {
        let (temp, layout) = worktree(&["data/abc"]);
        let root = temp.path();
        test_support_git::run_git(root, &["add", "data/abc"]);
        std::fs::rename(root.join("data/abc"), root.join("data/temp")).unwrap();
        std::fs::rename(root.join("data/temp"), root.join("data/ABC")).unwrap();

        test_support_git::run_git(root, &["config", "core.ignoreCase", "true"]);
        let (files, excluded) = discover(&layout, None, true);
        assert!(files.is_empty());
        assert_eq!(excluded[0].reason, AddExclusionReason::GitTracked);
        assert_eq!(excluded[0].files, 1);
        let git = GitDiscovery::open(&layout).unwrap();
        assert!(git.is_tracked(&path("data/abc")).unwrap());
        assert!(git.is_tracked(&path("DATA/abc")).unwrap());
        assert!(!git.is_tracked(&path("data/another")).unwrap());
        assert!(git.is_tracked(&path("data/abc")).unwrap());

        test_support_git::run_git(root, &["config", "core.ignoreCase", "false"]);
        let (files, excluded) = discover(&layout, None, true);
        assert_eq!(files, ["data/ABC"]);
        assert!(excluded.is_empty());
    }

    #[test]
    fn discovery_rejects_an_invalid_case_policy() {
        let (temp, layout) = worktree(&[]);
        test_support_git::run_git(temp.path(), &["config", "core.ignoreCase", "invalid"]);
        assert_eq!(
            GitDiscovery::open(&layout).unwrap_err().kind(),
            &GitDiscoveryErrorKind::OpenRepository
        );
    }

    #[test]
    fn discovery_excludes_an_unmerged_file_deleted_on_our_side() {
        use test_support_git::{GitCommand, commit_all, run_git};

        let (temp, layout) = worktree(&["file"]);
        let root = temp.path();
        run_git(root, &["config", "core.ignoreCase", "false"]);
        commit_all(root, "base");
        run_git(root, &["checkout", "-b", "other"]);
        std::fs::write(root.join("file"), b"theirs").unwrap();
        commit_all(root, "modify");
        run_git(root, &["checkout", "main"]);
        run_git(root, &["rm", "file"]);
        commit_all(root, "delete");
        let merge = GitCommand::new(root, &["merge", "other"]).output();
        assert_eq!(merge.status.code(), Some(1));

        let (files, excluded) = discover(&layout, None, true);
        assert!(files.is_empty());
        assert_eq!(excluded[0].reason, AddExclusionReason::GitTracked);
        assert_eq!(excluded[0].files, 1);
    }

    #[test]
    fn discovery_skips_git_tracked_files_nested_repositories_and_links() {
        let (temp, layout) = worktree(&["tracked.txt", "data/a.bin", "vendor/lib/x.bin"]);
        test_support_git::run_git(temp.path(), &["add", "tracked.txt"]);
        test_support_git::run_git(&temp.path().join("vendor"), &["init", "-q"]);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("data", temp.path().join("linked-dir")).unwrap();
            std::os::unix::fs::symlink("data/a.bin", temp.path().join("linked-file")).unwrap();
        }

        let (files, excluded) = discover(&layout, None, true);

        assert_eq!(files, ["data/a.bin"]);
        assert_eq!(
            excluded,
            [AddExclusion {
                reason: AddExclusionReason::GitTracked,
                files: 1,
                directories: 0,
            }]
        );
        for dir in ["vendor", "vendor/lib"] {
            assert!(discover(&layout, Some(dir), true).0.is_empty(), "{dir}");
        }
    }

    #[test]
    fn discovery_skips_filesystem_aliases_of_a_git_directory_at_any_depth() {
        let (_temp, layout) = worktree(&[
            "git~1/config",
            "data/a.bin",
            "data/git~1/config",
            "data/nested/git~1",
        ]);
        let (files, excluded) = discover(&layout, None, false);
        assert_eq!(files, ["data/a.bin"]);
        assert!(excluded.is_empty());
        assert!(
            discover(&layout, Some("data/git~1"), false).0.is_empty(),
            "a walk cannot start there either"
        );
    }

    #[cfg(unix)]
    #[test]
    fn discovery_never_starts_at_or_below_a_symlink() {
        let (repo, layout) = worktree(&[]);
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("sub")).unwrap();
        std::fs::write(outside.path().join("sub/file.bin"), b"x").unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.path().join("link")).unwrap();
        for dir in ["link", "link/sub"] {
            assert!(discover(&layout, Some(dir), false).0.is_empty(), "{dir}");
        }
    }

    #[test]
    fn discovery_never_starts_inside_infrastructure() {
        let (_temp, layout) = worktree(&["gat.lock/ab/01.tsv", "other/.git/config"]);
        for dir in ["gat.lock/ab", "other/.git"] {
            let (files, excluded) = discover(&layout, Some(dir), false);
            assert!(files.is_empty());
            assert!(excluded.is_empty());
        }
    }

    #[test]
    fn discovery_skips_nested_git_markers_regardless_of_case() {
        let (temp, layout) =
            worktree(&["vendor/.GiT/config", "vendor/lib/a", "vendor/drop", "keep"]);
        std::fs::write(temp.path().join(".gatignore"), "drop\n").unwrap();
        let (files, excluded) = discover(&layout, None, true);
        assert_eq!(files, ["keep"]);
        assert!(excluded.is_empty());
    }

    #[test]
    fn narrow_walks_sort_only_viable_candidates() {
        let (temp, layout) = worktree(&["a.bin", "a.txt", "skip.bin", "data/z.bin", "other"]);
        std::fs::write(temp.path().join(".gatignore"), "skip.bin\n").unwrap();
        let mut exclusions = Vec::new();
        let mut walk = Walk {
            discovery: &GitDiscovery::open(&layout).unwrap(),
            selector: Some(&GatGlobPattern::parse("*.bin").unwrap()),
            gatignore: &GatIgnore::load(&layout).unwrap(),
            cache: &layout.resolve_cache_root(None),
            exclusions: &mut exclusions,
            visit: |_| Ok::<_, GitDiscoveryError>(()),
        };
        assert_eq!(
            walk.candidates(temp.path(), &mut Vec::new()).unwrap(),
            [(OsString::from("a.bin"), false)]
        );
        assert_eq!(exclusions, [gatignored(1, 0)]);
    }

    #[test]
    fn a_selector_narrows_the_walk_and_what_it_reports() {
        let (temp, layout) = worktree(&[
            "data/a.bin",
            "data/a.tmp",
            "data/b.txt",
            "data/deep/c.bin",
            "data/scratch/d.bin",
            "other/e.bin",
        ]);
        std::fs::write(temp.path().join(".gatignore"), "*.tmp\nscratch/\nother/\n").unwrap();

        // `other` is ignored too, but `data/*` cannot reach it.
        let (files, excluded) = discover_selecting(&layout, None, Some("data/*"), true);
        assert_eq!(files, ["data/a.bin", "data/b.txt"]);
        assert_eq!(excluded, [gatignored(1, 0)]);

        let (files, excluded) = discover_selecting(&layout, None, Some("data/**/*.bin"), true);
        assert_eq!(files, ["data/a.bin", "data/deep/c.bin"]);
        assert_eq!(excluded, [gatignored(0, 1)]);
    }

    #[cfg(unix)]
    #[test]
    fn a_selector_keeps_the_walk_out_of_directories_it_cannot_match() {
        use std::os::unix::fs::PermissionsExt;
        if !test_support_git::permission_denial_is_enforced() {
            return;
        }
        let (temp, layout) = worktree(&["data/a.bin", "locked/b.bin"]);
        let locked = temp.path().join("locked");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let (files, _) = discover_selecting(&layout, None, Some("data/*.bin"), true);

        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(files, ["data/a.bin"]);
    }
}
