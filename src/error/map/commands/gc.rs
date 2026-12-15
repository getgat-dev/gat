//! `Failure` mapping for `gat_command::GcError`.

use super::super::super::{Diagnostic, ErrorCode, Failure};
use super::super::remote::remote_open_diagnostic;
use crate::presentation::UserLine;
use gat_command::{
    GcEngineError, GcError, GcFailureKind, GcRepositoryFailureKind, GcRepositoryIssue,
};

/// Authors one safe, single-line CLI problem statement for a
/// repository's failure reason -- explicitly matched so that adding a new
/// [`GcRepositoryFailureKind`] variant forces a decision here rather than
/// silently falling back to the typed reason's own `Display` (which is
/// developer-facing abstraction text, not presentation).
const fn repository_problem(kind: GcRepositoryFailureKind) -> &'static str {
    match kind {
        GcRepositoryFailureKind::InvalidLocation => "it is not a valid Git location",
        GcRepositoryFailureKind::CloneFailed => "it could not be cloned",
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
        UserLine::redacted_url(&crate::redaction::RedactedUrl::render(
            issue.location().as_location_str(),
        )),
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
        let GcError::Engine(engine) = err;
        match engine {
            GcEngineError::Repository(source) => source.into(),
            GcEngineError::RemoteCatalog(source) => source.into(),
            GcEngineError::History(source) => source.into(),
            GcEngineError::Lock(source) => source.into(),
            GcEngineError::Cancelled => {
                Self::expected(super::super::cancelled("Garbage collection cancelled"))
            }
            GcEngineError::LocalSweepCancelled => Self::expected(
                super::super::cancelled("Local garbage collection cancelled")
                    .with_detail(LOCAL_SWEEP_WARNING),
            ),
            GcEngineError::RemoteSweepCancelled { confirmed } => Self::expected(
                super::super::cancelled("Remote garbage collection cancelled")
                    .with_detail(confirmed_deletions(confirmed)),
            ),
            GcEngineError::RemoteOpen(ref source) => match source {
                gat_engine::RemoteSessionError::Identity(identity) => (*identity).into(),
                gat_engine::RemoteSessionError::Open { source } => {
                    let diagnostic = remote_open_diagnostic(source.kind(), source.template());
                    Self::with_source(diagnostic, GcError::Engine(engine))
                }
            },
            GcEngineError::RemoteDeletionRequiresUnsafe { name } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
                    "Deleting objects requires `--unsafe` for remote",
                )
                .with_subject(UserLine::identifier(name.as_str()))
                .with_hint(
                    "Preview the same remote and history with `--dry-run`. Supply `--repository` for every other \
                     repository that shares this storage.",
                ),
            ),
            GcEngineError::Failure(ref failure) => {
                let diagnostic = match failure.kind() {
                    GcFailureKind::CachePreview => Diagnostic::new(
                        ErrorCode::CacheUnavailable,
                        "Could not inspect the local object cache during garbage collection",
                    ),
                    GcFailureKind::CacheSweep => Diagnostic::new(
                        ErrorCode::CacheUnavailable,
                        "Could not update the local object cache during garbage collection",
                    ).with_detail(LOCAL_SWEEP_WARNING),
                    GcFailureKind::RemoteListing => Diagnostic::new(
                        ErrorCode::RemoteUnavailable,
                        "Could not list remote objects during garbage collection",
                    ),
                    GcFailureKind::RemoteSweep { confirmed, unconfirmed_batch } => Diagnostic::new(
                        ErrorCode::RemoteUnavailable,
                        "Could not finish deleting remote objects",
                    )
                    .with_detail(confirmed_deletions(confirmed))
                    .with_detail(if unconfirmed_batch {
                        "Additional deletions may have completed in an unconfirmed batch."
                    } else {
                        "Gat stopped at the first failed deletion. Later objects were left untouched."
                    }),
                };
                Self::with_source(diagnostic, GcError::Engine(engine))
            }
            GcEngineError::IncompleteKeepSet { scope, ref issues } => {
                let diagnostic = Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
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
                Self::with_source(diagnostic, GcError::Engine(engine))
            }
            GcEngineError::ShallowHistory { scope } => Self::expected(
                Diagnostic::new(
                    ErrorCode::InvalidArgumentValue,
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
                ])),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn gc_identifies_unresolved_remote_and_revision_in_dry_runs() {
        use gat_core::history::{HistoryRequest, HistoryRoot, HistorySelection};
        let tmp = ::test_support::git_repo_with_initial_commit();
        let repo = ::test_support::repository(tmp.path());
        for (remote, history, code, name) in [
            (
                Some("absent-remote".into()),
                HistoryRequest::CommandDefault,
                ErrorCode::RemoteNotFound,
                "absent-remote",
            ),
            (
                None,
                HistoryRequest::Selected(HistorySelection {
                    roots: vec![HistoryRoot::Revision("absent-revision".into())],
                    ..Default::default()
                }),
                ErrorCode::InvalidArgumentValue,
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
            assert_eq!(failure.diagnostic().code(), code);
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
            let failure: Failure = GcError::Engine(error).into();
            let diagnostic = failure.diagnostic();
            let detail = diagnostic.detail().unwrap();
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
            assert!(failure.technical_source().is_some());
        }
    }

    #[test]
    fn only_a_destructive_local_sweep_warns_about_possible_deletions() {
        for (error, warning) in [
            (GcEngineError::Cancelled, None),
            (
                GcEngineError::LocalSweepCancelled,
                Some(LOCAL_SWEEP_WARNING),
            ),
        ] {
            let failure = Failure::from(GcError::Engine(error));
            let diagnostic = failure.diagnostic();
            assert_eq!(diagnostic.code(), ErrorCode::Interrupted);
            assert_eq!(diagnostic.detail().as_deref(), warning);
        }
    }

    #[test]
    fn cancelled_remote_sweep_keeps_confirmed_deletions_and_interruption_status() {
        let failure = Failure::from(GcError::Engine(GcEngineError::RemoteSweepCancelled {
            confirmed: 1,
        }));
        let diagnostic = failure.diagnostic();
        assert_eq!(diagnostic.code(), ErrorCode::Interrupted);
        assert_eq!(
            diagnostic.detail().unwrap(),
            "1 remote object deletion confirmed."
        );
    }

    /// A synthetic `IncompleteKeepSet` containing a source-bearing
    /// repository issue must survive intact as `Failure::technical_source`
    /// -- not just its inner reason/source -- so the retained source
    /// chain can still be walked internally (tests/support tooling) all
    /// the way down to the original nested technical source.
    #[test]
    fn incomplete_keep_set_retains_the_complete_gc_error_as_its_technical_source() {
        let sentinel = "SENTINEL_REPOSITORY_INSPECTION_FAILURE";
        let issue = gat_engine::test_support::repository_issue(
            "peer".into(),
            GcRepositoryFailureKind::Inspection,
            io::Error::other(sentinel),
        );
        let err = GcError::Engine(GcEngineError::IncompleteKeepSet {
            scope: "local shared-cache",
            issues: vec![issue],
        });
        let failure: Failure = err.into();

        let source = failure
            .technical_source()
            .expect("IncompleteKeepSet must retain a technical source");
        let gc_err = source
            .downcast_ref::<GcError>()
            .expect("retained source must downcast to the complete GcError");
        let GcError::Engine(GcEngineError::IncompleteKeepSet { issues, .. }) = gc_err else {
            panic!("expected IncompleteKeepSet, got {gc_err:?}");
        };

        // Walk the retained source chain: GcError -> GcRepositoryIssue ->
        // technical source, confirming the
        // original nested technical source is still reachable.
        let mut chain: Vec<String> = Vec::new();
        let mut current: &(dyn std::error::Error + 'static) = &issues[0];
        loop {
            chain.push(current.to_string());
            match current.source() {
                Some(next) => current = next,
                None => break,
            }
        }
        assert!(
            chain.iter().any(|s| s.contains(sentinel)),
            "retained source chain must still reach the original nested technical source: \
             {chain:?}"
        );

        // None of the retained source text may leak into the Diagnostic.
        let diagnostic = failure.diagnostic();
        let rendered = format!(
            "{}{}",
            diagnostic.summary(),
            diagnostic.detail().unwrap_or_default()
        );
        assert!(
            !rendered.contains(sentinel),
            "diagnostic must never contain the retained technical source's text: {rendered}"
        );
        assert!(rendered.contains("peer"));
    }
}
