//! Sync, pull and Git-hook reconciliation reports on stderr.

use super::{render_scope_note, render_shallow_caution};
use crate::error::map::problem;
use crate::output::layout::DetailMode;
use crate::output::list::{render_full_paths, render_selected_rows};
use crate::output::rows::{ListRow, ListStatus, RowDetail};
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::SyncOutcome;

pub(super) fn render(
    output: &mut Output<'_>,
    outcome: &SyncOutcome,
    command: &'static str,
) -> Result<(), WriteFailure> {
    let sync = &outcome.outcome;
    let label = if sync.dry_run {
        " preview"
    } else if outcome.is_clean() {
        " complete"
    } else {
        " incomplete"
    };
    let status = if !outcome.is_clean() || !outcome.repair_failures.is_empty() {
        ListStatus::Warning
    } else if sync.dry_run {
        ListStatus::Pending
    } else {
        ListStatus::Success
    };
    ui::status_heading(
        output,
        Stream::Stderr,
        status,
        &UserLine::compose([UserLine::authored(command), UserLine::authored(label)]),
        &change_summary(outcome),
    )?;
    render_scope_note(output, Stream::Stderr, outcome.scope)?;
    render_shallow_caution(output, outcome.shallow)?;
    render_problems(output, outcome)?;

    // A concurrent cache update can resolve a path after a failed attempt.
    // Keep that attempt in the report, but base advice on the final check.
    if outcome.is_clean() {
        return Ok(());
    }
    let recovery = recovery_command(outcome);
    let mut hints = Vec::new();
    if recovery.is_some() || (!sync.dry_run && !sync.conflicts.is_empty()) {
        hints.push(UserLine::authored(
            "Run follow-up commands from the same directory with the same selection options.",
        ));
    }
    if !sync.conflicts.is_empty() {
        let review = if sync.dry_run {
            UserLine::authored("Review local edits before applying changes.")
        } else {
            UserLine::compose([
                UserLine::authored("Review local edits with "),
                UserLine::command("gat sync --dry-run"),
                UserLine::authored("."),
            ])
        };
        hints.push(UserLine::compose([
            review,
            UserLine::authored(" Adding "),
            UserLine::command("--force"),
            UserLine::authored(" can overwrite or remove local edits."),
        ]));
    }
    if !sync.corrupted.is_empty() {
        hints.extend(problem::repair_cache_hint(&outcome.repair_failures));
    }
    hints.extend(recovery);
    if !sync.obstructed.is_empty() {
        hints.push(UserLine::compose([
            UserLine::authored("Move the blocking files or directories aside before syncing. "),
            UserLine::command("--force"),
            UserLine::authored(" does not clear these obstructions."),
        ]));
    }
    ui::hints(output, Stream::Stderr, &hints)
}

/// Choose a cache recovery command from the final unresolved paths. A
/// preview must never lead directly to a working tree change.
fn recovery_command(outcome: &SyncOutcome) -> Option<UserLine> {
    let sync = &outcome.outcome;
    let missing = !sync.missing.is_empty();
    let corrupt = !sync.corrupted.is_empty();
    if sync.dry_run && (missing || corrupt) {
        return Some(UserLine::use_hint(
            "gat fetch",
            " with a trusted source to fill the cache without changing working files. Then repeat the original preview with the same options.",
        ));
    }
    if corrupt {
        if outcome.repair_failures.is_empty() {
            return Some(UserLine::use_hint(
                if missing {
                    "gat sync --fetch --repair"
                } else {
                    "gat sync --repair"
                },
                " with a remote that has clean copies of the required objects.",
            ));
        }
        if let Some(hint) = problem::repair_source_hint(&outcome.repair_failures) {
            return Some(hint);
        }
    }
    missing.then(|| {
        UserLine::use_hint(
            "gat sync --fetch",
            " with a remote that has the missing objects.",
        )
    })
}

/// Used by both normal reports and fetch failures after local work has run.
/// Every count names its unit: a single cache object can serve many paths.
pub(crate) fn change_summary(outcome: &SyncOutcome) -> UserLine {
    let sync = &outcome.outcome;
    let mut parts = Vec::new();
    for (count, singular, plural) in [
        (sync.conflicts.len(), "conflict", "conflicts"),
        (sync.obstructed.len(), "obstructed path", "obstructed paths"),
        (
            sync.missing.len(),
            "path missing cached content",
            "paths missing cached content",
        ),
        (
            sync.corrupted.len(),
            "path with corrupted cache data",
            "paths with corrupted cache data",
        ),
        (
            outcome.repair_failures.len(),
            "failed path repair",
            "failed path repairs",
        ),
    ] {
        if count > 0 {
            parts.push(UserLine::counted(count, singular, plural));
        }
    }
    append_changes(&mut parts, outcome);
    if parts.is_empty() {
        UserLine::authored("no changes")
    } else {
        UserLine::join(parts, ", ")
    }
}

/// An interrupted fetch has no final check of the unresolved paths. Keep
/// confirmed work, omitting stale findings and unexecuted plans.
pub(crate) fn interrupted_changes(outcome: &SyncOutcome) -> Option<UserLine> {
    let mut parts = Vec::new();
    if outcome.outcome.dry_run {
        // The preliminary rematerialization pass only planned the file changes.
        append_confirmed_changes(&mut parts, outcome);
    } else {
        append_changes(&mut parts, outcome);
    }
    (!parts.is_empty()).then(|| UserLine::join(parts, ", "))
}

fn append_changes(parts: &mut Vec<UserLine>, outcome: &SyncOutcome) {
    let sync = &outcome.outcome;
    for (count, preview, applied) in [
        (sync.materialized, "would restore ", "restored "),
        (sync.replaced, "would replace ", "replaced "),
        (sync.rematerialized, "would recreate ", "recreated "),
        (sync.removed, "would remove ", "removed "),
    ] {
        if count > 0 {
            parts.push(UserLine::compose([
                UserLine::authored(if sync.dry_run { preview } else { applied }),
                UserLine::counted(count, "file", "files"),
            ]));
        }
    }
    if let Some(gitignore) = sync.gitignore
        && gitignore.changed
    {
        parts.push(UserLine::compose([
            UserLine::authored(if sync.dry_run {
                "would update .gitignore ("
            } else {
                "updated .gitignore ("
            }),
            UserLine::counted(gitignore.count, "rule", "rules"),
            UserLine::authored(")"),
        ]));
    }
    append_confirmed_changes(parts, outcome);
}

fn append_confirmed_changes(parts: &mut Vec<UserLine>, outcome: &SyncOutcome) {
    if outcome.fetched > 0 {
        parts.push(UserLine::compose([
            UserLine::authored("fetched "),
            UserLine::counted(outcome.fetched, "object", "objects"),
        ]));
    }
    if outcome.repaired > 0 {
        parts.push(UserLine::compose([
            UserLine::authored("repaired cache content for "),
            UserLine::counted(outcome.repaired, "path", "paths"),
        ]));
    }
    if let Some(levels) = outcome.reshaped {
        let levels = usize::from(levels.get());
        parts.push(if levels == 0 {
            UserLine::authored("reshaped gat.lock into a flat file")
        } else {
            UserLine::compose([
                UserLine::authored("reshaped gat.lock into "),
                UserLine::counted(levels, "shard level", "shard levels"),
            ])
        });
    }
}

fn render_problems(output: &mut Output<'_>, outcome: &SyncOutcome) -> Result<(), WriteFailure> {
    let sync = &outcome.outcome;
    let mut conflicts = sync.conflicts.iter().map(|path| {
        ListRow::with_metadata(
            ListStatus::Conflict,
            UserLine::gat_path(path),
            RowDetail::authored(if sync.dry_run {
                "would keep local edits"
            } else {
                "local edits preserved"
            }),
        )
    });
    let mut obstructions = sync.obstructed.iter().map(|(path, obstruction)| {
        let detail = match obstruction {
            gat_engine::SyncObstruction::Directory => {
                "blocked by a directory containing unmanaged data"
            }
            gat_engine::SyncObstruction::Ancestor => "blocked by a file in a parent directory",
        };
        ListRow::with_metadata(
            ListStatus::Conflict,
            UserLine::gat_path(path),
            RowDetail::authored(detail),
        )
    });
    let mut missing = sync.missing.iter().map(|(path, oid)| {
        ListRow::with_metadata(
            ListStatus::Warning,
            UserLine::gat_path(path),
            RowDetail::message(UserLine::compose([
                UserLine::authored("missing cache object "),
                UserLine::oid_value(oid),
            ]))
            .with_annotation("uncached"),
        )
    });
    let mut repairs = outcome.repair_failures.iter().map(|failure| {
        let problem = problem::repair_problem(failure.error.clone());
        let annotation = UserLine::compose([
            UserLine::authored("repair failed: "),
            problem.summary_line().clone(),
        ]);
        ListRow::with_metadata(
            ListStatus::Warning,
            UserLine::gat_path(&failure.path),
            RowDetail::composed(
                UserLine::compose([
                    UserLine::authored("repair failed for "),
                    UserLine::oid_value(&failure.oid),
                    UserLine::authored(": "),
                ]),
                problem,
                "",
            )
            .with_annotation(annotation),
        )
    });
    // The failed attempts usually account for all remaining corruption. A
    // concurrent change can make the final pass observe a different set.
    let same_paths = outcome
        .repair_failures
        .iter()
        .map(|failure| (&failure.path, failure.oid))
        .eq(sync.corrupted.iter().map(|(path, oid)| (path, *oid)));
    let corrupted = if same_paths {
        &[][..]
    } else {
        &sync.corrupted[..]
    };
    let mut corrupt = corrupted.iter().map(|(path, oid)| {
        ListRow::with_metadata(
            ListStatus::Warning,
            UserLine::gat_path(path),
            RowDetail::message(UserLine::compose([
                UserLine::authored("corrupt cache object "),
                UserLine::oid_value(oid),
            ]))
            .with_annotation("corrupt cache object"),
        )
    });
    let paths = sync
        .conflicts
        .iter()
        .chain(sync.obstructed.iter().map(|(path, _)| path))
        .chain(sync.missing.iter().map(|(path, _)| path))
        .chain(outcome.repair_failures.iter().map(|failure| &failure.path))
        .chain(corrupted.iter().map(|(path, _)| path));
    render_groups(
        output,
        paths,
        [
            &mut conflicts,
            &mut obstructions,
            &mut missing,
            &mut repairs,
            &mut corrupt,
        ],
    )
}

/// If the list is capped, reserve an example from each problem group before
/// filling the remaining rows. Full reports retain the original group order.
fn render_groups<'a, const N: usize>(
    output: &mut Output<'_>,
    paths: impl Iterator<Item = &'a gat_core::lexical_path::GatPath>,
    mut groups: [&mut dyn ExactSizeIterator<Item = ListRow>; N],
) -> Result<(), WriteFailure> {
    let total = groups.iter().map(ExactSizeIterator::len).sum();
    if total == 0 {
        return Ok(());
    }
    output.section(Stream::Stderr);
    let layout = output.layout(Stream::Stderr);
    if layout.detail_mode() == DetailMode::Full {
        return render_full_paths(output, Stream::Stderr, paths, groups.into_iter().flatten());
    }
    let selection = layout.budget(total).take(total);
    let mut examples = Vec::new();
    if selection.omitted > 0 {
        examples.extend(groups.iter_mut().filter_map(Iterator::next));
    }
    render_selected_rows(
        output,
        examples.into_iter().chain(groups.into_iter().flatten()),
        Stream::Stderr,
        selection,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::{OutputLayout, strip_ansi};
    use gat_command::SelectionScope;
    use gat_core::lexical_path::GatPath;
    use gat_core::oid::Oid;

    fn report() -> SyncOutcome {
        SyncOutcome {
            scope: SelectionScope::Unrestricted,
            outcome: gat_engine::SyncOutcome::default(),
            fetched: 0,
            repaired: 0,
            repair_failures: Vec::new(),
            reshaped: None,
            shallow: false,
        }
    }

    fn text(report: &SyncOutcome, command: &'static str, width: usize, full: bool) -> String {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut stdout, &mut stderr);
        output.set_layouts(
            OutputLayout::default(),
            OutputLayout::bounded(width).with_full_output(full),
        );
        render(&mut output, report, command).unwrap();
        assert!(stdout.is_empty());
        let plain = strip_ansi(&String::from_utf8(stderr).unwrap());
        assert!(!plain.starts_with('\n'));
        assert!(!plain.contains("\n\n\n"));
        plain
    }

    #[test]
    fn only_visible_rows_are_projected_and_each_group_gets_an_example() {
        for full in [false, true] {
            let mut projected = 0;
            let mut large = (0..1000_i32).map(|i| {
                projected += 1;
                ListRow::new(ListStatus::Conflict, UserLine::number(i64::from(i)))
            });
            let mut small = std::iter::once(ListRow::new(ListStatus::Warning, "last".into()));
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            render_groups(&mut output, std::iter::empty(), [&mut large, &mut small]).unwrap();
            let plain = strip_ansi(&String::from_utf8(stderr).unwrap());
            assert_eq!(projected, if full { 1000 } else { 18 });
            assert!(plain.contains("last"));
            assert_eq!(plain.contains("982 more rows"), !full);
            assert_eq!(plain.ends_with("last\n"), full);
            assert!(stdout.is_empty());
        }
    }

    #[test]
    fn heading_failure_prevents_projection() {
        struct RejectWrites;
        impl std::io::Write for RejectWrites {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut outcome = report();
        outcome.outcome.missing.push((
            GatPath::parse_canonical("data.bin").unwrap(),
            Oid::from_bytes([7; 32]),
        ));
        let _ = gat_core::oid::test_support::take_to_hex_calls();
        assert!(
            render(
                &mut Output::new(&mut Vec::new(), &mut RejectWrites),
                &outcome,
                "Sync"
            )
            .is_err()
        );
        assert_eq!(gat_core::oid::test_support::take_to_hex_calls(), 0);
    }

    #[test]
    fn scope_precedes_conflicts_and_recovery_even_in_full_rows() {
        for scope in [SelectionScope::Explicit, SelectionScope::Configured] {
            let mut result = report();
            result.scope = scope;
            result
                .outcome
                .conflicts
                .push(GatPath::parse_canonical("a.bin").unwrap());
            for command in ["Sync", "Pull"] {
                for full in [false, true] {
                    let plain = text(&result, command, 100, full);
                    let note = super::super::selection_scope_note(scope).unwrap();
                    assert!(
                        plain.starts_with(&format!(
                            "! {command} incomplete: 1 conflict\n\nhint: {}",
                            note.as_str()
                        )),
                        "{plain}"
                    );
                    assert!(plain.contains("a.bin  local edits preserved"));
                    let joined = plain.split_whitespace().collect::<Vec<_>>().join(" ");
                    assert!(
                        joined.contains("from the same directory with the same selection options")
                    );
                    assert!(joined.contains("overwrite or remove local edits"));
                    assert!(!plain.contains("gat sync --force"));
                }
            }
        }
    }

    #[test]
    fn interrupted_planning_reports_only_confirmed_effects() {
        let mut result = report();
        result.outcome.dry_run = true;
        result.outcome.rematerialized = 3;
        assert!(interrupted_changes(&result).is_none());
        result.fetched = 1;
        assert_eq!(
            interrupted_changes(&result).unwrap().as_str(),
            "fetched 1 object"
        );
    }

    #[test]
    fn previews_name_planned_removal_and_recreation_without_past_tense() {
        let mut result = report();
        result.outcome.removed = 1;
        result.outcome.rematerialized = 3;
        result.outcome.dry_run = true;
        assert_eq!(
            text(&result, "Sync", 100, false),
            "→ Sync preview: would recreate 3 files, would remove 1 file\n"
        );
    }

    #[test]
    fn preview_recommends_cache_only_recovery_before_rechecking_local_edits() {
        let mut result = report();
        result.outcome.dry_run = true;
        result
            .outcome
            .conflicts
            .push(GatPath::parse_canonical("edited").unwrap());
        result.outcome.missing.push((
            GatPath::parse_canonical("missing").unwrap(),
            Oid::from_bytes([1; 32]),
        ));
        result.outcome.corrupted.push((
            GatPath::parse_canonical("corrupt").unwrap(),
            Oid::from_bytes([2; 32]),
        ));
        let plain = text(&result, "Sync", 39, false);
        let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words.contains("would keep local edits"));
        assert!(words.contains("same selection options"));
        assert_eq!(words.matches("`gat fetch`").count(), 1);
        assert!(words.contains("without changing working files"));
        assert!(words.contains("repeat the original preview with the same options"));
        assert!(!words.contains("gat sync --fetch"));
        assert!(!words.contains("gat sync --repair"));

        result.outcome.dry_run = false;
        let applied = text(&result, "Sync", 39, false);
        assert_eq!(applied.matches("`gat sync --fetch --repair`").count(), 1);
        assert!(!applied.contains("`gat sync --repair`"));
        assert!(!applied.contains("`gat sync --fetch`"));
        assert!(applied.contains("corrupt cache object"));
    }

    #[test]
    fn paths_count_separately_even_when_their_content_is_identical() {
        let mut result = report();
        let oid = Oid::from_bytes([7; 32]);
        for path in ["a.bin", "b.bin"] {
            result
                .outcome
                .missing
                .push((GatPath::parse_canonical(path).unwrap(), oid));
        }
        result.outcome.obstructed.push((
            GatPath::parse_canonical("data").unwrap(),
            gat_engine::SyncObstruction::Directory,
        ));
        result.outcome.obstructed.push((
            GatPath::parse_canonical("model/data").unwrap(),
            gat_engine::SyncObstruction::Ancestor,
        ));
        for width in [39, 40, 100] {
            let plain = text(&result, "Sync", width, false);
            let joined = plain.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(joined.contains("2 paths missing cached content"));
            assert_eq!(joined.matches("uncached").count(), 2);
            assert!(joined.contains("directory containing unmanaged data"));
            assert!(joined.contains("file in a parent directory"));
            assert!(joined.contains("does not clear these obstructions"));
            assert!(!joined.contains("gat sync --force"));
        }
        let full = text(&result, "Sync", 100, true);
        assert_eq!(full.matches(&oid.to_hex()).count(), 2);
    }

    #[test]
    fn failed_repair_names_the_problem_once_without_asking_for_an_identical_retry() {
        let path = GatPath::parse_canonical("data.bin").unwrap();
        let oid = Oid::from_bytes([0xaa; 32]);
        let mut result = report();
        result.outcome.corrupted.push((path.clone(), oid));
        result.repair_failures.push(gat_command::RepairFailure {
            path,
            oid,
            error: std::sync::Arc::new(gat_command::RepairError::UnknownRemoteOverride(
                gat_engine::UnknownRemoteOverrideError {
                    name: "missing".into(),
                },
            )),
        });
        for full in [false, true] {
            let plain = text(&result, "Sync", 39, full);
            let joined = plain.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(plain.matches("data.bin").count(), 1);
            assert!(joined.contains("does not name a configured remote"));
            assert!(!plain.contains("gat sync --repair"));
            assert_eq!(plain.contains(&oid.to_hex()), full);
        }
        result.repair_failures[0].error = std::sync::Arc::new(gat_command::RepairError::DataPlane(
            gat_engine::ReceiveError::Cancelled,
        ));
        let cancelled = text(&result, "Sync", 100, false);
        assert!(cancelled.contains("repair cancelled"));
        assert!(!cancelled.contains("follow-up commands"));
        result.outcome.corrupted.clear();
        let resolved = text(&result, "Sync", 100, false);
        assert!(resolved.contains("repair failed:"));
        assert!(!resolved.contains("hint:"));
    }
}
