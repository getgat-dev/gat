//! Authored summaries of non-fatal problems observed while a command otherwise
//! continued (repair's per-object failures, `gat system inspect`'s per-domain
//! findings, ...) -- the non-fatal counterpart of the `Failure` mappings.
//!
//! Each `*_problem` function takes a typed reason or error and authors its
//! text itself, rather than accepting a caller-chosen string, so no call site
//! can smuggle `err.to_string()` into a report.

use crate::presentation::UserLine;
use gat_command::{CandidateInvalidReason, DbUnreadableReason, LiveLockInvalidReason};

/// Authors the CLI-facing summary for [`DbUnreadableReason`]. State and
/// cache databases share these reasons, so the caller names the database.
#[must_use]
pub fn db_unreadable_problem(reason: &DbUnreadableReason) -> UserLine {
    match reason {
        DbUnreadableReason::NotARegularFile => {
            UserLine::authored("the metadata path is not a regular file")
        }
        DbUnreadableReason::OpenFailed(_) => UserLine::authored("could not open the metadata file"),
        DbUnreadableReason::SchemaVersionUnreadable(_) => {
            UserLine::authored("could not read the metadata format version")
        }
        DbUnreadableReason::IntegrityCheckFailed(_) => UserLine::authored("integrity check failed"),
        DbUnreadableReason::IntegrityCheckUnrunnable(_) => {
            UserLine::authored("integrity check could not be run")
        }
        DbUnreadableReason::NotInitialized { version } => UserLine::compose([
            UserLine::authored("metadata format version "),
            UserLine::number(*version),
            UserLine::authored(" is not initialized by this build"),
        ]),
    }
}

/// Authors the CLI-facing summary for [`LiveLockInvalidReason`].
#[must_use]
pub fn live_lock_invalid_problem(reason: &LiveLockInvalidReason) -> UserLine {
    match reason {
        LiveLockInvalidReason::LoadFailed(_) => UserLine::authored("could not load the live lock"),
        LiveLockInvalidReason::NeitherFileNorShardTree => {
            UserLine::authored("live gat.lock path is neither a file nor a shard tree")
        }
    }
}

/// Authors the CLI-facing summary for an undecodable transaction record.
#[must_use]
pub fn transaction_malformed_problem() -> UserLine {
    UserLine::authored("malformed transaction record")
}

/// Authors the CLI-facing summary for [`CandidateInvalidReason`].
#[must_use]
pub fn candidate_invalid_problem(reason: &CandidateInvalidReason) -> UserLine {
    match reason {
        CandidateInvalidReason::Missing => UserLine::authored("missing"),
        CandidateInvalidReason::ShapeMismatch => UserLine::authored("shape mismatch"),
        CandidateInvalidReason::LoadFailed(_) => UserLine::authored("invalid"),
        CandidateInvalidReason::ShapeUnreadable(_) => UserLine::authored("unreadable"),
    }
}

pub(crate) fn cache_write_hint(kind: gat_engine::FilesystemFailureKind) -> UserLine {
    UserLine::authored(match kind {
        gat_engine::FilesystemFailureKind::PermissionDenied => {
            "Check write permissions on the cache directory before retrying."
        }
        gat_engine::FilesystemFailureKind::StorageExhausted => {
            "Free up space on the volume holding the cache before retrying."
        }
        gat_engine::FilesystemFailureKind::Unavailable => {
            "Check the cache directory, write permissions and free space before retrying."
        }
    })
}

/// A local write failure needs attention even when other paths need a new source.
pub(crate) fn repair_cache_hint(failures: &[gat_command::RepairFailure]) -> Option<UserLine> {
    failures
        .iter()
        .find_map(|failure| match failure.error.as_ref() {
            gat_command::RepairError::DataPlane(gat_engine::ReceiveError::Cache(error)) => {
                Some(cache_write_hint(error.kind))
            }
            _ => None,
        })
}

/// Suggest another source once per report, only for a remote-side failure.
pub(crate) fn repair_source_hint(failures: &[gat_command::RepairFailure]) -> Option<UserLine> {
    use gat_command::RepairError;
    let remote = failures.iter().any(|failure| match failure.error.as_ref() {
        RepairError::DataPlane(error) => error.is_remote(),
        RepairError::MissingRemoteConfig(_) | RepairError::UnknownRemoteOverride(_) => true,
    });
    remote.then(|| {
        UserLine::compose([
            UserLine::run_hint("gat remote list -o", " to check sources. Use "),
            UserLine::command("gat fetch --remote <name>"),
            UserLine::authored(" with a source that has a clean copy before retrying."),
        ])
    })
}

/// Describes a repair failure in the words of the fatal failure for the same
/// error. A remote that could not be opened also names the cause.
#[must_use]
pub fn repair_problem(err: &gat_command::RepairError) -> UserLine {
    use gat_command::RepairError;
    let source = match err {
        RepairError::UnknownRemoteOverride(_) => {
            return "The `--remote` override does not name a configured remote".into();
        }
        RepairError::MissingRemoteConfig(_) => return "No remote selected for this path".into(),
        RepairError::DataPlane(source) => source,
    };
    let failure = super::commands::transfer::receive_failure(source);
    let diagnostic = failure.diagnostic();
    let summary = diagnostic.summary_line().clone();
    match (source, diagnostic.detail_lines()) {
        (gat_engine::ReceiveError::RemoteOpen { .. }, [cause, ..]) => {
            UserLine::compose([summary, UserLine::authored(": "), cause.clone()])
        }
        _ => summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_command::RepairError;
    use std::sync::Arc;

    #[test]
    fn cancelled_repair_does_not_suggest_changing_remotes() {
        let cancelled = gat_command::RepairFailure {
            path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
            oid: gat_core::oid::Oid::from_bytes([1; 32]),
            error: Arc::new(RepairError::DataPlane(gat_engine::ReceiveError::Cancelled)),
        };
        assert!(repair_source_hint(&[cancelled]).is_none());
    }

    #[test]
    fn integrity_problem_keeps_database_text_out_of_the_summary() {
        let sentinel = "SQLITE_INTERNAL_SENTINEL /private/database/path";
        let source = gat_engine::DbIntegrityFailure::for_test(sentinel.to_owned());
        let problem = super::db_unreadable_problem(
            &gat_command::DbUnreadableReason::IntegrityCheckFailed(source),
        );
        assert_eq!(problem.as_str(), "integrity check failed");
    }

    /// The easiest way to construct a cancelled (never-panicked)
    /// `JoinError` synchronously in a unit test.
    fn cancelled_join_error() -> tokio::task::JoinError {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        rt.block_on(async {
            let handle = tokio::spawn(std::future::pending::<()>());
            handle.abort();
            handle.await.expect_err("aborted task yields a JoinError")
        })
    }

    /// The wrapped task error never contributes to the visible summary.
    #[test]
    fn task_failed_summary_never_renders_the_underlying_join_error_text() {
        let err = RepairError::DataPlane(gat_engine::ReceiveError::TaskFailed {
            path: gat_core::lexical_path::GatPath::parse_canonical("secret.bin").unwrap(),
            source: cancelled_join_error(),
        });
        let problem = repair_problem(&err);
        let summary = problem.as_str();
        assert!(!summary.contains("JoinError"));
        assert!(!summary.contains("cancelled"));
        assert_eq!(
            summary,
            "The download task for this object did not complete normally"
        );
    }

    /// The remote name and safe failure class are visible. The backend
    /// message planted in the source stays private.
    #[test]
    fn remote_read_summary_hides_the_backend_text() {
        const SENTINEL: &str = "SENTINEL-repair-backend-text";
        let problem = repair_problem(&RepairError::DataPlane(
            gat_engine::ReceiveError::RemoteRead {
                kind: gat_engine::ReceiveRemoteFailureKind::Unavailable,
                remote_name: "origin".into(),
                route: None,
                path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
                source: Box::new(std::io::Error::other(SENTINEL)),
            },
        ));
        assert_eq!(problem.as_str(), "Could not reach remote `origin`");
    }

    #[test]
    fn remote_open_summary_names_the_remote_and_the_cause() {
        let problem = repair_problem(&RepairError::DataPlane(
            gat_engine::ReceiveError::RemoteOpen {
                remote_name: "origin".into(),
                route: None,
                path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
                source: gat_engine::test_support::remote_session_error_for_test(
                    "unsupported://host/path?token=SECRET",
                ),
            },
        ));
        assert_eq!(
            problem.as_str(),
            "Could not open remote `origin`: Unsupported remote scheme."
        );
    }

    /// A hash mismatch's summary names the problem without echoing either
    /// hash; the paths and object ids are appended by the caller from typed
    /// fields.
    #[test]
    fn hash_mismatch_summary_never_renders_the_raw_expected_actual_hashes() {
        let expected = gat_core::oid::Oid::from_bytes([1; 32]);
        let actual = gat_core::oid::Oid::from_bytes([2; 32]);
        let err = RepairError::DataPlane(gat_engine::ReceiveError::HashMismatch {
            path: gat_core::lexical_path::GatPath::parse_canonical("secret.bin").unwrap(),
            expected,
            actual,
        });
        let problem = repair_problem(&err);
        let summary = problem.as_str();
        assert!(!summary.contains(&expected.to_string()));
        assert!(!summary.contains(&actual.to_string()));
    }
}
