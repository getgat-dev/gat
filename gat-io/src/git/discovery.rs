use std::hash::{DefaultHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use gat_core::globs::GatGlobPattern;
use gat_core::lexical_path::{GatPath, LexicalPathError};
use gat_core::progress::ProgressHandle;

use gix::hashtable::hash_table::HashTable;

use gix::bstr::{BStr, ByteSlice as _};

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
    root: PathBuf,
    operation: String,
    source: BoxedSource,
}

impl GitDiscoveryError {
    #[must_use]
    pub const fn kind(&self) -> &GitDiscoveryErrorKind {
        &self.kind
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn operation(&self) -> &str {
        &self.operation
    }

    fn new(
        kind: GitDiscoveryErrorKind,
        root: &Path,
        operation: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            root: root.to_path_buf(),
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
        let index = summary
            .iter()
            .position(|item| item.reason == reason)
            .unwrap_or_else(|| {
                summary.push(Self {
                    reason,
                    files: 0,
                    directories: 0,
                });
                summary.len() - 1
            });
        let item = &mut summary[index];
        if directory {
            item.directories += 1;
        } else {
            item.files += 1;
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
    index: gix::worktree::Index,
    // Only ignoreCase repositories need a second lookup. Build it on the
    // first exact miss and share it across all selectors.
    folded: Option<OnceLock<HashTable<usize>>>,
}

// Git folds ASCII bytes only. Keep positions in the immutable index so
// neither building the table nor querying it allocates path strings. Hashing
// folded chunks is several times faster than hashing single bytes.
fn folded_hash(path: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut buffer = [0; 64];
    for chunk in path.chunks(buffer.len()) {
        let folded = &mut buffer[..chunk.len()];
        folded.copy_from_slice(chunk);
        folded.make_ascii_lowercase();
        hasher.write(folded);
    }
    hasher.finish()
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
        let repo = gix::open(root).map_err(|source| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::OpenRepository,
                root,
                "opening git repository",
                source,
            )
        })?;
        let index = repo.index_or_empty().map_err(|source| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::ReadIndex,
                root,
                "opening git index",
                source,
            )
        })?;
        let ignore_case = repo
            .config_snapshot()
            .try_boolean("core.ignoreCase")
            .map_err(|source| {
                GitDiscoveryError::new(
                    GitDiscoveryErrorKind::OpenRepository,
                    root,
                    "reading core.ignoreCase",
                    source,
                )
            })?
            .unwrap_or(false);
        Ok(Self {
            root: root.to_path_buf(),
            index,
            folded: ignore_case.then(OnceLock::new),
        })
    }

    /// Whether Git tracks `path` at any stage, including unresolved merges.
    #[must_use]
    pub fn is_tracked(&self, path: &GatPath) -> bool {
        self.tracks(BStr::new(path.as_str()))
    }

    fn tracks(&self, path: &BStr) -> bool {
        let exact = || self.index.entry_index_by_path(path).is_ok();
        let Some(folded) = &self.folded else {
            return exact();
        };
        if folded.get().is_none() && exact() {
            return true;
        }

        let entries = self.index.entries();
        let name = |i: usize| entries[i].path(&self.index);
        let table = folded.get_or_init(|| {
            let mut table = HashTable::with_capacity(entries.len());
            let hash = |i: &usize| folded_hash(name(*i));
            for i in 0..entries.len() {
                table.insert_unique(hash(&i), i, hash);
            }
            table
        });
        table
            .find(folded_hash(path), |&i| name(i).eq_ignore_ascii_case(path))
            .is_some()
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
                &self.root,
                "inspecting discovery directory",
                source,
            )),
        }
    }

    /// Discovers, in path order, the addable regular files below the
    /// directory `dir`, or below the root, that `selector` matches; all of
    /// them without one. Pass an empty `gatignore` for a forced add.
    ///
    /// Each entry that is excluded although the selector reaches it is
    /// recorded in `exclusions`. No excluded directory is entered, nor one
    /// the selector cannot match below.
    /// Gat's and Git's own files, symbolic links and nested repositories
    /// are passed over in silence: they are never candidates. `progress`
    /// counts each file as it is found.
    ///
    /// # Errors
    ///
    /// Returns an error if inspection or traversal fails, or a selected
    /// file's path cannot be represented in the lock.
    pub fn discover_files(
        &self,
        dir: Option<&GatPath>,
        selector: Option<&GatGlobPattern>,
        gatignore: &GatIgnore,
        exclusions: &mut Vec<AddExclusion>,
        progress: &ProgressHandle,
    ) -> Result<Vec<GatPath>, GitDiscoveryError> {
        let mut walk = Walk {
            discovery: self,
            selector,
            gatignore,
            exclusions,
            progress,
            files: Vec::new(),
        };
        match dir {
            Some(dir) if !self.can_enter(dir)? => {}
            Some(dir) if gatignore.is_ignored_directory(dir) => {
                AddExclusion::record(walk.exclusions, AddExclusionReason::GatIgnore, true);
            }
            dir => {
                let full =
                    dir.map_or_else(|| self.root.clone(), |dir| self.root.join(dir.as_str()));
                walk.directory(&full, dir.map(|dir| BStr::new(dir.as_str())))?;
            }
        }
        walk.files.sort_unstable();
        Ok(walk.files)
    }
}

struct Walk<'a> {
    discovery: &'a GitDiscovery,
    selector: Option<&'a GatGlobPattern>,
    gatignore: &'a GatIgnore,
    exclusions: &'a mut Vec<AddExclusion>,
    progress: &'a ProgressHandle,
    files: Vec<GatPath>,
}

impl Walk<'_> {
    /// Names stay as the filesystem spells them until a file is selected:
    /// one Gat cannot represent only matters if Gat would add it.
    fn directory(&mut self, full: &Path, dir: Option<&BStr>) -> Result<(), GitDiscoveryError> {
        let root = &self.discovery.root;
        let failed = |source: std::io::Error| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::Walk,
                root,
                format!("walking directory {}", dir.unwrap_or_default()),
                source,
            )
        };
        let listing = match full.read_dir() {
            Ok(listing) => listing,
            // A selector can name a directory that is not there.
            Err(source)
                if dir.is_some()
                    && matches!(
                        source.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
            {
                return Ok(());
            }
            Err(source) => return Err(failed(source)),
        };
        let mut entries = Vec::new();
        for entry in listing {
            let entry = entry.map_err(failed)?;
            let name = entry.file_name();
            // A directory with its own `.git` is another repository's worktree.
            if dir.is_some() && name.eq_ignore_ascii_case(".git") {
                return Ok(());
            }
            entries.push((name, entry.file_type().map_err(failed)?));
        }
        let mut path = dir.unwrap_or_default().to_vec();
        if dir.is_some() {
            path.push(b'/');
        }
        let prefix_len = path.len();
        for (name, kind) in entries {
            if !kind.is_dir() && !kind.is_file() {
                continue;
            }
            // Preserve invalid UTF-8 until selection. A lossy conversion here
            // could redirect a Windows name with an unpaired surrogate to
            // a different file containing the replacement character.
            path.truncate(prefix_len);
            path.extend_from_slice(name.as_encoded_bytes());
            let path = path.as_bstr();
            let text = path.to_str_lossy();
            // Below the root the only reserved component is .git, which
            // already pruned the entire directory during enumeration.
            if dir.is_none() && crate::worktree::is_infrastructure_path(&text) {
                continue;
            }
            if !self.reaches(&text, kind.is_dir()) {
                continue;
            }
            match self.exclusion(path, &text, kind.is_dir()) {
                Some(reason) => {
                    AddExclusion::record(self.exclusions, reason, kind.is_dir());
                }
                None if kind.is_dir() => self.directory(&full.join(&name), Some(path))?,
                None => {
                    let path = self.representable(path)?;
                    self.files.push(path);
                    self.progress.inc(1);
                }
            }
        }
        Ok(())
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
    fn exclusion(&self, path: &BStr, text: &str, directory: bool) -> Option<AddExclusionReason> {
        if !directory && self.discovery.tracks(path) {
            Some(AddExclusionReason::GitTracked)
        } else if self.gatignore.matches(text, directory) {
            Some(AddExclusionReason::GatIgnore)
        } else {
            None
        }
    }

    fn representable(&self, path: &BStr) -> Result<GatPath, GitDiscoveryError> {
        let display = || path.to_str_lossy().into_owned();
        path.to_str()
            .map_err(|_| LexicalPathError::NonUtf8 { display: display() })
            .and_then(GatPath::parse_canonical)
            .map_err(|source| {
                GitDiscoveryError::new(
                    GitDiscoveryErrorKind::InvalidPath { path: display() },
                    &self.discovery.root,
                    "validating discovered path",
                    source,
                )
            })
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
        let files = GitDiscovery::open(layout)
            .unwrap()
            .discover_files(
                dir.map(path).as_ref(),
                selector.as_ref(),
                &gatignore,
                &mut excluded,
                &ProgressHandle::default(),
            )
            .unwrap();
        (files.iter().map(ToString::to_string).collect(), excluded)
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
            .discover_files(
                None,
                None,
                &GatIgnore::default(),
                &mut Vec::new(),
                &ProgressHandle::default(),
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
        assert!(git.is_tracked(&path("data/abc")));
        assert!(git.is_tracked(&path("DATA/abc")));
        assert!(!git.is_tracked(&path("data/another")));
        assert!(git.is_tracked(&path("data/abc")));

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
        let (_temp, layout) = worktree(&["vendor/.GiT/config", "vendor/lib/a", "keep"]);
        let (files, _) = discover(&layout, None, false);
        assert_eq!(files, ["keep"]);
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
