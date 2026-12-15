//! Garbage collection reports. Incomplete history changes the meaning of the
//! object counts even when the caller explicitly permits deletion.

use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::{GcOutcome, GcRepositoryFailureKind};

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
            |name| UserLine::with_identifier("remote `", name.as_str(), "`"),
        ),
    ]);
    let status = if report.incomplete() {
        ui::Status::Warning
    } else if outcome.dry_run {
        ui::Status::Pending
    } else {
        ui::Status::Success
    };
    let summary = if report.incomplete() && !report.forced_incomplete_keep_set {
        UserLine::compose([
            UserLine::authored("0 deletions, "),
            UserLine::counted(report.uncertain, "uncertain object", "uncertain objects"),
        ])
    } else {
        UserLine::compose([
            UserLine::authored(if outcome.dry_run {
                "would delete "
            } else {
                "deleted "
            }),
            if report.forced_incomplete_keep_set {
                UserLine::counted(report.deleted, "uncertain object", "uncertain objects")
            } else {
                UserLine::counted(report.deleted, "object", "objects")
            },
        ])
    };
    ui::status_heading(output, Stream::Stderr, status, &label, &summary)?;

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
    }
    if report.forced_incomplete_keep_set {
        explanation(
            output,
            UserLine::authored(
                "`--unsafe` allows deletion of objects that other commits may still reference.",
            ),
        )?;
    }
    Ok(())
}

fn explanation(output: &mut Output<'_>, line: UserLine) -> Result<(), WriteFailure> {
    ui::paragraph(output, Stream::Stderr, &line, 2, ui::Emphasis::Normal)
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
            GcRepositoryFailureKind::CloneFailed => failed += 1,
            GcRepositoryFailureKind::ShallowHistory => shallow += 1,
            GcRepositoryFailureKind::Inspection => inspection += 1,
        }
    }
    for (count, reason) in [
        (invalid, " had an invalid location."),
        (failed, " could not be cloned."),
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
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut stdout, &mut stderr);
        output.set_layouts(OutputLayout::default(), OutputLayout::bounded(width));
        render(&mut output, outcome).unwrap();
        assert!(stdout.is_empty());
        crate::output::strip_ansi(&String::from_utf8(stderr).unwrap())
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn previews_and_deletions_always_name_the_target_and_preserve_uncertainty() {
        let mut outcome = GcOutcome {
            dry_run: true,
            remote: None,
            report: GcReport {
                deleted: 1,
                uncertain: 0,
                shallow: false,
                incomplete_repositories: Vec::new(),
                forced_incomplete_keep_set: false,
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
        outcome.report.shallow = true;
        outcome.report.deleted = 0;
        outcome.report.uncertain = 1;
        let text = displayed(&outcome, 39);
        assert!(
            text.starts_with("! GC preview for remote `origin`: 0 deletions, 1 uncertain object")
        );
        assert!(text.contains("shallow clone"));
        assert!(!text.contains("--unsafe"));

        outcome.report.incomplete_repositories = vec![GcRepositoryFailureKind::CloneFailed; 2];
        outcome.report.deleted = 1;
        outcome.report.uncertain = 0;
        outcome.report.forced_incomplete_keep_set = true;
        for dry_run in [false, true] {
            outcome.dry_run = dry_run;
            let text = displayed(&outcome, 39);
            assert!(text.starts_with(if dry_run {
                "! GC preview for remote `origin`: would delete 1 uncertain object"
            } else {
                "! GC for remote `origin`: deleted 1 uncertain object"
            }));
            assert!(text.contains("shallow clone"));
            assert!(text.contains("2 additional repositories could not be cloned."));
            assert!(text.contains("`--unsafe`"));
            assert!(!text.contains("unreferenced"));
        }
    }
}
