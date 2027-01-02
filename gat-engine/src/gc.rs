//! Repository-bound garbage collection.
//!
//! The engine owns reachability coordination and fail-closed policy while
//! physical Git, cache, and remote operations stay in
//! `gat-io`.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::PathBuf;

use futures::StreamExt;
use futures::stream::FuturesUnordered;
use gat_core::git_location::GitLocationSpec;
use gat_core::history::{HistoryRoot, HistorySelection, HistoryTraversal};
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressHandle, ProgressOperation, ProgressReporter, ProgressSpec,
    ProgressUnit, with_progress,
};
use gat_io::{CacheSweepDecision, LiveLockOids, RecordedLockFiles, RemoteErrorClass};
use rayon::prelude::*;

use crate::FilesystemFailureKind;
use crate::history::{HistoryCoverage, HistoryError, visit_recorded_history};
use crate::remote_catalog::RemoteCatalog;
use crate::repository::Repository;
use crate::session::Session;

type BoxedSource = Box<dyn std::error::Error + Send + Sync + 'static>;
type Result<T> = std::result::Result<T, GcError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcFailureKind {
    CachePreview(FilesystemFailureKind),
    CacheSweep(FilesystemFailureKind),
    /// Another process kept using the cache. Nothing was deleted.
    CacheInUse,
    /// The cache could not be locked against other processes. Nothing was
    /// deleted.
    CacheLock(FilesystemFailureKind),
    RemoteListing(RemoteErrorClass),
    /// Deletion stops after the first failed batch. The batches already
    /// running finish first and are counted. A failed native storage batch can
    /// have performed additional, unconfirmed deletions.
    RemoteSweep {
        confirmed: usize,
        unconfirmed_batch: bool,
        class: RemoteErrorClass,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("garbage collection failed while accessing {kind:?}")]
pub struct GcFailure {
    kind: GcFailureKind,
    remote: Option<RemoteName>,
    #[source]
    source: BoxedSource,
}

impl GcFailure {
    fn new(kind: GcFailureKind, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            kind,
            remote: None,
            source: Box::new(source),
        }
    }

    #[must_use]
    pub const fn kind(&self) -> GcFailureKind {
        self.kind
    }

    /// The remote being collected, unless it is the local cache.
    #[must_use]
    pub const fn remote(&self) -> Option<&RemoteName> {
        self.remote.as_ref()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcRepositoryFailureKind {
    InvalidLocation,
    Unavailable,
    ShallowHistory,
    Inspection,
}

#[derive(Debug, thiserror::Error)]
#[error("additional repository history is shallow")]
struct ShallowGcRepository;

#[derive(Debug, thiserror::Error)]
#[error("an additional repository could not be inspected")]
pub struct GcRepositoryIssue {
    location: GitLocationSpec,
    kind: GcRepositoryFailureKind,
    #[source]
    source: BoxedSource,
}

impl GcRepositoryIssue {
    fn new(
        location: GitLocationSpec,
        kind: GcRepositoryFailureKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            location,
            kind,
            source: Box::new(source),
        }
    }

    #[must_use]
    pub const fn location(&self) -> &GitLocationSpec {
        &self.location
    }

    #[must_use]
    pub const fn kind(&self) -> GcRepositoryFailureKind {
        self.kind
    }
}

/// A lock of one worktree could not be read.
#[derive(Debug, thiserror::Error)]
#[error("could not read the lock of the worktree `{}`", root.display())]
pub struct WorktreeLockError {
    pub root: PathBuf,
    pub source: WorktreeLockFailure,
}

#[derive(Debug, thiserror::Error)]
pub enum WorktreeLockFailure {
    /// The working lock.
    #[error(transparent)]
    Working(Box<crate::repo_snapshot::RepoSnapshotError>),
    /// The lock recorded in the Git index.
    #[error(transparent)]
    Index(crate::CompareError),
}

impl From<gat_io::IndexLockError> for WorktreeLockError {
    fn from(error: gat_io::IndexLockError) -> Self {
        Self {
            root: error.worktree,
            source: WorktreeLockFailure::Index(error.source.into()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GcError {
    #[error("garbage collection cancelled")]
    Cancelled,
    #[error("local garbage collection cancelled during deletion")]
    LocalSweepCancelled,
    #[error("remote garbage collection cancelled after {confirmed} confirmed deletions")]
    RemoteSweepCancelled { confirmed: usize },
    #[error(transparent)]
    Config(#[from] Box<crate::RepositoryError>),
    #[error(transparent)]
    Snapshot(#[from] crate::repo_snapshot::RepoSnapshotError),
    #[error(transparent)]
    WorktreeLock(#[from] WorktreeLockError),
    #[error(transparent)]
    RemoteCatalog(#[from] crate::RemoteCatalogError),
    #[error(transparent)]
    History(#[from] HistoryError),
    #[error(transparent)]
    Lock(#[from] gat_core::lock::LockDomainError),
    #[error("could not initialize remote for garbage collection")]
    RemoteOpen(#[source] crate::RemoteOpenError),
    #[error("remote deletion requires explicit unsafe acknowledgement")]
    RemoteDeletionRequiresUnsafe { name: RemoteName },
    #[error(transparent)]
    Failure(#[from] GcFailure),
    #[error("refusing destructive {scope} gc because the keep set is incomplete")]
    IncompleteKeepSet {
        scope: &'static str,
        issues: Vec<GcRepositoryIssue>,
    },
    #[error("refusing destructive {scope} gc because this repository is shallow")]
    ShallowHistory { scope: &'static str },
}

#[derive(Clone, Debug)]
pub struct GcOptions<'a> {
    pub dry_run: bool,
    pub unsafe_override: bool,
    pub remote: Option<&'a RemoteName>,
    pub repositories: &'a [GitLocationSpec],
    /// Applied to every repository; None keeps the working locks and peer HEAD locks.
    pub history: Option<&'a HistorySelection>,
}

/// All objects outside a collection's keep set share one decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcDecision {
    /// The selected history was inspected in full.
    Delete,
    /// Incomplete history protects every candidate during a safe preview.
    ProtectUncertain,
    /// An explicit override permits deletion despite incomplete history.
    DeleteUncertain,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcReport {
    /// Number of objects outside the keep set, including any protected objects.
    pub candidates: usize,
    /// Staging files of interrupted pushes removed from a file remote, or found
    /// by a preview. Independent of the keep set.
    pub abandoned_uploads: usize,
    /// Whether this repository's selected history was shallow.
    pub shallow: bool,
    /// One reason per additional repository whose history could not be protected.
    pub incomplete_repositories: Vec<GcRepositoryFailureKind>,
    /// Whether the caller permitted deletion despite incomplete history.
    pub unsafe_override: bool,
}

impl GcReport {
    /// The same decision controls the sweep and the meaning of its counts.
    #[must_use]
    pub const fn decision(&self) -> GcDecision {
        if !self.shallow && self.incomplete_repositories.is_empty() {
            GcDecision::Delete
        } else if self.unsafe_override {
            GcDecision::DeleteUncertain
        } else {
            GcDecision::ProtectUncertain
        }
    }

    /// Number of confirmed deletions, or planned deletions for a dry run.
    #[must_use]
    pub const fn deleted(&self) -> usize {
        match self.decision() {
            GcDecision::ProtectUncertain => 0,
            GcDecision::Delete | GcDecision::DeleteUncertain => self.candidates,
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum PeerMarkError {
    #[error("repository inspection cancelled")]
    Cancelled,
    #[error(transparent)]
    IoHistory(#[from] gat_io::GitHistoryError),
    #[error(transparent)]
    Lock(#[from] gat_core::lock::LockDomainError),
    #[error(transparent)]
    Worktree(#[from] WorktreeLockError),
}

fn failure(kind: GcFailureKind, source: impl std::error::Error + Send + Sync + 'static) -> GcError {
    GcFailure::new(kind, source).into()
}

fn listing_failure(source: gat_io::RemoteError) -> GcError {
    failure(GcFailureKind::RemoteListing(source.class()), source)
}

fn local_remote_failure(source: crate::remote_executor::LocalTransferError) -> GcError {
    match source {
        crate::remote_executor::LocalTransferError::Cancelled => GcError::Cancelled,
        source @ crate::remote_executor::LocalTransferError::Task(_) => failure(
            GcFailureKind::RemoteListing(RemoteErrorClass::Failed),
            source,
        ),
    }
}

/// A sweep that never ran its task, after `confirmed` deletions.
fn sweep_task_failure(
    source: crate::remote_executor::LocalTransferError,
    confirmed: usize,
    unconfirmed_batch: bool,
) -> GcError {
    match source {
        crate::remote_executor::LocalTransferError::Cancelled => {
            GcError::RemoteSweepCancelled { confirmed }
        }
        source @ crate::remote_executor::LocalTransferError::Task(_) => failure(
            GcFailureKind::RemoteSweep {
                confirmed,
                unconfirmed_batch,
                class: RemoteErrorClass::Failed,
            },
            source,
        ),
    }
}

fn sweep_failure(
    source: gat_io::RemoteError,
    confirmed: usize,
    unconfirmed_batch: bool,
) -> GcError {
    failure(
        GcFailureKind::RemoteSweep {
            confirmed,
            unconfirmed_batch,
            class: source.class(),
        },
        source,
    )
}

/// Reuse the larger table and avoid reserving space for already-shared OIDs.
fn merge_keep_set(keep: &mut HashSet<Oid>, mut marked: HashSet<Oid>) {
    if marked.len() > keep.len() {
        std::mem::swap(keep, &mut marked);
    }
    for oid in marked {
        keep.insert(oid);
    }
}

fn mark_file(keep: &mut HashSet<Oid>, file: &ValidatedLockFile<'_>) {
    // Copies can dominate even a single revision. Extending from an
    // exact-size iterator would reserve space for paths instead of objects.
    for oid in file.oids() {
        keep.insert(oid);
    }
}

/// Keep what the working locks of `worktrees` track. A worktree without a
/// lock contributes nothing. `locks` carries what earlier calls have read.
fn mark_worktrees(
    repo: &Repository,
    worktrees: Vec<PathBuf>,
    locks: &mut HashMap<PathBuf, LiveLockOids>,
    keep: &mut HashSet<Oid>,
) -> std::result::Result<(), WorktreeLockError> {
    for root in worktrees {
        let worktree = repo.at_worktree(root.clone());
        let lock = locks
            .entry(root.clone())
            .or_insert_with(|| LiveLockOids::new(worktree.layout()));
        crate::observation::visit_tracked_oids(&worktree, lock, |oid| {
            keep.insert(oid);
        })
        .map_err(|source| WorktreeLockError {
            root,
            source: WorktreeLockFailure::Working(Box::new(source)),
        })?;
    }
    Ok(())
}

/// Keep what the locks outside the history track, before and after `history`
/// is walked.
///
/// Git takes no lock that a collection could wait for. A commit or a stash
/// can move a row into the history after its refs were read, and a popped
/// stash can move one out of it before that. Each pass covers one direction.
///
/// Each distinct file in `files` is read once: usually the index still records
/// the lock of the last commit.
fn mark_around_history<E>(
    keep: &mut HashSet<Oid>,
    files: &mut RecordedLockFiles<'_>,
    mut mark_locks: impl FnMut(
        &mut HashSet<Oid>,
        &mut RecordedLockFiles<'_>,
    ) -> std::result::Result<(), E>,
    history: impl FnOnce(
        &mut HashSet<Oid>,
        &mut RecordedLockFiles<'_>,
    ) -> std::result::Result<HistoryCoverage, E>,
) -> std::result::Result<HistoryCoverage, E> {
    mark_locks(keep, files)?;
    let coverage = history(keep, files)?;
    mark_locks(keep, files)?;
    Ok(coverage)
}

fn mark_repository(
    repo: &Repository,
    selection: Option<&HistorySelection>,
) -> Result<(HashSet<Oid>, bool)> {
    let mut keep = HashSet::new();
    let git = repo.git_reader()?;
    let mut live = LiveLockOids::new(repo.layout());
    let mut worktree_locks = HashMap::new();
    let mut files = git.recorded_lock_files();
    // `git add` copies the working lock to the index, so read the index last.
    let mut mark_locks =
        |keep: &mut HashSet<Oid>, files: &mut RecordedLockFiles<'_>| -> Result<()> {
            crate::observation::visit_tracked_oids(repo, &mut live, |oid| {
                keep.insert(oid);
            })?;
            mark_worktrees(repo, repo.other_worktrees()?, &mut worktree_locks, keep)?;
            files
                .visit_indexes(|file| mark_file(keep, file))
                .map_err(WorktreeLockError::from)?;
            Ok(())
        };
    let Some(selection) = selection else {
        mark_locks(&mut keep, &mut files)?;
        return Ok((keep, false));
    };
    let coverage = mark_around_history(&mut keep, &mut files, mark_locks, |keep, files| {
        visit_recorded_history::<GcError>(
            files,
            selection,
            || repo.check_cancelled().map_err(|_| GcError::Cancelled),
            |file| {
                mark_file(keep, file);
                Ok(())
            },
        )
    })?;
    Ok((keep, coverage.is_shallow()))
}

fn complete_repository_inspection(
    location: GitLocationSpec,
    result: std::result::Result<(HashSet<Oid>, bool), PeerMarkError>,
) -> std::result::Result<HashSet<Oid>, GcRepositoryIssue> {
    let (keep, shallow) = result.map_err(|error| {
        GcRepositoryIssue::new(location.clone(), GcRepositoryFailureKind::Inspection, error)
    })?;
    if shallow {
        return Err(GcRepositoryIssue::new(
            location,
            GcRepositoryFailureKind::ShallowHistory,
            ShallowGcRepository,
        ));
    }
    Ok(keep)
}

fn inspect_additional_repository(
    repo: &Repository,
    location: &GitLocationSpec,
    selection: &HistorySelection,
) -> std::result::Result<HashSet<Oid>, GcRepositoryIssue> {
    let parsed = gat_io::parse_location(location).map_err(|error| {
        GcRepositoryIssue::new(
            location.clone(),
            GcRepositoryFailureKind::InvalidLocation,
            error,
        )
    })?;
    let prepared = gat_io::prepare_git_repository(
        &parsed,
        gat_io::CloneHistory::Full,
        repo.cancellation.git_interrupt(),
        &ProgressHandle::default(),
    )
    .map_err(|error| {
        GcRepositoryIssue::new(
            location.clone(),
            GcRepositoryFailureKind::Unavailable,
            error,
        )
    })?;
    complete_repository_inspection(
        location.clone(),
        mark_prepared_repository(repo, &prepared, selection),
    )
}

/// Run `inspect` on at most `concurrency` Rayon workers, handing each result
/// and its candidate's position to `consume` as soon as it completes.
fn inspect_concurrently<T, R>(
    candidates: impl Iterator<Item = T> + Send,
    concurrency: NonZeroUsize,
    inspect: impl Fn(T) -> R + Sync,
    consume: impl FnMut(usize, R) + Send,
) where
    T: Send,
{
    let worker_count = concurrency.get().min(rayon::current_num_threads());
    let worker_count = candidates
        .size_hint()
        .1
        .map_or(worker_count, |upper| upper.min(worker_count));
    let candidates = std::sync::Mutex::new(candidates.enumerate());
    let consume = std::sync::Mutex::new(consume);
    (0..worker_count).into_par_iter().for_each(|_| {
        loop {
            let next = candidates
                .lock()
                .expect("candidate iterator did not panic")
                .next();
            let Some((index, candidate)) = next else {
                break;
            };
            let result = inspect(candidate);
            // Merge each result before claiming another candidate so completed
            // keep sets are bounded by the same limit as active inspections.
            consume.lock().expect("inspection consumer did not panic")(index, result);
        }
    });
}

fn mark_prepared_repository(
    repo: &Repository,
    prepared: &gat_io::PreparedGitRepository,
    selection: &HistorySelection,
) -> std::result::Result<(HashSet<Oid>, bool), PeerMarkError> {
    let mut keep = HashSet::new();
    let mut worktree_locks = HashMap::new();
    let mut files = prepared.recorded_lock_files();
    let coverage = mark_around_history(
        &mut keep,
        &mut files,
        |keep, files| -> std::result::Result<(), PeerMarkError> {
            mark_worktrees(repo, prepared.worktrees()?, &mut worktree_locks, keep)?;
            files
                .visit_indexes(|file| mark_file(keep, file))
                .map_err(WorktreeLockError::from)?;
            Ok(())
        },
        |keep, files| {
            files.visit_history_while::<PeerMarkError>(
                selection,
                || repo.check_cancelled().map_err(|_| PeerMarkError::Cancelled),
                |file| {
                    mark_file(keep, file);
                    Ok(())
                },
            )
        },
    )?;
    Ok((keep, coverage.is_shallow()))
}

/// Explicit peer repositories inspected concurrently.
const REPOSITORY_CONCURRENCY: std::num::NonZeroUsize = std::num::NonZeroUsize::new(4).unwrap();

fn additional_repositories(
    repo: &Repository,
    options: &GcOptions<'_>,
    keep: &mut HashSet<Oid>,
) -> Vec<GcRepositoryIssue> {
    let mut issues = Vec::new();
    let tips = HistorySelection::new(vec![HistoryRoot::Head], HistoryTraversal::Tips);
    let selection = options.history.unwrap_or(&tips);
    let mut seen = HashSet::new();
    let candidates = options
        .repositories
        .iter()
        .take_while(|_| !repo.cancellation.is_cancelled())
        .filter(|location| seen.insert(location.as_location_str()));
    inspect_concurrently(
        candidates,
        REPOSITORY_CONCURRENCY,
        |location| inspect_additional_repository(repo, location, selection),
        |index, result| match result {
            Ok(marked) => merge_keep_set(keep, marked),
            Err(issue) => issues.push((index, issue)),
        },
    );
    issues.sort_unstable_by_key(|(index, _)| *index);
    issues.into_iter().map(|(_, issue)| issue).collect()
}

/// An incomplete keep set is only returned to a preview, or to a collection
/// whose caller overrides the protection.
fn compute_keep_set(
    repo: &Repository,
    options: &GcOptions<'_>,
    scope: &'static str,
) -> Result<(HashSet<Oid>, GcReport)> {
    if repo.cancellation.is_cancelled() {
        return Err(GcError::Cancelled);
    }
    let (mut keep, shallow) = mark_repository(repo, options.history)?;
    if shallow && !options.dry_run && !options.unsafe_override {
        return Err(GcError::ShallowHistory { scope });
    }
    let issues = additional_repositories(repo, options, &mut keep);
    // Even an unsafe override must never sweep from an interrupted keep set.
    if repo.cancellation.is_cancelled() {
        return Err(GcError::Cancelled);
    }
    if !issues.is_empty() && !options.dry_run && !options.unsafe_override {
        return Err(GcError::IncompleteKeepSet { scope, issues });
    }
    let report = GcReport {
        candidates: 0,
        abandoned_uploads: 0,
        shallow,
        unsafe_override: options.unsafe_override,
        incomplete_repositories: issues.iter().map(GcRepositoryIssue::kind).collect(),
    };
    Ok((keep, report))
}

fn gc_local(
    repo: &Repository,
    config: &gat_core::config::Config,
    options: &GcOptions<'_>,
    progress: &dyn ProgressReporter,
) -> Result<GcReport> {
    let cache_root = repo.resolved_cache_root_from(config);
    let cache = cache_root.maintenance();
    // Read the locks only once no other process relies on an object that it
    // has yet to reference. Nothing below waits for the repository lock.
    let claim = if options.dry_run {
        None
    } else {
        cache_root.claim().map_err(|source| {
            let kind = if matches!(source, gat_io::CacheError::InUse { .. }) {
                GcFailureKind::CacheInUse
            } else {
                GcFailureKind::CacheLock(crate::repository_access::classify_cache_filesystem(
                    &source,
                ))
            };
            failure(kind, source)
        })?
    };
    let (keep, mut report) = with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::ComputingReachability),
        |_| compute_keep_set(repo, options, "local cache"),
    )?;
    if claim.is_none() && !options.dry_run {
        // There was no cache to collect.
        return Ok(report);
    }
    let task = progress.begin(ProgressSpec::items(
        ProgressOperation::GarbageCollecting,
        ProgressUnit::Objects,
        None,
    ));
    let stats = cache
        .sweep(claim.as_ref(), |oid| -> Result<CacheSweepDecision> {
            if repo.cancellation.is_cancelled() {
                return Err(if options.dry_run {
                    GcError::Cancelled
                } else {
                    GcError::LocalSweepCancelled
                });
            }
            task.inc(1);
            if keep.contains(&oid) {
                return Ok(CacheSweepDecision::Keep);
            }
            Ok(CacheSweepDecision::Delete)
        })
        .map_err(|source| {
            let kind = crate::repository_access::classify_io_kind(source.io_kind());
            let kind = if options.dry_run {
                GcFailureKind::CachePreview(kind)
            } else {
                GcFailureKind::CacheSweep(kind)
            };
            failure(kind, source)
        })??;
    report.candidates = stats.deleted;
    Ok(report)
}

/// Retained objects and previewed candidates finish as they are listed.
/// Objects scheduled for deletion only count once deletion is confirmed.
/// A failed inventory never exposes candidates to the deletion phase.
fn collect_remote_candidates(
    keep: &HashSet<Oid>,
    preview: bool,
    progress: &ProgressHandle,
    list: impl FnOnce(&mut dyn FnMut(Oid)) -> Result<()>,
) -> Result<HashSet<Oid>> {
    let mut candidates = HashSet::new();
    list(&mut |oid| {
        let retained = keep.contains(&oid);
        if !retained && !candidates.insert(oid) {
            return;
        }
        if retained || preview {
            progress.inc(1);
        }
    })?;
    Ok(candidates)
}

/// Returns the abandoned uploads found beside the listed objects.
fn visit_remote_oids(
    remote: &gat_io::RemoteClient,
    executor: &crate::remote_executor::RemoteExecutor,
    progress: &ProgressHandle,
    record: &mut dyn FnMut(Oid),
) -> Result<gat_io::AbandonedUploads> {
    progress.set_activity(ProgressActivity::ListingRemoteObjects);
    tokio::runtime::Handle::current().block_on(async {
        if let Some(file_gc) = remote.file_gc() {
            let mut scan = file_gc.listing();
            loop {
                let (returned, batch) = executor
                    .local_transfer(move || {
                        let batch = scan.next_batch();
                        (scan, batch)
                    })
                    .await
                    .map_err(local_remote_failure)?;
                scan = returned;
                let Some(batch) = batch.map_err(listing_failure)? else {
                    return Ok(scan.into_abandoned_uploads());
                };
                for oid in batch {
                    record(oid);
                }
            }
        }
        let mut lister = executor
            .cancellable(remote.enumerate_objects())
            .await
            .map_err(|()| GcError::Cancelled)?
            .map_err(listing_failure)?;
        while let Some(entry) = executor
            .cancellable(lister.next())
            .await
            .map_err(|()| GcError::Cancelled)?
        {
            record(entry.map_err(listing_failure)?);
        }
        Ok(gat_io::AbandonedUploads::default())
    })
}

fn gc_remote(
    repo: &Repository,
    config: &gat_core::config::Config,
    name: &RemoteName,
    options: &GcOptions<'_>,
    progress: &dyn ProgressReporter,
) -> Result<GcReport> {
    // Identify a typo without asking the user to override deletion safety.
    // Catalog resolution is local. No remote or peer is opened before the gate.
    let catalog = RemoteCatalog::from_config(&config.remotes)?;
    let remote_id = catalog.resolve(Some(name))?;
    if !options.dry_run && !options.unsafe_override {
        return Err(GcError::RemoteDeletionRequiresUnsafe { name: name.clone() });
    }
    let (keep, mut report) = with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::ComputingReachability),
        |_| compute_keep_set(repo, options, "remote"),
    )?;
    let task = progress.begin(ProgressSpec::items(
        ProgressOperation::GarbageCollecting,
        ProgressUnit::Objects,
        None,
    ));
    let mut session = Session::new(repo, config);
    let remote = session
        .remotes
        .open(
            &catalog,
            remote_id,
            &task.handle(),
            &ProgressActivity::ListingRemoteObjects,
        )
        .map_err(|error| match error {
            crate::remote_session::OpenError::Cancelled => GcError::Cancelled,
            crate::remote_session::OpenError::Failed(source) => GcError::RemoteOpen(source),
        })?;
    let preview = options.dry_run;
    let mut abandoned = gat_io::AbandonedUploads::default();
    let candidates = collect_remote_candidates(&keep, preview, &task.handle(), |record| {
        abandoned = visit_remote_oids(&remote, &session.remote_executor, &task.handle(), record)?;
        Ok(())
    })?;
    drop(keep);
    report.abandoned_uploads = abandoned.len();
    report.candidates = if preview {
        candidates.len()
    } else {
        delete_remote_candidates(
            &remote,
            &session.remote_executor,
            candidates,
            &task.handle(),
        )?
    };
    if !preview && !abandoned.is_empty() {
        delete_abandoned_uploads(&session.remote_executor, abandoned, report.candidates)?;
    }
    Ok(report)
}

/// `confirmed` counts the objects already deleted by this collection.
fn delete_abandoned_uploads(
    executor: &crate::remote_executor::RemoteExecutor,
    uploads: gat_io::AbandonedUploads,
    confirmed: usize,
) -> Result<()> {
    let outcome = tokio::runtime::Handle::current()
        .block_on(executor.local_transfer(move || uploads.delete()))
        .map_err(|error| sweep_task_failure(error, confirmed, false))?;
    outcome.error.map_or(Ok(()), |source| {
        Err(sweep_failure(source, confirmed, false))
    })
}

/// Deletion batches in flight at once, to overlap their round trips.
const DELETE_CONCURRENCY: usize = 8;

/// What one finished deletion batch is known to have done.
struct FinishedBatch {
    confirmed: usize,
    failure: Option<BatchFailure>,
}

enum BatchFailure {
    /// The batch deleted only the objects it confirmed.
    Remote(gat_io::RemoteError),
    /// The batch may have deleted objects it could not confirm.
    Unconfirmed(gat_io::RemoteError),
    Worker(crate::remote_executor::LocalTransferError),
}

impl BatchFailure {
    /// The batch never started.
    const fn is_cancellation(&self) -> bool {
        matches!(
            self,
            Self::Worker(crate::remote_executor::LocalTransferError::Cancelled)
        )
    }

    const fn is_unconfirmed(&self) -> bool {
        match self {
            Self::Remote(_) => false,
            Self::Unconfirmed(_) => true,
            Self::Worker(_) => !self.is_cancellation(),
        }
    }

    fn into_error(self, confirmed: usize, unconfirmed_batch: bool) -> GcError {
        match self {
            Self::Remote(source) | Self::Unconfirmed(source) => {
                sweep_failure(source, confirmed, unconfirmed_batch)
            }
            Self::Worker(source) => sweep_task_failure(source, confirmed, unconfirmed_batch),
        }
    }
}

/// Run the batches that `admit` yields and count the confirmed deletions. The
/// first failure admits no further batch, but every started one finishes and
/// counts.
async fn run_delete_batches<B: Future<Output = FinishedBatch>>(
    mut admit: impl FnMut() -> Option<B>,
    progress: &ProgressHandle,
) -> Result<usize> {
    let mut active = FuturesUnordered::new();
    let mut confirmed = 0;
    let mut unconfirmed_batch = false;
    let mut first_failure: Option<BatchFailure> = None;
    loop {
        while first_failure.is_none()
            && active.len() < DELETE_CONCURRENCY
            && let Some(batch) = admit()
        {
            active.push(batch);
        }
        let Some(finished) = active.next().await else {
            break;
        };
        confirmed += finished.confirmed;
        progress.inc(finished.confirmed as u64);
        if let Some(failure) = finished.failure {
            unconfirmed_batch |= failure.is_unconfirmed();
            // A cancellation must not hide what went wrong in another batch.
            if first_failure
                .as_ref()
                .is_none_or(BatchFailure::is_cancellation)
            {
                first_failure = Some(failure);
            }
        }
    }
    first_failure.map_or(Ok(confirmed), |failure| {
        Err(failure.into_error(confirmed, unconfirmed_batch))
    })
}

/// Delete candidates from a completed inventory in bounded backend batches.
fn delete_remote_candidates(
    remote: &gat_io::RemoteClient,
    executor: &crate::remote_executor::RemoteExecutor,
    candidates: impl IntoIterator<Item = Oid, IntoIter: ExactSizeIterator>,
    progress: &ProgressHandle,
) -> Result<usize> {
    // Batches on this thread take turns drawing their objects.
    let candidates = std::cell::RefCell::new(candidates.into_iter());
    let remaining = || candidates.borrow().len() != 0;
    if !remaining() {
        return Ok(0);
    }
    progress.set_activity(ProgressActivity::DeletingRemoteObjects);
    let admitting = || remaining() && !executor.is_cancelled();
    let runtime = tokio::runtime::Handle::current();
    let confirmed = if let Some(file_gc) = remote.file_gc() {
        let admit = || {
            if !admitting() {
                return None;
            }
            let batch = file_gc.prepare_delete_batch(&mut *candidates.borrow_mut())?;
            Some(async move {
                match executor.local_transfer(move || batch.delete()).await {
                    Ok(outcome) => FinishedBatch {
                        confirmed: outcome.confirmed,
                        failure: outcome.error.map(BatchFailure::Remote),
                    },
                    Err(error) => FinishedBatch {
                        confirmed: 0,
                        failure: Some(BatchFailure::Worker(error)),
                    },
                }
            })
        };
        runtime.block_on(run_delete_batches(admit, progress))?
    } else {
        // A batch draws its objects once it runs, so the last ones admitted
        // can find none left.
        let admit = || {
            admitting().then_some(async {
                let mut oids = std::iter::from_fn(|| candidates.borrow_mut().next());
                match remote.delete_batch(&mut oids).await {
                    Ok(confirmed) => FinishedBatch {
                        confirmed,
                        failure: None,
                    },
                    Err(source) => FinishedBatch {
                        confirmed: 0,
                        failure: Some(BatchFailure::Unconfirmed(source)),
                    },
                }
            })
        };
        runtime.block_on(run_delete_batches(admit, progress))?
    };
    if remaining() {
        return Err(GcError::RemoteSweepCancelled { confirmed });
    }
    Ok(confirmed)
}

impl Repository {
    pub fn garbage_collect(
        &self,
        options: &GcOptions<'_>,
        progress: &dyn ProgressReporter,
    ) -> Result<GcReport> {
        let config = if options.dry_run {
            self.observe_config().map(|pinned| pinned.effective)
        } else {
            self.load_config()
        }
        .map_err(Box::new)?;
        if let Some(name) = options.remote {
            gc_remote(self, &config, name, options, progress).map_err(|error| match error {
                GcError::Failure(failure) => GcError::Failure(GcFailure {
                    remote: Some(name.clone()),
                    ..failure
                }),
                error => error,
            })
        } else {
            gc_local(self, &config, options, progress)
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_support {
    use super::{
        GcError, GcFailure, GcFailureKind, GcRepositoryFailureKind, GcRepositoryIssue,
        GitLocationSpec,
    };

    pub fn gc_sweep_failure(
        confirmed: usize,
        unconfirmed_batch: bool,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> GcError {
        GcFailure::new(
            GcFailureKind::RemoteSweep {
                confirmed,
                unconfirmed_batch,
                class: gat_io::RemoteErrorClass::PermissionDenied,
            },
            source,
        )
        .into()
    }

    pub fn repository_issue(
        location: GitLocationSpec,
        kind: GcRepositoryFailureKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> GcRepositoryIssue {
        GcRepositoryIssue::new(location, kind, source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::endpoint::RemoteUrlTemplate;
    use gat_core::name::RemoteName;
    use gat_core::progress::NoopProgress;
    use std::error::Error;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    fn oid(value: u64) -> Oid {
        Oid::from_hex(&format!("{value:064x}")).unwrap()
    }

    struct DeletionProgress(AtomicUsize);

    impl gat_core::progress::ActivityBackend for DeletionProgress {
        fn inc(&self, count: u64) {
            self.0
                .fetch_add(usize::try_from(count).unwrap(), Ordering::Relaxed);
        }
        fn set_activity(&self, _: &ProgressActivity) {}
        fn finish(&self) {}
    }

    #[test]
    fn historical_copies_do_not_reserve_space_per_path() {
        let mut lock = gat_core::lock::Lock::default();
        for i in 0..64 {
            let path =
                gat_core::lexical_path::GatPath::parse_canonical(&format!("copy-{i}")).unwrap();
            lock.upsert(path, oid(1));
        }
        let text = lock.to_string();
        let file = ValidatedLockFile::parse(&text).unwrap();
        let mut keep = HashSet::new();
        mark_file(&mut keep, &file);
        assert_eq!(keep, HashSet::from([oid(1)]));
        assert!(keep.capacity() < file.len());

        let capacity = keep.capacity();
        mark_file(&mut keep, &file);
        assert_eq!(keep.capacity(), capacity);
    }

    /// Git takes no lock that would keep these rows in place.
    #[test]
    fn rows_that_git_moves_around_the_history_walk_are_kept() {
        let tracked = crate::test_harness::entry("a.bin", 1);
        for popped in [false, true] {
            let tmp = crate::test_harness::test_repo();
            let repo = crate::test_harness::repository(tmp.path());
            repo.publish_lock_fixture(&gat_core::lock::Lock {
                entries: vec![tracked.clone()],
            })
            .unwrap();
            let git = |args: &[&str]| crate::test_harness::git(tmp.path(), args);
            let stash = ["stash", "-q", "--include-untracked"];
            if popped {
                git(&stash);
            }
            let mut keep = HashSet::new();
            let mut live = LiveLockOids::new(repo.layout());
            let git_reader = repo.git_reader().unwrap();
            mark_around_history(
                &mut keep,
                &mut git_reader.recorded_lock_files(),
                |keep, _| -> Result<()> {
                    crate::observation::visit_tracked_oids(&repo, &mut live, |oid| {
                        keep.insert(oid);
                    })?;
                    Ok(())
                },
                |keep, files| {
                    if popped {
                        git(&["stash", "pop", "-q"]);
                    }
                    let selection = HistorySelection::conservative_default();
                    let coverage = visit_recorded_history::<GcError>(
                        files,
                        &selection,
                        || Ok(()),
                        |file| {
                            mark_file(keep, file);
                            Ok(())
                        },
                    )?;
                    if !popped {
                        git(&stash);
                    }
                    Ok(coverage)
                },
            )
            .unwrap();
            assert_eq!(keep, HashSet::from([tracked.oid]), "popped={popped}");
        }
    }

    #[test]
    fn remote_candidates_deduplicate_and_filter_unordered_inventory() {
        let mut keep = HashSet::from([oid(1), oid(5)]);
        merge_keep_set(&mut keep, HashSet::from([oid(3), oid(5)]));
        let candidates =
            collect_remote_candidates(&keep, false, &ProgressHandle::default(), |record| {
                for value in [5, 4, 1, 4, 2, 3, 1, 2] {
                    record(oid(value));
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(candidates, HashSet::from([oid(2), oid(4)]));
        assert_eq!(keep, HashSet::from([oid(1), oid(3), oid(5)]));
    }

    #[test]
    fn previews_count_candidates_during_listing_and_ignore_repeated_candidates() {
        let progress = Arc::new(DeletionProgress(AtomicUsize::new(0)));
        let task = gat_core::progress::ProgressTask::from_backend(progress.clone());
        let keep = HashSet::from([oid(1)]);
        collect_remote_candidates(&keep, true, &task.handle(), |record| {
            for (value, count) in [(2, 1), (2, 1), (1, 2), (3, 3)] {
                record(oid(value));
                assert_eq!(progress.0.load(Ordering::Relaxed), count);
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn failed_listing_discards_candidates_even_after_a_full_deletion_window() {
        let result = collect_remote_candidates(
            &HashSet::new(),
            false,
            &ProgressHandle::default(),
            |record| {
                for value in 0..10_001 {
                    record(oid(value));
                }
                Err(failure(
                    GcFailureKind::RemoteListing(RemoteErrorClass::Failed),
                    std::io::Error::other("listing failed"),
                ))
            },
        );
        let Err(GcError::Failure(error)) = result else {
            panic!("an incomplete inventory must not yield deletion candidates");
        };
        assert_eq!(
            error.kind(),
            GcFailureKind::RemoteListing(RemoteErrorClass::Failed)
        );
    }

    #[test]
    fn empty_and_fully_reachable_inventories_retain_no_candidates() {
        for values in [vec![], vec![1, 3, 1]] {
            let keep = HashSet::from([oid(1), oid(3)]);
            let candidates =
                collect_remote_candidates(&keep, false, &ProgressHandle::default(), |record| {
                    for value in &values {
                        record(oid(*value));
                    }
                    Ok(())
                })
                .unwrap();
            assert!(candidates.is_empty());
        }
    }

    #[test]
    fn cancelled_file_listing_admits_no_workers_or_deletion_candidates() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_root, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let executor = crate::remote_executor::RemoteExecutor::new(
            crate::limits::ExecutionLimits::default().remote,
        );
        executor.cancellation().cancel();
        let progress = Arc::new(DeletionProgress(AtomicUsize::new(0)));
        let task = gat_core::progress::ProgressTask::from_backend(progress.clone());
        let result = collect_remote_candidates(&HashSet::new(), false, &task.handle(), |record| {
            visit_remote_oids(handles[0].client(), &executor, &task.handle(), record).map(|_| ())
        });
        assert!(matches!(result, Err(GcError::Cancelled)));
        assert_eq!(executor.local_submissions(), 0);
        assert_eq!(progress.0.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn cancellation_before_local_deletion_admission_is_not_a_remote_failure() {
        struct CancelBeforeAdmission(crate::TransferCancellation);
        impl gat_core::progress::ActivityBackend for CancelBeforeAdmission {
            fn inc(&self, _: u64) {
                panic!("no deletion should complete");
            }
            fn set_activity(&self, _: &ProgressActivity) {
                self.0.cancel();
            }
            fn finish(&self) {}
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (root, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let candidate = oid(1);
        let path = root.path().join(gat_io::object_key_oid(&candidate));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"preserve").unwrap();
        let executor = crate::remote_executor::RemoteExecutor::new(
            crate::limits::ExecutionLimits::default().remote,
        );
        let task = gat_core::progress::ProgressTask::from_backend(Arc::new(CancelBeforeAdmission(
            executor.cancellation(),
        )));
        let result =
            delete_remote_candidates(handles[0].client(), &executor, [candidate], &task.handle());
        assert!(matches!(
            result,
            Err(GcError::RemoteSweepCancelled { confirmed: 0 })
        ));
        assert_eq!(executor.local_submissions(), 0);
        assert_eq!(std::fs::read(path).unwrap(), b"preserve");
    }

    #[test]
    fn cancellation_counts_the_running_file_batches_and_starts_no_other() {
        struct CancelAfterConfirmation {
            cancellation: crate::TransferCancellation,
            confirmed: AtomicUsize,
        }

        impl gat_core::progress::ActivityBackend for CancelAfterConfirmation {
            fn inc(&self, count: u64) {
                self.confirmed
                    .fetch_add(usize::try_from(count).unwrap(), Ordering::Relaxed);
                self.cancellation.cancel();
            }
            fn set_activity(&self, _: &ProgressActivity) {}
            fn finish(&self) {}
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (root, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let running = 128 * DELETE_CONCURRENCY as u64;
        let last = root.path().join(gat_io::object_key_oid(&oid(running)));
        std::fs::create_dir_all(last.parent().unwrap()).unwrap();
        std::fs::write(&last, b"preserve").unwrap();
        let executor = crate::remote_executor::RemoteExecutor::new(
            crate::limits::ExecutionLimits::default().remote,
        );
        let backend = Arc::new(CancelAfterConfirmation {
            cancellation: executor.cancellation(),
            confirmed: AtomicUsize::new(0),
        });
        let task = gat_core::progress::ProgressTask::from_backend(backend.clone());
        let candidates: Vec<_> = (0..=running).map(oid).collect();
        let result =
            delete_remote_candidates(handles[0].client(), &executor, candidates, &task.handle());
        let Err(GcError::RemoteSweepCancelled { confirmed }) = result else {
            panic!("expected a cancelled sweep, got {result:?}");
        };
        // A queued batch can still be discarded, but never a started one.
        assert!(confirmed >= 128 && confirmed.is_multiple_of(128));
        assert_eq!(backend.confirmed.load(Ordering::Relaxed), confirmed);
        assert!(executor.local_submissions() <= DELETE_CONCURRENCY);
        assert_eq!(std::fs::read(last).unwrap(), b"preserve");
    }

    #[test]
    fn remote_listing_restores_activity_before_reporting_any_objects() {
        struct ListingProgress(std::sync::Mutex<ProgressActivity>);
        impl gat_core::progress::ActivityBackend for ListingProgress {
            fn inc(&self, _: u64) {
                assert_eq!(
                    *self.0.lock().unwrap(),
                    ProgressActivity::ListingRemoteObjects
                );
            }
            fn set_activity(&self, activity: &ProgressActivity) {
                *self.0.lock().unwrap() = activity.clone();
            }
            fn finish(&self) {}
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (root, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let path = root.path().join(gat_io::object_key_oid(&oid(1)));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"object").unwrap();
        let executor = crate::remote_executor::RemoteExecutor::new(
            crate::limits::ExecutionLimits::default().remote,
        );
        let backend = Arc::new(ListingProgress(std::sync::Mutex::new(
            ProgressActivity::CheckingRemote,
        )));
        let task = gat_core::progress::ProgressTask::from_backend(backend);
        let mut seen = Vec::new();
        visit_remote_oids(handles[0].client(), &executor, &task.handle(), &mut |oid| {
            task.inc(1);
            seen.push(oid);
        })
        .unwrap();
        assert_eq!(seen, [oid(1)]);
    }

    #[test]
    fn file_gc_groups_listing_and_deletion_into_bounded_workers() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (root, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let remote = handles[0].client();
        for index in 0..257 {
            // Seed the file backend directly: this test measures listing and
            // deletion worker batches, not the remote upload implementation.
            let path = root.path().join(gat_io::object_key_oid(&oid(index)));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"orphan").unwrap();
        }
        let executor = crate::remote_executor::RemoteExecutor::new(
            crate::limits::ExecutionLimits::default().remote,
        );
        let progress = Arc::new(DeletionProgress(AtomicUsize::new(0)));
        let task = gat_core::progress::ProgressTask::from_backend(progress.clone());
        let candidates =
            collect_remote_candidates(&HashSet::new(), false, &task.handle(), |record| {
                visit_remote_oids(remote, &executor, &task.handle(), record).map(|_| ())
            })
            .unwrap();
        assert_eq!(
            executor.local_submissions(),
            4,
            "three pages plus EOF, not a worker per object"
        );
        assert_eq!(candidates, (0..257).map(oid).collect::<HashSet<_>>());
        assert_eq!(progress.0.load(Ordering::Relaxed), 0);
        let deleted =
            delete_remote_candidates(remote, &executor, candidates, &task.handle()).unwrap();
        assert_eq!(deleted, 257);
        assert_eq!(progress.0.load(Ordering::Relaxed), 257);
        assert_eq!(
            executor.local_submissions(),
            7,
            "three bounded deletion workers"
        );
        let mut scan = remote.file_gc().unwrap().listing();
        while let Some(batch) = scan.next_batch().unwrap() {
            assert!(batch.is_empty());
        }
    }

    #[test]
    fn remote_sweep_deletion_failure_reports_only_confirmed_objects() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_root, handles) =
            crate::remote_session::test_support::open_handles_on_current_runtime(&["remote"]);
        let remote = handles[0].client();
        for index in [1, 3] {
            remote
                .write(&gat_io::object_key_oid(&oid(index)), b"orphan")
                .unwrap();
        }
        // A nonempty directory at an object key cannot be removed as a file.
        let child = format!("{}/child", gat_io::object_key_oid(&oid(2)));
        remote.write(&child, b"preserve").unwrap();
        let progress = Arc::new(DeletionProgress(AtomicUsize::new(0)));
        let task = gat_core::progress::ProgressTask::from_backend(progress.clone());
        let error = delete_remote_candidates(
            remote,
            &crate::remote_executor::RemoteExecutor::new(
                crate::limits::ExecutionLimits::default().remote,
            ),
            [1, 2, 3].map(oid),
            &task.handle(),
        )
        .unwrap_err();
        let GcError::Failure(error) = error else {
            panic!("expected remote failure")
        };
        // The class depends on how the platform refuses to unlink a directory.
        assert!(matches!(
            error.kind(),
            GcFailureKind::RemoteSweep {
                confirmed: 1,
                unconfirmed_batch: false,
                ..
            }
        ));
        assert_eq!(progress.0.load(Ordering::Relaxed), 1);
        assert!(!remote.exists(&gat_io::object_key_oid(&oid(1))).unwrap());
        assert!(remote.exists(&child).unwrap());
        assert!(remote.exists(&gat_io::object_key_oid(&oid(3))).unwrap());
    }

    /// Runs one batch per outcome. The first batch finishes before the others.
    fn run_batches(outcomes: Vec<FinishedBatch>) -> (Result<usize>, usize, usize) {
        let progress = Arc::new(DeletionProgress(AtomicUsize::new(0)));
        let task = gat_core::progress::ProgressTask::from_backend(progress.clone());
        let active = std::cell::Cell::new(0);
        let mut outcomes = outcomes.into_iter().enumerate();
        let admit = || {
            let (index, outcome) = outcomes.next()?;
            active.set(active.get() + 1);
            assert!(active.get() <= DELETE_CONCURRENCY);
            let active = &active;
            Some(async move {
                if index != 0 {
                    tokio::task::yield_now().await;
                }
                active.set(active.get() - 1);
                outcome
            })
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = runtime.block_on(run_delete_batches(admit, &task.handle()));
        assert_eq!(active.get(), 0, "a started batch was abandoned");
        (result, progress.0.load(Ordering::Relaxed), outcomes.len())
    }

    const fn finished(confirmed: usize, failure: Option<BatchFailure>) -> FinishedBatch {
        FinishedBatch { confirmed, failure }
    }

    #[test]
    fn deletion_batches_refill_until_the_candidates_run_out() {
        let batches = 3 * DELETE_CONCURRENCY;
        let outcomes = (0..batches).map(|_| finished(10, None)).collect();
        let (result, progress, unstarted) = run_batches(outcomes);
        assert_eq!(result.unwrap(), 10 * batches);
        assert_eq!((progress, unstarted), (10 * batches, 0));
    }

    #[test]
    fn a_failed_batch_stops_admission_and_counts_the_batches_still_running() {
        use crate::remote_executor::LocalTransferError::Cancelled;
        use gat_io::RemoteError::MissingFileRoot;

        for (first, second, unconfirmed_batch) in [
            (BatchFailure::Remote(MissingFileRoot), None, false),
            (BatchFailure::Unconfirmed(MissingFileRoot), None, true),
            (
                BatchFailure::Remote(MissingFileRoot),
                Some(BatchFailure::Unconfirmed(MissingFileRoot)),
                true,
            ),
            (
                BatchFailure::Worker(Cancelled),
                Some(BatchFailure::Remote(MissingFileRoot)),
                false,
            ),
        ] {
            let outcomes = [finished(3, Some(first)), finished(4, second)]
                .into_iter()
                .chain((0..DELETE_CONCURRENCY).map(|_| finished(10, None)))
                .collect();
            let (result, progress, unstarted) = run_batches(outcomes);
            let confirmed = 7 + 10 * (DELETE_CONCURRENCY - 2);
            let Err(GcError::Failure(failure)) = result else {
                panic!("expected a failed sweep, got {result:?}");
            };
            assert_eq!(
                failure.kind(),
                GcFailureKind::RemoteSweep {
                    confirmed,
                    unconfirmed_batch,
                    class: RemoteErrorClass::Unavailable,
                }
            );
            assert_eq!((progress, unstarted), (confirmed, 2));
        }
    }

    #[test]
    fn inspection_consumption_refills_capacity_while_an_earlier_peer_is_pending() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let ready = std::sync::Barrier::new(2);
        let (consumed, receive) = std::sync::mpsc::sync_channel(1);
        let receive = std::sync::Mutex::new(receive);
        let mut results = Vec::new();
        pool.install(|| {
            inspect_concurrently(
                [0, 1, 2].into_iter(),
                NonZeroUsize::new(2).unwrap(),
                |candidate| {
                    if candidate < 2 {
                        ready.wait();
                    }
                    if candidate == 1 {
                        receive.lock().unwrap().recv().unwrap();
                    }
                    candidate
                },
                |index, result| {
                    if index == 2 {
                        consumed.send(()).unwrap();
                    }
                    results.push(result);
                },
            );
        });
        results.sort_unstable();
        assert_eq!(results, [0, 1, 2]);
    }

    #[test]
    fn remote_repository_inspections_respect_the_concurrency_limit() {
        let concurrency = NonZeroUsize::new(2).unwrap();
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let candidates = 0..8;
        let mut results = Vec::new();
        inspect_concurrently(
            candidates.clone(),
            concurrency,
            |candidate| {
                let current = active.fetch_add(1, Ordering::AcqRel) + 1;
                peak.fetch_max(current, Ordering::AcqRel);
                std::thread::yield_now();
                active.fetch_sub(1, Ordering::AcqRel);
                candidate * 2
            },
            |index, result| results.push((index, result)),
        );

        results.sort_unstable_by_key(|(index, _)| *index);
        let results: Vec<_> = results.into_iter().map(|(_, result)| result).collect();
        assert_eq!(results.len(), candidates.len());
        assert_eq!(
            results,
            candidates
                .map(|candidate| candidate * 2)
                .collect::<Vec<_>>()
        );
        assert!(peak.load(Ordering::Acquire) <= concurrency.get());
        assert_eq!(active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn local_cancellation_distinguishes_previews_from_destructive_sweeps() {
        struct CancelOnSweep(crate::TransferCancellation);

        impl ProgressReporter for CancelOnSweep {
            fn begin(&self, spec: ProgressSpec) -> gat_core::progress::ProgressTask {
                if spec.operation() == ProgressOperation::GarbageCollecting {
                    self.0.cancel();
                }
                NoopProgress.begin(spec)
            }
        }

        for dry_run in [true, false] {
            let test = crate::test_harness::test_repo();
            let repo = crate::test_harness::repository(test.path());
            let cache = crate::test_support::cache_root(&repo);
            let oid = cache
                .writer()
                .ingest(std::io::Cursor::new(b"unused"))
                .unwrap()
                .0
                .oid;
            let result = repo.garbage_collect(
                &GcOptions {
                    repositories: &[],
                    dry_run,
                    unsafe_override: false,
                    remote: None,
                    history: None,
                },
                &CancelOnSweep(repo.cancellation.clone()),
            );
            assert!(matches!(
                (dry_run, result),
                (true, Err(GcError::Cancelled)) | (false, Err(GcError::LocalSweepCancelled))
            ));
            assert!(cache.presence().contains(&oid));
        }
    }

    fn cache_in_use(error: &GcError) -> bool {
        matches!(error, GcError::Failure(failure) if failure.kind() == GcFailureKind::CacheInUse)
    }

    /// An add relies on an object from its first check, whether it stored the
    /// object or found it cached, until `gat.lock` references it.
    #[test]
    fn objects_of_an_unfinished_add_survive_a_concurrent_collection() {
        use gat_core::lexical_path::GatPath;

        for already_cached in [false, true] {
            let tmp = crate::test_harness::test_repo();
            let repo = crate::test_harness::repository(tmp.path());
            let cache = crate::test_support::cache_root(&repo);
            std::fs::write(tmp.path().join("added.bin"), b"added").unwrap();
            if already_cached {
                let _ = cache.writer().ingest(&b"added"[..]).unwrap();
            }
            let options = GcOptions {
                dry_run: false,
                unsafe_override: false,
                remote: None,
                repositories: &[],
                history: None,
            };
            let oid = repo
                .with_add_state(false, &NoopProgress, |_, desired| {
                    let entries = desired.materialization_session().prepare(
                        vec![GatPath::parse_canonical("added.bin").unwrap()],
                        &ProgressHandle::default(),
                    )?;
                    let oid = entries[0].entry().oid;
                    let error = gat_io::cache_lease_test_support::without_waiting(|| {
                        repo.garbage_collect(&options, &NoopProgress).unwrap_err()
                    });
                    assert!(cache_in_use(&error));
                    let preview = GcOptions {
                        dry_run: true,
                        ..options.clone()
                    };
                    let preview = repo.garbage_collect(&preview, &NoopProgress).unwrap();
                    assert_eq!(preview.candidates, 1);
                    desired.with_mutation(|confirmed, desired| {
                        let _ = desired.publish_upserts(confirmed, entries)?;
                        Ok::<_, AddTestError>(())
                    })?;
                    Ok::<_, AddTestError>(oid)
                })
                .unwrap();
            let report = repo.garbage_collect(&options, &NoopProgress).unwrap();
            assert_eq!(report.deleted(), 0);
            assert!(cache.presence().contains(&oid));
        }
    }

    #[derive(Debug, thiserror::Error)]
    enum AddTestError {
        #[error(transparent)]
        Snapshot(#[from] crate::RepoSnapshotError),
        #[error(transparent)]
        State(#[from] crate::RepositoryStateError),
        #[error(transparent)]
        Mutation(#[from] crate::RepositoryMutationError),
    }

    /// Both read the whole cache as their own, so neither may start while the
    /// other runs. Reconciliation must fail before it owns the repository.
    #[test]
    fn collections_exclude_reconciliation_and_purges() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let cache = crate::test_support::cache_root(&repo);
        let lease = cache.lease().unwrap();
        gat_io::cache_lease_test_support::without_waiting(|| {
            for (temporary, objects) in [(true, false), (false, true)] {
                let error = repo
                    .maintenance()
                    .clean_cache(crate::CachePurge { temporary, objects })
                    .unwrap_err();
                assert_eq!(*error.kind(), crate::MaintenanceErrorKind::CacheInUse);
            }
            let error = repo
                .maintenance()
                .repair_cache(&ProgressHandle::default())
                .unwrap_err();
            assert_eq!(*error.kind(), crate::MaintenanceErrorKind::CacheInUse);
            repo.maintenance()
                .clean_cache(crate::CachePurge::default())
                .unwrap();
            drop(lease);

            let claim = cache.claim().unwrap().unwrap();
            let mut operation =
                crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
            let error = operation.mutate(None).map(drop).unwrap_err();
            assert_eq!(
                *error.kind(),
                crate::SyncErrorKind::Cache(crate::SyncCacheFailureKind::InUse)
            );
            let error = repo
                .maintenance()
                .repair_cache(&ProgressHandle::default())
                .unwrap_err();
            assert_eq!(*error.kind(), crate::MaintenanceErrorKind::CacheInUse);
            drop(claim);
            operation.mutate(None).unwrap();
        });
    }

    #[test]
    fn local_gc_loads_config_and_resolves_cache_location_once() {
        let test = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(test.path());
        let selection = HistorySelection::conservative_default();
        let config_before = crate::test_support::config_loads();
        let location_before = crate::test_support::cache_location_resolutions();

        repo.garbage_collect(
            &GcOptions {
                repositories: &[],
                dry_run: true,
                unsafe_override: false,
                remote: None,
                history: Some(&selection),
            },
            &NoopProgress,
        )
        .unwrap();

        assert_eq!(crate::test_support::config_loads(), config_before + 1);
        assert_eq!(
            crate::test_support::cache_location_resolutions(),
            location_before + 1
        );
    }

    #[test]
    fn remote_gc_loads_effective_config_once() {
        let test = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(test.path());
        let remote_dir = tempfile::tempdir().unwrap();
        let remote_name = RemoteName::from_string("origin".to_string());
        let mut config = repo
            .load_config_scoped(gat_core::config::ConfigScope::Project)
            .unwrap();
        config.remotes.default = Some(remote_name.clone());
        config.remotes.by_name.insert(
            remote_name.clone(),
            RemoteUrlTemplate::from_string(test_support_git::file_remote_url(remote_dir.path()))
                .into(),
        );
        repo.write_scoped_config_fixture(&config, gat_core::config::ConfigScope::Project)
            .unwrap();
        let selection = HistorySelection::conservative_default();
        let config_before = crate::test_support::config_loads();
        let opens_before = crate::test_support::remote_opens();
        let named_opens_before = crate::test_support::remote_open_count_for("origin");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let _runtime_guard = runtime.enter();

        repo.garbage_collect(
            &GcOptions {
                repositories: &[],
                dry_run: true,
                unsafe_override: false,
                remote: Some(&remote_name),
                history: Some(&selection),
            },
            &NoopProgress,
        )
        .unwrap();

        assert_eq!(crate::test_support::config_loads(), config_before + 1);
        assert_eq!(crate::test_support::remote_opens(), opens_before + 1);
        assert_eq!(
            crate::test_support::remote_open_count_for("origin"),
            named_opens_before + 1
        );
    }

    #[test]
    fn remote_clone_failure_retains_the_complete_io_source_chain() {
        let current = crate::test_harness::test_repo();
        let missing = tempfile::tempdir().unwrap().path().join("missing.git");
        let location = GitLocationSpec::from_string(test_support_git::file_remote_url(&missing));

        let Err(issue) = inspect_additional_repository(
            &crate::test_harness::repository(current.path()),
            &location,
            &HistorySelection::conservative_default(),
        ) else {
            panic!("missing remote clone should fail")
        };

        assert_eq!(issue.kind(), GcRepositoryFailureKind::Unavailable);
        let prepare = issue
            .source()
            .and_then(|source| source.downcast_ref::<gat_io::PrepareGitRepositoryError>())
            .expect("prepared-clone error was dropped");
        let gat_io::PrepareGitRepositoryError::Clone(clone) = prepare else {
            panic!("expected physical clone failure, got {prepare:?}");
        };
        assert!(
            clone.source().is_some(),
            "physical clone source was dropped"
        );
    }

    #[test]
    fn remote_repository_is_inspected_through_the_prepared_bare_owner() {
        let current = crate::test_harness::test_repo();
        let source = crate::test_harness::test_repo();
        let location =
            GitLocationSpec::from_string(test_support_git::file_remote_url(source.path()));

        let keep = inspect_additional_repository(
            &crate::test_harness::repository(current.path()),
            &location,
            &HistorySelection::conservative_default(),
        )
        .unwrap();

        assert!(keep.is_empty());
    }

    #[test]
    fn shallow_peer_history_is_an_incomplete_repository() {
        let keep = HashSet::from([oid(1)]);
        let Err(issue) = complete_repository_inspection("peer".into(), Ok((keep, true))) else {
            panic!("shallow history should be incomplete")
        };

        assert_eq!(issue.kind(), GcRepositoryFailureKind::ShallowHistory);
    }
}
