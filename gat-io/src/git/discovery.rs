use std::path::{Path, PathBuf};

use gat_core::lexical_path::{GatPath, LexicalPathError};
use gix::bstr::ByteSlice;

use super::BoxedSource;
use crate::RepositoryLayout;

/// Semantic stage at which Git path discovery failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitDiscoveryErrorKind {
    OpenRepository,
    ReadIndex,
    ConfigureWalk,
    Walk,
    InvalidPath,
}

/// Failure to discover or classify worktree paths through Git.
#[derive(Debug)]
pub struct GitDiscoveryError {
    kind: GitDiscoveryErrorKind,
    root: PathBuf,
    operation: String,
    source: BoxedSource,
}

impl GitDiscoveryError {
    #[must_use]
    pub const fn kind(&self) -> GitDiscoveryErrorKind {
        self.kind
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
        if self.kind == GitDiscoveryErrorKind::InvalidPath {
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

/// Git's semantic status for one root-relative path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GitPathStatus {
    pub tracked: bool,
    pub gitignored: bool,
}

/// Why an observed add input was excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AddExclusionReason {
    GitIgnore,
    GatIgnore,
    GitTracked,
    Infrastructure,
}

/// Counts describe observed entries only; pruned directory contents are unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddExclusion {
    pub reason: AddExclusionReason,
    pub files: usize,
    pub directories: usize,
    pub samples: Vec<GatPath>,
}

impl AddExclusion {
    pub fn record(
        summary: &mut Vec<Self>,
        reason: AddExclusionReason,
        path: GatPath,
        directory: bool,
    ) {
        let index = summary
            .iter()
            .position(|item| item.reason == reason)
            .unwrap_or_else(|| {
                summary.push(Self {
                    reason,
                    files: 0,
                    directories: 0,
                    samples: Vec::new(),
                });
                summary.len() - 1
            });
        let item = &mut summary[index];
        if directory {
            item.directories += 1;
        } else {
            item.files += 1;
        }
        match item.samples.binary_search(&path) {
            Ok(_) => {}
            Err(index) if index < 3 => {
                item.samples.insert(index, path);
                item.samples.truncate(3);
            }
            Err(_) => {}
        }
    }
}

/// An opened Git path-discovery capability.
///
/// Repository, index, exclude-stack, and dirwalk types remain private.
pub struct GitDiscovery {
    root: PathBuf,
    repo: gix::Repository,
    index: gix::worktree::Index,
    /// Git's repository-independent ignore rules, without Gat's own.
    unmanaged_excludes: UnmanagedExcludes,
}

impl std::fmt::Debug for GitDiscovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitDiscovery")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl GitDiscovery {
    /// Opens a repository and its index for repeated discovery queries.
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
        let unmanaged_excludes = UnmanagedExcludes::read(&repo, root)?;
        Ok(Self {
            root: root.to_path_buf(),
            repo,
            index,
            unmanaged_excludes,
        })
    }

    /// Git's exclude stack as Gat consults it: every ignore rule Git applies
    /// except Gat's own managed block. That block keeps Gat's files out of
    /// Git; it must not also hide them, or anything else below a managed
    /// directory rule, from Gat.
    fn excludes(&self) -> gix::worktree::Stack {
        let UnmanagedExcludes { rules, case } = &self.unmanaged_excludes;
        let state =
            gix::worktree::stack::State::IgnoreStack(gix::worktree::stack::state::Ignore::new(
                gix::ignore::Search::default(),
                rules.clone(),
                None,
                gix::worktree::stack::state::ignore::Source::default(),
                GIT_IGNORE_SYNTAX,
            ));
        let ignore_files =
            state.id_mappings_from_index(&self.index, self.index.path_backing(), *case);
        gix::worktree::Stack::new(
            self.repo.workdir().unwrap_or_else(|| self.repo.git_dir()),
            state,
            *case,
            Vec::new(),
            ignore_files,
        )
    }

    /// Whether `path` is present in the plain-Git index.
    pub fn is_tracked(&self, path: &GatPath) -> bool {
        self.index
            .entry_by_path(gix::bstr::BStr::new(path.as_str().as_bytes()))
            .is_some()
    }

    /// Discovers regular files under a literal root-relative directory.
    pub fn discover_files(
        &self,
        dir: Option<&GatPath>,
        force: bool,
    ) -> Result<Vec<GatPath>, GitDiscoveryError> {
        self.discover_files_observing(dir, force, &mut |_, _, _| true)
    }

    /// Like [`Self::discover_files`], reporting each excluded entry to
    /// `observe` as `(path, reason, is_directory)`. Returning `false` from
    /// `observe` stops the walk early.
    pub fn discover_files_observing(
        &self,
        dir: Option<&GatPath>,
        force: bool,
        observe: &mut dyn FnMut(&str, AddExclusionReason, bool) -> bool,
    ) -> Result<Vec<GatPath>, GitDiscoveryError> {
        let mut collect = PruneInfraDelegate {
            paths: Vec::new(),
            observe,
            excludes: (!force).then(|| self.excludes()),
            objects: &self.repo.objects,
            failure: None,
        };
        let mut options = self.repo.dirwalk_options().map_err(|source| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::ConfigureWalk,
                &self.root,
                "configuring git directory walk",
                source,
            )
        })?;
        options = options
            .emit_ignored(Some(gix::dir::walk::EmissionMode::Matching))
            .emit_tracked(true);
        let patterns: Vec<gix::bstr::BString> = dir
            .map(|dir| gix::bstr::BString::from(format!(":(literal,top){dir}")))
            .into_iter()
            .collect();
        let walked = self.repo.dirwalk(
            &self.index,
            patterns,
            &Default::default(),
            options,
            &mut collect,
        );
        if let Some(source) = collect.failure {
            return Err(GitDiscoveryError::new(
                GitDiscoveryErrorKind::ConfigureWalk,
                &self.root,
                "checking git excludes",
                source,
            ));
        }
        walked.map_err(|source| {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::Walk,
                &self.root,
                format!("walking directory {}", dir.map_or("", GatPath::as_str)),
                source,
            )
        })?;

        collect.paths.sort_unstable();
        collect
            .paths
            .into_iter()
            .map(|path| {
                let rel = String::from_utf8(path.into()).map_err(|error| {
                    GitDiscoveryError::new(
                        GitDiscoveryErrorKind::InvalidPath,
                        &self.root,
                        "decoding discovered git path",
                        LexicalPathError::NonUtf8 {
                            display: String::from_utf8_lossy(error.as_bytes()).into_owned(),
                        },
                    )
                })?;
                GatPath::from_canonical_string(rel).map_err(|source| {
                    GitDiscoveryError::new(
                        GitDiscoveryErrorKind::InvalidPath,
                        &self.root,
                        "validating discovered git path",
                        source,
                    )
                })
            })
            .collect()
    }

    /// Runs repeated index/exclude-stack lookups without reopening Git.
    pub fn with_path_status_lookup<T, E>(
        &self,
        f: impl FnOnce(&mut dyn FnMut(&str) -> Result<GitPathStatus, GitDiscoveryError>) -> Result<T, E>,
    ) -> Result<Result<T, E>, GitDiscoveryError> {
        let mut excludes = self.excludes();
        let mut lookup = |rel: &str| -> Result<GitPathStatus, GitDiscoveryError> {
            let tracked = self
                .index
                .entry_by_path(gix::bstr::BStr::new(rel.as_bytes()))
                .is_some();
            let gitignored = is_excluded(&mut excludes, &self.repo.objects, rel.into(), false)
                .map_err(|source| {
                    GitDiscoveryError::new(
                        GitDiscoveryErrorKind::ConfigureWalk,
                        &self.root,
                        format!("checking git excludes for {rel}"),
                        source,
                    )
                })?;
            Ok(GitPathStatus {
                tracked,
                gitignored,
            })
        };
        Ok(f(&mut lookup))
    }
}

/// Whether a rule in `excludes` ignores `path`, a directory or not.
fn is_excluded(
    excludes: &mut gix::worktree::Stack,
    objects: &gix::OdbHandle,
    path: &gix::bstr::BStr,
    directory: bool,
) -> std::io::Result<bool> {
    let mode = if directory {
        gix::index::entry::Mode::DIR
    } else {
        gix::index::entry::Mode::FILE
    };
    Ok(excludes.at_entry(path, Some(mode), objects)?.is_excluded())
}

/// The ignore rules Git reads for a repository as a whole -- the user's
/// global excludes file and `.git/info/exclude` -- with Gat's managed block
/// left out of the latter. gix cannot leave lines out of the files it loads,
/// so this assembles what `gix::Repository::excludes` would from the rest.
struct UnmanagedExcludes {
    rules: gix::ignore::Search,
    case: gix::glob::pattern::Case,
}

/// How Git itself reads ignore patterns.
const GIT_IGNORE_SYNTAX: gix::ignore::search::Ignore = gix::ignore::search::Ignore {
    support_precious: false,
};

impl UnmanagedExcludes {
    fn read(repo: &gix::Repository, root: &Path) -> Result<Self, GitDiscoveryError> {
        fn unreadable(
            root: &Path,
            source: impl std::error::Error + Send + Sync + 'static,
        ) -> GitDiscoveryError {
            GitDiscoveryError::new(
                GitDiscoveryErrorKind::ConfigureWalk,
                root,
                "reading git excludes",
                source,
            )
        }

        let mut rules = gix::ignore::Search::default();
        // Later lists win, as in Git: the repository's file after the user's.
        let global = repo
            .config_snapshot()
            .trusted_path("core.excludesFile")
            .map_err(|source| unreadable(root, source))?
            // Git's default when none is configured, located as gix locates
            // the rest of Git's per-user configuration.
            .or_else(|| gix::path::env::xdg_config("ignore", &mut gix::path::env::var));
        if let Some(global) = global {
            let list = gix::glob::search::pattern::List::from_file(
                global,
                None,
                true,
                &mut Vec::new(),
                GIT_IGNORE_SYNTAX,
            );
            rules
                .patterns
                .extend(list.map_err(|source| unreadable(root, source))?);
        }
        let info_exclude = super::exclude::path_in(repo.common_dir());
        let contents = super::exclude::read_at(&info_exclude)
            .map_err(|source| unreadable(root, source))?
            .unwrap_or_default();
        let unmanaged = gat_core::managed_block::remove(
            &contents,
            gat_core::git_ignore::MANAGED_EXCLUDE_BEGIN,
            gat_core::git_ignore::MANAGED_EXCLUDE_END,
        )
        .unwrap_or(contents);
        rules
            .add_patterns_buffer(unmanaged.as_bytes(), info_exclude, None, GIT_IGNORE_SYNTAX)
            .map_err(|source| unreadable(root, source))?;
        let filesystem = repo
            .filesystem_options()
            .map_err(|source| unreadable(root, source))?;
        let case = if filesystem.ignore_case {
            gix::glob::pattern::Case::Fold
        } else {
            gix::glob::pattern::Case::Sensitive
        };
        Ok(Self { rules, case })
    }
}

struct PruneInfraDelegate<'a> {
    paths: Vec<gix::bstr::BString>,
    observe: &'a mut dyn FnMut(&str, AddExclusionReason, bool) -> bool,
    /// Decides for an entry the walk reports ignored, which also counts
    /// Gat's own managed rules, whether any other rule ignores it. `None`
    /// when the walk is forced past every ignore rule.
    excludes: Option<gix::worktree::Stack>,
    objects: &'a gix::OdbHandle,
    failure: Option<std::io::Error>,
}

impl PruneInfraDelegate<'_> {
    /// Whether Git ignores `entry` by a rule that is not Gat's own.
    fn ignored(&mut self, entry: &gix::dir::EntryRef<'_>) -> bool {
        let Some(excludes) = &mut self.excludes else {
            return false;
        };
        if !matches!(entry.status, gix::dir::entry::Status::Ignored(_)) {
            return false;
        }
        let ignored = is_excluded(
            excludes,
            self.objects,
            entry.rela_path.as_ref(),
            is_directory(entry.disk_kind),
        );
        ignored.unwrap_or_else(|error| {
            self.failure.get_or_insert(error);
            true
        })
    }
}

const fn is_directory(kind: Option<gix::dir::entry::Kind>) -> bool {
    matches!(
        kind,
        Some(gix::dir::entry::Kind::Directory | gix::dir::entry::Kind::Repository)
    )
}

impl gix::dir::walk::Delegate for PruneInfraDelegate<'_> {
    fn emit(
        &mut self,
        entry: gix::dir::EntryRef<'_>,
        _collapsed_directory_status: Option<gix::dir::entry::Status>,
    ) -> gix::dir::walk::Action {
        let rel = entry.rela_path.to_str_lossy();
        let reason = if crate::worktree::is_infrastructure_path(&rel) {
            Some(AddExclusionReason::Infrastructure)
        } else if matches!(entry.status, gix::dir::entry::Status::Tracked) {
            Some(AddExclusionReason::GitTracked)
        } else if self.ignored(&entry) {
            Some(AddExclusionReason::GitIgnore)
        } else {
            None
        };
        if self.failure.is_some() {
            return gix::dir::walk::Action::Break(());
        }
        if let Some(reason) = reason {
            if !(self.observe)(&rel, reason, is_directory(entry.disk_kind)) {
                return gix::dir::walk::Action::Break(());
            }
            return gix::dir::walk::Action::Continue(());
        }
        if entry.disk_kind == Some(gix::dir::entry::Kind::File) {
            self.paths.push(entry.rela_path.as_ref().to_owned());
        }
        gix::dir::walk::Action::Continue(())
    }

    fn can_recurse(
        &mut self,
        entry: gix::dir::EntryRef<'_>,
        for_deletion: Option<gix::dir::walk::ForDeletionMode>,
        worktree_root_is_repository: bool,
    ) -> bool {
        let rel = entry.rela_path.to_str_lossy();
        if crate::worktree::is_infrastructure_path(&rel) {
            return false;
        }
        if matches!(entry.status, gix::dir::entry::Status::Ignored(_))
            && is_recursable_dir(entry.disk_kind, worktree_root_is_repository)
            && !self.ignored(&entry)
        {
            return true;
        }
        entry.status.can_recurse(
            entry.disk_kind,
            entry.pathspec_match,
            for_deletion,
            worktree_root_is_repository,
        )
    }
}

const fn is_recursable_dir(
    kind: Option<gix::dir::entry::Kind>,
    worktree_root_is_repository: bool,
) -> bool {
    match kind {
        Some(gix::dir::entry::Kind::Directory) => true,
        Some(gix::dir::entry::Kind::Repository) => worktree_root_is_repository,
        _ => false,
    }
}

/// Failure to load a repository's optional `.gatignore`.
#[derive(Debug, thiserror::Error)]
#[error("could not read {}", path.display())]
pub struct GatIgnoreError {
    path: PathBuf,
    #[source]
    source: std::io::Error,
}

impl GatIgnoreError {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn into_source(self) -> std::io::Error {
        self.source
    }
}

/// A parsed root `.gatignore`, or an empty matcher when the file is absent.
pub struct GatIgnore(Option<GitIgnoreMatcher>);

impl GatIgnore {
    pub fn load(layout: &RepositoryLayout) -> Result<Self, GatIgnoreError> {
        let path = layout.root_path().join(".gatignore");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self(None));
            }
            Err(source) => return Err(GatIgnoreError { path, source }),
        };
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect();
        Ok(Self(
            (!lines.is_empty()).then(|| GitIgnoreMatcher::new(lines)),
        ))
    }

    #[must_use]
    pub fn is_ignored(&self, rel: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|matcher| matcher.is_ignored(rel))
    }
}

/// An opaque Git-ignore pattern matcher backed by Gix semantics.
pub struct GitIgnoreMatcher(gix::ignore::Search);

impl GitIgnoreMatcher {
    pub fn new<'a>(patterns: impl IntoIterator<Item = &'a str>) -> Self {
        Self(gix::ignore::Search::from_overrides(
            patterns,
            gix::ignore::search::Ignore::default(),
        ))
    }

    /// Whether the root-relative file path `rel` is ignored.
    ///
    /// As in Git, a file below an ignored ancestor directory stays ignored
    /// even when a negated pattern matches the file itself.
    #[must_use]
    pub fn is_ignored(&self, rel: &str) -> bool {
        let bytes = rel.as_bytes();
        bytes
            .iter()
            .enumerate()
            .filter(|(_, byte)| **byte == b'/')
            .any(|(index, _)| self.excludes(&bytes[..index], true))
            || self.excludes(bytes, false)
    }

    fn excludes(&self, path: &[u8], is_dir: bool) -> bool {
        self.0
            .pattern_matching_relative_path(
                gix::bstr::BStr::new(path),
                Some(is_dir),
                gix::glob::pattern::Case::Sensitive,
            )
            .is_some_and(|matched| !matched.pattern.is_negative())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignore_matcher_follows_git_ancestor_and_negation_semantics() {
        let matcher = GitIgnoreMatcher::new(["build/", "!build/keep.bin", "*.tmp", "!keep.tmp"]);
        for (path, ignored) in [
            ("build/out.bin", true),
            // Git cannot re-include a file below an ignored directory.
            ("build/keep.bin", true),
            ("nested/build/out.bin", true),
            ("build", false),
            ("scratch.tmp", true),
            ("keep.tmp", false),
            ("dir/keep.tmp", false),
            ("src/main.rs", false),
        ] {
            assert_eq!(matcher.is_ignored(path), ignored, "{path}");
        }
    }

    #[test]
    fn negated_ancestor_match_does_not_hide_a_leaf_rule() {
        let matcher = GitIgnoreMatcher::new(["data/*", "!data/keep/", "*.bin"]);
        assert!(!matcher.is_ignored("data/keep/notes.txt"));
        assert!(matcher.is_ignored("data/keep/weights.bin"));
        assert!(matcher.is_ignored("data/other/notes.txt"));
    }
}
