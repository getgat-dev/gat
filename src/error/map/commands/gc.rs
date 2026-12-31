//! `Failure` mapping for `gat_command::GcError`.

use super::super::super::{Diagnostic, Failure};
use super::super::remote::{remote_open_diagnostic, with_remote_cause};
use crate::presentation::UserLine;
use gat_command::{GcError, GcFailureKind, GcRepositoryFailureKind, GcRepositoryIssue};
use gat_engine::WorktreeLockFailure;

/// Authors one safe, single-line CLI problem statement for a
/// repository's failure reason -- explicitly matched so that adding a new
/// [`GcRepositoryFailureKind`] variant forces a decision here rather than
/// silently falling back to the typed reason's own `Display` (which is
/// developer-facing abstraction text, not presentation).
const fn repository_problem(kind: GcRepositoryFailureKind) -> &'static str {
    match kind {
        GcRepositoryFailureKind::InvalidLocation => "it is not a valid Git location",
        GcRepositoryFailureKind::Unavailable => "it could not be opened or cloned",
        GcRepositoryFailureKind::ShallowHistory => {
            "its shallow history could not provide a complete keep set"
        }
        GcRepositoryFailureKind::Inspection => "it could not be inspected for reachability",
    }
}

/// Renders one repository issue as exactly one safe detail line:
/// `repository` is converted from its domain identity (a path or redacted
/// URL) to a display-safe single-line `UserLine`, `reason` contributes
/// only its authored problem text (never its own `Display`/source
/// chain), so a repository identity containing a literal newline or
/// forged `hint:`/`error:` prefix can never manufacture an extra
/// rendered line.
fn repository_detail_line(issue: &GcRepositoryIssue) -> UserLine {
    UserLine::compose([
        UserLine::git_location(issue.location()),
        UserLine::authored(": "),
        UserLine::authored(repository_problem(issue.kind())),
    ])
}

fn confirmed_deletions(count: usize) -> UserLine {
    UserLine::compose([
        UserLine::counted(count, "remote object deletion", "remote object deletions"),
        UserLine::authored(" confirmed."),
    ])
}

// Parallel cache traversal cannot report exact counts after an interruption.
const LOCAL_SWEEP_WARNING: &str = "Some cached objects may already have been deleted.";

impl From<GcError> for Failure {
    fn from(err: GcError) -> Self {
        match err {
            GcError::Config(source) => (*source).into(),
            GcError::Snapshot(source) => source.into(),
            GcError::WorktreeLock(error) => match error.source {
                WorktreeLockFailure::Working(source) => Self::from(*source),
                WorktreeLockFailure::Index(source) => source.into(),
            }
            .map_diagnostic(|diagnostic| {
                diagnostic.with_detail(UserLine::compose([
                    UserLine::authored("Found in the worktree "),
                    UserLine::path(&error.root),
                    UserLine::authored("."),
                ]))
            }),
            GcError::RemoteCatalog(source) => source.into(),
            GcError::History(source) => source.into(),
            GcError::Lock(source) => source.into(),
            GcError::Cancelled => {
                Self::new(super::super::cancelled("Garbage collection cancelled"))
            }
            GcError::LocalSweepCancelled => Self::new(super::super::cancelled("Local garbage collection cancelled")
                    .with_detail(LOCAL_SWEEP_WARNING)),
            GcError::RemoteSweepCancelled { confirmed } => Self::new(super::super::cancelled("Remote garbage collection cancelled")
                    .with_detail(confirmed_deletions(confirmed))),
            GcError::RemoteOpen(ref source) => match source {
                gat_engine::RemoteSessionError::Identity(identity) => (*identity).into(),
                gat_engine::RemoteSessionError::Open { source } => {
                    let diagnostic = remote_open_diagnostic(source.kind(), source.template());
                    Self::new(diagnostic)
                }
            },
            GcError::RemoteDeletionRequiresUnsafe { name } => Self::new(Diagnostic::new(
                    "Deleting remote objects requires `--unsafe`",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_hint(
                    "Preview the same remote and history with `--dry-run`. Supply `--repository` for every other \
                     repository that shares this storage.",
                )),
            GcError::Failure(ref failure) => {
                let diagnostic = match failure.kind() {
                    GcFailureKind::CachePreview(kind) => super::super::filesystem_diagnostic(
                        kind,
                        "Could not inspect the local object cache during garbage collection",
                    ),
                    GcFailureKind::CacheSweep(kind) => super::super::filesystem_diagnostic(
                        kind,
                        "Could not update the local object cache during garbage collection",
                    ).with_detail(LOCAL_SWEEP_WARNING),
                    GcFailureKind::CacheInUse => super::super::cache_in_use_diagnostic(),
                    GcFailureKind::CacheLock(kind) => super::super::filesystem_diagnostic(
                        kind,
                        "Could not lock the local object cache for garbage collection",
                    )
                    .with_detail("No cached objects were deleted.")
                    .with_hint(super::super::problem::cache_write_hint(kind)),
                    GcFailureKind::RemoteListing(class) => with_remote_cause(
                        Diagnostic::new(
                            "Could not list remote objects during garbage collection",
                        ),
                        class,
                    ),
                    GcFailureKind::RemoteSweep { confirmed, unconfirmed_batch, class } => with_remote_cause(
                        Diagnostic::new(
                            "Could not finish deleting remote objects",
                        ),
                        class,
                    )
                    .with_detail(confirmed_deletions(confirmed))
                    .with_detail(if unconfirmed_batch {
                        "Additional deletions may have completed in an unconfirmed batch."
                    } else {
                        "Gat stopped at the first failed deletion. Later objects were left untouched."
                    }),
                };
                Self::new(match failure.remote() {
                    Some(name) => diagnostic.with_subject(UserLine::identifier(name.as_str())),
                    None => diagnostic,
                })
            }
            GcError::IncompleteKeepSet { scope, ref issues } => {
                let diagnostic = Diagnostic::new(
                    UserLine::compose([
                        UserLine::authored("Cannot delete objects from the "),
                        UserLine::authored(scope),
                        UserLine::authored(": "),
                        UserLine::counted(
                            issues.len(),
                            "additional repository",
                            "additional repositories",
                        ),
                        UserLine::authored(" could not be inspected"),
                    ]),
                )
                .with_hint(
                    "Check each repository location and its history. Repeat with `--dry-run` to \
                     review uncertain objects before deleting anything.",
                );
                let diagnostic = issues
                    .iter()
                    .map(repository_detail_line)
                    .fold(diagnostic, Diagnostic::with_detail);
                Self::new(diagnostic)
            }
            GcError::ShallowHistory { scope } => Self::new(Diagnostic::new(
                    UserLine::compose([
                        UserLine::authored("Cannot delete objects from the "),
                        UserLine::authored(scope),
                        UserLine::authored(": this repository is a shallow clone"),
                    ]),
                )
                .with_detail(
                    "Earlier commits are unavailable. They may still reference these objects.",
                )
                .with_hint(UserLine::compose([
                    UserLine::authored("Fetch the full history with "),
                    UserLine::command("git fetch --unshallow"),
                    UserLine::authored(" and repeat with `--dry-run` to review the result."),
                ]))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::map::assert_sentinel_hidden;
    use std::io;

    #[test]
    fn a_malformed_lock_in_another_worktree_names_that_worktree() {
        let tmp = ::test_support::git_repo_with_initial_commit();
        let parent = tempfile::tempdir().unwrap();
        let linked = parent.path().join("linked");
        tmp.git(&["worktree", "add", "-q", linked.to_str().unwrap()]);
        std::fs::write(linked.join("gat.lock"), "invalid\n").unwrap();
        let repo = ::test_support::repository(tmp.path());
        let failure = || {
            let error = repo
                .garbage_collect(
                    &gat_engine::GcOptions {
                        dry_run: true,
                        unsafe_override: false,
                        remote: None,
                        repositories: &[],
                        history: None,
                    },
                    &gat_core::progress::NoopProgress,
                )
                .unwrap_err();
            Failure::from(error)
        };
        let working = failure();
        assert_eq!(working.diagnostic().summary(), "gat.lock is corrupted");
        assert!(working.diagnostic().detail().unwrap().contains("linked"));

        test_support_git::run_git(&linked, &["add", "gat.lock"]);
        std::fs::remove_file(linked.join("gat.lock")).unwrap();
        let staged = failure();
        assert_ne!(
            staged.diagnostic().summary(),
            working.diagnostic().summary()
        );
        assert!(staged.diagnostic().detail().unwrap().contains("linked"));
    }

    #[test]
    fn gc_identifies_unresolved_remote_and_revision_in_dry_runs() {
        use gat_core::history::{HistoryRequest, HistoryRoot, HistorySelection};
        let tmp = ::test_support::git_repo_with_initial_commit();
        let repo = ::test_support::repository(tmp.path());
        for (remote, history, summary, name) in [
            (
                Some("absent-remote".into()),
                HistoryRequest::CommandDefault,
                "Unknown remote",
                "absent-remote",
            ),
            (
                None,
                HistoryRequest::Selected(HistorySelection::new(
                    vec![HistoryRoot::Revision("absent-revision".into())],
                    gat_core::history::HistoryTraversal::Ancestors { per_root: None },
                )),
                "Could not resolve that revision",
                "absent-revision",
            ),
        ] {
            let request = gat_command::GcRequest {
                dry_run: true,
                unsafe_override: false,
                remote,
                repositories: Vec::new(),
                history,
            };
            let error =
                gat_command::gc(&repo, request, &gat_core::progress::NoopProgress).unwrap_err();
            let failure = Failure::from(error);
            assert_eq!(failure.diagnostic().summary(), summary);
            assert_eq!(failure.diagnostic().subject(), Some(name));
            assert!(!failure.diagnostic().hints().is_empty());
        }
    }

    #[test]
    fn partial_sweep_reports_confirmed_count_without_leaking_the_source() {
        for unconfirmed_batch in [false, true] {
            let error = gat_engine::test_support::gc_sweep_failure(
                17,
                unconfirmed_batch,
                io::Error::other("SENTINEL_SECRET"),
            );
            let failure: Failure = error.into();
            let diagnostic = failure.diagnostic();
            let detail = diagnostic.detail().unwrap();
            assert!(detail.contains("The remote denied access."));
            assert!(detail.contains("17 remote object deletions confirmed"));
            assert_eq!(
                detail.contains("Additional deletions may have completed"),
                unconfirmed_batch
            );
            assert_eq!(
                detail.contains("Later objects were left untouched"),
                !unconfirmed_batch
            );
            assert!(!detail.contains("SENTINEL_SECRET"));
            assert!(!diagnostic.summary().contains("SENTINEL_SECRET"));
        }
    }

    #[test]
    fn a_failed_collection_of_a_remote_names_it() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let tmp = ::test_support::git_repo_with_initial_commit();
        let repo = ::test_support::repository(tmp.path());
        let storage = ::test_support::git_repo_with_initial_commit();
        ::test_support::remote_add_with_default(&repo, "origin", storage.file_remote_url())
            .unwrap();
        // The directory that holds the objects cannot be listed.
        std::fs::write(storage.path().join("blake3"), "").unwrap();
        let request = gat_command::GcRequest {
            dry_run: true,
            unsafe_override: false,
            remote: Some("origin".into()),
            repositories: Vec::new(),
            history: gat_core::history::HistoryRequest::CommandDefault,
        };
        let error = gat_command::gc(&repo, request, &gat_core::progress::NoopProgress).unwrap_err();
        assert!(matches!(
            &error,
            GcError::Failure(failure)
                if matches!(failure.kind(), GcFailureKind::RemoteListing(_))
        ));
        assert_eq!(Failure::from(error).diagnostic().subject(), Some("origin"));
    }

    #[test]
    fn only_a_destructive_local_sweep_warns_about_possible_deletions() {
        for (error, warning) in [
            (GcError::Cancelled, None),
            (GcError::LocalSweepCancelled, Some(LOCAL_SWEEP_WARNING)),
        ] {
            let failure = Failure::from(error);
            let diagnostic = failure.diagnostic();
            assert!(diagnostic.interrupted());
            assert_eq!(diagnostic.detail().as_deref(), warning);
        }
    }

    #[test]
    fn cancelled_remote_sweep_keeps_confirmed_deletions_and_interruption_status() {
        let failure = Failure::from(GcError::RemoteSweepCancelled { confirmed: 1 });
        let diagnostic = failure.diagnostic();
        assert!(diagnostic.interrupted());
        assert_eq!(
            diagnostic.detail().unwrap(),
            "1 remote object deletion confirmed."
        );
    }

    #[test]
    fn incomplete_keep_set_names_the_repository_without_its_technical_cause() {
        let sentinel = "SENTINEL_REPOSITORY_INSPECTION_FAILURE";
        let failure = Failure::from(GcError::IncompleteKeepSet {
            scope: "local shared-cache",
            issues: vec![gat_engine::test_support::repository_issue(
                "peer".into(),
                GcRepositoryFailureKind::Inspection,
                io::Error::other(sentinel),
            )],
        });
        assert_sentinel_hidden(&failure, sentinel);
        assert_eq!(
            failure.diagnostic().detail().as_deref(),
            Some("peer: it could not be inspected for reachability")
        );
    }
}
