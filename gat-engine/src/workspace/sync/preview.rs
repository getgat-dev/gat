//! Planning a sync without changing the worktree, the ledger or the cache.

use super::progress::{PathDisposition, SyncProgress, set_phase};
use super::{
    Obstruction, PlanTarget, Publication, PublishKind, Result, SyncAction, SyncOptions,
    SyncOutcome, may_contain_later, plan,
};
use crate::desired_revision::{DesiredRevisionError, StaleDesiredRevisionError};
use crate::gitignore;
use crate::repository::Repository as Repo;
use gat_core::lexical_path::GatPath;
use gat_core::lock::LockShardLevels;
use gat_core::progress::{ProgressActivity, ProgressHandle};
use gat_io::{
    DesiredRefreshError, LockStore, StateMutation, StateStore, ValidatedLock, WorktreeClient,
};

/// A preview never creates or refreshes the desired mirror. Missing or
/// uninitialized state counts as empty. Supported older schemas are read in place.
pub(crate) struct PreviewState<'repo> {
    repo: &'repo Repo,
    rows: PreviewRows,
}

enum PreviewRows {
    Mirror {
        store: StateStore,
        levels: Option<LockShardLevels>,
    },
    Lock {
        lock: ValidatedLock,
        store: Option<StateStore>,
    },
}

/// What a sync would do.
pub struct SyncPreview {
    pub outcome: SyncOutcome,
    /// The shard depth that sync would first give an existing `gat.lock`.
    pub reshape: Option<LockShardLevels>,
}

impl<'repo> PreviewState<'repo> {
    pub(crate) fn open(
        repo: &'repo Repo,
        progress: Option<&ProgressHandle>,
    ) -> std::result::Result<Self, DesiredRefreshError> {
        set_phase(progress, ProgressActivity::LoadingMaterializedState);
        let store = StateStore::open_pinned_if_exists(repo.layout())?;
        set_phase(progress, ProgressActivity::LoadingTrackedState);
        let rows = match store {
            Some(store) if let Some(catalog) = store.sync_preview_catalog(repo.layout()) => {
                let levels = catalog.shard_identities().next().map(|(id, _)| id.levels());
                PreviewRows::Mirror { store, levels }
            }
            store => PreviewRows::Lock {
                lock: LockStore::read_for_checkout(repo.layout())?,
                store,
            },
        };
        Ok(Self { repo, rows })
    }

    pub(crate) fn plan(
        self,
        cfg: &gat_core::config::Config,
        cache_root: &gat_io::CacheRoot,
        limits: &crate::ExecutionLimits,
        opts: &SyncOptions,
        progress: Option<&ProgressHandle>,
    ) -> Result<SyncPreview> {
        let Self { repo, mut rows } = self;
        set_phase(progress, ProgressActivity::ValidatingWorkingTree);
        // Only the source of rows varies. Both plans inspect working files
        // and simulate publications using the same read-only cache client.
        let planned = rows.preview(repo, cfg, &opts.selection, |desired| {
            let checkout = desired.checkout();
            // A repair may have rebuilt the ledger without checking files.
            let policy = opts
                .policy
                .for_ledger(checkout.is_some_and(|view| view.store.validation_required()));
            let mut sink = DryRunPlanSink::new(repo);
            if let Some(view) = checkout {
                sink = sink.with_spellings(&view.spellings);
            }
            let planned = plan::plan_into_sink(
                repo,
                &cache_root.preview_client(),
                desired,
                policy,
                limits.sync.merge_window,
                &mut PlanTarget {
                    force: opts.force,
                    sink: &mut sink,
                    progress: progress.map(SyncProgress::all),
                },
            );
            set_phase(progress, ProgressActivity::PlanningChanges);
            planned?;
            sink.finish()
        });
        // Include all ledger reads, even a failed plan or a block preview.
        if !rows.is_unchanged() {
            return Err(DesiredRevisionError::from(StaleDesiredRevisionError).into());
        }
        planned
    }
}

impl PreviewRows {
    fn is_unchanged(&self) -> bool {
        match self {
            Self::Mirror { store, .. } => store.is_unchanged(),
            Self::Lock { store, .. } => store.as_ref().is_none_or(StateStore::is_unchanged),
        }
    }

    /// The plan, managed block and shard layout must all describe the
    /// same generation. Only file checks are restricted to the selection.
    fn preview(
        &mut self,
        repo: &Repo,
        cfg: &gat_core::config::Config,
        selection: &gat_core::selection::Selection,
        plan: impl FnOnce(plan::DesiredSource<'_>) -> Result<SyncOutcome>,
    ) -> Result<SyncPreview> {
        let (outcome, levels) = match self {
            Self::Mirror { store, levels } => {
                let checkout = plan::Checkout::new(store, selection, None);
                let mut outcome = plan(plan::DesiredSource::Store(&checkout))?;
                outcome.gitignore = gitignore::preview_mirror(repo, cfg, &store.gitignore_state())?;
                (outcome, *levels)
            }
            Self::Lock { lock, store } => {
                let checkout = store
                    .as_ref()
                    .map(|s| plan::Checkout::new(s, selection, Some(lock)));
                let mut outcome = plan(plan::DesiredSource::Lock {
                    checkout: checkout.as_ref(),
                    lock,
                    selection,
                })?;
                outcome.gitignore = gitignore::preview(repo, cfg, lock)?;
                (outcome, lock.shard_levels())
            }
        };
        let target = cfg.lock.shard_levels();
        let reshape = levels
            .is_some_and(|levels| levels != target)
            .then_some(target);
        Ok(SyncPreview { outcome, reshape })
    }
}

/// Whether `path` lies strictly beneath `ancestor`.
fn is_beneath(path: &GatPath, ancestor: &GatPath) -> bool {
    path != ancestor && path.is_or_under(ancestor)
}

/// A preview publication a directory obstructs, with the planned removals
/// beneath that directory seen so far.
struct BlockedPreview {
    publication: Publication,
    removed: Vec<GatPath>,
}

/// Preview sink with read-only worktree access and no persistence. Actions are
/// tallied as they stream past, retaining only the unresolved paths needed by
/// the report.
///
/// A publication is previewed against what execution would find after this
/// plan's earlier actions:
///
/// - Nothing in the way, or a non-directory ancestor that a planned removal
///   deletes first (a file giving way to a directory), counts as published.
///   A [`SyncAction::Forget`] deletes nothing and is not consulted.
/// - Any other non-directory ancestor is reported as obstructed.
/// - A directory at the path is decided once the stream leaves its subtree,
///   as execution retries it: it clears, and the path counts as published,
///   only when every entry beneath it is a file this plan removes and pruning
///   then reaches every directory level (see
///   [`WorktreeClient::directory_clears`]). Without any planned removal
///   beneath it, nothing can clear it, so it is reported as obstructed
///   without reading the directory, exactly as execution reports it.
///
/// Retained memory: planned removals that may still be an ancestor of a later
/// path, bounded by the latest path's length; and, for each directory-blocked
/// publication whose subtree has not streamed past (a chain of ancestors,
/// bounded by path length), every planned removal beneath it. That last set
/// is O(removals beneath the blocked path): replacing a directory of N
/// tracked files with one file retains N paths until the subtree is decided.
pub(super) struct DryRunPlanSink<'a> {
    worktree: WorktreeClient<'a>,
    obstructions: gat_io::WorktreeObstructionPreview<'a>,
    checkout: gat_io::WorktreeCheckout<'a>,
    /// Planned removals that may still be an ancestor of a later path. Each
    /// remains a prefix of the latest path, so these are bounded by its
    /// length.
    removed: Vec<GatPath>,
    /// Directory-obstructed publications whose subtree has not yet streamed
    /// past; bounded by path length for the same reason.
    blocked: Vec<BlockedPreview>,
    outcome: SyncOutcome,
}

impl<'a> DryRunPlanSink<'a> {
    pub(super) fn new(repo: &'a Repo) -> Self {
        Self {
            worktree: repo.worktree_client(),
            obstructions: repo.worktree_client().obstructions(),
            checkout: repo.worktree_client().checkout(),
            removed: Vec::new(),
            blocked: Vec::new(),
            outcome: SyncOutcome {
                dry_run: true,
                ..Default::default()
            },
        }
    }

    fn with_spellings(mut self, names: &'a gat_io::CheckoutSpellings<'a>) -> Self {
        self.checkout = self.checkout.with_spellings(names);
        self
    }

    /// The tallied preview. The caller fills in the `.gitignore` fields.
    ///
    /// # Errors
    ///
    /// Fails when a still-blocked directory cannot be inspected.
    pub(super) fn finish(mut self) -> Result<SyncOutcome> {
        for blocked in std::mem::take(&mut self.blocked) {
            self.decide(blocked)?;
        }
        self.outcome.sort_unresolved();
        Ok(self.outcome)
    }

    fn decide(&mut self, blocked: BlockedPreview) -> Result<()> {
        let path = blocked.publication.path();
        if self.worktree.directory_clears(path, &blocked.removed)? {
            self.outcome.record_publication(blocked.publication.kind);
        } else {
            self.outcome
                .record_obstruction(path, Obstruction::Directory);
        }
        Ok(())
    }

    fn preview_publication(&mut self, publication: Publication) -> Result<()> {
        let path = publication.path();
        // An absent destination has no physical alias to take over.
        if publication.kind != PublishKind::Materialize {
            self.outcome.removed += self.checkout.preview_retirements(path)?;
        }
        if publication
            .guard
            .is_some_and(gat_io::WorktreeGuard::observed_file)
        {
            self.outcome.record_publication(publication.kind);
            return Ok(());
        }
        // Validation saw a file or link at each path planned for removal, so
        // nothing remains beneath it once execution unlinks it.
        if self.removed.iter().any(|removed| is_beneath(path, removed)) {
            self.outcome.record_publication(publication.kind);
            return Ok(());
        }
        match self.obstructions.find(path)? {
            None => self.outcome.record_publication(publication.kind),
            Some(Obstruction::Ancestor) => {
                self.outcome.record_obstruction(path, Obstruction::Ancestor);
            }
            Some(Obstruction::Directory) => self.blocked.push(BlockedPreview {
                publication,
                removed: Vec::new(),
            }),
        }
        Ok(())
    }
}

impl super::PlanSink for DryRunPlanSink<'_> {
    fn retiring_alias(&mut self, parent: &GatPath) {
        self.removed.push(parent.clone());
    }

    fn recovered(&mut self, count: usize) {
        self.outcome.recovered += count;
    }

    /// Drop retained paths the stream has left behind, deciding blocked
    /// publications whose subtree is now complete.
    fn advance(&mut self, path: &GatPath) -> Result<()> {
        self.removed
            .retain(|removed| may_contain_later(removed, path));
        if self
            .blocked
            .iter()
            .all(|blocked| may_contain_later(blocked.publication.path(), path))
        {
            return Ok(());
        }
        let (open, done): (Vec<_>, Vec<_>) = std::mem::take(&mut self.blocked)
            .into_iter()
            .partition(|blocked| may_contain_later(blocked.publication.path(), path));
        self.blocked = open;
        for blocked in done {
            self.decide(blocked)?;
        }
        Ok(())
    }

    fn apply(&mut self, action: SyncAction) -> Result<PathDisposition> {
        match action {
            SyncAction::Publish(publication) => self.preview_publication(publication)?,
            SyncAction::Remove { path, .. } => {
                if self.checkout.delegates_retirement(&path)? {
                    return Ok(PathDisposition::Complete);
                }
                for blocked in &mut self.blocked {
                    if is_beneath(&path, blocked.publication.path()) {
                        blocked.removed.push(path.clone());
                    }
                }
                self.removed.push(path);
                self.outcome.removed += 1;
            }
            SyncAction::Forget(_) => self.outcome.removed += 1,
            SyncAction::Unresolved(unresolved) => {
                self.outcome.record_unresolved(unresolved);
            }
        }
        Ok(PathDisposition::Complete)
    }

    fn unchanged(&mut self, refresh: Option<StateMutation>) -> Result<()> {
        if let Some(path) = refresh.as_ref().and_then(StateMutation::claimed_path) {
            self.outcome.removed += self.checkout.preview_retirements(path)?;
        }
        Ok(())
    }
}
