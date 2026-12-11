//! Pull, sync, and Git-hook reconciliation orchestration.

use super::selection::{self, ResolvedSelection};
use gat_core::history::HistorySelection;
use gat_core::lock::LockShardLevels;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
    with_progress,
};
use gat_core::selection::Selection;
use gat_engine::{
    DesiredOperation, Operation, ReconciliationPolicy, Repository, SyncError as EngineSyncError,
    SyncOptions as EngineSyncOptions, SyncOutcome as EngineSyncOutcome, sync_from_snapshot,
};
use std::collections::HashSet;

/// Raw invocation preferences. Configuration precedence is resolved before any
/// fetch, repair, or reconciliation is dispatched. Preview suppresses transfers.
#[derive(Clone, Debug)]
pub struct SyncRequest {
    /// None uses configured defaults; Some replaces them completely.
    pub selection: Option<Selection>,
    pub force: bool,
    pub dry_run: bool,
    pub trust_state: bool,
    pub fetch: bool,
    pub repair: bool,
    pub remote: Option<RemoteName>,
    pub rematerialize: bool,
}

#[derive(Clone, Debug)]
pub struct PullRequest {
    /// None uses configured defaults; Some replaces them completely.
    pub selection: Option<Selection>,
    pub remote: Option<RemoteName>,
    pub history: Option<HistorySelection>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct HookRequest;

/// Report of a completed reconciliation attempt, including any unresolved paths.
/// Execution failures are returned separately as [`SyncError`].
#[derive(Debug)]
pub struct SyncOutcome {
    pub scope: super::SelectionScope,
    pub outcome: EngineSyncOutcome,
    pub fetched: usize,
    pub repaired: usize,
    pub repair_failures: Vec<super::RepairFailure>,
    pub reshaped: Option<LockShardLevels>,
    pub shallow: bool,
}

impl SyncOutcome {
    /// Whether reconciliation left no conflicts, obstructed paths, missing objects, or
    /// corrupted objects.
    /// This describes filesystem facts independently of the invocation's exit policy.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.outcome.is_clean()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Acquisition(#[from] Box<gat_engine::RepoSnapshotError>),
    #[error(transparent)]
    Repository(Box<gat_engine::RepositoryError>),
    #[error(transparent)]
    Repo(Box<gat_engine::RepoError>),
    #[error(transparent)]
    DesiredRevision(#[from] gat_engine::DesiredRevisionError),
    #[error(transparent)]
    Reconciliation(#[from] EngineSyncError),
    #[error(transparent)]
    Fetch(#[from] Box<super::FetchError>),
}

impl From<gat_engine::RepoSnapshotError> for SyncError {
    fn from(error: gat_engine::RepoSnapshotError) -> Self {
        Self::Acquisition(Box::new(error))
    }
}

impl From<gat_engine::RepositoryError> for SyncError {
    fn from(error: gat_engine::RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}

impl From<gat_engine::RepoError> for SyncError {
    fn from(error: gat_engine::RepoError) -> Self {
        Self::Repo(Box::new(error))
    }
}

impl From<super::FetchError> for SyncError {
    fn from(error: super::FetchError) -> Self {
        Self::Fetch(Box::new(error))
    }
}

pub fn sync(
    repo: &Repository,
    request: SyncRequest,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    if request.dry_run {
        let mut operation = gat_engine::acquire_operation_without_desired_state(repo, progress)?;
        let request = resolve_request(request, operation.config())?;
        return sync_with_operation_impl(&mut operation, request, progress);
    }
    let desired = DesiredOperation::acquire(repo, progress)?;
    let mut operation = desired.finish_selection();
    let request = resolve_request(request, operation.config())?;
    sync_with_operation_impl(&mut operation, request, progress)
}

pub fn pull(
    repo: &Repository,
    request: PullRequest,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    let desired = DesiredOperation::acquire(repo, progress)?;
    pull_with_desired_operation(desired, request, progress)
}

pub fn pull_with_desired_operation(
    mut desired: DesiredOperation<'_>,
    request: PullRequest,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection.as_ref(), desired.operation().config())?;
    let fetched = super::fetch::fetch_with_desired_operation(
        &mut desired,
        super::FetchRequest {
            selection: Some(&selection),
            remote: request.remote.as_ref(),
            source: super::FetchSource::CurrentAndHistory(request.history.as_ref()),
        },
        progress,
    )?;
    let mut operation = desired.finish_selection();
    let request = ReconciliationRequest {
        fetched: fetched.fetched,
        shallow: fetched.shallow,
        ..ReconciliationRequest::configured(
            operation.config(),
            scope,
            selection.into_owned(),
            request.remote,
            Fetch::Never,
        )
    };
    sync_with_operation_impl(&mut operation, request, progress)
}

/// Reconciles through an operation the caller already holds, as if `fetched`
/// objects had just been fetched.
#[cfg(feature = "test-support")]
pub fn sync_with_operation(
    operation: &mut Operation<'_>,
    request: SyncRequest,
    fetched: usize,
    shallow: bool,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    let mut request = resolve_request(request, operation.config())?;
    request.fetched = fetched;
    request.shallow = shallow;
    sync_with_operation_impl(operation, request, progress)
}

/// Reconciles after a Git operation with the configured policy. With
/// `sync.auto_fetch`, objects that reconciliation finds missing are fetched
/// and published by one more pass. Remote failures do not fail the hook;
/// whatever stays missing is reported. Local failures, such as a cache that
/// cannot be written, are returned.
pub fn hook(
    repo: &Repository,
    _request: HookRequest,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    let mut operation = DesiredOperation::acquire(repo, progress)?.finish_selection();
    let config = operation.config();
    let ResolvedSelection { selection, scope } = selection::resolve(None, config)?;
    let fetch = if config.sync.auto_fetch() {
        Fetch::BestEffort
    } else {
        Fetch::Never
    };
    let request =
        ReconciliationRequest::configured(config, scope, selection.into_owned(), None, fetch);
    sync_with_operation_impl(&mut operation, request, progress)
}

fn resolve_policy(
    config: &gat_core::config::Config,
    trust_state: bool,
    rematerialize: bool,
) -> ReconciliationPolicy {
    if !rematerialize && (trust_state || config.sync.trust_state == Some(true)) {
        ReconciliationPolicy::TrustState
    } else {
        ReconciliationPolicy::Validate { rematerialize }
    }
}

/// Preview carries no active transfer or repair work, even when configuration
/// enables automatic maintenance for mutating invocations.
#[derive(Debug, PartialEq, Eq)]
enum ReconciliationMode {
    Preview,
    Execute {
        fetch: Fetch,
        repair: bool,
        remote: Option<RemoteName>,
    },
}

/// Whether reconciliation fetches the objects it reports missing, then
/// publishes them in one more pass. Only missing objects behind planned
/// actions are fetched, so a run that needs nothing opens no remote.
///
/// Whenever a fetch was attempted, the follow-up pass runs even if the fetch
/// failed, so the working tree reflects every object that is now cached. A
/// fetch error that is not ignored is returned after that pass: the tree may
/// then be partially updated, which the next (idempotent) sync completes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fetch {
    /// Report missing objects; the caller fetched beforehand or never fetches.
    Never,
    /// Any fetch failure fails the invocation.
    Required,
    /// Remote failures (see [`super::FetchError::is_remote_failure`]) are
    /// ignored and still-missing objects are reported; local failures fail
    /// the invocation.
    BestEffort,
}

impl ReconciliationMode {
    const fn is_preview(&self) -> bool {
        matches!(self, Self::Preview)
    }
}

struct ReconciliationRequest {
    scope: super::SelectionScope,
    selection: Selection,
    force: bool,
    policy: ReconciliationPolicy,
    mode: ReconciliationMode,
    fetched: usize,
    shallow: bool,
}

impl ReconciliationRequest {
    /// Reconciliation without invocation flags follows configured trust and
    /// repair defaults.
    fn configured(
        config: &gat_core::config::Config,
        scope: super::SelectionScope,
        selection: Selection,
        remote: Option<RemoteName>,
        fetch: Fetch,
    ) -> Self {
        Self {
            scope,
            selection,
            force: false,
            policy: resolve_policy(config, false, false),
            mode: ReconciliationMode::Execute {
                fetch,
                repair: config.sync.auto_repair(),
                remote,
            },
            fetched: 0,
            shallow: false,
        }
    }
}

fn resolve_request(
    request: SyncRequest,
    config: &gat_core::config::Config,
) -> Result<ReconciliationRequest, SyncError> {
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection.as_ref(), config)?;
    Ok(ReconciliationRequest {
        scope,
        selection: selection.into_owned(),
        force: request.force,
        policy: resolve_policy(config, request.trust_state, request.rematerialize),
        mode: if request.dry_run {
            ReconciliationMode::Preview
        } else {
            ReconciliationMode::Execute {
                fetch: if request.fetch || config.sync.auto_fetch() {
                    Fetch::Required
                } else {
                    Fetch::Never
                },
                repair: request.repair || config.sync.auto_repair(),
                remote: request.remote,
            }
        },
        fetched: 0,
        shallow: false,
    })
}

fn sync_with_operation_impl(
    operation: &mut Operation<'_>,
    request: ReconciliationRequest,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    operation.check_cancelled()?;
    // An explicit override is validated even when nothing turns out to need
    // a transfer, so a mistyped name never passes silently.
    if let ReconciliationMode::Execute {
        fetch,
        repair,
        remote: Some(name),
    } = &request.mode
        && (*fetch != Fetch::Never || *repair)
    {
        super::fetch::validate_remote_override(operation, name)?;
    }
    let mut options = EngineSyncOptions {
        selection: request.selection,
        force: request.force,
        dry_run: request.mode.is_preview(),
        policy: request.policy,
    };
    let sync_task = progress.begin(ProgressSpec::indeterminate(
        ProgressOperation::Synchronizing,
    ));
    let reshaped = if options.dry_run {
        None
    } else {
        operation.reshape_lock_if_needed(|| {
            sync_task.set_activity(ProgressActivity::ReshapingLock);
        })?
    };

    // Rematerialization rewrites every selected clean file, so when a
    // transfer may require a follow-up pass, the first pass only plans and
    // the follow-up pass is the single one that rewrites files.
    let transfers_then_rematerialize = matches!(
        request.mode,
        ReconciliationMode::Execute { repair: true, .. }
            | ReconciliationMode::Execute {
                fetch: Fetch::Required | Fetch::BestEffort,
                ..
            }
    ) && options.policy.rematerialize();
    options.dry_run |= transfers_then_rematerialize;
    let mut outcome = sync_from_snapshot(operation, &options, Some(&sync_task.handle()))?;
    options.dry_run = request.mode.is_preview();
    sync_task.finish();
    operation.check_cancelled()?;

    // Missing objects are fetched by OID; `fetched` later counts those that
    // the follow-up pass found cached, including objects from a window that
    // failed part-way or that another clone sharing the cache provided.
    let mut fetch_attempt: Option<(HashSet<Oid>, Option<super::FetchError>)> = None;
    if let ReconciliationMode::Execute { fetch, remote, .. } = &request.mode
        && *fetch != Fetch::Never
        && !outcome.missing.is_empty()
    {
        let failure =
            super::fetch::fetch_objects(operation, &outcome.missing, remote.as_ref(), progress)
                .err()
                .filter(|error| *fetch == Fetch::Required || !error.is_remote_failure());
        let requested = outcome.missing.iter().map(|(_, oid)| *oid).collect();
        fetch_attempt = Some((requested, failure));
        operation.check_cancelled()?;
    }

    let repair = if let ReconciliationMode::Execute {
        repair: true,
        remote,
        ..
    } = &request.mode
        && !outcome.corrupted.is_empty()
    {
        let task = progress.begin(ProgressSpec::items(
            ProgressOperation::Repairing,
            ProgressUnit::Entries,
            Some(outcome.corrupted.len() as u64),
        ));
        Some(super::repair::repair_with_operation(
            operation,
            super::repair::RepairRequest {
                corrupted: &outcome.corrupted,
                remote: remote.as_ref(),
            },
            &task.handle(),
        ))
    } else {
        None
    };
    if transfers_then_rematerialize {
        outcome = run_sync_pass(operation, &options, progress)?;
    } else if repair.is_some() || fetch_attempt.is_some() {
        let follow_up = run_sync_pass(operation, &options, progress)?;
        outcome = followed_by(outcome, follow_up);
    }
    let repair = repair.unwrap_or_default();
    let fetched = match fetch_attempt {
        Some((_, Some(failure))) => return Err(failure.into()),
        Some((mut requested, None)) => {
            for (_, oid) in &outcome.missing {
                requested.remove(oid);
            }
            requested.len()
        }
        None => 0,
    };

    Ok(SyncOutcome {
        scope: request.scope,
        outcome,
        fetched: request.fetched + fetched,
        repaired: repair.repaired,
        repair_failures: repair.failures,
        reshaped,
        shallow: request.shallow,
    })
}

/// Combines an applied pass with the follow-up pass that retried its
/// unresolved paths after a transfer: work adds up, while unresolved paths and
/// the exclude block's final size come from the follow-up.
fn followed_by(first: EngineSyncOutcome, follow_up: EngineSyncOutcome) -> EngineSyncOutcome {
    EngineSyncOutcome {
        materialized: first.materialized + follow_up.materialized,
        replaced: first.replaced + follow_up.replaced,
        removed: first.removed + follow_up.removed,
        rematerialized: first.rematerialized + follow_up.rematerialized,
        excludes_changed: first.excludes_changed || follow_up.excludes_changed,
        ..follow_up
    }
}

fn run_sync_pass(
    operation: &mut Operation<'_>,
    options: &EngineSyncOptions,
    progress: &dyn ProgressReporter,
) -> Result<EngineSyncOutcome, SyncError> {
    with_progress(
        progress,
        ProgressSpec::indeterminate(ProgressOperation::Synchronizing),
        |task| {
            Ok(sync_from_snapshot(
                operation,
                options,
                Some(&task.handle()),
            )?)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::config::{Config, SyncConfig};

    #[test]
    fn rematerialization_and_trust_preferences_resolve_to_one_policy() {
        for configured_trust in [None, Some(false), Some(true)] {
            for trust_state in [false, true] {
                for rematerialize in [false, true] {
                    let config = Config {
                        sync: SyncConfig {
                            trust_state: configured_trust,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let policy = resolve_policy(&config, trust_state, rematerialize);
                    if rematerialize {
                        assert_eq!(
                            policy,
                            ReconciliationPolicy::Validate {
                                rematerialize: true
                            }
                        );
                    } else if trust_state || configured_trust == Some(true) {
                        assert_eq!(policy, ReconciliationPolicy::TrustState);
                    } else {
                        assert_eq!(
                            policy,
                            ReconciliationPolicy::Validate {
                                rematerialize: false
                            }
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn preview_requests_discard_transfers_while_execution_resolves_config_defaults() {
        for dry_run in [false, true] {
            for auto_fetch in [false, true] {
                for auto_repair in [false, true] {
                    for fetch in [false, true] {
                        for repair in [false, true] {
                            let config = Config {
                                sync: SyncConfig {
                                    auto_fetch: Some(auto_fetch),
                                    auto_repair: Some(auto_repair),
                                    ..Default::default()
                                },
                                ..Default::default()
                            };
                            let remote = RemoteName::from_string("origin".to_string());
                            let resolved = resolve_request(
                                SyncRequest {
                                    selection: Some(Selection::root()),
                                    force: false,
                                    dry_run,
                                    trust_state: false,
                                    fetch,
                                    repair,
                                    remote: Some(remote.clone()),
                                    rematerialize: false,
                                },
                                &config,
                            )
                            .unwrap();
                            assert_eq!(
                                resolved.mode,
                                if dry_run {
                                    ReconciliationMode::Preview
                                } else {
                                    ReconciliationMode::Execute {
                                        fetch: if fetch || auto_fetch {
                                            Fetch::Required
                                        } else {
                                            Fetch::Never
                                        },
                                        repair: repair || auto_repair,
                                        remote: Some(remote),
                                    }
                                }
                            );
                        }
                    }
                }
            }
        }
    }
}
