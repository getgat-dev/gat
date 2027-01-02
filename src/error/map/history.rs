//! `Failure` mapping for engine-owned Git history errors.

use super::super::{Diagnostic, Failure};
use crate::presentation::UserLine;
use gat_engine::{HistoryError, HistoryErrorKind};

impl From<gat_core::history::ReversedTimeWindow> for Failure {
    fn from(_: gat_core::history::ReversedTimeWindow) -> Self {
        Self::new(
            Diagnostic::new("The history start date must not be later than the end date")
                .with_hint("Use `--since` with a date at or before `--until`."),
        )
    }
}

pub(super) fn open_repository_diagnostic() -> Diagnostic {
    Diagnostic::new("Could not open the Git repository")
}

pub(super) fn unresolved_revision_diagnostic(revision: &str) -> Diagnostic {
    Diagnostic::new("Could not resolve that revision")
        .with_subject(UserLine::identifier(revision))
        .with_hint(if revision == "HEAD" {
            "Check that the current branch has at least one commit."
        } else {
            "Check the branch, tag or commit ID and try again."
        })
}

pub(super) fn invalid_lock_snapshot_diagnostic(label: &str) -> Diagnostic {
    Diagnostic::new("A persisted gat.lock is not valid")
        .with_subject(UserLine::identifier(label))
        .with_hint("Check the selected lock for corruption or incompatible formatting.")
}

impl From<HistoryError> for Failure {
    fn from(err: HistoryError) -> Self {
        match err.kind() {
            HistoryErrorKind::InvalidDate => {
                let diagnostic = Diagnostic::new("Invalid date")
                    .with_subject(UserLine::identifier(err.subject()))
                    .with_hint("Use a Git date such as `2025-01-30`.");
                Self::new(diagnostic)
            }
            HistoryErrorKind::OpenRepository => {
                let diagnostic = match err.root() {
                    Some(root) => open_repository_diagnostic().with_subject(UserLine::path(root)),
                    None => open_repository_diagnostic(),
                };
                Self::new(diagnostic)
            }
            HistoryErrorKind::RevisionResolution => {
                let diagnostic = unresolved_revision_diagnostic(err.subject());
                Self::new(diagnostic)
            }
            HistoryErrorKind::UnreadableRef => Self::new(
                Diagnostic::new("Could not read a Git reference")
                    .with_subject(UserLine::identifier(err.subject()))
                    .with_hint(UserLine::run_hint(
                        "git fsck",
                        " to check the repository. Delete the reference if you do not need it.",
                    )),
            ),
            HistoryErrorKind::UnavailableWorktree => {
                let mut diagnostic = Diagnostic::new("Gat could not verify a locked worktree");
                if let Some(path) = err.root() {
                    diagnostic = diagnostic.with_subject(UserLine::path(path));
                }
                Self::new(diagnostic.with_hint(UserLine::compose([
                    UserLine::authored("Reconnect its drive or check the worktree link with "),
                    UserLine::command("git worktree list"),
                    UserLine::authored(". If the worktree is gone for good, run "),
                    UserLine::command("git worktree unlock"),
                    UserLine::authored(" on it."),
                ])))
            }
            HistoryErrorKind::MissingObject => Self::new(
                Diagnostic::new("The selected history needs a Git object that is not available")
                    .with_subject(UserLine::oid(err.subject().to_owned()))
                    .with_hint(UserLine::compose([
                        UserLine::authored("In a partial clone, run "),
                        UserLine::command("git fetch --refetch --no-filter"),
                        UserLine::authored(" to download the complete history."),
                    ])),
            ),
            HistoryErrorKind::Traversal => Self::new(Diagnostic::new(
                "Could not read the repository's commit history",
            )),
            HistoryErrorKind::InvalidLockSnapshot => {
                let diagnostic = invalid_lock_snapshot_diagnostic(err.subject());
                Self::new(diagnostic)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history_error(repo: &gat_engine::Repository) -> HistoryError {
        *repo
            .visit_history_lock_files::<Box<dyn std::error::Error + Send + Sync>>(
                &gat_core::history::HistorySelection::conservative_default(),
                |_| Ok(()),
            )
            .unwrap_err()
            .downcast()
            .expect("a history failure")
    }

    #[test]
    fn invalid_date_names_the_input_and_an_accepted_format() {
        let input = "not-a-date-7f86916d";
        let err = gat_engine::parse_cli_date(input).unwrap_err();
        let failure = Failure::from(err);

        assert_eq!(failure.diagnostic().summary(), "Invalid date");
        assert_eq!(failure.diagnostic().subject(), Some(input));
        assert!(failure.diagnostic().hints()[0].contains("2025-01-30"));
        assert!(gat_engine::parse_cli_date("2025-01-30").is_ok());
    }

    #[test]
    fn repository_open_failure_uses_the_production_history_chain() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = ::test_support::repository(tmp.path());
        let error = history_error(&repo);
        let failure = Failure::from(error);

        assert_eq!(
            failure.diagnostic().summary(),
            "Could not open the Git repository"
        );
        assert_eq!(
            failure.diagnostic().subject(),
            Some(tmp.path().to_string_lossy().as_ref())
        );
    }

    #[test]
    fn a_ref_to_a_missing_object_is_named_without_the_technical_cause() {
        const NAME: &str = "history-dangling-ref";
        let tmp = ::test_support::git_repo_with_initial_commit();
        std::fs::write(
            tmp.path().join(".git/refs/heads").join(NAME),
            format!("{}\n", "0123456789".repeat(4)),
        )
        .unwrap();
        let repo = ::test_support::repository(tmp.path());
        let error = history_error(&repo);
        assert_eq!(error.kind(), HistoryErrorKind::UnreadableRef);
        let failure = Failure::from(error);

        assert_eq!(
            failure.diagnostic().summary(),
            "Could not read a Git reference"
        );
        assert_eq!(
            failure.diagnostic().subject(),
            Some(format!("refs/heads/{NAME}").as_str())
        );
        crate::error::map::assert_sentinel_hidden(&failure, &"0123456789".repeat(4));
    }

    #[test]
    fn a_history_object_missing_from_a_partial_clone_names_the_command_that_gets_it() {
        let tmp = ::test_support::git_repo_with_initial_commit();
        tmp.write("gat.lock", format!("{}\n", gat_core::lock::VERSION));
        tmp.commit_all("lock");
        let blob = test_support_git::GitCommand::new(tmp.path(), &["rev-parse", "HEAD:gat.lock"])
            .run()
            .stdout;
        let blob = String::from_utf8(blob).unwrap().trim().to_owned();
        std::fs::remove_file(
            tmp.path()
                .join(".git/objects")
                .join(&blob[..2])
                .join(&blob[2..]),
        )
        .unwrap();
        let error = history_error(&::test_support::repository(tmp.path()));
        assert_eq!(error.kind(), HistoryErrorKind::MissingObject);
        let failure = Failure::from(error);

        assert_eq!(failure.diagnostic().subject(), Some(blob.as_str()));
        assert!(failure.diagnostic().hints()[0].contains("git fetch --refetch --no-filter"));
    }

    #[test]
    fn an_unavailable_locked_worktree_is_named_by_its_directory() {
        let tmp = ::test_support::git_repo_with_initial_commit();
        let parent = tempfile::tempdir().unwrap();
        let linked = parent.path().join("linked");
        for args in [&["worktree", "add", "-q"][..], &["worktree", "lock"]] {
            test_support_git::GitCommand::new(tmp.path(), args)
                .arg(&linked)
                .run();
        }
        std::fs::remove_dir_all(&linked).unwrap();
        let error = ::test_support::repository(tmp.path())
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
        let failure = Failure::from(error);

        assert_eq!(
            failure.diagnostic().summary(),
            "Gat could not verify a locked worktree"
        );
        assert!(
            failure
                .diagnostic()
                .subject()
                .is_some_and(|path| path.contains("linked"))
        );
        assert!(failure.diagnostic().hints()[0].contains("git worktree unlock"));
    }

    /// A historical `gat.lock` blob that is not UTF-8 names the snapshot,
    /// while the decoder's explanation stays technical.
    #[test]
    fn invalid_historical_lock_names_the_snapshot_and_hides_the_decoder_detail() {
        const TECHNICAL: &str = "not valid UTF-8";
        let tmp = ::test_support::git_repo_with_initial_commit();
        let mut lock = format!("{}\n", gat_core::lock::VERSION).into_bytes();
        lock.extend_from_slice("a".repeat(64).as_bytes());
        lock.extend_from_slice(b"\t\xffbad.bin\n");
        tmp.write("gat.lock", lock);
        tmp.commit_all("invalid lock");
        let repo = ::test_support::repository(tmp.path());
        let error = history_error(&repo);
        assert_eq!(error.kind(), HistoryErrorKind::InvalidLockSnapshot);
        let label = error.subject().to_owned();
        assert!(label.starts_with("gat.lock blob "), "{label}");
        let failure = Failure::from(error);

        assert_eq!(
            failure.diagnostic().summary(),
            "A persisted gat.lock is not valid"
        );
        assert_eq!(failure.diagnostic().subject(), Some(label.as_str()));
        crate::error::map::assert_sentinel_hidden(&failure, TECHNICAL);
    }
}
