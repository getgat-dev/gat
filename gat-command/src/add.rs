use crate::ownership::{OwnershipError, assert_root_owned};
use gat_core::git_ignore::GitIgnoreRule;
use gat_core::globs::{GatGlobPattern, GlobError};
use gat_core::lexical_path::{GatPath, GatPathRef, GatSubpath, LexicalPathError};
use gat_core::lifecycle::Surface;
use gat_core::pathspec::Pathspec;
use gat_core::progress::{
    ProgressActivity, ProgressHandle, ProgressOperation, ProgressReporter, ProgressSpec,
    ProgressTask, ProgressUnit,
};
use gat_engine::{
    AddCandidate, AddExclusion, DesiredState, EntryKind, MaterializationSession, MaterializedEntry,
    MountOwnership, PathPolicyError, Repository, RepositoryError, RepositoryMutationError,
    RepositoryStateError, WorktreePathError, inspect_read_path,
};
use std::collections::HashSet;

struct AddLimits {
    candidates: usize,
    #[cfg(feature = "test-support")]
    high_water: std::cell::Cell<usize>,
}

impl Default for AddLimits {
    fn default() -> Self {
        Self {
            candidates: 4096,
            #[cfg(feature = "test-support")]
            high_water: Default::default(),
        }
    }
}

impl AddLimits {
    fn observe(&self, count: usize) {
        debug_assert!(count <= self.candidates);
        #[cfg(feature = "test-support")]
        self.high_water.set(self.high_water.get().max(count));
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddRequest {
    /// Resolved arguments: a literal path, or a wildcard when nothing exists
    /// at that path.
    pub paths: Vec<Pathspec>,
    pub force: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddOutcome {
    pub rows: Vec<AddedRow>,
    pub added_count: usize,
    pub exclusions: Vec<AddExclusion>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddedRow {
    pub path: GatSubpath,
    pub file_count: Option<usize>,
}

#[derive(Debug, thiserror::Error)]
pub enum AddError {
    #[error(transparent)]
    Snapshot(Box<gat_engine::RepoSnapshotError>),
    #[error("`{path}` is already tracked by git")]
    AlreadyGitTracked { path: GatPath },
    #[error("`{path}` is ignored by .gatignore")]
    IgnoredByGatignore { path: GatPath },
    #[error(transparent)]
    MountOwned(#[from] OwnershipError),
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error(transparent)]
    Lexical(#[from] LexicalPathError),
    #[error("`{path}` is not a regular file or directory")]
    UnsupportedFileType { path: GatPath },
    #[error("`{pattern}` does not exist and matches no files")]
    NoMatch { pattern: GatPath },
    #[error(transparent)]
    Glob(#[from] GlobError),
    #[error(transparent)]
    Config(#[from] Box<RepositoryError>),
    #[error(transparent)]
    PathPolicy(#[from] PathPolicyError),
    #[error(transparent)]
    RepositoryState(#[from] Box<RepositoryStateError>),
    #[error(transparent)]
    RepositoryMutation(#[from] Box<RepositoryMutationError>),
}

impl From<gat_engine::RepoSnapshotError> for AddError {
    fn from(error: gat_engine::RepoSnapshotError) -> Self {
        Self::Snapshot(Box::new(error))
    }
}

impl From<RepositoryError> for AddError {
    fn from(error: RepositoryError) -> Self {
        Self::Config(Box::new(error))
    }
}

impl From<RepositoryStateError> for AddError {
    fn from(error: RepositoryStateError) -> Self {
        Self::RepositoryState(Box::new(error))
    }
}

impl From<RepositoryMutationError> for AddError {
    fn from(error: RepositoryMutationError) -> Self {
        Self::RepositoryMutation(Box::new(error))
    }
}

type Result<T> = std::result::Result<T, AddError>;

pub fn add(
    repo: &Repository,
    request: AddRequest,
    progress: &dyn ProgressReporter,
    observe: &dyn Fn(Surface<'_>),
) -> Result<AddOutcome> {
    add_with_limits(repo, request, progress, observe, &AddLimits::default())
}

fn add_with_limits(
    repo: &Repository,
    request: AddRequest,
    progress: &dyn ProgressReporter,
    observe: &dyn Fn(Surface<'_>),
    limits: &AddLimits,
) -> Result<AddOutcome> {
    repo.with_add_state(progress, |cfg, desired| {
        let policy = MountOwnership::new(&cfg.mounts)?;

        let mut exclusions = Vec::new();
        // The Git rule each argument asks for; `.gitignore` keeps those
        // that cover a path this add tracks.
        let mut proposed = Vec::new();
        let (added, rows) = {
            let mut context = AddContext {
                progress,
                observe,
                limits,
                desired: &desired,
                materialization: desired.materialization_session(),
                seen: HashSet::new(),
                directories: HashSet::new(),
                pending: Vec::new(),
                added: Vec::new(),
                rows: Vec::new(),
                exclusions: &mut exclusions,
                discovering: None,
                hashing: None,
            };
            // Opening the Git index can itself be expensive.
            context.discovery_activity(ProgressActivity::ClassifyingSelectors);
            let classified = add_selectors(&mut context, &policy, repo, &request, &mut proposed);
            // Earlier candidates must finish before reporting a later selector error.
            context.flush_candidates()?;
            classified?;
            context.exclusions.sort_unstable_by_key(|item| item.reason);
            (context.added, context.rows)
        };
        let added_count = added.len();
        if added.is_empty() {
            return Ok(AddOutcome {
                rows,
                added_count,
                exclusions,
            });
        }

        let applying = progress.begin(ProgressSpec::indeterminate(
            ProgressOperation::ApplyingChanges,
        ));
        let mut desired = desired.into_mutation().map_err(Box::new)?;
        applying.set_activity(ProgressActivity::PublishingDesiredState);
        let published = desired.publish_upserts(added).map_err(Box::new)?;
        applying.set_activity(ProgressActivity::RecordingMaterializedState);
        desired.record_published_materialized().map_err(Box::new)?;
        applying.set_activity(ProgressActivity::ReconcilingGitIgnore);
        desired
            .reconcile_gitignore(published, &proposed)
            .map_err(Box::new)?;
        applying.finish();

        Ok(AddOutcome {
            rows,
            added_count,
            exclusions,
        })
    })
}

struct AddContext<'a, 'repo, 'config, 'materialization> {
    exclusions: &'a mut Vec<AddExclusion>,
    limits: &'a AddLimits,
    seen: HashSet<GatPath>,
    directories: HashSet<Option<GatPathRef<'a>>>,
    pending: Vec<AddCandidate>,
    added: Vec<MaterializedEntry>,
    rows: Vec<AddedRow>,
    progress: &'a dyn ProgressReporter,
    discovering: Option<ProgressTask>,
    hashing: Option<ProgressTask>,
    observe: &'a dyn Fn(Surface<'_>),
    desired: &'materialization DesiredState<'repo, 'config>,
    materialization: MaterializationSession<'materialization, 'repo, 'config>,
}

impl AddContext<'_, '_, '_, '_> {
    fn discovery_activity(&mut self, activity: ProgressActivity) {
        let task = if let Some(hashing) = &self.hashing {
            hashing
        } else {
            self.discovering.get_or_insert_with(|| {
                self.progress.begin(ProgressSpec::items(
                    ProgressOperation::DiscoveringFiles,
                    ProgressUnit::Files,
                    None,
                ))
            })
        };
        task.set_activity(activity);
    }

    /// Counts files as discovery finds them. Once hashing has begun, its task
    /// counts hashed files instead, so later finds go uncounted.
    fn found(&self) -> ProgressHandle {
        self.discovering
            .as_ref()
            .map(ProgressTask::handle)
            .unwrap_or_default()
    }

    fn queue_candidate(&mut self, candidate: AddCandidate, show_path: bool) -> Result<bool> {
        if !self.seen.insert(candidate.path().clone()) {
            return Ok(false);
        }
        if show_path {
            self.rows.push(AddedRow {
                path: GatSubpath::Path(candidate.path().clone()),
                file_count: None,
            });
        }
        self.pending.push(candidate);
        if self.pending.len() == self.limits.candidates {
            self.flush_candidates()?;
        }
        Ok(true)
    }

    fn flush_candidates(&mut self) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.limits.observe(self.pending.len());
        self.discovery_activity(ProgressActivity::CheckingReuseStatus);
        let candidates = std::mem::take(&mut self.pending);
        let (reused, to_hash) = self.materialization.partition_reusable(candidates)?;
        self.added.extend(reused);
        let ingested = ingest_files(self, &to_hash)?;
        self.added.extend(ingested);
        Ok(())
    }
}

/// Queues what each argument selects and collects, in `proposed`, the Git
/// rule each asks for. Stops at the first argument that cannot be added.
fn add_selectors<'a>(
    context: &mut AddContext<'a, '_, '_, '_>,
    policy: &MountOwnership,
    repo: &Repository,
    request: &'a AddRequest,
    proposed: &mut Vec<GitIgnoreRule<'static>>,
) -> Result<()> {
    let mut selectors = HashSet::new();
    for spec in &request.paths {
        let path = spec.path().as_path();
        if !selectors.insert(path) {
            continue;
        }
        // The root is a directory that needs no inspecting.
        let Some(path) = path else {
            add_directory(context, policy, spec.path(), request.force, proposed)?;
            continue;
        };
        let kind = inspect_read_path(repo, path)?;
        match kind {
            EntryKind::Symlink => {
                return Err(AddError::Path(WorktreePathError::UnsupportedLeafSymlink {
                    path: path.to_string(),
                }));
            }
            EntryKind::Directory => {
                add_directory(context, policy, spec.path(), request.force, proposed)?;
            }
            EntryKind::File => {
                assert_addable(context, policy, path, request.force)?;
                if context.desired.is_git_tracked(path)? {
                    return Err(AddError::AlreadyGitTracked { path: path.clone() });
                }
                context.found().inc(1);
                context.queue_candidate(AddCandidate::new(path.clone()), true)?;
                // Reconciliation gives an uncovered file its own rule. Proposing
                // it here would only defeat the proof for an unchanged one.
            }
            EntryKind::Other => {
                return Err(AddError::UnsupportedFileType { path: path.clone() });
            }
            EntryKind::Missing => match spec.wildcard()? {
                Some(glob) => {
                    add_glob(context, policy, path, &glob, request.force)?;
                    proposed.push(GitIgnoreRule::glob(&glob));
                }
                None => {
                    return Err(AddError::NoMatch {
                        pattern: path.clone(),
                    });
                }
            },
        }
    }
    Ok(())
}

fn assert_addable(
    context: &AddContext<'_, '_, '_, '_>,
    policy: &MountOwnership,
    path: &GatPath,
    force: bool,
) -> Result<()> {
    assert_root_owned(policy, path)?;
    if !force && context.desired.is_gatignored(path) {
        return Err(AddError::IgnoredByGatignore { path: path.clone() });
    }
    Ok(())
}

fn ingest_files(
    context: &mut AddContext<'_, '_, '_, '_>,
    files: &[GatPath],
) -> Result<Vec<MaterializedEntry>> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let strategy = context.desired.ingest_strategy();
    (context.observe)(Surface::ConfigValue {
        key: "cache.ingest_strategy",
        value: strategy.as_str(),
    });
    // Discovery and reuse continue between windows, so no whole-task total
    // is known. Keep one task for every hashing window.
    context.discovering.take();
    let hashing = context.hashing.get_or_insert_with(|| {
        context.progress.begin(ProgressSpec::items(
            ProgressOperation::Hashing,
            ProgressUnit::Files,
            None,
        ))
    });
    hashing.set_activity(ProgressActivity::Working);
    Ok(context
        .materialization
        .ingest_materialized_entries(files, strategy, &hashing.handle())?)
}

/// Adds what is below `directory`, the root included, and proposes the one
/// rule that covers it.
fn add_directory<'a>(
    context: &mut AddContext<'a, '_, '_, '_>,
    policy: &MountOwnership,
    directory: &'a GatSubpath,
    force: bool,
    proposed: &mut Vec<GitIgnoreRule<'static>>,
) -> Result<()> {
    let path = directory.as_path();
    // A directory already walked took everything below it.
    let walked = context.directories.contains(&None)
        || path.is_some_and(|path| {
            path.ancestors()
                .any(|prefix| context.directories.contains(&Some(prefix)))
        });
    let count = if walked {
        0
    } else {
        context.discovery_activity(ProgressActivity::WalkingDirectory);
        let candidates = context
            .desired
            .discover_add_candidates(path, None, force, context.exclusions, &context.found())
            .map_err(Box::new)?;
        let count = process_candidates(context, policy, candidates, false)?;
        context.directories.insert(path.map(GatPath::as_borrowed));
        count
    };
    context.rows.push(AddedRow {
        path: directory.clone(),
        file_count: Some(count),
    });
    proposed.push(GitIgnoreRule::directory(directory));
    Ok(())
}

/// Adds the files matching `glob`; `pattern` is the argument as resolved,
/// which reports progress and a miss.
fn add_glob(
    context: &mut AddContext<'_, '_, '_, '_>,
    policy: &MountOwnership,
    pattern: &GatPath,
    glob: &GatGlobPattern,
    force: bool,
) -> Result<()> {
    let directory = match glob_traversal_dir(glob) {
        "" => None,
        directory => Some(GatPath::parse_canonical(directory)?),
    };
    context.discovery_activity(ProgressActivity::ExpandingPattern {
        pattern: pattern.to_string(),
    });
    let excluded_before = excluded_count(context.exclusions);
    let candidates = context
        .desired
        .discover_add_candidates(
            directory.as_ref(),
            Some(glob),
            force,
            context.exclusions,
            &context.found(),
        )
        .map_err(Box::new)?;
    if candidates.is_empty() && excluded_count(context.exclusions) == excluded_before {
        return Err(AddError::NoMatch {
            pattern: pattern.clone(),
        });
    }
    process_candidates(context, policy, candidates, true)?;
    Ok(())
}

fn excluded_count(exclusions: &[AddExclusion]) -> usize {
    exclusions
        .iter()
        .map(|item| item.files + item.directories)
        .sum()
}

fn process_candidates(
    context: &mut AddContext<'_, '_, '_, '_>,
    policy: &MountOwnership,
    candidates: Vec<AddCandidate>,
    show_paths: bool,
) -> Result<usize> {
    // Check ownership for the whole selector before any of its candidates
    // can trigger a hashing window.
    for candidate in &candidates {
        assert_root_owned(policy, candidate.path())?;
    }
    let mut count = 0;
    for candidate in candidates {
        count += usize::from(context.queue_candidate(candidate, show_paths)?);
    }
    Ok(count)
}

fn glob_traversal_dir(glob: &GatGlobPattern) -> &str {
    let prefix = glob.bound().literal_prefix();
    prefix.rfind('/').map_or("", |index| &prefix[..index])
}

/// Adds with at most `window` candidates in flight and returns the observed
/// high-water mark alongside the outcome.
#[cfg(feature = "test-support")]
pub fn add_with_window(
    repo: &Repository,
    request: AddRequest,
    window: std::num::NonZeroUsize,
    progress: &dyn ProgressReporter,
) -> Result<(AddOutcome, usize)> {
    let limits = AddLimits {
        candidates: window.get(),
        high_water: Default::default(),
    };
    let outcome = add_with_limits(repo, request, progress, &|_| {}, &limits)?;
    Ok((outcome, limits.high_water.get()))
}
