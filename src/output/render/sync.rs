//! `sync`, `pull` and hook reconciliation reports on stderr: repair failures,
//! problem groups sharing one row budget, recovery hints, and the summary.

use super::{count_line, render_message, render_scope_note, render_shallow_caution};
use crate::error::map::problem;
use crate::output::layout::{DetailMode, RowBudget};
use crate::output::list::{begin_row_section, render_selected_rows};
use crate::output::rows;
use crate::output::rows::RowDetail;
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;

pub(super) fn render(
    output: &mut Output<'_>,
    outcome: &gat_command::SyncOutcome,
    command: &'static str,
) -> Result<(), WriteFailure> {
    let sync = &outcome.outcome;
    let repair_failures = repair_failure_rows(&outcome.repair_failures);
    let mut budget = output.layout(Stream::Stderr).budget(
        repair_failures.len()
            + sync.missing.len()
            + sync.conflicts.len()
            + sync.obstructed.len()
            + sync.corrupted.len(),
    );
    let repair_count = repair_failures.len();
    render_selected_rows(
        output,
        repair_failures,
        Stream::Stderr,
        budget.take(repair_count),
    )?;

    if let Some(levels) = outcome.reshaped {
        if repair_count > 0 {
            ui::section(output, Stream::Stderr)?;
        }
        let levels = levels.get();
        let shape = if levels == 0 {
            UserLine::authored("a flat gat.lock file")
        } else {
            UserLine::compose([
                UserLine::authored("gat.lock/ sharded into "),
                UserLine::counted(usize::from(levels), "level", "levels"),
            ])
        };
        ui::success(
            output,
            &UserLine::compose([
                UserLine::authored("gat.lock reshaped to match lock.shard_levels ("),
                shape,
                UserLine::authored(")"),
            ]),
        )?;
    }

    let mut preceding_output = repair_count > 0 || outcome.reshaped.is_some();
    render_sync_group(
        output,
        "Missing objects",
        missing_rows(sync),
        &mut budget,
        &mut preceding_output,
    )?;
    render_sync_group(
        output,
        "Conflicts",
        conflict_rows(sync),
        &mut budget,
        &mut preceding_output,
    )?;
    render_sync_group(
        output,
        "Obstructed paths",
        obstructed_rows(sync),
        &mut budget,
        &mut preceding_output,
    )?;
    render_sync_group(
        output,
        "Corrupted objects",
        corrupted_rows(sync),
        &mut budget,
        &mut preceding_output,
    )?;
    let mut hints = Vec::new();
    if !sync.missing.is_empty() {
        hints.push(UserLine::compose([
            UserLine::authored("Run "),
            UserLine::authored("`gat fetch`").unbroken(),
            UserLine::authored(" or "),
            UserLine::authored("`gat pull`").unbroken(),
            UserLine::authored(" to retrieve missing objects, or configure a remote."),
        ]));
    }
    if !sync.conflicts.is_empty() {
        hints.push(UserLine::compose([
            UserLine::authored("Locally modified files were left untouched. Use "),
            UserLine::authored("`gat sync --force`").unbroken(),
            UserLine::authored(" to overwrite them."),
        ]));
    }
    if !sync.obstructed.is_empty() {
        hints.push(obstruction_hint());
    }
    if !sync.corrupted.is_empty() {
        hints.push(corruption_hint());
    }
    if repair_count > 0 && output.layout(Stream::Stderr).detail_mode() == DetailMode::Compact {
        hints.push(UserLine::authored(
            "Use --full-output to inspect individual repair failures.",
        ));
    }
    ui::hints(output, Stream::Stderr, &hints)?;
    if preceding_output {
        ui::section(output, Stream::Stderr)?;
    }

    let mut parts: Vec<UserLine> = [
        (sync.materialized, " materialized"),
        (sync.replaced, " replaced"),
        (sync.rematerialized, " rematerialized"),
        (sync.removed, " removed"),
        (outcome.fetched, " fetched"),
        (outcome.repaired, " repaired"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, label)| count_line(count, label))
    .collect();
    if sync.excludes_changed {
        parts.push(if sync.dry_run {
            UserLine::compose([
                UserLine::authored("would update excludes ("),
                UserLine::counted(sync.excludes_count, "path", "paths"),
                UserLine::authored(")"),
            ])
        } else {
            UserLine::compose([
                UserLine::counted(sync.excludes_count, "path", "paths"),
                UserLine::authored(" excluded"),
            ])
        });
    }
    let summary = if parts.is_empty() {
        UserLine::authored("no changes")
    } else {
        UserLine::join(parts, ", ")
    };
    let (kind, label) = if !outcome.is_clean() {
        (rows::MessageKind::Caution, " incomplete (")
    } else if sync.dry_run {
        (rows::MessageKind::Action, " preview (")
    } else {
        (rows::MessageKind::Success, " complete (")
    };
    render_message(
        output,
        &rows::Message::new(
            kind,
            UserLine::compose([
                UserLine::authored(command),
                UserLine::authored(label),
                summary,
                UserLine::authored(")"),
            ]),
        ),
    )?;
    render_scope_note(output, Stream::Stderr, outcome.scope)?;
    render_shallow_caution(output, outcome.shallow)
}

/// Retain headings for omitted groups, but only separate a row block when it
/// contains visible rows or the report's omission marker.
fn render_sync_group(
    output: &mut Output<'_>,
    label: &'static str,
    rows: impl ExactSizeIterator<Item = rows::ListRow>,
    budget: &mut RowBudget,
    preceding_output: &mut bool,
) -> Result<(), WriteFailure> {
    let total = rows.len();
    if total == 0 {
        return Ok(());
    }
    if *preceding_output {
        ui::section(output, Stream::Stderr)?;
    }
    ui::caution_heading(
        output,
        Stream::Stderr,
        &UserLine::authored(label),
        &UserLine::count(total),
    )?;
    let selection = budget.take(total);
    begin_row_section(output, Stream::Stderr, &selection)?;
    render_selected_rows(output, rows, Stream::Stderr, selection)?;
    *preceding_output = true;
    Ok(())
}

fn missing_rows(
    outcome: &gat_engine::SyncOutcome,
) -> impl ExactSizeIterator<Item = rows::ListRow> + '_ {
    outcome.missing.iter().map(|(path, oid)| {
        rows::ListRow::with_metadata(
            rows::ListStatus::Conflict,
            UserLine::gat_path(path),
            RowDetail::message(UserLine::compose([
                UserLine::authored("object "),
                UserLine::oid_value(oid),
                UserLine::authored(" missing from cache; run "),
                UserLine::authored("`gat fetch`").unbroken(),
                UserLine::authored(" or "),
                UserLine::authored("`gat pull`").unbroken(),
                UserLine::authored(", or configure a remote"),
            ]))
            .with_annotation("uncached"),
        )
    })
}

fn conflict_rows(
    outcome: &gat_engine::SyncOutcome,
) -> impl ExactSizeIterator<Item = rows::ListRow> + '_ {
    outcome.conflicts.iter().map(|path| {
        rows::ListRow::with_metadata(
            rows::ListStatus::Conflict,
            UserLine::gat_path(path),
            RowDetail::authored(
                "locally modified; left untouched (use `gat sync --force` to overwrite)",
            )
            .with_annotation("conflict"),
        )
    })
}

fn obstructed_rows(
    outcome: &gat_engine::SyncOutcome,
) -> impl ExactSizeIterator<Item = rows::ListRow> + '_ {
    outcome.obstructed.iter().map(|(path, obstruction)| {
        let detail = match obstruction {
            gat_engine::SyncObstruction::Directory => {
                "a directory holding data gat does not manage is in the way; move or remove it"
            }
            gat_engine::SyncObstruction::Ancestor => {
                "a parent path is a file, not a directory; move or remove that file"
            }
        };
        rows::ListRow::with_metadata(
            rows::ListStatus::Conflict,
            UserLine::gat_path(path),
            RowDetail::authored(detail).with_annotation("obstructed"),
        )
    })
}

fn corrupted_rows(
    outcome: &gat_engine::SyncOutcome,
) -> impl ExactSizeIterator<Item = rows::ListRow> + '_ {
    outcome.corrupted.iter().map(|(path, oid)| {
        rows::ListRow::with_metadata(
            rows::ListStatus::Conflict,
            UserLine::gat_path(path),
            RowDetail::message(UserLine::compose([
                UserLine::authored("cache object "),
                UserLine::oid_value(oid),
                UserLine::authored(" is corrupted; run "),
                UserLine::authored("`gat sync --repair`").unbroken(),
                UserLine::authored(" to re-fetch it from a remote"),
            ]))
            .with_annotation("corrupt"),
        )
    })
}

fn repair_failure_rows(
    repair_failures: &[gat_command::RepairFailure],
) -> impl ExactSizeIterator<Item = rows::ListRow> + '_ {
    repair_failures.iter().map(|failure| {
        let problem = problem::repair_problem(failure.error.clone());
        let prefix = UserLine::compose([
            UserLine::authored("repair of object "),
            UserLine::oid_value(&failure.oid),
            UserLine::authored(" failed: "),
        ]);
        rows::ListRow::with_metadata(
            rows::ListStatus::Conflict,
            UserLine::gat_path(&failure.path),
            RowDetail::composed(prefix, problem, "").with_annotation("repair failed"),
        )
    })
}

/// The hint for files blocked by data gat does not manage.
fn obstruction_hint() -> UserLine {
    UserLine::compose([
        UserLine::authored(
            "Data gat does not manage blocks some files, and gat never removes it, \
             even with ",
        ),
        UserLine::authored("`--force`").unbroken(),
        UserLine::authored(". Move or remove what is in the way, then run "),
        UserLine::authored("`gat sync`").unbroken(),
        UserLine::authored("."),
    ])
}

/// The hint for corrupted cache objects.
fn corruption_hint() -> UserLine {
    UserLine::compose([
        UserLine::authored("Run "),
        UserLine::authored("`gat sync --repair`").unbroken(),
        UserLine::authored(" to re-fetch corrupted objects from a remote."),
    ])
}

#[cfg(test)]
mod tests {
    use super::super::selection_scope_note;
    use super::*;
    use crate::app::Outcome;
    use gat_core::lexical_path::GatPath;

    #[test]
    fn sync_projects_only_visible_rows_and_omitted_groups_do_not_add_empty_blocks() {
        for full in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            let mut budget = output.layout(Stream::Stderr).budget(2500);
            let mut preceding = false;
            let mut projected = 0;
            for (label, total) in [
                ("Missing objects", 1000_i32),
                ("Conflicts", 1000),
                ("Corrupted objects", 500),
            ] {
                let rows = (0..total).map(|index| {
                    projected += 1;
                    rows::ListRow::new(
                        rows::ListStatus::Conflict,
                        UserLine::number(i64::from(index)),
                    )
                });
                render_sync_group(&mut output, label, rows, &mut budget, &mut preceding).unwrap();
            }
            let text = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
            assert_eq!(projected, if full { 2500 } else { 19 });
            assert!(!text.contains("\n\n\n"));
            assert_eq!(text.contains("(... 2481 more rows)"), !full);
            assert!(text.contains("! Conflicts: 1000"));
            assert!(text.contains("! Corrupted objects: 500"));
            assert!(stdout.is_empty());
        }
    }

    #[test]
    fn sync_heading_failure_prevents_row_projection() {
        struct RejectWrites;
        impl std::io::Write for RejectWrites {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut stdout = Vec::new();
        let mut writer = RejectWrites;
        let mut output = Output::new(&mut stdout, &mut writer);
        let mut budget = output.layout(Stream::Stderr).budget(1000);
        let rows = (0..1000)
            .map(|_| -> rows::ListRow { panic!("a failed heading must not project rows") });
        assert!(
            render_sync_group(
                &mut output,
                "Missing objects",
                rows,
                &mut budget,
                &mut false
            )
            .is_err()
        );
    }

    #[test]
    fn repair_only_reports_separate_the_summary_in_both_detail_modes() {
        let outcome = gat_command::SyncOutcome {
            scope: gat_command::SelectionScope::Unrestricted,
            outcome: gat_engine::SyncOutcome::default(),
            fetched: 0,
            repaired: 0,
            reshaped: None,
            shallow: false,
            repair_failures: vec![gat_command::RepairFailure {
                path: GatPath::parse_canonical("data.bin").unwrap(),
                oid: gat_core::oid::Oid::from_bytes([0xaa; 32]),
                error: std::sync::Arc::new(gat_command::RepairError::UnknownRemoteOverride(
                    gat_engine::UnknownRemoteOverrideError {
                        name: "missing".into(),
                    },
                )),
            }],
        };
        for full in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            render(&mut output, &outcome, "Sync").unwrap();
            let text = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
            assert!(text.ends_with("\n\n✓ Sync complete (no changes)\n"));
            assert!(!text.contains("\n\n\n"));
            assert_eq!(text.contains("hint: Use --full-output"), !full);
        }
    }

    #[test]
    fn sync_problem_sections_have_no_leading_blank_and_separate_headings_from_rows() {
        let path = GatPath::parse_canonical("data.bin").unwrap();
        let oid = gat_core::oid::Oid::from_bytes([0xaa; 32]);
        let outcome = gat_command::SyncOutcome {
            scope: gat_command::SelectionScope::Unrestricted,
            outcome: gat_engine::SyncOutcome {
                missing: vec![(path.clone(), oid)],
                conflicts: vec![path.clone()],
                obstructed: vec![(path.clone(), gat_engine::SyncObstruction::Directory)],
                corrupted: vec![(path, oid)],
                ..Default::default()
            },
            fetched: 0,
            repaired: 0,
            repair_failures: Vec::new(),
            reshaped: None,
            shallow: false,
        };
        let mut stderr = Vec::new();
        render(
            &mut Output::new(&mut Vec::new(), &mut stderr),
            &outcome,
            "Sync",
        )
        .unwrap();
        let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
        assert!(plain.starts_with("! Missing objects: 1\n\n!  data.bin"));
        for heading in ["Conflicts", "Obstructed paths", "Corrupted objects"] {
            assert!(plain.contains(&format!("\n\n! {heading}: 1\n\n!  data.bin")));
        }
        assert!(plain.ends_with("\n\n! Sync incomplete (no changes)\n"));
    }

    #[test]
    fn obstructed_paths_name_what_is_in_the_way_without_suggesting_force() {
        let outcome = gat_command::SyncOutcome {
            scope: gat_command::SelectionScope::Unrestricted,
            outcome: gat_engine::SyncOutcome {
                obstructed: vec![
                    (
                        GatPath::parse_canonical("data").unwrap(),
                        gat_engine::SyncObstruction::Directory,
                    ),
                    (
                        GatPath::parse_canonical("model/weights.bin").unwrap(),
                        gat_engine::SyncObstruction::Ancestor,
                    ),
                ],
                ..Default::default()
            },
            fetched: 0,
            repaired: 0,
            repair_failures: Vec::new(),
            reshaped: None,
            shallow: false,
        };
        assert!(!outcome.is_clean());
        for (command, full) in [("Sync", false), ("Sync", true), ("Pull", true)] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            render(&mut output, &outcome, command).unwrap();
            let text = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
            assert!(text.starts_with("! Obstructed paths: 2\n\n"), "{text}");
            assert!(text.contains("!  data "), "{text}");
            assert!(text.contains("!  model/weights.bin "), "{text}");
            assert_eq!(
                text.contains("a directory holding data gat does not manage is in the way"),
                full,
                "{text}"
            );
            assert_eq!(
                text.contains("a parent path is a file, not a directory"),
                full,
                "{text}"
            );
            assert!(
                text.contains("gat never removes it, even with `--force`"),
                "{text}"
            );
            assert!(text.contains("then run `gat sync`."), "{text}");
            assert!(!text.contains("Conflicts"));
            assert!(!text.contains("--force` to"));
            assert!(!text.contains("gat sync --force"));
            assert!(text.ends_with(&format!("! {command} incomplete (no changes)\n")));
        }
    }

    #[test]
    fn sync_groups_share_one_limit_and_retain_hidden_group_guidance() {
        let oid = gat_core::oid::Oid::from_bytes([0xaa; 32]);
        let outcome = gat_command::SyncOutcome {
            scope: gat_command::SelectionScope::Unrestricted,
            outcome: gat_engine::SyncOutcome {
                missing: (0..25)
                    .map(|index| {
                        (
                            GatPath::parse_canonical(&format!("missing-{index}.bin")).unwrap(),
                            oid,
                        )
                    })
                    .collect(),
                conflicts: vec![GatPath::parse_canonical("hidden-conflict.bin").unwrap()],
                ..Default::default()
            },
            fetched: 0,
            repaired: 0,
            repair_failures: Vec::new(),
            reshaped: None,
            shallow: false,
        };
        let mut stderr = Vec::new();
        render(
            &mut Output::new(&mut Vec::new(), &mut stderr),
            &outcome,
            "Sync",
        )
        .unwrap();
        let text = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
        assert_eq!(
            text.lines().filter(|line| line.starts_with("!  ")).count(),
            19
        );
        assert_eq!(text.matches("(... 7 more rows)").count(), 1);
        assert!(!text.contains("hidden-conflict.bin"));
        assert!(text.contains("! Conflicts: 1"));
        assert!(text.contains("Use `gat sync --force`"));
    }

    #[test]
    fn sync_scope_is_a_single_dim_hint_after_the_result() {
        for scope in [
            gat_command::SelectionScope::Explicit,
            gat_command::SelectionScope::Configured,
        ] {
            for pull in [false, true] {
                let result = gat_command::SyncOutcome {
                    scope,
                    outcome: gat_engine::SyncOutcome::default(),
                    fetched: 0,
                    repaired: 0,
                    repair_failures: Vec::new(),
                    reshaped: None,
                    shallow: false,
                };
                let outcome = if pull {
                    Outcome::Pulled(result)
                } else {
                    Outcome::Synced(result)
                };
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                super::super::render(&mut Output::new(&mut stdout, &mut stderr), outcome).unwrap();
                assert!(stdout.is_empty());
                let styled = String::from_utf8(stderr).unwrap();
                let lines: Vec<_> = styled.lines().collect();
                assert_eq!(lines[1], "");
                assert_eq!(
                    crate::output::strip_ansi(lines[0]),
                    if pull {
                        "✓ Pull complete (no changes)"
                    } else {
                        "✓ Sync complete (no changes)"
                    }
                );
                assert_eq!(
                    lines[2..].join("\n"),
                    ui::list_hint_text(&selection_scope_note(scope).unwrap(), 100)
                );
                assert!(lines[2].starts_with("\x1b[2mhint: "));
            }
        }
    }

    #[test]
    fn sync_summaries_distinguish_completion_preview_and_incomplete_outcomes() {
        for pull in [false, true] {
            for (dry_run, incomplete, expected) in [
                (false, false, "✓ Sync complete (no changes)\n"),
                (true, false, "→ Sync preview (no changes)\n"),
                (false, true, "! Sync incomplete (no changes)\n"),
            ] {
                let outcome = gat_command::SyncOutcome {
                    scope: gat_command::SelectionScope::Unrestricted,
                    outcome: gat_engine::SyncOutcome {
                        dry_run,
                        conflicts: if incomplete {
                            vec![GatPath::parse_canonical("local.bin").unwrap()]
                        } else {
                            Vec::new()
                        },
                        ..Default::default()
                    },
                    fetched: 0,
                    repaired: 0,
                    repair_failures: Vec::new(),
                    reshaped: None,
                    shallow: false,
                };
                let mut stderr = Vec::new();
                let outcome = if pull {
                    Outcome::Pulled(outcome)
                } else {
                    Outcome::Synced(outcome)
                };
                super::super::render(&mut Output::new(&mut Vec::new(), &mut stderr), outcome)
                    .unwrap();
                let styled = String::from_utf8(stderr).unwrap();
                let summary = styled.lines().last().unwrap();
                assert!(!summary.contains("\x1b[2m"));
                assert_eq!(
                    crate::output::strip_ansi(summary) + "\n",
                    if pull {
                        expected.replace("Sync", "Pull")
                    } else {
                        expected.to_owned()
                    }
                );
            }
        }
    }
}
