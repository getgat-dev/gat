//! `Failure` mapping for `gat_command::SystemError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::output::cleanup;
use crate::presentation::UserLine;
use gat_command::SystemError;
use gat_engine::MaintenanceErrorKind;

impl From<SystemError> for Failure {
    fn from(err: SystemError) -> Self {
        let diagnostic = match err.source.kind() {
            MaintenanceErrorKind::Cancelled => super::super::cancelled("Operation cancelled"),
            MaintenanceErrorKind::UnsupportedCacheSchema { version } => Diagnostic::new(
                ErrorCode::StateIncompatible,
                "Gat's local cache uses an unsupported format version",
            )
            .with_detail(UserLine::compose([
                UserLine::authored("Found format version "),
                UserLine::number(*version),
                UserLine::authored(". Gat left cached objects and metadata unchanged."),
            ]))
            .with_hint("Use a compatible version of Gat to repair the cache first."),
            MaintenanceErrorKind::Configuration(scope, kind) => {
                super::super::config::configuration_diagnostic(
                    kind,
                    super::super::config_load_summary(*scope),
                )
            }
            MaintenanceErrorKind::GitIgnore(kind) => super::super::sync::classify_gitignore(kind),
            MaintenanceErrorKind::Lock => {
                Diagnostic::new(ErrorCode::StateUnavailable, "Could not maintain gat.lock")
            }
            MaintenanceErrorKind::State => Diagnostic::new(
                ErrorCode::StateUnavailable,
                "Could not maintain repository state metadata",
            ),
            MaintenanceErrorKind::Cache => Diagnostic::new(
                ErrorCode::CacheUnavailable,
                "Could not maintain local cache state",
            ),
            MaintenanceErrorKind::CacheInUse => super::super::cache_in_use_diagnostic(),
            MaintenanceErrorKind::Git => Diagnostic::new(
                ErrorCode::GitOperationFailed,
                "Could not maintain Git integration",
            ),
        };
        let diagnostic = err.completed.iter().fold(diagnostic, completed_changes);
        Self::new(diagnostic)
    }
}

/// Only earlier domains have confirmed results. An inspection, a no-op, or
/// an incompatible database left in place is never reported as a change.
fn completed_changes(mut diagnostic: Diagnostic, fact: &gat_command::DomainFact) -> Diagnostic {
    use gat_command::{
        CacheFact, CacheRepair, DomainFact, LockFact, StateFact, StateRepair, TemporaryCleanOutcome,
    };
    let removed = |artifacts| {
        UserLine::compose([
            UserLine::authored("Already removed "),
            artifacts,
            UserLine::authored("."),
        ])
    };
    match fact {
        DomainFact::Lock(LockFact::Clean(clean)) if clean.removed > 0 => {
            diagnostic.with_detail(removed(cleanup::transaction_directories(clean.removed)))
        }
        DomainFact::State(StateFact::Clean(clean)) if clean.removed > 0 => {
            diagnostic.with_detail(removed(cleanup::state_sidecars(clean.removed)))
        }
        DomainFact::Cache(CacheFact::Clean(clean)) => {
            if let TemporaryCleanOutcome::Purged { count } = clean.temporary {
                diagnostic = diagnostic.with_detail(removed(cleanup::temporary_objects(count)));
            }
            if let Some(count) = clean.objects_purged.filter(|&count| count > 0) {
                diagnostic = diagnostic.with_detail(removed(cleanup::cached_objects(count)));
            }
            diagnostic
        }
        DomainFact::State(StateFact::Repair(StateRepair::Rebuilt)) => diagnostic
            .with_detail("State metadata was rebuilt. Working files still need validation.")
            .with_hint(UserLine::run_hint(
                "gat system inspect state",
                " to review validation steps.",
            )),
        DomainFact::Cache(CacheFact::Repair(CacheRepair::Ready {
            metadata_rebuilt,
            recovered,
            ..
        })) => {
            if *metadata_rebuilt {
                diagnostic = diagnostic.with_detail("Cache metadata was rebuilt.");
            }
            if *recovered > 0 {
                diagnostic = diagnostic.with_detail(UserLine::compose([
                    UserLine::authored("Recovered "),
                    UserLine::counted(*recovered, "cache object", "cache objects"),
                    UserLine::authored(" from working files."),
                ]));
            }
            diagnostic
        }
        _ => diagnostic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden;

    #[test]
    fn interrupted_cache_repair_is_a_cancellation() {
        let tmp = tempfile::tempdir().unwrap();
        let invocation = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0]).unwrap();
        let repo = invocation.repository_at(tmp.path().to_owned());
        invocation.cancellation().cancel();
        let source = repo
            .maintenance()
            .repair_cache(&gat_core::progress::ProgressHandle::default())
            .unwrap_err();
        let failure = Failure::from(SystemError {
            source,
            completed: Vec::new(),
        });
        assert_eq!(failure.diagnostic().code(), ErrorCode::Interrupted);
        assert_sentinel_hidden(&failure, "maintenance cancelled");
    }

    /// A maintenance failure's physical source (here the unusable
    /// `.gitignore`, whose error names the repository path) stays technical.
    #[test]
    fn maintenance_failure_hides_its_source_text() {
        const SENTINEL: &str = "SENTINEL-maintenance-git-root-41d2";
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join(SENTINEL);
        std::fs::create_dir_all(root.join(".gitignore")).unwrap();
        let error = ::test_support::repository(&root)
            .maintenance()
            .repair_git()
            .unwrap_err();
        assert!(matches!(error.kind(), MaintenanceErrorKind::GitIgnore(_)));

        let failure = Failure::from(SystemError {
            source: error,
            completed: Vec::new(),
        });
        assert_eq!(failure.diagnostic().code(), ErrorCode::UnsupportedFileType);
        assert!(!failure.diagnostic().hints().is_empty());
        assert_sentinel_hidden(&failure, SENTINEL);
    }

    /// Purging objects from a cache whose metadata uses a newer format is
    /// refused with the found version; the technical message stays hidden.
    #[test]
    fn unsupported_cache_schema_reports_its_version_without_technical_text() {
        const TECHNICAL: &str = "cache database has unsupported schema version";
        let tmp = ::test_support::git_repo_with_initial_commit();
        let repo = ::test_support::repository(tmp.path());
        let objects = tmp.path().join(".gat/objects");
        std::fs::create_dir_all(&objects).unwrap();
        rusqlite::Connection::open(objects.join("cache.sqlite3"))
            .unwrap()
            .pragma_update(None, "user_version", 999_i64)
            .unwrap();

        let error = repo
            .maintenance()
            .clean_cache(gat_engine::CachePurge {
                objects: true,
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(
            error.kind(),
            &MaintenanceErrorKind::UnsupportedCacheSchema { version: 999 }
        );
        let failure = Failure::from(SystemError {
            source: error,
            completed: Vec::new(),
        });
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::StateIncompatible);
        assert_eq!(
            diagnostic.summary(),
            "Gat's local cache uses an unsupported format version"
        );
        assert!(diagnostic.detail().unwrap().contains("999"));
        assert_sentinel_hidden(&failure, TECHNICAL);
    }
}
