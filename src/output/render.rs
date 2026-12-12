//! Durable rendering of completed command outcomes to borrowed writers.
//! [`render`] dispatches each outcome to the submodule that authors its
//! wording, report structure, and stream ordering; wording shared across
//! reports lives here. Shared list mechanics live in `list`; styling lives in
//! `terminal`. The process adapter owns destinations, color policy, and
//! write-failure exit codes.

mod config;
mod init;
mod resource;
mod sync;
mod tracked;
mod transfer;

use crate::app::Outcome;
use crate::output::rows;
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;

/// Final interruption notice, emitted only after owned command work has drained.
pub fn interrupted(output: &mut Output<'_>) -> Result<(), WriteFailure> {
    ui::caution(output, &UserLine::authored("Interrupted"))
}

/// Render a completed command's results and coverage notices to borrowed streams.
/// Stops at the first write failure. Partial output is not rolled back; callers
/// must never repeat the completed operation to recover from an output failure.
pub fn render(output: &mut Output<'_>, outcome: Outcome) -> Result<(), WriteFailure> {
    render_outcome(output, outcome)?;
    output.flush_stdout()
}

fn render_outcome(output: &mut Output<'_>, outcome: Outcome) -> Result<(), WriteFailure> {
    match outcome {
        Outcome::Initialized(outcome) => init::render(output, &outcome),
        Outcome::Added(outcome) => tracked::render_added(output, &outcome),
        Outcome::Removed(outcome) => tracked::render_removed(output, &outcome),
        Outcome::Selection(outcome) => resource::render_selection(output, &outcome),
        Outcome::Remote(outcome) => resource::render_remote(output, &outcome),
        Outcome::Configured(outcome) => config::render(output, &outcome),
        Outcome::Status(outcome) => tracked::render_status(output, &outcome),
        Outcome::RemoteStatus(outcome) => transfer::render_remote_status(output, &outcome),
        Outcome::Diff(outcome) => tracked::render_diff(output, &outcome),
        Outcome::ListedFiles { scope, listing } => {
            tracked::render_listed_files(output, scope, &listing)
        }
        Outcome::Pushed(outcome) => transfer::render_pushed(output, &outcome),
        Outcome::Fetched {
            scope,
            count,
            shallow,
        } => transfer::render_fetched(output, scope, count, shallow),
        Outcome::Pulled(outcome) => sync::render(output, &outcome, "Pull"),
        Outcome::Synced(outcome) | Outcome::Hooked(outcome) => {
            sync::render(output, &outcome, "Sync")
        }
        // Deliberately silent: a clean semantic merge should produce no
        // noise during a Git merge (Git only re-invokes gat as a plain
        // CLI here through the merge-driver protocol, not interactively).
        Outcome::MergeDriverApplied => Ok(()),
        Outcome::GarbageCollected(outcome) => render_gc(output, &outcome),
        Outcome::Moved(outcome) => ui::success(
            output,
            &UserLine::compose([
                UserLine::gat_path(&outcome.src),
                UserLine::authored(" → "),
                UserLine::gat_path(&outcome.dst),
            ]),
        ),
        Outcome::Mount(outcome) => resource::render_mount(output, &outcome),
        Outcome::Route(outcome) => resource::render_route(output, &outcome),
        Outcome::System(outcome) => super::system::render(output, outcome),
    }
}

fn render_gc(
    output: &mut Output<'_>,
    outcome: &gat_command::GcOutcome,
) -> Result<(), WriteFailure> {
    let message = if outcome.incomplete_repositories != 0 {
        if outcome.forced_incomplete_keep_set {
            let verb = if outcome.dry_run {
                "Would delete"
            } else {
                "Deleted"
            };
            rows::Message::new(
                rows::MessageKind::Caution,
                UserLine::compose([
                    UserLine::authored(verb),
                    UserLine::authored(" "),
                    UserLine::counted(outcome.deleted, "object", "objects"),
                    UserLine::authored(" despite an incomplete keep set; "),
                    UserLine::counted(
                        outcome.incomplete_repositories,
                        "additional repository",
                        "additional repositories",
                    ),
                    UserLine::authored(" could not be inspected."),
                ]),
            )
        } else {
            rows::Message::new(
                rows::MessageKind::Caution,
                UserLine::compose([
                    UserLine::authored(
                        "Keep set incomplete: no objects are provably collectible, leaving ",
                    ),
                    UserLine::counted(outcome.uncertain, "uncertain object", "uncertain objects"),
                    UserLine::authored(" because "),
                    UserLine::counted(
                        outcome.incomplete_repositories,
                        "additional repository",
                        "additional repositories",
                    ),
                    UserLine::authored(" could not be inspected."),
                ]),
            )
        }
    } else if outcome.dry_run {
        rows::Message::new(
            rows::MessageKind::Action,
            UserLine::compose([
                UserLine::authored("Would delete "),
                UserLine::counted(
                    outcome.deleted,
                    "unreferenced object",
                    "unreferenced objects",
                ),
                UserLine::authored("."),
            ]),
        )
    } else {
        rows::Message::new(
            rows::MessageKind::Success,
            UserLine::compose([
                UserLine::authored("Deleted "),
                UserLine::counted(
                    outcome.deleted,
                    "unreferenced object",
                    "unreferenced objects",
                ),
                UserLine::authored("."),
            ]),
        )
    };
    render_message(output, &message)
}

/// Composes `<count><suffix>` for a suffix that does not inflect with the
/// count (e.g. `24 fetched`); nouns go through [`UserLine::counted`].
fn count_line(count: usize, suffix: &'static str) -> UserLine {
    UserLine::compose([UserLine::count(count), UserLine::authored(suffix)])
}

fn render_message(output: &mut Output<'_>, message: &rows::Message) -> Result<(), WriteFailure> {
    match message.kind() {
        rows::MessageKind::Action => ui::action(output, message.line()),
        rows::MessageKind::Success => ui::success(output, message.line()),
        rows::MessageKind::Caution => ui::caution(output, message.line()),
    }
}

/// Prints the shared caution for a history-aware command (`status
/// --remote`, `push`, `fetch`, `pull`) whose explicit selection may be
/// incomplete because the repository is a shallow clone. A no-op when
/// `shallow` is `false`.
fn render_shallow_caution(output: &mut Output<'_>, shallow: bool) -> Result<(), WriteFailure> {
    if shallow {
        ui::caution(
            output,
            &UserLine::authored(
                "this repository is a shallow clone: history beyond the shallow boundary is \
                 unavailable, so the selected history may be incomplete",
            ),
        )?;
    }
    Ok(())
}

fn selection_scope_note(scope: gat_command::SelectionScope) -> Option<UserLine> {
    match scope {
        gat_command::SelectionScope::Unrestricted => None,
        gat_command::SelectionScope::Configured => Some(UserLine::authored(
            "Configured path selection applied; other paths were not checked.",
        )),
        gat_command::SelectionScope::Explicit => Some(UserLine::authored(
            "Results cover selected paths only; other paths were not checked.",
        )),
    }
}

/// The selection coverage note as its own hint block, for reports with no
/// other hints.
fn render_scope_note(
    output: &mut Output<'_>,
    stream: Stream,
    scope: gat_command::SelectionScope,
) -> Result<(), WriteFailure> {
    ui::hints(output, stream, selection_scope_note(scope).as_slice())
}

fn no_changes_summary(scope: gat_command::SelectionScope) -> UserLine {
    UserLine::authored(match scope {
        gat_command::SelectionScope::Unrestricted => "no changes",
        gat_command::SelectionScope::Explicit | gat_command::SelectionScope::Configured => {
            "no changes in selected paths"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_command::{DiffOutcome, DiffTarget};
    use gat_core::lexical_path::GatPath;

    #[test]
    fn scope_hints_are_separated_from_results_and_precede_count_footers() {
        use gat_command::SelectionScope;
        for scope in [
            SelectionScope::Unrestricted,
            SelectionScope::Explicit,
            SelectionScope::Configured,
        ] {
            for (outcome, stream) in [
                (
                    Outcome::Status(gat_command::StatusOutcome::WorkingTree {
                        scope,
                        rows: Vec::new(),
                    }),
                    Stream::Stdout,
                ),
                (
                    Outcome::Diff(DiffOutcome::NoChanges {
                        scope,
                        from: gat_core::git::GitRevisionSpec::from_string("HEAD".into()),
                        to: DiffTarget::WorkingLock,
                    }),
                    Stream::Stdout,
                ),
                (
                    Outcome::Diff(DiffOutcome::Changes {
                        scope,
                        from: gat_core::git::GitRevisionSpec::from_string("HEAD".into()),
                        to: DiffTarget::WorkingLock,
                        rows: vec![gat_command::DiffRow {
                            path: GatPath::parse_canonical("data.bin").unwrap(),
                            change: gat_command::DiffChange::Removed,
                            mount: None,
                        }],
                    }),
                    Stream::Stdout,
                ),
                (
                    Outcome::ListedFiles {
                        scope,
                        listing: {
                            let mut paths = crate::output::ReportPaths::new(false);
                            paths.push(GatPath::parse_canonical("data.bin").unwrap());
                            crate::output::FileListing::Report(paths)
                        },
                    },
                    Stream::Stdout,
                ),
                (
                    Outcome::Status(gat_command::StatusOutcome::NoMatchingFiles { scope }),
                    Stream::Stdout,
                ),
                (
                    Outcome::RemoteStatus(gat_command::RemoteStatusOutcome {
                        scope,
                        checked: 1,
                        missing: Vec::new(),
                        shallow: false,
                    }),
                    Stream::Stdout,
                ),
                (
                    Outcome::RemoteStatus(gat_command::RemoteStatusOutcome {
                        scope,
                        checked: 1,
                        missing: vec![gat_command::MissingRemoteObject {
                            object: gat_engine::SelectedObject {
                                oid: gat_core::oid::Oid::from_bytes([7; 32]),
                                representative_path: GatPath::parse_canonical("data.bin").unwrap(),
                            },
                            remote_name: "origin".into(),
                            route: None,
                        }],
                        shallow: false,
                    }),
                    Stream::Stdout,
                ),
                (
                    Outcome::Pushed(gat_command::PushOutcome {
                        scope,
                        total: 1,
                        skipped: Vec::new(),
                        shallow: false,
                    }),
                    Stream::Stderr,
                ),
                (
                    Outcome::Fetched {
                        scope,
                        count: 1,
                        shallow: false,
                    },
                    Stream::Stderr,
                ),
            ] {
                let has_footer = matches!(
                    &outcome,
                    Outcome::Status(gat_command::StatusOutcome::WorkingTree { .. })
                        | Outcome::ListedFiles { .. }
                        | Outcome::Diff(DiffOutcome::Changes { .. })
                ) || matches!(&outcome, Outcome::RemoteStatus(status) if !status.missing.is_empty());
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                render(&mut Output::new(&mut stdout, &mut stderr), outcome).unwrap();
                let (result, other) = match stream {
                    Stream::Stdout => (stdout, stderr),
                    Stream::Stderr => (stderr, stdout),
                };
                assert!(other.is_empty());
                let styled = String::from_utf8(result).unwrap();
                if let Some(note) = selection_scope_note(scope) {
                    assert_eq!(styled.matches("hint:").count(), 1);
                    let lines: Vec<_> = styled.lines().collect();
                    let index = lines
                        .iter()
                        .position(|line| line.contains("hint:"))
                        .unwrap();
                    let hint = ui::list_hint_text(&note, 100);
                    let hint_lines: Vec<_> = hint.lines().collect();
                    let end = index + hint_lines.len();
                    assert_eq!(&lines[index..end], hint_lines.as_slice());
                    if has_footer {
                        assert_eq!(lines[index - 1], "");
                        assert_eq!(lines[end], "");
                        assert_eq!(end + 2, lines.len());
                    } else {
                        assert_eq!(index, 2);
                        assert_eq!(lines[1], "");
                        assert_eq!(lines.len(), end);
                    }
                } else {
                    assert!(!styled.contains("hint:"));
                }
            }
        }
    }
}
