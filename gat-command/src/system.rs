//! Use-case orchestration for `gat system`.

use gat_core::progress::{
    ProgressHandle, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
};
use gat_engine::{LockRepairRequest, MaintenanceError, Repository};

pub use gat_engine::{
    CacheClean, CacheDbState, CacheInspect, CacheRepair, CandidateInvalidReason, CandidateOutcome,
    DbUnreadableReason, GitClean, GitIgnoreClean, GitIgnoreInspect, GitInspect, GitRepair,
    LiveLockInvalidReason, LiveLockState, LockClean, LockMaintenanceState as LockState, LockRepair,
    PreparedTxnStatus, RecoveryChoice, RecoverySelectionFailure, StateClean, StateDbState,
    StateInspect, StateRepair, TemporaryCleanOutcome, TransactionKind, TransactionMalformedReason,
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

/// Raw maintenance input. Execution accepts only the private validated form,
/// constructed before repository work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SystemRequest {
    Inspect {
        scope: SystemScope,
    },
    Repair {
        scope: SystemScope,
        transaction: Option<String>,
        recovery: Option<RecoveryChoice>,
    },
    Clean {
        scope: SystemScope,
        purge_temporary: bool,
        purge_objects: bool,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum SystemError {
    #[error("a transaction id requires an explicit recovery choice")]
    TransactionChoiceRequired,
    #[error("an explicit recovery choice is only valid for lock repair")]
    RecoveryChoiceOnlyForLock,
    #[error("cache purge options are only valid for cache or all scope")]
    CachePurgeOnlyForCacheScope,
    /// A domain failed after zero or more completed repairs or cleanups.
    /// No effects are inferred for the domain that failed.
    #[error("{source}")]
    Maintenance {
        #[source]
        source: MaintenanceError,
        completed: Vec<DomainFact>,
    },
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
    Inspect(GitInspect),
    Repair(GitRepair),
    Clean(GitClean),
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
    match ValidatedSystemRequest::try_from(request)? {
        ValidatedSystemRequest::Inspect(scope) => inspect(repo, scope, progress),
        ValidatedSystemRequest::Repair(request) => repair(repo, request, progress),
        ValidatedSystemRequest::Clean(request) => clean(repo, request, progress),
    }
}

fn inspect(
    repo: &Repository,
    scope: SystemScope,
    progress: &dyn ProgressReporter,
) -> Result<SystemOutcome, SystemError> {
    let maintenance = repo.maintenance();
    run_domains(scope, SystemVerb::Inspect, progress, |domain, _| {
        Ok(match domain {
            Domain::Lock => DomainFact::Lock(LockFact::Inspect(maintenance.inspect_lock()?)),
            Domain::State => DomainFact::State(StateFact::Inspect(maintenance.inspect_state()?)),
            Domain::Cache => DomainFact::Cache(CacheFact::Inspect(maintenance.inspect_cache()?)),
            Domain::Git => DomainFact::Git(GitFact::Inspect(maintenance.inspect_git()?)),
        })
    })
}

fn repair(
    repo: &Repository,
    request: ValidatedRepair,
    progress: &dyn ProgressReporter,
) -> Result<SystemOutcome, SystemError> {
    let ValidatedRepair {
        scope,
        lock_request,
    } = request;
    let maintenance = repo.maintenance();
    run_domains(scope, SystemVerb::Repair, progress, |domain, objects| {
        Ok(match domain {
            Domain::Lock => {
                DomainFact::Lock(LockFact::Repair(maintenance.repair_lock(&lock_request)?))
            }
            Domain::State => DomainFact::State(StateFact::Repair(maintenance.repair_state()?)),
            Domain::Cache => {
                DomainFact::Cache(CacheFact::Repair(maintenance.repair_cache(objects)?))
            }
            Domain::Git => DomainFact::Git(GitFact::Repair(maintenance.repair_git()?)),
        })
    })
}

fn clean(
    repo: &Repository,
    request: ValidatedClean,
    progress: &dyn ProgressReporter,
) -> Result<SystemOutcome, SystemError> {
    let ValidatedClean {
        scope,
        purge_temporary,
        purge_objects,
    } = request;
    let maintenance = repo.maintenance();
    run_domains(scope, SystemVerb::Clean, progress, |domain, _| {
        Ok(match domain {
            Domain::Lock => DomainFact::Lock(LockFact::Clean(maintenance.clean_lock()?)),
            Domain::State => DomainFact::State(StateFact::Clean(maintenance.clean_state()?)),
            Domain::Cache => DomainFact::Cache(CacheFact::Clean(
                maintenance.clean_cache(purge_temporary, purge_objects)?,
            )),
            Domain::Git => DomainFact::Git(GitFact::Clean(maintenance.clean_git()?)),
        })
    })
}

// These private types are the executable boundary. Only this conversion creates
// them; maintenance dispatch never accepts raw dependent option combinations.
enum ValidatedSystemRequest {
    Inspect(SystemScope),
    Repair(ValidatedRepair),
    Clean(ValidatedClean),
}

struct ValidatedRepair {
    scope: SystemScope,
    lock_request: LockRepairRequest,
}

struct ValidatedClean {
    scope: SystemScope,
    purge_temporary: bool,
    purge_objects: bool,
}

impl TryFrom<SystemRequest> for ValidatedSystemRequest {
    type Error = SystemError;

    fn try_from(request: SystemRequest) -> Result<Self, Self::Error> {
        match request {
            SystemRequest::Inspect { scope } => Ok(Self::Inspect(scope)),
            SystemRequest::Repair {
                scope,
                transaction,
                recovery,
            } => {
                if transaction.is_some() && recovery.is_none() {
                    return Err(SystemError::TransactionChoiceRequired);
                }
                if recovery.is_some() && scope != SystemScope::Lock {
                    return Err(SystemError::RecoveryChoiceOnlyForLock);
                }
                Ok(Self::Repair(ValidatedRepair {
                    scope,
                    lock_request: LockRepairRequest {
                        choice: recovery,
                        transaction,
                    },
                }))
            }
            SystemRequest::Clean {
                scope,
                purge_temporary,
                purge_objects,
            } => {
                if (purge_temporary || purge_objects)
                    && !matches!(scope, SystemScope::Cache | SystemScope::All)
                {
                    return Err(SystemError::CachePurgeOnlyForCacheScope);
                }
                Ok(Self::Clean(ValidatedClean {
                    scope,
                    purge_temporary,
                    purge_objects,
                }))
            }
        }
    }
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
    // A standalone cache repair can cover many objects in one domain.
    // Keep multi-domain commands on their single domain counter.
    let count_objects = scope == SystemScope::Cache && verb == SystemVerb::Repair;
    let task = progress.begin(if count_objects {
        ProgressSpec::items(operation, ProgressUnit::Objects, None)
    } else {
        ProgressSpec::items(operation, ProgressUnit::Domains, Some(domains.len() as u64))
    });
    let objects = if count_objects {
        task.handle()
    } else {
        ProgressHandle::default()
    };
    let mut facts = Vec::with_capacity(domains.len());
    for &domain in domains {
        let fact = match run(domain, &objects) {
            Ok(fact) => fact,
            Err(mut source) => {
                if let Some(repair) = source.take_completed_cache_repair() {
                    facts.push(DomainFact::Cache(CacheFact::Repair(repair)));
                }
                return Err(SystemError::Maintenance {
                    source,
                    completed: if verb == SystemVerb::Inspect {
                        Vec::new()
                    } else {
                        facts
                    },
                });
            }
        };
        if !count_objects {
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
    use gat_core::progress::{
        ActivityBackend, ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec,
        ProgressTask,
    };
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Default)]
    struct RecordingBackend {
        position: AtomicU64,
        finishes: AtomicU64,
    }

    impl ActivityBackend for RecordingBackend {
        fn inc(&self, delta: u64) {
            self.position.fetch_add(delta, Ordering::SeqCst);
        }

        fn set_activity(&self, _activity: &ProgressActivity) {}

        fn finish(&self) {
            self.finishes.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[derive(Default)]
    struct RecordingProgress {
        specs: Mutex<Vec<(ProgressOperation, Option<u64>)>>,
        backend: Arc<RecordingBackend>,
    }

    impl RecordingProgress {
        fn only(&self, operation: ProgressOperation) -> (Option<u64>, u64, u64) {
            let specs = self.specs.lock().unwrap();
            let matching = specs
                .iter()
                .filter(|(candidate, _)| *candidate == operation)
                .collect::<Vec<_>>();
            assert_eq!(matching.len(), 1);
            (
                matching[0].1,
                self.backend.position.load(Ordering::SeqCst),
                self.backend.finishes.load(Ordering::SeqCst),
            )
        }
    }

    impl ProgressReporter for RecordingProgress {
        fn begin(&self, spec: ProgressSpec) -> ProgressTask {
            self.specs
                .lock()
                .unwrap()
                .push((spec.operation(), spec.total()));
            ProgressTask::from_backend(Arc::clone(&self.backend) as Arc<dyn ActivityBackend>)
        }
    }

    #[test]
    fn repair_validation_preserves_scope_rules_and_error_precedence() {
        for scope in [
            SystemScope::Lock,
            SystemScope::State,
            SystemScope::Cache,
            SystemScope::Git,
            SystemScope::All,
        ] {
            for transaction in [None, Some("txn".to_string())] {
                for recovery in [
                    None,
                    Some(RecoveryChoice::RestoreBackup),
                    Some(RecoveryChoice::PromoteStaged),
                ] {
                    let result = ValidatedSystemRequest::try_from(SystemRequest::Repair {
                        scope,
                        transaction: transaction.clone(),
                        recovery,
                    });
                    if transaction.is_some() && recovery.is_none() {
                        assert!(matches!(
                            result,
                            Err(SystemError::TransactionChoiceRequired)
                        ));
                    } else if recovery.is_some() && scope != SystemScope::Lock {
                        assert!(matches!(
                            result,
                            Err(SystemError::RecoveryChoiceOnlyForLock)
                        ));
                    } else {
                        let Ok(ValidatedSystemRequest::Repair(request)) = result else {
                            panic!("valid repair request rejected")
                        };
                        assert_eq!(request.scope, scope);
                        assert_eq!(request.lock_request.choice, recovery);
                        assert_eq!(request.lock_request.transaction, transaction);
                    }
                }
            }
        }
    }

    #[test]
    fn clean_validation_keeps_purge_choices_only_for_cache_and_all() {
        for scope in [
            SystemScope::Lock,
            SystemScope::State,
            SystemScope::Cache,
            SystemScope::Git,
            SystemScope::All,
        ] {
            for purge_temporary in [false, true] {
                for purge_objects in [false, true] {
                    let result = ValidatedSystemRequest::try_from(SystemRequest::Clean {
                        scope,
                        purge_temporary,
                        purge_objects,
                    });
                    if (purge_temporary || purge_objects)
                        && !matches!(scope, SystemScope::Cache | SystemScope::All)
                    {
                        assert!(matches!(
                            result,
                            Err(SystemError::CachePurgeOnlyForCacheScope)
                        ));
                    } else {
                        let Ok(ValidatedSystemRequest::Clean(request)) = result else {
                            panic!("valid clean request rejected")
                        };
                        assert_eq!(request.scope, scope);
                        assert_eq!(request.purge_temporary, purge_temporary);
                        assert_eq!(request.purge_objects, purge_objects);
                    }
                }
            }
        }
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
            SystemRequest::Inspect {
                scope: SystemScope::Cache,
            },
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

        system(
            &repo,
            SystemRequest::Inspect {
                scope: SystemScope::All,
            },
            &progress,
        )
        .unwrap();

        assert_eq!(
            progress.only(ProgressOperation::SystemInspect),
            (Some(4), 4, 1)
        );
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

        system(
            &repo,
            SystemRequest::Inspect {
                scope: SystemScope::Cache,
            },
            &progress,
        )
        .unwrap();

        assert_eq!(
            progress.only(ProgressOperation::SystemInspect),
            (Some(1), 1, 1)
        );
    }

    #[test]
    fn standalone_cache_repair_counts_distinct_objects_once() {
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
        system(
            &repo,
            SystemRequest::Repair {
                scope: SystemScope::Cache,
                transaction: None,
                recovery: None,
            },
            &progress,
        )
        .unwrap();
        assert_eq!(progress.only(ProgressOperation::SystemRepair), (None, 2, 1));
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

        system(
            &repo,
            SystemRequest::Inspect {
                scope: SystemScope::All,
            },
            &progress,
        )
        .unwrap_err();

        assert_eq!(
            progress.only(ProgressOperation::SystemInspect),
            (Some(4), 3, 1)
        );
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

        system(
            &repo,
            SystemRequest::Repair {
                scope: SystemScope::All,
                transaction: None,
                recovery: None,
            },
            &progress,
        )
        .unwrap_err();

        assert_eq!(
            progress.only(ProgressOperation::SystemRepair),
            (Some(4), 3, 1)
        );
    }
}
