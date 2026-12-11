//! `Failure` mapping for `gat_command::SystemError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use crate::presentation::UserLine;
use gat_command::SystemError;
use gat_engine::MaintenanceErrorKind;

impl From<SystemError> for Failure {
    fn from(err: SystemError) -> Self {
        match &err {
            SystemError::TransactionChoiceRequired => Self::expected(Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                "`--transaction` requires either `--restore-backup` or `--promote-staged`",
            )),
            SystemError::RecoveryChoiceOnlyForLock => Self::expected(Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                UserLine::compose([
                    UserLine::authored(
                        "`--restore-backup` or `--promote-staged` are only valid with ",
                    ),
                    UserLine::authored("`gat system repair lock`").unbroken(),
                ]),
            )),
            SystemError::CachePurgeOnlyForCacheScope => Self::expected(Diagnostic::new(
                ErrorCode::InvalidArgumentValue,
                UserLine::compose([
                    UserLine::authored(
                        "`--purge-objects` or `--purge-temporary` are only valid with ",
                    ),
                    UserLine::authored("`gat system clean cache`").unbroken(),
                    UserLine::authored(" or "),
                    UserLine::authored("`gat system clean all`").unbroken(),
                ]),
            )),
            SystemError::Maintenance(source) => {
                let diagnostic = match source.kind() {
                    MaintenanceErrorKind::UnsupportedCacheSchema { version } => Diagnostic::new(
                        ErrorCode::StateIncompatible,
                        "Gat's local cache uses an unsupported format version",
                    )
                    .with_detail(UserLine::compose([
                        UserLine::authored("found format version "),
                        UserLine::number(version),
                        UserLine::authored("; refusing to purge objects or rewrite it"),
                    ]))
                    .with_hint("Use a compatible `gat` version to repair the cache first."),
                    MaintenanceErrorKind::Repository => Diagnostic::new(
                        ErrorCode::InvalidConfig,
                        "Could not load repository maintenance configuration",
                    ),
                    MaintenanceErrorKind::Lock => Diagnostic::new(
                        ErrorCode::StateUnavailable,
                        "Could not maintain Gat lock state",
                    ),
                    MaintenanceErrorKind::State => Diagnostic::new(
                        ErrorCode::StateUnavailable,
                        "Could not maintain repository state metadata",
                    ),
                    MaintenanceErrorKind::Cache => Diagnostic::new(
                        ErrorCode::CacheUnavailable,
                        "Could not maintain local cache state",
                    ),
                    MaintenanceErrorKind::Git => Diagnostic::new(
                        ErrorCode::GitOperationFailed,
                        "Could not maintain Git integration",
                    ),
                };
                Self::with_source(diagnostic, err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden_but_retained;

    /// A maintenance failure's physical source (here the Git open error,
    /// which names the repository path) stays technical.
    #[test]
    fn maintenance_failure_hides_its_source_text_but_retains_it() {
        const SENTINEL: &str = "SENTINEL-maintenance-git-root-41d2";
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join(SENTINEL);
        std::fs::create_dir_all(&root).unwrap();
        let error = ::test_support::repository(&root)
            .maintenance()
            .repair_git()
            .unwrap_err();
        assert_eq!(error.kind(), MaintenanceErrorKind::Git);

        let failure = Failure::from(SystemError::Maintenance(error));
        assert_eq!(failure.diagnostic().code(), ErrorCode::GitOperationFailed);
        assert_sentinel_hidden_but_retained(&failure, SENTINEL);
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

        let error = repo.maintenance().clean_cache(false, true).unwrap_err();
        assert_eq!(
            error.kind(),
            MaintenanceErrorKind::UnsupportedCacheSchema { version: 999 }
        );
        let failure = Failure::from(SystemError::Maintenance(error));
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::StateIncompatible);
        assert_eq!(
            diagnostic.summary(),
            "Gat's local cache uses an unsupported format version"
        );
        assert!(diagnostic.detail().unwrap().contains("999"));
        assert_sentinel_hidden_but_retained(&failure, TECHNICAL);
    }
}
