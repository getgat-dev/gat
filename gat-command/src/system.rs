//! Use-case orchestration for `gat system`.

use gat_core::progress::{
    ProgressHandle, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
};
use gat_engine::{MaintenanceError, Repository};

pub use gat_engine::{
    CacheClean, CacheDbState, CacheInspect, CachePurge, CacheRepair, CandidateInvalidReason,
    CandidateOutcome, DbUnreadableReason, GitIgnoreClean, GitIgnoreInspect, GitRepair,
    LiveLockInvalidReason, LiveLockState, LockClean, LockMaintenanceState as LockState, LockRepair,
    LockRepairRequest, PreparedTxnStatus, RecoveryChoice, RecoverySelectionFailure, StateClean,
    StateDbState, StateInspect, StateRepair, TemporaryCleanOutcome, TransactionKind,
    TransactionState,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemScope {
    Lock,
    State,
    Cache,
    Git,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SystemVerb {
    Inspect,
    Repair,
    Clean,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemRequest {
    Inspect(SystemScope),
    Repair(RepairTarget),
    Clean(CleanTarget),
}

/// What to repair. Only a repair of the lock alone can choose how to recover
/// an interrupted reshape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepairTarget {
    Lock(LockRepairRequest),
    State,
    Cache,
    Git,
    All,
}

impl RepairTarget {
    const fn scope(&self) -> SystemScope {
        match self {
            Self::Lock(_) => SystemScope::Lock,
            Self::State => SystemScope::State,
            Self::Cache => SystemScope::Cache,
            Self::Git => SystemScope::Git,
            Self::All => SystemScope::All,
        }
    }
}

/// What to clean. Only targets that include the cache can purge it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanTarget {
    Lock,
    State,
    Cache(CachePurge),
    Git,
    All(CachePurge),
}

impl CleanTarget {
    const fn scope(self) -> SystemScope {
        match self {
            Self::Lock => SystemScope::Lock,
            Self::State => SystemScope::State,
            Self::Cache(_) => SystemScope::Cache,
            Self::Git => SystemScope::Git,
            Self::All(_) => SystemScope::All,
        }
    }
}

/// A domain failed after zero or more completed repairs or cleanups.
/// No effects are inferred for the domain that failed.
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct SystemError {
    pub source: MaintenanceError,
    pub completed: Vec<DomainFact>,
}

#[derive(Debug)]
pub enum DomainFact {
    Lock(LockFact),
    State(StateFact),
    Cache(CacheFact),
    Git(GitFact),
}

#[derive(Debug)]
pub enum LockFact {
    Inspect(LockState),
    Repair(LockRepair),
    Clean(LockClean),
}

#[derive(Debug)]
pub enum StateFact {
    Inspect(StateInspect),
    Repair(StateRepair),
    Clean(StateClean),
}

#[derive(Debug)]
pub enum CacheFact {
    Inspect(CacheInspect),
    Repair(CacheRepair),
    Clean(CacheClean),
}

#[derive(Debug)]
pub enum GitFact {
    Inspect(GitIgnoreInspect),
    Repair(GitRepair),
    Clean(GitIgnoreClean),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Completion {
    Complete,
    IncompatibleSchema,
    UnresolvedLock,
}

impl DomainFact {
    // Both unresolved repairs affect the exit status. Only a blocking lock
    // makes it unsafe to continue with the other domains.
    fn completion(&self) -> Completion {
        match self {
            Self::Lock(LockFact::Repair(repair)) if !repair.is_complete() => {
                Completion::UnresolvedLock
            }
            Self::State(StateFact::Repair(StateRepair::NewerVersion { .. }))
            | Self::Cache(CacheFact::Repair(CacheRepair::UnsupportedVersion { .. })) => {
                Completion::IncompatibleSchema
            }
            _ => Completion::Complete,
        }
    }
}

#[derive(Debug)]
pub struct SystemOutcome {
    pub verb: SystemVerb,
    pub scope: SystemScope,
    pub facts: Vec<DomainFact>,
}

impl SystemOutcome {
    /// Inspection reports findings successfully. Repair must resolve the
    /// requested work, even if an incompatible schema was safely preserved.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.facts
            .iter()
            .all(|fact| fact.completion() == Completion::Complete)
    }

    #[must_use]
    pub fn skipped_after_lock(&self) -> bool {
        self.facts.len() < resolve_domains(self.scope).len()
            && self
                .facts
                .last()
                .is_some_and(|fact| fact.completion() == Completion::UnresolvedLock)
    }
}

#[derive(Clone, Copy)]
enum Domain {
    Lock,
    State,
    Cache,
    Git,
}

pub fn system(
    repo: &Repository,
    request: SystemRequest,
    progress: &dyn ProgressReporter,
) -> Result<SystemOutcome, SystemError> {
    match request {
        SystemRequest::Inspect(scope) => inspect(repo, scope, progress),
        SystemRequest::Repair(target) => repair(repo, target, progress),
        SystemRequest::Clean(target) => clean(repo, target, progress),
    }
}

fn inspect(
    repo: &Repository,
    scope: SystemScope,
    progress: &dyn ProgressReporter,
) -> Result<SystemOutcome, SystemError> {
    let mut inspection = repo.inspection();
    run_domains(scope, SystemVerb::Inspect, progress, |domain, _| {
        Ok(match domain {
            Domain::Lock => DomainFact::Lock(LockFact::Inspect(inspection.lock()?)),
            Domain::State => DomainFact::State(StateFact::Inspect(inspection.state()?)),
            Domain::Cache => DomainFact::Cache(CacheFact::Inspect(inspection.cache()?)),
            Domain::Git => DomainFact::Git(GitFact::Inspect(inspection.git()?)),
        })
    })
}

fn repair(
    repo: &Repository,
    target: RepairTarget,
    progress: &dyn ProgressReporter,
) -> Result<SystemOutcome, SystemError> {
    let scope = target.scope();
    let lock_request = match target {
        RepairTarget::Lock(request) => request,
        _ => LockRepairRequest {
            choice: None,
            transaction: None,
        },
    };
    let maintenance = repo.maintenance();
    run_domains(scope, SystemVerb::Repair, progress, |domain, files| {
        Ok(match domain {
            Domain::Lock => {
                DomainFact::Lock(LockFact::Repair(maintenance.repair_lock(&lock_request)?))
            }
            Domain::State => DomainFact::State(StateFact::Repair(maintenance.repair_state()?)),
            Domain::Cache => DomainFact::Cache(CacheFact::Repair(maintenance.repair_cache(files)?)),
            Domain::Git => DomainFact::Git(GitFact::Repair(maintenance.repair_git()?)),
        })
    })
}

fn clean(
    repo: &Repository,
    target: CleanTarget,
    progress: &dyn ProgressReporter,
) -> Result<SystemOutcome, SystemError> {
    let purge = match target {
        CleanTarget::Cache(purge) | CleanTarget::All(purge) => purge,
        CleanTarget::Lock | CleanTarget::State | CleanTarget::Git => CachePurge::default(),
    };
    let maintenance = repo.maintenance();
    run_domains(target.scope(), SystemVerb::Clean, progress, |domain, _| {
        Ok(match domain {
            Domain::Lock => DomainFact::Lock(LockFact::Clean(maintenance.clean_lock()?)),
            Domain::State => DomainFact::State(StateFact::Clean(maintenance.clean_state()?)),
            Domain::Cache => DomainFact::Cache(CacheFact::Clean(maintenance.clean_cache(purge)?)),
            Domain::Git => DomainFact::Git(GitFact::Clean(maintenance.clean_git()?)),
        })
    })
}

const fn resolve_domains(scope: SystemScope) -> &'static [Domain] {
    match scope {
        SystemScope::Lock => &[Domain::Lock],
        SystemScope::State => &[Domain::State],
        SystemScope::Cache => &[Domain::Cache],
        SystemScope::Git => &[Domain::Git],
        SystemScope::All => &[Domain::Lock, Domain::State, Domain::Cache, Domain::Git],
    }
}

fn run_domains(
    scope: SystemScope,
    verb: SystemVerb,
    progress: &dyn ProgressReporter,
    mut run: impl FnMut(Domain, &ProgressHandle) -> Result<DomainFact, MaintenanceError>,
) -> Result<SystemOutcome, SystemError> {
    let domains = resolve_domains(scope);
    let operation = match verb {
        SystemVerb::Inspect => ProgressOperation::SystemInspect,
        SystemVerb::Repair => ProgressOperation::SystemRepair,
        SystemVerb::Clean => ProgressOperation::SystemClean,
    };
    // A standalone cache repair can cover many files in one domain.
    // Keep multi-domain commands on their single domain counter.
    let count_files = scope == SystemScope::Cache && verb == SystemVerb::Repair;
    let task = progress.begin(if count_files {
        ProgressSpec::items(operation, ProgressUnit::Files, None)
    } else {
        ProgressSpec::items(operation, ProgressUnit::Domains, Some(domains.len() as u64))
    });
    let files = if count_files {
        task.handle()
    } else {
        ProgressHandle::default()
    };
    let mut facts = Vec::with_capacity(domains.len());
    for &domain in domains {
        let fact = match run(domain, &files) {
            Ok(fact) => fact,
            Err(mut source) => {
                if let Some(repair) = source.take_completed_cache_repair() {
                    facts.push(DomainFact::Cache(CacheFact::Repair(repair)));
                }
                return Err(SystemError {
                    source,
                    completed: if verb == SystemVerb::Inspect {
                        Vec::new()
                    } else {
                        facts
                    },
                });
            }
        };
        if !count_files {
            task.inc(1);
        }
        let completion = fact.completion();
        facts.push(fact);
        if completion == Completion::UnresolvedLock {
            break;
        }
    }
    Ok(SystemOutcome { verb, scope, facts })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::progress::ProgressOperation;
    use gat_core::progress::test_support::RecordingProgress;

    /// The one task for `operation` finished with this total and position.
    fn assert_progress(
        progress: &RecordingProgress,
        operation: ProgressOperation,
        total: Option<u64>,
        position: u64,
    ) {
        let task = progress.only(operation);
        assert_eq!(
            (task.total, task.position, task.finished),
            (total, position, true)
        );
    }

    #[test]
    fn all_scope_resolves_domains_in_fixed_order() {
        assert!(matches!(
            resolve_domains(SystemScope::All),
            [Domain::Lock, Domain::State, Domain::Cache, Domain::Git]
        ));
    }

    #[test]
    fn cache_inspection_loads_config_once_without_registering_cache_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());
        let before_loads = gat_engine::test_support::config_loads();
        let before_resolutions = gat_engine::test_support::cache_location_resolutions();

        system(
            &repo,
            SystemRequest::Inspect(SystemScope::Cache),
            &gat_core::progress::NoopProgress,
        )
        .unwrap();

        assert_eq!(gat_engine::test_support::config_loads() - before_loads, 1);
        assert_eq!(
            gat_engine::test_support::cache_location_resolutions() - before_resolutions,
            1
        );
    }

    #[test]
    fn all_scope_reports_the_exact_domain_total() {
        let tmp = test_support_git::empty_git_repo();
        let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());
        let progress = RecordingProgress::default();

        system(&repo, SystemRequest::Inspect(SystemScope::All), &progress).unwrap();

        assert_progress(&progress, ProgressOperation::SystemInspect, Some(4), 4);
    }

    #[test]
    fn one_domain_scope_reports_a_total_of_one() {
        let tmp = tempfile::tempdir().unwrap();
        // The Git domain, last of the four, cannot manage a directory.
        std::fs::create_dir(tmp.path().join(".gitignore")).unwrap();
        let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());
        let progress = RecordingProgress::default();

        system(&repo, SystemRequest::Inspect(SystemScope::Cache), &progress).unwrap();

        assert_progress(&progress, ProgressOperation::SystemInspect, Some(1), 1);
    }

    #[test]
    fn standalone_cache_repair_counts_each_referring_path_once() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());
        let entries = [("a", 1), ("b", 1), ("c", 2)].map(|(path, id)| gat_core::lock::Entry {
            path: gat_core::lexical_path::GatPath::parse_canonical(path).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([id; 32]),
        });
        repo.publish_lock_fixture(&gat_core::lock::Lock {
            entries: entries.into(),
        })
        .unwrap();
        let progress = RecordingProgress::default();
        system(&repo, SystemRequest::Repair(RepairTarget::Cache), &progress).unwrap();
        assert_progress(&progress, ProgressOperation::SystemRepair, None, 3);
    }

    #[test]
    fn inspect_stops_progress_before_the_first_failing_domain() {
        let tmp = tempfile::tempdir().unwrap();
        // The Git domain, last of the four, cannot manage a directory.
        std::fs::create_dir(tmp.path().join(".gitignore")).unwrap();
        let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());
        let progress = RecordingProgress::default();

        system(&repo, SystemRequest::Inspect(SystemScope::All), &progress).unwrap_err();

        assert_progress(&progress, ProgressOperation::SystemInspect, Some(4), 3);
    }

    #[test]
    fn repair_stops_progress_before_the_first_failing_domain() {
        let tmp = tempfile::tempdir().unwrap();
        // The Git domain, last of the four, cannot manage a directory.
        std::fs::create_dir(tmp.path().join(".gitignore")).unwrap();
        let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());
        let progress = RecordingProgress::default();

        system(&repo, SystemRequest::Repair(RepairTarget::All), &progress).unwrap_err();

        assert_progress(&progress, ProgressOperation::SystemRepair, Some(4), 3);
    }
}
