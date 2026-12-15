//! Durable rendering of completed command outcomes to borrowed writers.
//! [`render`] dispatches each outcome to the submodule that authors its
//! wording, report structure, and stream ordering; wording shared across
//! reports lives here. Shared list mechanics live in `list`; styling lives in
//! `terminal`. The process adapter owns destinations, color policy, and
//! write-failure exit codes.

mod config;
mod gc;
mod init;
mod resource;
mod sync;
mod tracked;
mod transfer;

use crate::app::Outcome;
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;

/// An interruption that arrived once the command had done all its work. The
/// outcome itself would read like the report of an uninterrupted command.
pub fn interrupted_after_finishing(output: &mut Output<'_>) -> Result<(), WriteFailure> {
    interrupted(
        output,
        &[UserLine::authored(
            "The command finished before it could stop.",
        )],
    )
}

/// Report a signal once after work drains. Preserve confirmed effects from
/// the cancellation diagnostic without suggesting a retry after a signal.
pub fn interrupted(output: &mut Output<'_>, details: &[UserLine]) -> Result<(), WriteFailure> {
    ui::caution(output, &UserLine::authored("Interrupted"))?;
    super::error::details(output, details)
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
        Outcome::GarbageCollected(outcome) => gc::render(output, &outcome),
        Outcome::Moved(outcome) => ui::success_heading(
            output,
            Stream::Stderr,
            &UserLine::authored("Moved"),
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

/// Composes `<count><suffix>` for a suffix that does not inflect with the
/// count (e.g. `24 fetched`); nouns go through [`UserLine::counted`].
fn count_line(count: usize, suffix: &'static str) -> UserLine {
    UserLine::compose([UserLine::count(count), UserLine::authored(suffix)])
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
                "This repository is a shallow clone. Earlier history is unavailable, so the selection may be incomplete.",
            ),
        )?;
    }
    Ok(())
}

fn selection_scope_note(scope: gat_command::SelectionScope) -> Option<UserLine> {
    match scope {
        gat_command::SelectionScope::Unrestricted => None,
        gat_command::SelectionScope::Configured => Some(UserLine::authored(
            "Results cover the configured selection only.",
        )),
        gat_command::SelectionScope::Explicit => {
            Some(UserLine::authored("Results cover selected paths only."))
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use gat_command::{DiffOutcome, DiffTarget};
    use gat_core::lexical_path::GatPath;

    #[test]
    fn interruption_includes_confirmed_effects_once_without_a_success_claim() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        interrupted(
            &mut Output::new(&mut stdout, &mut stderr),
            &[UserLine::authored("1 remote object deletion confirmed.")],
        )
        .unwrap();
        assert!(stdout.is_empty());
        assert_eq!(
            crate::output::strip_ansi(&String::from_utf8(stderr).unwrap()),
            "! Interrupted\n\n  1 remote object deletion confirmed.\n"
        );
    }

    #[test]
    fn scope_hints_follow_the_outcome_on_its_own_stream() {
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
                            requires_mount_scope: false,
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
                        excluded_mounts: Default::default(),
                        destinations: [(
                            "origin".into(),
                            gat_command::PushCounts {
                                uploaded: 1,
                                ..Default::default()
                            },
                        )]
                        .into(),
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
                    assert_eq!(styled.matches(note.as_str()).count(), 1);
                    let lines: Vec<_> = styled.lines().collect();
                    let index = lines
                        .iter()
                        .position(|line| line.contains("hint:"))
                        .unwrap();
                    let hint = ui::list_hint_text(&note, 100);
                    let hint_lines: Vec<_> = hint.lines().collect();
                    let end = index + hint_lines.len();
                    assert_eq!(&lines[index..end], hint_lines.as_slice());
                    assert_eq!(index, 2, "{styled}");
                    assert_eq!(lines[1], "");
                } else {
                    assert!(!styled.contains("Results cover"), "{styled}");
                }
            }
        }
    }
}
