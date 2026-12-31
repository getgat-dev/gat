use crate::ownership::{OwnershipError, assert_root_file};
use gat_core::git_ignore::GitIgnoreRule;
use gat_core::globs::{GatGlobPattern, GlobError};
use gat_core::lexical_path::{GatPath, GatPathRef, GatSubpath, LexicalPathError};
use gat_core::lifecycle::Surface;
use gat_core::pathspec::Pathspec;
use gat_core::progress::{
    ProgressActivity, ProgressHandle, ProgressOperation, ProgressReporter, ProgressSpec,
    ProgressUnit,
};
use gat_engine::{
    AddExclusion, AddPreparation, EntryKind, MaterializationSession, MaterializedEntry,
    MountFileOwnership, MountOwnership, PathPolicyError, Repository, RepositoryMutationError,
    RepositoryStateError, WorktreePathError,
};
use std::collections::HashSet;
use std::time::{Duration, Instant};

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
    PathPolicy(#[from] PathPolicyError),
    #[error(transparent)]
    RepositoryState(Box<RepositoryStateError>),
    #[error(transparent)]
    RepositoryMutation(Box<RepositoryMutationError>),
}

impl From<gat_engine::RepoSnapshotError> for AddError {
    fn from(error: gat_engine::RepoSnapshotError) -> Self {
        Self::Snapshot(Box::new(error))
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

type Result<T, E = AddError> = std::result::Result<T, E>;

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
    repo.with_add_state(request.force, progress, |cfg, desired| {
        let ownership = MountOwnership::new(&cfg.mounts)?;
        let mut selection = AddSelection {
            policy: ownership.for_file_writes(),
            directories: HashSet::new(),
            proposed: Vec::new(),
            exclusions: Vec::new(),
        };

        let adding = progress.begin(ProgressSpec::items(
            ProgressOperation::Adding,
            ProgressUnit::Files,
            None,
        ));
        let (added, rows, added_count) = {
            let mut context = AddContext {
                progress: adding.handle(),
                batch_started: Instant::now(),
                limits,
                desired: &desired,
                materialization: desired.materialization_session(),
                // A single walk yields each path once. Only overlapping
                // selectors need a second copy of every path.
                seen: (request.paths.len() > 1).then(HashSet::new),
                pending: Vec::new(),
                prepared: 0,
                added: Vec::new(),
                rows: Vec::new(),
            };
            // Opening the Git index can itself be expensive.
            context
                .progress
                .set_activity(ProgressActivity::ClassifyingSelectors);
            // Storing content is the expensive part, so every argument is
            // checked before the first one is prepared.
            let selectors = classify(&desired, &selection.policy, &request.paths)?;
            let prepared = add_selectors(&mut context, &mut selection, &selectors)
                .and_then(|()| Ok(context.flush_candidates()?));
            if let Some(strategy) = context.materialization.used_strategy() {
                observe(Surface::ConfigValue {
                    key: "cache.ingest_strategy",
                    value: strategy.as_str(),
                });
            }
            prepared?;
            (context.added, context.rows, context.prepared)
        };
        let AddSelection {
            proposed,
            mut exclusions,
            ..
        } = selection;
        exclusions.sort_unstable_by_key(|item| item.reason);
        if added_count == 0 {
            return Ok(AddOutcome {
                rows,
                added_count,
                exclusions,
            });
        }

        desired.with_mutation(|confirmed, desired| -> Result<()> {
            adding.set_activity(ProgressActivity::PublishingDesiredState);
            let published = desired.publish_upserts(confirmed, added)?;
            adding.set_activity(ProgressActivity::ReconcilingGitIgnore);
            desired.reconcile_gitignore(published, &proposed)?;
            Ok(())
        })?;
        adding.finish();

        Ok(AddOutcome {
            rows,
            added_count,
            exclusions,
        })
    })
}

struct AddSelection<'a> {
    policy: MountFileOwnership<'a>,
    directories: HashSet<Option<GatPathRef<'a>>>,
    // Each argument proposes the Git rule that covers it. Reconciliation
    // keeps only the rules that cover a tracked path.
    proposed: Vec<GitIgnoreRule<'static>>,
    exclusions: Vec<AddExclusion>,
}

struct AddContext<'a, 'repo, 'config, 'materialization> {
    limits: &'a AddLimits,
    seen: Option<HashSet<GatPath>>,
    pending: Vec<GatPath>,
    /// Files prepared so far. `added` holds the ones left to record.
    prepared: usize,
    added: Vec<MaterializedEntry>,
    rows: Vec<AddedRow>,
    progress: ProgressHandle,
    batch_started: Instant,
    desired: &'materialization AddPreparation<'repo, 'config>,
    materialization: MaterializationSession<'materialization, 'repo, 'config>,
}

impl AddContext<'_, '_, '_, '_> {
    fn queue_candidate(
        &mut self,
        candidate: GatPath,
        show_path: bool,
    ) -> Result<bool, RepositoryStateError> {
        if let Some(seen) = &mut self.seen
            && !seen.insert(candidate.clone())
        {
            return Ok(false);
        }
        if show_path {
            self.rows.push(AddedRow {
                path: GatSubpath::Path(candidate.clone()),
                file_count: None,
            });
        }
        self.pending.push(candidate);
        if self.batch_ready() {
            self.flush_candidates()?;
        }
        Ok(true)
    }

    // Give live walks an early first result. Sample the clock only every
    // few dozen candidates so fast walks still use full set-based lookups.
    fn batch_ready(&self) -> bool {
        const SAMPLE: usize = 64;
        const MAX_WALK: Duration = Duration::from_millis(50);
        let count = self.pending.len();
        count == self.limits.candidates
            || (count.is_multiple_of(SAMPLE)
                && self.progress.is_enabled()
                && (self.prepared == 0 || self.batch_started.elapsed() >= MAX_WALK))
    }

    fn flush_candidates(&mut self) -> Result<(), RepositoryStateError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let count = self.pending.len();
        self.limits.observe(count);
        self.progress.set_activity(ProgressActivity::Working);
        let prepared = self
            .materialization
            .prepare(std::mem::take(&mut self.pending), &self.progress)?;
        self.prepared += count;
        self.added.extend(prepared);
        self.batch_started = Instant::now();
        Ok(())
    }
}

/// What one argument selects.
enum AddSelector<'a> {
    File(&'a GatPath),
    Directory(&'a GatSubpath),
    /// `pattern` is the argument as resolved, which reports progress and a miss.
    Glob {
        pattern: &'a GatPath,
        glob: GatGlobPattern,
    },
}

/// Classify each distinct argument in order. Only walking a pattern can show
/// that it matches nothing.
fn classify<'a>(
    desired: &AddPreparation<'_, '_>,
    policy: &MountFileOwnership<'_>,
    paths: &'a [Pathspec],
) -> Result<Vec<AddSelector<'a>>> {
    let mut seen = HashSet::new();
    let mut selectors = Vec::with_capacity(paths.len());
    for spec in paths {
        let path = spec.path().as_path();
        if !seen.insert(path) {
            continue;
        }
        // The root is a directory that needs no inspecting.
        let Some(path) = path else {
            selectors.push(AddSelector::Directory(spec.path()));
            continue;
        };
        selectors.push(match desired.inspect_add_path(path)? {
            EntryKind::Symlink => {
                return Err(AddError::Path(WorktreePathError::UnsupportedLeafSymlink {
                    path: path.to_string(),
                }));
            }
            EntryKind::Directory => AddSelector::Directory(spec.path()),
            EntryKind::File => {
                assert_root_file(policy, path)?;
                if desired.is_gatignored(path) {
                    return Err(AddError::IgnoredByGatignore { path: path.clone() });
                }
                if desired.is_git_tracked(path)? {
                    return Err(AddError::AlreadyGitTracked { path: path.clone() });
                }
                AddSelector::File(path)
            }
            EntryKind::Other => {
                return Err(AddError::UnsupportedFileType { path: path.clone() });
            }
            EntryKind::Missing => {
                let Some(glob) = spec.wildcard()? else {
                    return Err(AddError::NoMatch {
                        pattern: path.clone(),
                    });
                };
                AddSelector::Glob {
                    pattern: path,
                    glob,
                }
            }
        });
    }
    Ok(selectors)
}

/// Queue the files of each selector in order, stopping at the first error.
fn add_selectors<'a>(
    context: &mut AddContext<'a, '_, '_, '_>,
    selection: &mut AddSelection<'a>,
    selectors: &[AddSelector<'a>],
) -> Result<()> {
    for selector in selectors {
        match selector {
            // Reconciliation gives an uncovered file its own rule. Proposing
            // it here would only defeat the proof for an unchanged one.
            AddSelector::File(path) => {
                context.queue_candidate((*path).clone(), true)?;
            }
            AddSelector::Directory(directory) => add_directory(context, selection, directory)?,
            AddSelector::Glob { pattern, glob } => add_glob(context, selection, pattern, glob)?,
        }
    }
    Ok(())
}

/// Adds what is below `directory`, the root included, and proposes the one
/// rule that covers it.
fn add_directory<'a>(
    context: &mut AddContext<'a, '_, '_, '_>,
    selection: &mut AddSelection<'a>,
    directory: &'a GatSubpath,
) -> Result<()> {
    let path = directory.as_path();
    // A directory already walked took everything below it.
    let walked = selection.directories.contains(&None)
        || path.is_some_and(|path| {
            path.ancestors()
                .any(|prefix| selection.directories.contains(&Some(prefix)))
        });
    let count = if walked {
        0
    } else {
        context
            .progress
            .set_activity(ProgressActivity::WalkingDirectory);
        let count = selection.walk(context, path, None)?.unwrap_or_default();
        selection.directories.insert(path.map(GatPath::as_borrowed));
        count
    };
    context.rows.push(AddedRow {
        path: directory.clone(),
        file_count: Some(count),
    });
    selection.proposed.push(GitIgnoreRule::directory(directory));
    Ok(())
}

/// Adds the files matching `glob`.
fn add_glob(
    context: &mut AddContext<'_, '_, '_, '_>,
    selection: &mut AddSelection<'_>,
    pattern: &GatPath,
    glob: &GatGlobPattern,
) -> Result<()> {
    let directory = match glob_traversal_dir(glob) {
        "" => None,
        directory => Some(GatPath::parse_canonical(directory)?),
    };
    context
        .progress
        .set_activity(ProgressActivity::ExpandingPattern {
            pattern: pattern.to_string(),
        });
    if selection
        .walk(context, directory.as_ref(), Some(glob))?
        .is_none()
    {
        return Err(AddError::NoMatch {
            pattern: pattern.clone(),
        });
    }
    selection.proposed.push(GitIgnoreRule::glob(glob));
    Ok(())
}

impl AddSelection<'_> {
    /// Count new paths, distinguishing an empty match from an overlap or
    /// exclusion. Only selectors that could cross a mount need preflight.
    fn walk(
        &mut self,
        context: &mut AddContext<'_, '_, '_, '_>,
        dir: Option<&GatPath>,
        glob: Option<&GatGlobPattern>,
    ) -> Result<Option<usize>> {
        let before = self.excluded_count();
        let desired = context.desired;
        let mut matched = false;
        let mut count = 0;
        let mut queue = |path| {
            matched = true;
            count += usize::from(context.queue_candidate(path, glob.is_some())?);
            Ok::<_, RepositoryStateError>(())
        };
        if self.policy.overlaps_selection(dir, glob) {
            // Validate ownership for this entire selector before it can
            // cause a cache write, even if a mount is reached very late.
            let mut candidates = Vec::new();
            desired.visit_add_candidates(dir, glob, &mut self.exclusions, |path| {
                candidates.push(path);
                Ok(())
            })?;
            for candidate in &candidates {
                assert_root_file(&self.policy, candidate)?;
            }
            for candidate in candidates {
                queue(candidate)?;
            }
        } else {
            desired.visit_add_candidates(dir, glob, &mut self.exclusions, queue)?;
        }
        Ok((matched || self.excluded_count() != before).then_some(count))
    }

    fn excluded_count(&self) -> usize {
        self.exclusions
            .iter()
            .map(|item| item.files + item.directories)
            .sum()
    }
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
