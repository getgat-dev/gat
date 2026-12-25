//! The constructors through which the rest of the crate builds a
//! [`super::super::UserProblem`] -- `UserProblem::new`/`with_source` are
//! `pub(in crate::error)`, so output renderers go through the semantic
//! constructors below instead. This mirrors the `Diagnostic`/`Failure`
//! boundary rule for the non-fatal counterpart: presentation text is
//! authored at one reviewable seam, not scattered across every place a
//! non-fatal finding is discovered.
//!
//! Each `*_problem` function below takes a typed reason (or a concrete
//! `#[source]`-bearing error) and authors the summary text itself, rather
//! than accepting an arbitrary caller-chosen string -- this makes it
//! impossible for a call site to smuggle `err.to_string()` (or any other
//! low-level text) into a rendered `UserProblem::summary()`.

use super::super::UserProblem;
use crate::presentation::UserLine;
use gat_command::{
    CandidateInvalidReason, DbUnreadableReason, LiveLockInvalidReason, TransactionMalformedReason,
};
use std::sync::Arc;

/// Authors the CLI-facing summary for [`DbUnreadableReason`], retaining
/// the engine's opaque diagnostic as a private technical source. State and
/// cache databases share these reasons, so the caller names the database.
#[must_use]
pub fn db_unreadable_problem(reason: DbUnreadableReason) -> UserProblem {
    match reason {
        DbUnreadableReason::NotARegularFile => {
            UserProblem::new("the metadata path is not a regular file")
        }
        DbUnreadableReason::OpenFailed(err) => {
            UserProblem::with_source("could not open the metadata file", err)
        }
        DbUnreadableReason::SchemaVersionUnreadable(err) => {
            UserProblem::with_source("could not read the metadata format version", err)
        }
        DbUnreadableReason::IntegrityCheckFailed(source) => {
            UserProblem::with_source("integrity check failed", source)
        }
        DbUnreadableReason::IntegrityCheckUnrunnable(err) => {
            UserProblem::with_source("integrity check could not be run", err)
        }
        DbUnreadableReason::NotInitialized { version } => UserProblem::new(UserLine::compose([
            UserLine::authored("metadata format version "),
            UserLine::number(version),
            UserLine::authored(" is not initialized by this build"),
        ])),
    }
}

/// Authors the CLI-facing summary for [`LiveLockInvalidReason`].
#[must_use]
pub fn live_lock_invalid_problem(reason: LiveLockInvalidReason) -> UserProblem {
    match reason {
        LiveLockInvalidReason::LoadFailed(err) => {
            UserProblem::with_source("could not load the live lock", err)
        }
        LiveLockInvalidReason::NeitherFileNorShardTree => {
            UserProblem::new("live gat.lock path is neither a file nor a shard tree")
        }
    }
}

/// Authors the CLI-facing summary for [`TransactionMalformedReason`].
#[must_use]
pub fn transaction_malformed_problem(reason: TransactionMalformedReason) -> UserProblem {
    match reason {
        TransactionMalformedReason::RecordDecodeFailed(err) => {
            UserProblem::with_source("malformed transaction record", err)
        }
        TransactionMalformedReason::UnrecognizedPhase => {
            UserProblem::new("unrecognized transaction phase")
        }
        TransactionMalformedReason::IdMismatch => {
            UserProblem::new("recorded transaction id does not match directory")
        }
        TransactionMalformedReason::MetadataOutsideScratchLayout => {
            UserProblem::new("transaction metadata points outside its expected scratch layout")
        }
    }
}

/// Authors the CLI-facing summary for [`CandidateInvalidReason`].
#[must_use]
pub fn candidate_invalid_problem(reason: CandidateInvalidReason) -> UserProblem {
    match reason {
        CandidateInvalidReason::Missing => UserProblem::new("missing"),
        CandidateInvalidReason::ShapeMismatch => UserProblem::new("shape mismatch"),
        CandidateInvalidReason::LoadFailed(err) => UserProblem::with_source("invalid", err),
        CandidateInvalidReason::ShapeUnreadable(err) => UserProblem::with_source("unreadable", err),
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

/// Describe a repair failure using the configured remote name when available.
/// Keep backend error text and endpoints in the private technical source.
#[must_use]
pub fn repair_problem(err: Arc<gat_command::RepairError>) -> UserProblem {
    use gat_command::RepairError;
    use gat_engine::{ReceiveError, ReceiveRemoteFailureKind};
    let summary: UserLine = match err.as_ref() {
        RepairError::UnknownRemoteOverride(_) => {
            "the `--remote` override does not name a configured remote".into()
        }
        RepairError::MissingRemoteConfig(_) => "no remote selected for this path".into(),
        RepairError::DataPlane(source) => match source {
            ReceiveError::Identity(_) => "remote or route belongs to another operation".into(),
            ReceiveError::Cancelled => "repair cancelled".into(),
            ReceiveError::RemoteOpen {
                remote_name,
                source,
                ..
            } => UserLine::compose([
                UserLine::authored("remote "),
                UserLine::identifier(remote_name).inline(),
                UserLine::authored(": "),
                UserLine::authored(super::remote::remote_open_clause(source.kind())),
            ]),
            ReceiveError::RemoteRead {
                remote_name, kind, ..
            } => {
                let reason = match kind {
                    ReceiveRemoteFailureKind::PermissionDenied => "read access denied by remote ",
                    ReceiveRemoteFailureKind::NotFound => "object missing from remote ",
                    ReceiveRemoteFailureKind::Unavailable => "could not reach remote ",
                    ReceiveRemoteFailureKind::OperationFailed => {
                        "could not read the object from remote "
                    }
                };
                UserLine::compose([
                    UserLine::authored(reason),
                    UserLine::identifier(remote_name).inline(),
                ])
            }
            ReceiveError::Cache(_) => "the re-fetched object could not be cached".into(),
            ReceiveError::HashMismatch { .. } => {
                "the re-fetched object's content did not match its expected hash".into()
            }
            ReceiveError::TaskFailed { .. } => "the repair task did not complete normally".into(),
        },
    };
    UserProblem::with_source(summary, err)
}

/// Test-only escape hatch for `output::rows`'s own `RowDetail` tests,
/// which need a source-bearing `UserProblem` fixture without duplicating
/// a `*_problem` reason enum solely for that purpose.
#[cfg(test)]
pub(crate) fn with_source_for_test(
    summary: impl Into<UserLine>,
    source: impl std::error::Error + Send + Sync + 'static,
) -> UserProblem {
    UserProblem::with_source(summary, source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_command::RepairError;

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
            gat_command::DbUnreadableReason::IntegrityCheckFailed(source),
        );
        assert_eq!(problem.summary(), "integrity check failed");
        let retained = problem
            .technical_source()
            .unwrap()
            .downcast_ref::<gat_engine::DbIntegrityFailure>()
            .expect("retain the engine's opaque diagnostic");
        assert_eq!(retained.to_string(), sentinel);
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
        let err = Arc::new(RepairError::DataPlane(
            gat_engine::ReceiveError::TaskFailed {
                path: gat_core::lexical_path::GatPath::parse_canonical("secret.bin").unwrap(),
                source: cancelled_join_error(),
            },
        ));
        let problem = repair_problem(err);
        let summary = problem.summary();
        assert!(!summary.contains("JoinError"));
        assert!(!summary.contains("cancelled"));
        assert_eq!(summary, "the repair task did not complete normally");
    }

    /// The remote name and safe failure class are visible. The backend
    /// message planted in the source stays private.
    #[test]
    fn remote_read_summary_hides_the_backend_text_but_retains_it() {
        const SENTINEL: &str = "SENTINEL-repair-backend-text";
        let problem = repair_problem(Arc::new(RepairError::DataPlane(
            gat_engine::ReceiveError::RemoteRead {
                kind: gat_engine::ReceiveRemoteFailureKind::Unavailable,
                remote_name: "origin".into(),
                route: None,
                path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
                source: Box::new(std::io::Error::other(SENTINEL)),
            },
        )));
        assert_eq!(problem.summary(), "could not reach remote `origin`");
        let technical: &(dyn std::error::Error + 'static) = problem
            .technical_source()
            .expect("repair problems retain their source");
        assert!(
            std::iter::successors(Some(technical), |error| error.source())
                .any(|error| error.to_string().contains(SENTINEL))
        );
    }

    /// A hash mismatch's summary names the problem without echoing either
    /// hash; the paths and object ids are appended by the caller from typed
    /// fields.
    #[test]
    fn hash_mismatch_summary_never_renders_the_raw_expected_actual_hashes() {
        let expected = gat_core::oid::Oid::from_bytes([1; 32]);
        let actual = gat_core::oid::Oid::from_bytes([2; 32]);
        let err = Arc::new(RepairError::DataPlane(
            gat_engine::ReceiveError::HashMismatch {
                path: gat_core::lexical_path::GatPath::parse_canonical("secret.bin").unwrap(),
                expected,
                actual,
            },
        ));
        let problem = repair_problem(err);
        let summary = problem.summary();
        assert!(!summary.contains(&expected.to_string()));
        assert!(!summary.contains(&actual.to_string()));
    }

    /// The complete typed `RepairError` is retained as the problem's
    /// private technical source, not just discarded -- mirrors the same
    /// source-retention contract `Failure::with_source` gives the
    /// fatal path.
    #[test]
    fn repair_problem_retains_the_complete_repair_error_as_source() {
        let err = Arc::new(RepairError::DataPlane(
            gat_engine::ReceiveError::HashMismatch {
                path: gat_core::lexical_path::GatPath::parse_canonical("file.bin").unwrap(),
                expected: gat_core::oid::Oid::from_bytes([1; 32]),
                actual: gat_core::oid::Oid::from_bytes([2; 32]),
            },
        ));
        let problem = repair_problem(err);
        let retained = problem
            .technical_source()
            .expect("hash mismatch retains a technical source");
        assert!(retained.downcast_ref::<Arc<RepairError>>().is_some());
    }
}
