//! Repository path layout, discovery, and local-storage capability: the physical `.gat` layout
//! facts (repo root, config/state/lock paths) and the walk-up-to-`.git`
//! discovery algorithm, with no knowledge of config/lock domain types.
//! The type centralizes repository paths owned by the I/O layer.

use crate::CacheRoot;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gat_core::lexical_path::{GatPath, GatSubpath, LexicalPathError};
use gat_core::{cache_location::CacheLocation, config::ConfigScope, pathspec::PathspecBase};

/// Typed failures from repository discovery and layout-path resolution.
#[derive(Debug, thiserror::Error)]
pub enum LayoutError {
    /// [`std::env::current_dir`] failed (e.g. the directory was deleted
    /// out from under the process, or is otherwise unreadable).
    #[error("could not resolve the current working directory")]
    CurrentDirectory(#[source] std::io::Error),

    /// No `.git` marker was found in the current directory or any
    /// ancestor.
    #[error("not a git repository (or any parent up to /)")]
    NotRepository,

    /// A [`ConfigScope::Global`] config path was requested but
    /// `$HOME`/`%USERPROFILE%` is not set.
    #[error(
        "cannot resolve the global gat config path: $HOME (or %USERPROFILE% on Windows) is not set"
    )]
    ConfigPathUnavailable,
}

/// Whether `path` (a candidate `<dir>/.git`) actually marks a git repo
/// root, not just some unrelated file or directory that happens to be
/// named `.git`. A real git checkout's `.git` is either a directory (the
/// common case) or, for worktrees and submodules, a file whose contents
/// start with `gitdir: ` pointing at the real git dir elsewhere. Anything
/// else (a stray empty file, a symlink to nowhere, etc.) is rejected so
/// discovery doesn't mistake it for a repo root.
fn is_git_marker(path: &Path) -> bool {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => true,
        Ok(meta) if meta.is_file() => {
            std::fs::read_to_string(path).is_ok_and(|s| s.trim_start().starts_with("gitdir:"))
        }
        _ => false,
    }
}

/// Anchors path arguments at `start`, where discovery of `root` began.
/// Discovery only pops trailing components, so the anchor is lexical: a
/// start inside repository infrastructure (such as `.git/`) or with a
/// name Gat cannot represent anchors nothing. Its components are the host's:
/// a backslash in a Unix directory name is no separator, unlike in user input.
fn anchor_path_arguments(root: PathBuf, start: &Path) -> PathspecBase {
    let relative = start
        .strip_prefix(&root)
        .expect("discovery pops trailing components of its start");
    match host_subpath(relative) {
        Ok(GatSubpath::Path(directory))
            if crate::worktree::is_infrastructure_path(directory.as_str()) =>
        {
            let directory = directory.to_string();
            PathspecBase::unanchored(
                root,
                LexicalPathError::WorkingDirectoryNotInWorkTree { directory },
            )
        }
        Ok(directory) => PathspecBase::in_directory(root, directory),
        Err(reason) => PathspecBase::unanchored(root, reason),
    }
}

fn host_subpath(relative: &Path) -> Result<GatSubpath, LexicalPathError> {
    let mut path = String::new();
    for component in relative {
        let name = component
            .to_str()
            .ok_or_else(|| LexicalPathError::NonUtf8 {
                display: relative.display().to_string(),
            })?;
        if !path.is_empty() {
            path.push('/');
        }
        path.push_str(name);
    }
    if path.is_empty() {
        return Ok(GatSubpath::Root);
    }
    GatPath::from_canonical_string(path)
        .map(GatSubpath::Path)
        .map_err(|_| LexicalPathError::WorkingDirectoryNotInWorkTree {
            directory: relative.display().to_string(),
        })
}

/// The physical layout of a `gat` repository: its root directory and the
/// derived paths for `.gat`-owned state (config, materialized state
/// database, sync lock). Owns discovery (walking up to find `.git`) and
/// lazy local-storage initialization capability -- no config/lock domain policy and no
/// object maintenance. Cache-location derivation consumes already-resolved
/// config/environment inputs without reading either source itself.
#[derive(Debug, Clone)]
pub struct RepositoryLayout {
    root: PathBuf,
    local_directory: Arc<crate::local_directory::LocalDirectory>,
}

const LOCK: &str = "gat.lock";
const CONFIG: &str = "gat.yaml";
const GITIGNORE: &str = ".gitignore";
const GATIGNORE: &str = ".gatignore";

/// The names at the repository root that are Gat's or Git's own. Nothing at
/// or below one of them is ever a tracked path.
pub(crate) const RESERVED_ROOT_NAMES: [&str; 6] =
    [".git", ".gat", LOCK, CONFIG, GITIGNORE, GATIGNORE];

impl RepositoryLayout {
    /// The lock's name at the repository root: a file, or a directory of
    /// shards.
    pub const LOCK_NAME: &str = LOCK;

    /// The names at the repository root that Gat writes for Git to keep:
    /// its lock, the project config and the two ignore files. The managed
    /// `.gitignore` block closes with a line re-including each.
    pub const COMMITTED_ROOT_NAMES: [&str; 4] = [LOCK, CONFIG, GITIGNORE, GATIGNORE];

    /// Discover the repository containing the current working directory
    /// by walking up to find a `.git` marker. Also returns where that
    /// directory anchors the invocation's path arguments; this is the only
    /// place the process working directory is read.
    pub fn discover() -> Result<(Self, PathspecBase), LayoutError> {
        let dir = std::env::current_dir().map_err(LayoutError::CurrentDirectory)?;
        Self::discover_from(dir)
    }

    /// Pure variant of [`Self::discover`] that walks up from an explicit
    /// starting directory instead of reading the process's current
    /// working directory; path arguments are anchored at `start`.
    pub fn discover_from(start: PathBuf) -> Result<(Self, PathspecBase), LayoutError> {
        Self::discover_with_marker(start, is_git_marker)
    }

    fn discover_with_marker(
        start: PathBuf,
        mut has_marker: impl FnMut(&Path) -> bool,
    ) -> Result<(Self, PathspecBase), LayoutError> {
        let mut root = start.clone();
        while !has_marker(&root.join(".git")) {
            if !root.pop() {
                return Err(LayoutError::NotRepository);
            }
        }
        let base = anchor_path_arguments(root.clone(), &start);
        Ok((Self::at(root), base))
    }

    /// Construct a layout for a known repository root whose local storage is
    /// `root.join(".gat")`.
    #[must_use]
    pub fn at(root: PathBuf) -> Self {
        let local_directory = root.join(".gat");
        Self {
            root,
            local_directory: Arc::new(crate::local_directory::LocalDirectory::new(local_directory)),
        }
    }

    pub(crate) fn root_path(&self) -> &Path {
        &self.root
    }

    /// Borrow this repository's working-tree capability without exposing
    /// raw-path construction to downstream crates. It acts for an invocation
    /// at the root; see [`crate::WorktreeClient::in_directory`].
    #[must_use]
    pub fn worktree_client(&self) -> crate::WorktreeClient<'_> {
        crate::WorktreeClient::new(self.root_path())
    }

    pub(crate) fn cache_root_path(&self) -> &Path {
        self.local_directory.path()
    }

    pub(crate) const fn local_directory(&self) -> &Arc<crate::local_directory::LocalDirectory> {
        &self.local_directory
    }

    /// `<repo_root>/gat.yaml` (the project-scope config location).
    pub(crate) fn config_path(&self) -> PathBuf {
        self.root.join(CONFIG)
    }

    /// The root `.gitignore`, where Gat keeps its managed block.
    #[must_use]
    pub fn gitignore_path(&self) -> PathBuf {
        self.root.join(GITIGNORE)
    }

    /// The `.gatignore` that says what `gat add` skips.
    #[must_use]
    pub fn gatignore_path(&self) -> PathBuf {
        self.root.join(GATIGNORE)
    }

    /// The repo-local `SQLite` database backing materialized state.
    pub(crate) fn materialized_db_path(&self) -> PathBuf {
        self.local_directory
            .path()
            .join("state")
            .join("state.sqlite3")
    }

    pub(crate) fn sync_lock_path(&self) -> PathBuf {
        self.local_directory.path().join("state").join("sync.lock")
    }

    /// Resolve the repository's object-cache directory from already-read
    /// configuration and environment inputs.
    ///
    /// Keeping this physical path derivation beside the rest of the
    /// repository layout prevents higher layers from independently
    /// reconstructing the default and relative configured locations.
    #[must_use]
    pub fn resolve_cache_root(&self, configured_location: Option<&CacheLocation>) -> CacheRoot {
        let objects_dir = match configured_location {
            Some(location) if location.as_path().is_absolute() => location.as_path().to_path_buf(),
            Some(location) => self.root.join(location.as_path()),
            None => self.local_directory.path().join("objects"),
        };
        CacheRoot::new(objects_dir, Arc::clone(&self.local_directory))
    }

    /// Pure resolver: the global config directory from an explicit,
    /// already-resolved home directory (or `None` if there isn't one),
    /// with no environment access.
    #[must_use]
    #[allow(
        clippy::single_option_map,
        reason = "This resolver centralizes the configuration directory layout for all callers"
    )]
    pub fn global_config_dir_from(home: Option<&Path>) -> Option<PathBuf> {
        home.map(|home| home.join(".gat"))
    }

    /// The `gat.yaml` path for `scope`, given an already-resolved global
    /// config directory (see [`Self::global_config_dir_from`]). Fails only
    /// for [`ConfigScope::Global`] when `global_config_dir` is `None`.
    pub(crate) fn scoped_config_path(
        &self,
        scope: ConfigScope,
        global_config_dir: Option<&Path>,
    ) -> Result<PathBuf, LayoutError> {
        Ok(match scope {
            ConfigScope::Global => global_config_dir
                .ok_or(LayoutError::ConfigPathUnavailable)?
                .join(CONFIG),
            ConfigScope::Project => self.config_path(),
            ConfigScope::Local => self.local_directory.path().join(CONFIG),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_writers_share_initialization_without_per_object_filesystem_inspections() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        let clone = layout.clone();
        let cache = clone.resolve_cache_root(None);
        let writer = cache.writer();
        crate::StateStore::open(&layout).unwrap();
        cache.maintenance().rebuild_database().unwrap();
        for _ in 0..32 {
            writer.ingest(&b"content"[..]).unwrap();
            assert!(crate::StateStore::open_if_exists(&clone).unwrap().is_some());
            assert!(matches!(
                crate::inspect_database(&clone).unwrap(),
                crate::StateDatabaseHealth::Healthy {
                    validation_required: false
                }
            ));
            assert!(matches!(
                cache.maintenance().inspect_database().unwrap(),
                crate::CacheDatabaseHealth::Healthy
            ));
        }
        crate::MountJournal::open(&clone)
            .reset_staged_rows()
            .unwrap();
        crate::RepoLock::acquire_repository(&clone).unwrap();
        assert_eq!(layout.local_directory().inspection_count(), 1);
    }

    #[test]
    fn a_fresh_layout_repairs_a_missing_ignore_file() {
        let temp = tempfile::tempdir().unwrap();
        let layout = RepositoryLayout::at(temp.path().to_path_buf());
        crate::StateStore::open(&layout).unwrap();
        std::fs::remove_file(temp.path().join(".gat/.gitignore")).unwrap();
        let fresh = RepositoryLayout::at(temp.path().to_path_buf());
        crate::StateStore::open(&fresh).unwrap();
        assert_eq!(
            std::fs::read(temp.path().join(".gat/.gitignore")).unwrap(),
            b"*\n"
        );
    }

    #[test]
    fn at_derives_cache_root_under_dot_gat() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        assert_eq!(layout.root_path(), Path::new("/repo"));
        assert_eq!(layout.cache_root_path(), Path::new("/repo/.gat"));
    }

    #[test]
    fn config_path_is_project_scoped_at_repo_root() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        assert_eq!(layout.config_path(), PathBuf::from("/repo/gat.yaml"));
    }

    #[test]
    fn materialized_db_path_is_under_cache_root_state() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        assert_eq!(
            layout.materialized_db_path(),
            PathBuf::from("/repo/.gat/state/state.sqlite3")
        );
    }

    #[test]
    fn sync_lock_path_is_under_cache_root_state() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        assert_eq!(
            layout.sync_lock_path(),
            PathBuf::from("/repo/.gat/state/sync.lock")
        );
    }

    #[test]
    fn cache_resolution_joins_only_relative_configured_locations() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        let relative =
            CacheLocation::try_from_path(PathBuf::from("shared")).expect("nonempty cache location");
        let absolute = CacheLocation::try_from_path(PathBuf::from("/var/cache/gat"))
            .expect("nonempty cache location");

        assert_eq!(
            layout.resolve_cache_root(Some(&relative)).display_path(),
            Path::new("/repo/shared")
        );
        assert_eq!(
            layout.resolve_cache_root(Some(&absolute)).display_path(),
            Path::new("/var/cache/gat")
        );
        assert_eq!(
            layout.resolve_cache_root(None).display_path(),
            Path::new("/repo/.gat/objects")
        );
    }

    #[cfg(unix)]
    #[test]
    fn cache_resolution_preserves_non_utf8_path_bytes() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};

        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        let override_path = std::ffi::OsString::from_vec(vec![b'c', b'a', 0xff]);
        let resolved = layout.resolve_cache_root(Some(
            &gat_core::cache_location::CacheLocation::try_from_path(std::path::PathBuf::from(
                &override_path,
            ))
            .expect("nonempty fixture cache path"),
        ));

        assert_eq!(
            resolved.display_path().as_os_str().as_bytes(),
            Path::new("/repo")
                .join(&override_path)
                .as_os_str()
                .as_bytes()
        );
    }

    #[test]
    fn global_config_dir_from_appends_dot_gat_to_an_explicit_home() {
        let home = Path::new("/home/alice");
        assert_eq!(
            RepositoryLayout::global_config_dir_from(Some(home)),
            Some(PathBuf::from("/home/alice/.gat"))
        );
    }

    #[test]
    fn global_config_dir_from_is_none_without_a_home() {
        assert_eq!(RepositoryLayout::global_config_dir_from(None), None);
    }

    #[test]
    fn scoped_config_path_resolves_project_scope() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        assert_eq!(
            layout
                .scoped_config_path(ConfigScope::Project, None)
                .unwrap(),
            PathBuf::from("/repo/gat.yaml")
        );
    }

    #[test]
    fn scoped_config_path_resolves_local_scope() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        assert_eq!(
            layout.scoped_config_path(ConfigScope::Local, None).unwrap(),
            PathBuf::from("/repo/.gat/gat.yaml")
        );
    }

    #[test]
    fn scoped_config_path_resolves_global_scope_from_an_explicit_dir() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        let global_dir = PathBuf::from("/home/alice/.gat");
        assert_eq!(
            layout
                .scoped_config_path(ConfigScope::Global, Some(&global_dir))
                .unwrap(),
            PathBuf::from("/home/alice/.gat/gat.yaml")
        );
    }

    #[test]
    fn scoped_config_path_reports_config_path_unavailable_without_a_home() {
        let layout = RepositoryLayout::at(PathBuf::from("/repo"));
        let err = layout
            .scoped_config_path(ConfigScope::Global, None)
            .unwrap_err();
        assert!(matches!(err, LayoutError::ConfigPathUnavailable));
    }

    #[test]
    fn discover_from_finds_a_dot_git_directory_in_the_starting_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let layout = RepositoryLayout::discover_from(dir.path().to_path_buf())
            .unwrap()
            .0;
        assert_eq!(layout.root_path(), dir.path());
    }

    #[test]
    fn discover_from_walks_up_ancestors_to_find_a_dot_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let nested = dir.path().join("a").join("b").join("c");
        std::fs::create_dir_all(&nested).unwrap();
        let layout = RepositoryLayout::discover_from(nested).unwrap().0;
        assert_eq!(layout.root_path(), dir.path());
    }

    #[test]
    fn discovery_anchors_path_arguments_at_the_start_directory() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let nested = dir.path().join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        let resolve = |start: PathBuf, argument: &str| {
            let (_, base) = RepositoryLayout::discover_from(start).unwrap();
            base.subpath(Path::new(argument)).unwrap().to_string()
        };

        assert_eq!(resolve(nested.clone(), "x.bin"), "a/b/x.bin");
        assert_eq!(resolve(nested, "../.."), ".");
        assert_eq!(resolve(dir.path().to_path_buf(), "x.bin"), "x.bin");
    }

    #[test]
    fn discovery_inside_repository_infrastructure_anchors_no_relative_argument() {
        let dir = tempfile::tempdir().unwrap();
        let refs = dir.path().join(".git").join("refs");
        std::fs::create_dir_all(&refs).unwrap();

        let (layout, base) = RepositoryLayout::discover_from(refs).unwrap();
        assert_eq!(layout.root_path(), dir.path());
        assert_eq!(base.working_directory(), None);
        assert_eq!(
            base.subpath(Path::new(".")).unwrap_err(),
            LexicalPathError::WorkingDirectoryNotInWorkTree {
                directory: ".git/refs".to_owned()
            }
        );
        let absolute = dir.path().join("data").join("a.bin");
        assert_eq!(base.subpath(&absolute).unwrap().to_string(), "data/a.bin");
    }

    #[cfg(unix)]
    #[test]
    fn a_backslash_in_the_start_directory_is_not_a_separator() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let start = dir.path().join("a\\b");
        std::fs::create_dir(&start).unwrap();

        let (_, base) = RepositoryLayout::discover_from(start).unwrap();
        assert_eq!(base.working_directory(), None);
        assert_eq!(
            base.subpath(Path::new("x.bin")).unwrap_err(),
            LexicalPathError::WorkingDirectoryNotInWorkTree {
                directory: "a\\b".to_owned()
            }
        );
        let absolute = dir.path().join("data/a.bin");
        assert_eq!(base.subpath(&absolute).unwrap().to_string(), "data/a.bin");
    }

    #[test]
    fn discover_from_recognizes_a_gitdir_file_marker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".git"),
            "gitdir: /elsewhere/.git/worktrees/x\n",
        )
        .unwrap();
        let layout = RepositoryLayout::discover_from(dir.path().to_path_buf())
            .unwrap()
            .0;
        assert_eq!(layout.root_path(), dir.path());
    }

    #[test]
    fn discover_from_skips_a_stray_dot_git_file_without_a_gitdir_prefix() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let nested = dir.path().join("nested");
        std::fs::create_dir(&nested).unwrap();
        std::fs::write(nested.join(".git"), "not a gitdir marker").unwrap();
        let layout = RepositoryLayout::discover_from(nested).unwrap().0;
        assert_eq!(layout.root_path(), dir.path());
    }

    #[test]
    fn discovery_without_markers_checks_every_ancestor_and_reports_not_repository() {
        let dir = tempfile::tempdir().unwrap();
        // Even a real marker must not affect the injected marker-free filesystem.
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        let start = dir.path().join("a").join("b");
        let mut visited = Vec::new();
        let err = RepositoryLayout::discover_with_marker(start.clone(), |path| {
            visited.push(path.to_path_buf());
            false
        })
        .unwrap_err();
        assert!(matches!(err, LayoutError::NotRepository));
        let expected: Vec<_> = start.ancestors().map(|path| path.join(".git")).collect();
        assert_eq!(visited, expected);
    }
}
