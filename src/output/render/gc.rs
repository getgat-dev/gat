//! Garbage collection reports. Incomplete history changes the meaning of the
//! object counts even when the caller explicitly permits deletion.

use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::{GcOutcome, GcRepositoryFailureKind};
use gat_engine::GcDecision;

pub(super) fn render(output: &mut Output<'_>, outcome: &GcOutcome) -> Result<(), WriteFailure> {
    let report = &outcome.report;
    let label = UserLine::compose([
        UserLine::authored(if outcome.dry_run {
            "GC preview for "
        } else {
            "GC for "
        }),
        outcome.remote.as_ref().map_or_else(
            || UserLine::authored("local cache"),
            |name| {
                UserLine::compose([
                    UserLine::authored("remote "),
                    UserLine::identifier(name.as_str()).inline(),
                ])
            },
        ),
    ]);
    let decision = report.decision();
    let status = match decision {
        GcDecision::ProtectUncertain | GcDecision::DeleteUncertain => ui::Status::Warning,
        GcDecision::Delete if outcome.dry_run => ui::Status::Pending,
        GcDecision::Delete => ui::Status::Success,
    };
    let action = match decision {
        GcDecision::ProtectUncertain => "0 deletions, ",
        _ if outcome.dry_run => "would delete ",
        _ => "deleted ",
    };
    let objects = match decision {
        GcDecision::Delete => UserLine::counted(report.candidates, "object", "objects"),
        GcDecision::ProtectUncertain | GcDecision::DeleteUncertain => {
            UserLine::counted(report.candidates, "uncertain object", "uncertain objects")
        }
    };
    let summary = UserLine::compose([UserLine::authored(action), objects]);
    ui::status_heading(output, Stream::Stderr, status, &label, &summary)?;

    if report.abandoned_uploads > 0 {
        explanation(
            output,
            UserLine::compose([
                UserLine::authored(if outcome.dry_run {
                    "Would remove "
                } else {
                    "Removed "
                }),
                UserLine::counted(
                    report.abandoned_uploads,
                    "unfinished upload",
                    "unfinished uploads",
                ),
                UserLine::authored(" older than 7 days."),
            ]),
        )?;
    }
    if report.shallow {
        explanation(
            output,
            UserLine::authored(
                "This repository is a shallow clone. Earlier history is unavailable.",
            ),
        )?;
    }
    if !report.incomplete_repositories.is_empty() {
        peer_problems(output, &report.incomplete_repositories)?;
        if decision == GcDecision::DeleteUncertain {
            explanation(
                output,
                UserLine::authored(
                    "Gat could not use any locks from those repositories, even at their latest commit.",
                ),
            )?;
        }
    }
    match decision {
        GcDecision::Delete
            if outcome.dry_run
                && outcome.remote.is_some()
                && (report.candidates > 0 || report.abandoned_uploads > 0) =>
        {
            ui::hints(
                output,
                Stream::Stderr,
                &[UserLine::compose([
                    UserLine::authored(
                        "Back up shared storage before deleting anything. Include every other repository that uses it with ",
                    ),
                    UserLine::command("--repository"),
                    UserLine::authored(". Remote deletion requires "),
                    UserLine::command("--unsafe"),
                    UserLine::authored("."),
                ])],
            )?;
        }
        GcDecision::Delete => {}
        GcDecision::ProtectUncertain => explanation(
            output,
            UserLine::authored(
                "Restore access to the missing history and repeat the same preview.",
            ),
        )?,
        GcDecision::DeleteUncertain => explanation(
            output,
            UserLine::authored(
                "`--unsafe` allows deletion of objects that other commits may still reference.",
            ),
        )?,
    }
    Ok(())
}

fn explanation(output: &mut Output<'_>, line: UserLine) -> Result<(), WriteFailure> {
    ui::paragraph(output, Stream::Stderr, &line, 2)
}

/// Summarize every failure class without exposing repository URLs or allowing
/// a long repository list to bury the override warning.
fn peer_problems(
    output: &mut Output<'_>,
    problems: &[GcRepositoryFailureKind],
) -> Result<(), WriteFailure> {
    let mut invalid = 0_usize;
    let mut failed = 0_usize;
    let mut shallow = 0_usize;
    let mut inspection = 0_usize;
    for problem in problems {
        match problem {
            GcRepositoryFailureKind::InvalidLocation => invalid += 1,
            GcRepositoryFailureKind::Unavailable => failed += 1,
            GcRepositoryFailureKind::ShallowHistory => shallow += 1,
            GcRepositoryFailureKind::Inspection => inspection += 1,
        }
    }
    for (count, reason) in [
        (invalid, " had an invalid location."),
        (failed, " could not be opened or cloned."),
        (shallow, " had shallow history."),
        (inspection, " could not be inspected."),
    ] {
        if count > 0 {
            explanation(
                output,
                UserLine::compose([
                    UserLine::counted(count, "additional repository", "additional repositories"),
                    UserLine::authored(reason),
                ]),
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::OutputLayout;
    use gat_engine::GcReport;

    fn displayed(outcome: &GcOutcome, width: usize) -> String {
        let layout = OutputLayout::bounded(width);
        let styled =
            crate::output::rendered(Stream::Stderr, layout, |output| render(output, outcome));
        crate::output::strip_ansi(&styled)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn a_zero_candidate_preview_still_reports_every_missing_history_once() {
        use GcRepositoryFailureKind::{Inspection, InvalidLocation, ShallowHistory, Unavailable};
        let outcome = GcOutcome {
            dry_run: true,
            remote: None,
            report: GcReport {
                candidates: 0,
                abandoned_uploads: 0,
                shallow: false,
                incomplete_repositories: vec![
                    Inspection,
                    InvalidLocation,
                    Unavailable,
                    Inspection,
                    ShallowHistory,
                ],
                unsafe_override: false,
            },
        };
        let text = displayed(&outcome, 30);
        assert!(text.starts_with("! GC preview for local cache: 0 deletions, 0 uncertain objects"));
        assert!(text.contains("1 additional repository had an invalid location."));
        assert!(text.contains("1 additional repository could not be opened or cloned."));
        assert!(text.contains("1 additional repository had shallow history."));
        assert!(text.contains("2 additional repositories could not be inspected."));
        assert!(text.contains("repeat the same preview"));
        assert!(!text.contains("--unsafe"));
        assert!(!text.contains("could not use any locks"));
    }

    #[test]
    fn previews_and_deletions_always_name_the_target_and_preserve_uncertainty() {
        let mut outcome = GcOutcome {
            dry_run: true,
            remote: None,
            report: GcReport {
                candidates: 1,
                abandoned_uploads: 0,
                shallow: false,
                incomplete_repositories: Vec::new(),
                unsafe_override: false,
            },
        };
        assert_eq!(
            displayed(&outcome, 80),
            "→ GC preview for local cache: would delete 1 object"
        );
        outcome.dry_run = false;
        assert_eq!(
            displayed(&outcome, 80),
            "✓ GC for local cache: deleted 1 object"
        );

        outcome.dry_run = true;
        outcome.remote = Some("origin".into());
        let text = displayed(&outcome, 39);
        assert!(text.contains("hint: Back up shared storage"));
        assert!(text.contains("`--repository`"));
        assert!(text.contains("Remote deletion requires `--unsafe`."));
        outcome.report.candidates = 0;
        assert!(!displayed(&outcome, 39).contains("--unsafe"));
        outcome.report.candidates = 1;
        outcome.report.shallow = true;
        let text = displayed(&outcome, 39);
        assert!(
            text.starts_with("! GC preview for remote `origin`: 0 deletions, 1 uncertain object")
        );
        assert!(text.contains("shallow clone"));
        assert!(!text.contains("--unsafe"));

        outcome.report.incomplete_repositories = vec![GcRepositoryFailureKind::Unavailable; 2];
        outcome.report.unsafe_override = true;
        for dry_run in [false, true] {
            outcome.dry_run = dry_run;
            let text = displayed(&outcome, 39);
            assert!(text.starts_with(if dry_run {
                "! GC preview for remote `origin`: would delete 1 uncertain object"
            } else {
                "! GC for remote `origin`: deleted 1 uncertain object"
            }));
            assert!(text.contains("shallow clone"));
            assert!(text.contains("2 additional repositories could not be opened or cloned."));
            assert!(text.contains("could not use any locks from those repositories"));
            assert!(text.contains("`--unsafe`"));
            assert!(!text.contains("unreferenced"));
        }
    }

    #[test]
    fn reclaimed_uploads_are_reported_apart_from_objects() {
        let mut outcome = GcOutcome {
            dry_run: true,
            remote: Some("origin".into()),
            report: GcReport {
                candidates: 0,
                abandoned_uploads: 1,
                shallow: false,
                incomplete_repositories: Vec::new(),
                unsafe_override: true,
            },
        };
        let text = displayed(&outcome, 80);
        assert!(text.contains("would delete 0 objects"), "{text}");
        assert!(text.contains("Would remove 1 unfinished upload older than 7 days."));
        assert!(text.contains("Remote deletion requires `--unsafe`."));
        outcome.dry_run = false;
        outcome.report.abandoned_uploads = 2;
        assert!(
            displayed(&outcome, 80).ends_with("Removed 2 unfinished uploads older than 7 days.")
        );
    }
}
