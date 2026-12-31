//! `Failure` mapping for [`gat_engine::DesiredRevisionError`].

use super::super::{Diagnostic, Failure};
use super::repository::repository_access_diagnostic;
use gat_engine::DesiredRevisionError;

/// Next step after an optimistic-concurrency check observed a newer state.
pub(super) const RERUN_HINT: &str = "Run the command again to observe the current state.";

pub(super) fn desired_state_changed_diagnostic() -> Diagnostic {
    Diagnostic::new("The desired state (gat.lock) changed during this operation")
        .with_hint(RERUN_HINT)
}

impl From<DesiredRevisionError> for Failure {
    fn from(err: DesiredRevisionError) -> Self {
        match err {
            DesiredRevisionError::Access(source) => {
                Self::new(repository_access_diagnostic(source.kind()))
            }
            DesiredRevisionError::Stale(_) => Self::new(desired_state_changed_diagnostic()),
            DesiredRevisionError::Configuration(source) => (*source).into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_engine::StaleDesiredRevisionError;
    use gat_engine::{RepositoryAccessError, RepositoryAccessFailureKind};

    #[test]
    fn desired_revision_lock_failure_hides_physical_paths() {
        const SENTINEL: &str = "sentinel-private-sync-lock";
        let err = DesiredRevisionError::Access(RepositoryAccessError::for_test(
            RepositoryAccessFailureKind::RepositoryLocked,
            std::io::Error::other(SENTINEL),
        ));

        let failure = Failure::from(err);
        assert_eq!(
            failure.diagnostic().summary(),
            "Another Gat process is modifying this repository"
        );
        let rendered = format!(
            "{}{}{:?}",
            failure.diagnostic().summary(),
            failure.diagnostic().detail().unwrap_or_default(),
            failure.diagnostic().hints()
        );
        assert!(!rendered.contains(SENTINEL));
    }

    #[test]
    fn stale_desired_revision_keeps_its_conflict_diagnostic() {
        let failure = Failure::from(DesiredRevisionError::Stale(StaleDesiredRevisionError));

        assert_eq!(
            failure.diagnostic().summary(),
            "The desired state (gat.lock) changed during this operation"
        );
        assert_eq!(
            failure.diagnostic().hints(),
            ["Run the command again to observe the current state."]
        );
    }
}
