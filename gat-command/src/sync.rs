//! Pull, sync, and Git-hook reconciliation orchestration.

use super::selection::{self, ResolvedSelection};
use super::transfer::TransferRequest;
use gat_core::lock::LockShardLevels;
use gat_core::name::RemoteName;
use gat_core::progress::{
    ProgressActivity, ProgressHandle, ProgressOperation, ProgressReporter, ProgressSpec,
    ProgressUnit,
};
use gat_core::selection::Selection;
use gat_engine::{
    DesiredOperation, Operation, ReconciliationPolicy, Repository, SyncError as EngineSyncError,
    SyncOptions as EngineSyncOptions, SyncOutcome as EngineSyncOutcome, SyncPass, SyncTransfers,
};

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

/// Report of a completed reconciliation attempt, including any unresolved paths.
/// Execution failures are returned separately as [`SyncError`].
#[derive(Debug)]
pub struct SyncOutcome {
    pub scope: super::SelectionScope,
    pub outcome: EngineSyncOutcome,
    /// Downloads completed by this invocation, excluding cache hits.
    pub fetched: usize,
    /// Paths whose cache content was successfully repaired.
    pub repaired: usize,
    pub repair_failures: Vec<super::RepairFailure>,
    pub reshaped: Option<LockShardLevels>,
    pub shallow: bool,
}

/// Counts of files, cache work and lock changes, independent of any findings
/// that a subsequent reconciliation pass may invalidate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncChanges {
    pub recovered: usize,
    pub fetched: usize,
    pub repaired: usize,
    pub reshaped: Option<LockShardLevels>,
    pub materialized: usize,
    pub replaced: usize,
    pub rematerialized: usize,
    /// Managed paths removed, including stale records for files already gone.
    pub removed: usize,
    /// Rule count after a change to the managed block, including its removal.
    pub gitignore_rules: Option<usize>,
}

impl SyncChanges {
    /// These cache and lock changes with the files and rules `pass` changed.
    fn with_pass(self, pass: &EngineSyncOutcome) -> Self {
        Self {
            recovered: pass.recovered,
            materialized: pass.materialized,
            replaced: pass.replaced,
            rematerialized: pass.rematerialized,
            removed: pass.removed,
            gitignore_rules: pass
                .gitignore
                .filter(|ignore| ignore.changed)
                .map(|ignore| ignore.count),
            ..self
        }
    }

    /// Keeps the work a failed pass had applied.
    fn failed_pass(&mut self, error: EngineSyncError) -> EngineSyncError {
        if let Some(pass) = error.completed() {
            *self = self.with_pass(pass);
        }
        error
    }

    fn failure(self, source: SyncError) -> SyncError {
        if self == Self::default() {
            source
        } else {
            SyncError::Partial {
                source: Box::new(source),
                effects: self,
            }
        }
    }
}

impl SyncOutcome {
    /// Whether reconciliation left no conflicts, obstructed paths, missing objects, or
    /// corrupted objects.
    /// This describes filesystem facts independently of the invocation's exit policy.
    #[must_use]
    pub const fn is_clean(&self) -> bool {
        self.outcome.is_clean()
    }

    /// Includes planned file changes and local cache recoveries in a preview.
    /// Fetch, repair and lock reshaping counts describe completed work.
    #[must_use]
    pub fn changes(&self) -> SyncChanges {
        self.cache_and_lock_changes().with_pass(&self.outcome)
    }

    /// Excludes previewed work.
    #[must_use]
    pub fn confirmed_effects(&self) -> SyncChanges {
        if self.outcome.dry_run {
            self.cache_and_lock_changes()
        } else {
            self.changes()
        }
    }

    fn cache_and_lock_changes(&self) -> SyncChanges {
        SyncChanges {
            fetched: self.fetched,
            repaired: self.repaired,
            reshaped: self.reshaped,
            ..SyncChanges::default()
        }
    }

    fn fetch_failure(self, source: super::FetchError) -> SyncError {
        SyncError::FetchDuringSync {
            source: Box::new(source),
            outcome: Box::new(self),
        }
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
    /// Some steps completed, but there is no final reconciliation outcome.
    #[error("{source}")]
    Partial {
        #[source]
        source: Box<Self>,
        effects: SyncChanges,
    },
    /// Fetch failed, but reconciliation ran and may have applied changes.
    #[error("fetch failed during reconciliation")]
    FetchDuringSync {
        #[source]
        source: Box<super::FetchError>,
        outcome: Box<SyncOutcome>,
    },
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
        let (outcome, scope) = repo.preview_sync(progress, |config| {
            resolve_request(request, config).map(|resolved| (resolved.options, resolved.scope))
        })?;
        return Ok(SyncOutcome {
            scope,
            outcome,
            fetched: 0,
            repaired: 0,
            repair_failures: Vec::new(),
            reshaped: None,
            shallow: false,
        });
    }
    let desired = DesiredOperation::acquire(repo, progress)?;
    let mut operation = desired.finish_selection();
    let request = resolve_request(request, operation.config())?;
    sync_with_operation_impl(&mut operation, request, progress)
}

pub fn pull(
    repo: &Repository,
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    let desired = DesiredOperation::acquire(repo, progress)?;
    pull_with_desired_operation(desired, request, progress)
}

pub fn pull_with_desired_operation(
    mut desired: DesiredOperation<'_>,
    request: TransferRequest,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    let ResolvedSelection { selection, scope } =
        selection::resolve(request.selection.as_ref(), desired.operation().config())?;
    // Current paths receive one credit each. Historical prefetch and
    // checkout can update the activity without counting files again.
    let pulling = progress.begin(ProgressSpec::items(
        ProgressOperation::Pulling,
        ProgressUnit::Files,
        None,
    ));
    let checkout = ReconciliationRequest::configured(
        desired.operation().config(),
        scope,
        selection.into_owned(),
        request.remote.clone(),
        Fetch::Never,
    );
    let fetched = super::fetch::fetch_selected(
        &mut desired,
        &checkout.options.selection,
        request.remote.as_ref(),
        super::fetch::FetchStates::Pull {
            history: request.history.as_ref(),
            policy: checkout.options.policy,
        },
        pulling.handle(),
    );
    let mut operation = desired.finish_recovery().map_err(|error| {
        let completed = match &fetched {
            Ok(success) => success.objects,
            Err(super::FetchError::Partial { completed, .. }) => *completed,
            Err(_) => Default::default(),
        };
        SyncChanges {
            fetched: completed.downloaded,
            recovered: completed.recovered,
            ..SyncChanges::default()
        }
        .failure(error.into())
    })?;
    let fetched = fetched?;
    let request = ReconciliationRequest {
        fetched: fetched.objects.downloaded,
        recovered: fetched.objects.recovered,
        shallow: fetched.shallow,
        ..checkout
    };
    run_reconciliation(&mut operation, request, &pulling.handle().activities_only())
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
pub fn hook(repo: &Repository, progress: &dyn ProgressReporter) -> Result<SyncOutcome, SyncError> {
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
    if !rematerialize && (trust_state || config.sync.trust_state()) {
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
/// failed, so the working tree reflects every object that is now cached. It
/// decides again only the paths the first pass left missing or corrupted
/// (see [`SyncPass`]). A fetch error that is not ignored is returned
/// after that pass: the tree may then be partially updated, which the next
/// (idempotent) sync completes.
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
    options: EngineSyncOptions,
    mode: ReconciliationMode,
    fetched: usize,
    recovered: usize,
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
            options: EngineSyncOptions {
                selection,
                policy: resolve_policy(config, false, false),
                ..EngineSyncOptions::default()
            },
            mode: ReconciliationMode::Execute {
                fetch,
                repair: config.sync.auto_repair(),
                remote,
            },
            fetched: 0,
            recovered: 0,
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
    let mode = if request.dry_run {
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
    };
    Ok(ReconciliationRequest {
        scope,
        options: EngineSyncOptions {
            selection: selection.into_owned(),
            force: request.force,
            policy: resolve_policy(config, request.trust_state, request.rematerialize),
            dry_run: mode.is_preview(),
        },
        mode,
        fetched: 0,
        recovered: 0,
        shallow: false,
    })
}

fn sync_with_operation_impl(
    operation: &mut Operation<'_>,
    request: ReconciliationRequest,
    progress: &dyn ProgressReporter,
) -> Result<SyncOutcome, SyncError> {
    let sync_task = progress.begin(ProgressSpec::items(
        ProgressOperation::Synchronizing,
        ProgressUnit::Files,
        None,
    ));
    run_reconciliation(operation, request, &sync_task.handle())
}

fn run_reconciliation(
    operation: &mut Operation<'_>,
    request: ReconciliationRequest,
    progress: &ProgressHandle,
) -> Result<SyncOutcome, SyncError> {
    let mut confirmed = SyncChanges {
        fetched: request.fetched,
        ..SyncChanges::default()
    };
    let recovered_before_sync = request.recovered;
    let (mut outcome, failure) =
        reconcile(operation, request, &mut confirmed, progress).map_err(|source| {
            confirmed.recovered += recovered_before_sync;
            confirmed.failure(source)
        })?;
    outcome.outcome.recovered += recovered_before_sync;
    match failure {
        Some(source) => Err(outcome.fetch_failure(source)),
        None => Ok(outcome),
    }
}

/// Keeps `confirmed` at the work completed so far, so any step may fail with
/// `?` and the caller still reports it. A failed fetch does not stop the
/// remaining steps and is returned beside their outcome.
fn reconcile(
    operation: &mut Operation<'_>,
    request: ReconciliationRequest,
    confirmed: &mut SyncChanges,
    progress: &ProgressHandle,
) -> Result<(SyncOutcome, Option<super::FetchError>), SyncError> {
    operation.check_cancelled()?;
    let (fetch, repair, remote) = match &request.mode {
        ReconciliationMode::Preview => (Fetch::Never, false, None),
        ReconciliationMode::Execute {
            fetch,
            repair,
            remote,
        } => (*fetch, *repair, remote.as_ref()),
    };
    let transfers = SyncTransfers {
        fetch: fetch != Fetch::Never,
        repair,
    };
    // Report a mistyped override even if all objects are available locally.
    if let Some(name) = remote
        && (transfers.fetch || transfers.repair)
    {
        super::fetch::validate_remote_override(operation, name)?;
    }
    let options = request.options;
    if !options.dry_run {
        confirmed.reshaped = operation.reshape_lock_if_needed(|| {
            progress.set_activity(ProgressActivity::ReshapingLock);
        })?;
    }

    let mut pass = SyncPass::begin(operation, options, transfers, progress)
        .map_err(|error| confirmed.failed_pass(error))?;
    let outcome = pass.outcome();
    if !outcome.dry_run {
        *confirmed = confirmed.with_pass(outcome);
    }
    progress.set_activity(ProgressActivity::Working);
    operation.check_cancelled()?;

    let failure = if transfers.fetch && !outcome.missing.is_empty() {
        progress.set_activity(ProgressActivity::FetchingObjects);
        let attempt = super::fetch::fetch_objects(operation, &mut pass, remote);
        progress.set_activity(ProgressActivity::Working);
        // A partial download contributes once to the whole sync, even if a
        // signal prevents a second reconciliation pass.
        let (downloaded, error) = match attempt {
            Ok(count) => (count, None),
            Err(super::FetchError::Partial { completed, source }) => {
                (completed.downloaded, Some(*source))
            }
            Err(source) => (0, Some(source)),
        };
        confirmed.fetched += downloaded;
        operation.check_cancelled()?;
        error.filter(|error| fetch == Fetch::Required || !error.is_remote_failure())
    } else {
        None
    };

    let mut repair_failures = Vec::new();
    if transfers.repair && !pass.outcome().corrupted.is_empty() {
        progress.set_activity(ProgressActivity::RepairingObjects);
        let repair = super::repair::repair_with_operation(
            operation,
            super::repair::RepairRequest {
                corrupted: &pass.outcome().corrupted,
                remote,
            },
            &progress.counts_only(),
        );
        progress.set_activity(ProgressActivity::Working);
        confirmed.repaired = repair.repaired;
        repair_failures = repair.failures;
        operation.check_cancelled()?;
    }
    let outcome = pass
        .finish(operation)
        .map_err(|error| confirmed.failed_pass(error))?;
    if !outcome.dry_run {
        *confirmed = confirmed.with_pass(&outcome);
    }
    // A fetch that failed on its own reports that and this outcome.
    if failure.is_none() {
        operation.check_cancelled()?;
    }
    let result = SyncOutcome {
        scope: request.scope,
        outcome,
        fetched: confirmed.fetched,
        repaired: confirmed.repaired,
        repair_failures,
        reshaped: confirmed.reshaped,
        shallow: request.shallow,
    };
    Ok((result, failure))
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
