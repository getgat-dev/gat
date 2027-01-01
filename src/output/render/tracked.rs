//! Tracked-file reports: `add`, `rm`, `status`, `diff` and `ls-files`.

use super::{render_scope_note, resource_heading, selection_scope_note};
use crate::output::layout::DetailMode;
use crate::output::list::{render_paths, render_projected_rows, render_selected_rows};
use crate::output::rows;
use crate::output::rows::RowDetail;
use crate::output::terminal as ui;
use crate::output::{Output, RecordFormat, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::{CachePresence, DiffOutcome, DiffTarget};
use gat_core::lexical_path::GatPath;
use gat_core::name::MountName;

pub(super) fn render_added(
    output: &mut Output<'_>,
    outcome: &gat_command::AddOutcome,
) -> Result<(), WriteFailure> {
    let mut eligible = outcome
        .rows
        .iter()
        .filter(|row| row.file_count != Some(0))
        .peekable();
    // A single dot looks like an empty or truncated row. Say what it
    // represents in the summary when the root was the only operand.
    let root_only =
        eligible.peek().is_some_and(|row| row.path.is_root()) && eligible.clone().nth(1).is_none();
    ui::success_heading(
        output,
        Stream::Stdout,
        &UserLine::authored("Add"),
        &UserLine::compose([
            UserLine::authored("processed "),
            UserLine::counted(outcome.added_count, "file", "files"),
            UserLine::authored(if root_only {
                " from the repository root"
            } else {
                ""
            }),
        ]),
    )?;
    if root_only {
        return ui::hints(output, Stream::Stdout, &add_hints(outcome));
    }
    if eligible.peek().is_some() {
        output.section(Stream::Stdout);
    }
    let detail =
        |row: &gat_command::AddedRow| row.file_count.filter(|count| *count < outcome.added_count);
    let project = |row: &gat_command::AddedRow| {
        let path = add_label(row);
        match detail(row) {
            Some(count) => rows::ListRow::with_metadata(
                rows::ListStatus::Neutral,
                path,
                RowDetail::message(UserLine::counted(count, "file", "files").secondary()),
            ),
            None => rows::ListRow::new(rows::ListStatus::Neutral, path),
        }
    };
    // Only directories have counts. Include the trailing slash without
    // constructing a second copy of every directory label.
    let aligned = |row: &gat_command::AddedRow| {
        detail(row).map(|_| row.path.as_path().map_or(1, ui::path_width) + 1)
    };
    render_projected_rows(output, eligible, Stream::Stdout, aligned, project)?;
    ui::hints(output, Stream::Stdout, &add_hints(outcome))
}

fn add_label(row: &gat_command::AddedRow) -> UserLine {
    let path = UserLine::gat_subpath(&row.path);
    if row.file_count.is_some() {
        UserLine::compose([path, UserLine::authored("/")])
    } else {
        path
    }
}

/// An excluded entry can match several selectors, even though each eligible
/// file is processed once. Counts describe matches, not unique skipped paths.
fn add_hints(outcome: &gat_command::AddOutcome) -> Vec<UserLine> {
    let mut hints = Vec::new();
    if outcome.added_count == 0 && outcome.exclusions.is_empty() {
        hints.push(UserLine::authored("No eligible files found."));
    }
    let mut ignored = false;
    for exclusion in &outcome.exclusions {
        let reason = match exclusion.reason {
            gat_engine::AddExclusionReason::GatIgnore => "ignored by .gatignore",
            gat_engine::AddExclusionReason::GitTracked => "tracked by Git",
            gat_engine::AddExclusionReason::MoveBackup => {
                hints.push(UserLine::compose([
                    UserLine::authored("Skipped "),
                    UserLine::counted(exclusion.directories, "backup", "backups"),
                    UserLine::authored(" of an interrupted "),
                    UserLine::command("gat mv"),
                    UserLine::authored(". Before you delete "),
                    UserLine::identifier(".gat-move-*"),
                    UserLine::authored(", check it for the only copy of a file."),
                ]));
                continue;
            }
        };
        if exclusion.files != 0 {
            hints.push(UserLine::compose([
                UserLine::authored("Skipped "),
                UserLine::counted(exclusion.files, "file match", "file matches"),
                UserLine::authored(" "),
                UserLine::authored(reason),
                UserLine::authored("."),
            ]));
        }
        if exclusion.directories != 0 {
            hints.push(UserLine::compose([
                UserLine::authored("Skipped "),
                UserLine::counted(
                    exclusion.directories,
                    "directory match",
                    "directory matches",
                ),
                UserLine::authored(" "),
                UserLine::authored(reason),
                UserLine::authored(". Contents were not scanned and may contain glob matches."),
            ]));
        }
        ignored |= exclusion.reason == gat_engine::AddExclusionReason::GatIgnore;
    }
    if ignored {
        hints.push(UserLine::use_hint(
            "--force",
            " only if you intend to include all ignored files in this selection.",
        ));
    }
    hints
}

pub(super) fn render_removed(
    output: &mut Output<'_>,
    outcome: &gat_command::RemoveOutcome,
) -> Result<(), WriteFailure> {
    ui::success_heading(
        output,
        Stream::Stdout,
        &UserLine::authored("Untracked"),
        &UserLine::counted(outcome.paths.len(), "file", "files"),
    )?;
    ui::paragraph(
        output,
        Stream::Stdout,
        &UserLine::authored(if outcome.cached {
            "Working files were left untouched."
        } else {
            "Removed any working copies that were present."
        }),
        2,
    )?;
    output.section(Stream::Stdout);
    render_paths(
        output,
        outcome.paths.iter().map(Into::into),
        outcome.paths.len(),
        Stream::Stdout,
        rows::ListStatus::Deleted,
    )
}

pub(super) fn render_status(
    output: &mut Output<'_>,
    outcome: &gat_command::StatusOutcome,
) -> Result<(), WriteFailure> {
    let (scope, rows) = match outcome {
        gat_command::StatusOutcome::NoMatchingFiles { scope } => {
            ui::success_heading(
                output,
                Stream::Stdout,
                &UserLine::authored("Selected paths"),
                &UserLine::authored("no tracked files match the current selection"),
            )?;
            return render_scope_note(output, Stream::Stdout, *scope);
        }
        gat_command::StatusOutcome::NoTrackedFiles => {
            return ui::success_heading(
                output,
                Stream::Stdout,
                &UserLine::authored("gat.lock"),
                &UserLine::authored("no tracked files"),
            );
        }
        gat_command::StatusOutcome::WorkingTree { scope, rows } => (*scope, rows),
    };
    render_status_entries(output, scope, rows.entries(), |path| {
        rows.mount_for_path(path)
    })
}

fn render_status_entries<'a>(
    output: &mut Output<'_>,
    scope: gat_command::SelectionScope,
    rows: impl ExactSizeIterator<Item = gat_command::StatusRow<'a>> + Clone,
    mount: impl Fn(&GatPath) -> Option<&'a MountName>,
) -> Result<(), WriteFailure> {
    let layout = output.layout(Stream::Stdout);
    let count = rows.len();
    let selection =
        (layout.detail_mode() == DetailMode::Compact).then(|| layout.budget(count).take(count));
    let StatusSummary {
        changes,
        missing,
        preview,
    } = summarize_status(rows.clone(), selection.as_ref().map_or(0, |s| s.visible));
    let status = if missing > 0 {
        rows::ListStatus::Warning
    } else if changes > 0 {
        rows::ListStatus::Pending
    } else {
        rows::ListStatus::Success
    };
    let mut summary = vec![
        if changes > 0 {
            UserLine::counted(changes, "change", "changes")
        } else {
            UserLine::authored("no changes")
        },
        UserLine::authored(" "),
        UserLine::compose([
            UserLine::authored("across "),
            UserLine::counted(count, "file", "files"),
        ])
        .secondary(),
    ];
    if missing > 0 {
        summary.extend([
            UserLine::authored(", "),
            UserLine::counted_state(missing, "uncached"),
        ]);
    }
    ui::status_heading(
        output,
        Stream::Stdout,
        status,
        &UserLine::authored("gat.lock"),
        &UserLine::compose(summary),
    )?;
    render_scope_note(output, Stream::Stdout, scope)?;
    if count > 0 {
        output.section(Stream::Stdout);
    }
    let project = |row: gat_command::StatusRow<'a>| status_row(row, mount(row.path));
    if let Some(selection) = selection {
        render_selected_rows(
            output,
            preview.into_iter().map(|row| project(row).project()),
            Stream::Stdout,
            selection,
        )?;
    } else {
        render_tracked_rows(output, rows, |row| row.path, project)?;
    }
    if missing > 0 {
        // An explicit root selector may have overridden a configured default,
        // even when the resulting scope covers the whole repository.
        ui::hints(
            output,
            Stream::Stdout,
            &[UserLine::run_hint(
                "gat fetch",
                " from the same directory with the same selection options to retrieve missing cache objects.",
            )],
        )?;
    }
    Ok(())
}

struct StatusSummary<'a> {
    changes: usize,
    missing: usize,
    preview: Vec<gat_command::StatusRow<'a>>,
}

/// Count the whole inventory once. Retain at most a preview of each priority
/// in path order, and no extra rows at all for a full report.
fn summarize_status<'a>(
    rows: impl Iterator<Item = gat_command::StatusRow<'a>> + Clone,
    limit: usize,
) -> StatusSummary<'a> {
    use gat_command::{CachePresence, StatusChange};

    let mut changes = 0;
    let mut missing = 0;
    let mut first_uncached = None;
    let mut preview = Vec::new();
    let mut uncached = Vec::new();
    for row in rows.clone() {
        let absent = row.change.cache_presence() == Some(CachePresence::Missing);
        if absent {
            missing += 1;
            first_uncached.get_or_insert(row);
        }
        if !matches!(row.change, StatusChange::Unchanged { .. }) {
            changes += 1;
            if preview.len() < limit {
                preview.push(row);
            }
        } else if absent && uncached.len() < limit {
            uncached.push(row);
        }
    }
    // If ordinary inventory rows are needed, they must come from the
    // first `limit` paths. Never scan the whole inventory again.
    let ordinary = rows.take(limit).filter(|row| {
        matches!(
            row.change,
            StatusChange::Unchanged {
                cache: CachePresence::Present,
                ..
            }
        )
    });
    preview.extend(
        uncached
            .into_iter()
            .chain(ordinary)
            .take(limit - preview.len()),
    );
    // A long run of cached changes must not hide the warning's cause.
    if let Some(first) = first_uncached
        && !preview
            .iter()
            .any(|row| row.change.cache_presence() == Some(CachePresence::Missing))
        && let Some(last) = preview.last_mut()
    {
        *last = first;
    }
    StatusSummary {
        changes,
        missing,
        preview,
    }
}

struct TrackedRow<'a> {
    path: &'a GatPath,
    status: rows::ListStatus,
    detail: TrackedDetail,
    mount: Option<&'a MountName>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TrackedDetail {
    Change(&'static str),
    Availability(Option<&'static str>, CachePresence),
}

impl TrackedRow<'_> {
    fn metadata(&self) -> UserLine {
        let detail = match self.detail {
            TrackedDetail::Change(label) => UserLine::authored(label),
            TrackedDetail::Availability(change, presence) => {
                let cache = match presence {
                    CachePresence::Present => UserLine::authored("cached").secondary(),
                    CachePresence::Missing => UserLine::authored("uncached"),
                };
                match change {
                    Some(label) => UserLine::compose([
                        UserLine::authored(label),
                        UserLine::authored(", "),
                        cache,
                    ]),
                    None => cache,
                }
            }
        };
        with_mount_metadata(detail, self.mount)
    }

    fn project(self) -> rows::ListRow {
        let path = UserLine::gat_path(self.path);
        let metadata = self.metadata();
        rows::ListRow::with_metadata(self.status, path, RowDetail::message(metadata))
    }
}

/// Resolve row details only for output, never while measuring path widths.
fn render_tracked_rows<'a, T>(
    output: &mut Output<'_>,
    rows: impl Iterator<Item = T> + Clone,
    path: impl Fn(T) -> &'a GatPath,
    project: impl Fn(T) -> TrackedRow<'a>,
) -> Result<(), WriteFailure> {
    if output.layout(Stream::Stdout).detail_mode() == DetailMode::Compact {
        // Compact rows have no shared column to align.
        return render_projected_rows(
            output,
            rows,
            Stream::Stdout,
            |_| None,
            |row| project(row).project(),
        );
    }
    let columns = ui::FullColumns::measure(rows.clone().map(|row| ui::path_width(path(row))));
    // Adjacent paths often share the same mount and change. Keep one
    // formatted detail, even for reports spanning many different mounts.
    let mut previous = None;
    output.lines(Stream::Stdout, |lines| {
        for row in rows.map(project) {
            let key = (row.detail, row.mount);
            let detail = match &previous {
                Some((prior, detail)) if *prior == key => detail,
                _ => &previous.insert((key, row.metadata())).1,
            };
            columns.path(lines, row.status, row.path.into(), Some(detail))?;
        }
        Ok(())
    })
}

const fn status_row<'a>(
    row: gat_command::StatusRow<'a>,
    mount: Option<&'a MountName>,
) -> TrackedRow<'a> {
    use TrackedDetail::{Availability, Change};
    use gat_command::StatusChange;
    use rows::ListStatus;

    let (status, detail) = match row.change {
        StatusChange::Added { cache, .. } => (ListStatus::Added, Availability(Some("new"), cache)),
        StatusChange::Modified { cache, .. } => {
            (ListStatus::Modified, Availability(Some("changed"), cache))
        }
        StatusChange::Unchanged { cache, .. } => (
            match cache {
                CachePresence::Present => ListStatus::Neutral,
                CachePresence::Missing => ListStatus::Warning,
            },
            Availability(None, cache),
        ),
        StatusChange::Removed => (ListStatus::Deleted, Change("removed")),
    };
    TrackedRow {
        path: row.path,
        status,
        detail,
        mount,
    }
}

fn with_mount_metadata(metadata: UserLine, mount: Option<&MountName>) -> UserLine {
    match mount {
        None => metadata,
        Some(name) => UserLine::compose([
            metadata,
            UserLine::authored(" "),
            UserLine::with_identifier("(mount ", name.as_str(), ")").secondary(),
        ]),
    }
}

pub(super) fn render_diff(
    output: &mut Output<'_>,
    outcome: &DiffOutcome,
) -> Result<(), WriteFailure> {
    let (scope, from, to, rows) = match outcome {
        DiffOutcome::NoChanges { scope, from, to } => (*scope, from, to, None),
        DiffOutcome::Changes {
            scope,
            from,
            to,
            rows,
        } => (*scope, from, to, Some(rows)),
    };
    let label = UserLine::compose([
        UserLine::authored("Diff "),
        UserLine::identifier(from.as_str()),
        UserLine::authored(".."),
        UserLine::identifier(diff_target_label(to)),
    ]);
    let Some(rows) = rows else {
        ui::success_heading(
            output,
            Stream::Stdout,
            &label,
            &UserLine::authored("no changes"),
        )?;
        return render_scope_note(output, Stream::Stdout, scope);
    };
    ui::action_heading(
        output,
        Stream::Stdout,
        &label,
        &UserLine::counted(rows.len(), "change", "changes").secondary(),
    )?;
    render_scope_note(output, Stream::Stdout, scope)?;
    output.section(Stream::Stdout);
    render_tracked_rows(
        output,
        rows.iter(),
        |row| &row.path,
        |row| {
            let (status, detail) = diff_row_metadata(&row.change);
            TrackedRow {
                path: &row.path,
                status,
                detail: TrackedDetail::Change(detail),
                mount: row.mount.as_ref(),
            }
        },
    )
}

/// Authors the CLI-facing label/wording for one `gat diff` row's change,
/// keeping "new"/"removed"/"changed" prose in root presentation rather
/// than the command crate that only computes the typed change.
const fn diff_row_metadata(change: &gat_command::DiffChange) -> (rows::ListStatus, &'static str) {
    match change {
        gat_command::DiffChange::Added { .. } => (rows::ListStatus::Added, "new"),
        gat_command::DiffChange::Removed => (rows::ListStatus::Deleted, "removed"),
        gat_command::DiffChange::Modified { .. } => (rows::ListStatus::Modified, "changed"),
    }
}

fn diff_target_label(target: &DiffTarget) -> &str {
    match target {
        DiffTarget::Revision(revision) => revision.as_str(),
        DiffTarget::WorkingLock => "working lock",
    }
}

pub(super) fn render_listed_files(
    output: &mut Output<'_>,
    scope: gat_command::SelectionScope,
    entries: &gat_engine::TrackedEntries,
    format: Option<RecordFormat>,
) -> Result<(), WriteFailure> {
    if let Some(format) = format {
        format.render(output, entries.entries())?;
        // Stdout carries only records. Keep the coverage note on stderr.
        return render_scope_note(output, Stream::Stderr, scope);
    }
    let total = entries.total();
    let count = UserLine::count(total);
    resource_heading(
        output,
        "Tracked files",
        if total == 0 { count } else { count.secondary() },
    )?;
    let mut hints = Vec::new();
    if total == 0 && scope != gat_command::SelectionScope::Unrestricted {
        hints.push(UserLine::authored(
            "No tracked files match the current selection.",
        ));
    }
    hints.extend(selection_scope_note(scope));
    ui::hints(output, Stream::Stdout, &hints)?;
    if total > 0 {
        output.section(Stream::Stdout);
        render_paths(
            output,
            entries.entries().map(|row| row.path),
            total,
            Stream::Stdout,
            rows::ListStatus::Neutral,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Outcome;
    use crate::output::list::render_projected_rows;
    use crate::output::render::render;
    use gat_core::lexical_path::GatPath;

    #[test]
    fn ignored_selection_has_normal_contrast_guidance_without_zero_or_sample_rows() {
        let outcome = gat_command::AddOutcome {
            rows: vec![gat_command::AddedRow {
                path: gat_core::lexical_path::GatSubpath::Path(
                    gat_core::lexical_path::GatPath::parse_canonical("small-files").unwrap(),
                ),
                file_count: Some(0),
            }],
            added_count: 0,
            exclusions: vec![gat_engine::AddExclusion {
                reason: gat_engine::AddExclusionReason::GatIgnore,
                files: 1000,
                directories: 0,
            }],
        };
        let mut stdout = Vec::new();
        render(
            &mut Output::new(&mut stdout, &mut Vec::new()),
            Outcome::Added(outcome),
        )
        .unwrap();
        let styled = String::from_utf8(stdout).unwrap();
        let hints: Vec<_> = styled
            .lines()
            .filter(|line| line.contains("hint:"))
            .collect();
        assert_eq!(hints.len(), 2);
        assert!(hints.iter().all(|line| line.starts_with("hint:")));
        assert_eq!(
            crate::output::strip_ansi(&styled),
            "✓ Add: processed 0 files\n\nhint: Skipped 1000 file matches ignored by .gatignore.\n\
             hint: Use `--force` only if you intend to include all ignored files in this selection.\n"
        );
    }

    #[test]
    fn a_move_backup_is_reported_as_a_possible_only_copy() {
        let hints = add_hints(&gat_command::AddOutcome {
            rows: Vec::new(),
            added_count: 0,
            exclusions: vec![gat_engine::AddExclusion {
                reason: gat_engine::AddExclusionReason::MoveBackup,
                files: 0,
                directories: 1,
            }],
        });
        let lines: Vec<_> = hints.iter().map(ToString::to_string).collect();
        assert_eq!(
            lines,
            [
                "Skipped 1 backup of an interrupted `gat mv`. Before you delete .gat-move-*, \
                 check it for the only copy of a file."
            ]
        );
    }

    #[test]
    fn hints_summarize_exclusions() {
        let outcome = gat_command::AddOutcome {
            rows: Vec::new(),
            added_count: 0,
            exclusions: vec![gat_engine::AddExclusion {
                reason: gat_engine::AddExclusionReason::GatIgnore,
                files: 9,
                directories: 2,
            }],
        };
        let lines: Vec<_> = add_hints(&outcome)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(lines.iter().any(|line| {
            line.contains(
                "Skipped 2 directory matches ignored by .gatignore. Contents were not scanned",
            )
        }));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("may contain glob matches"))
        );
        assert!(lines.iter().any(|line| line.contains("--force")));
        assert!(lines.iter().all(|line| !line.contains('\x1b')));
    }

    #[test]
    fn an_empty_selection_says_so_and_does_not_suggest_force() {
        let outcome = gat_command::AddOutcome {
            rows: Vec::new(),
            added_count: 0,
            exclusions: Vec::new(),
        };
        let lines: Vec<_> = add_hints(&outcome)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(lines, ["No eligible files found."]);
    }

    #[test]
    fn full_and_compact_add_align_counts_after_quoted_directory_names() {
        let outcome = gat_command::AddOutcome {
            rows: ["a", "日 "]
                .map(|name| gat_command::AddedRow {
                    path: gat_core::lexical_path::GatSubpath::parse_canonical(name).unwrap(),
                    file_count: Some(1),
                })
                .into(),
            added_count: 2,
            exclusions: Vec::new(),
        };
        for full in [false, true] {
            let layout = crate::output::OutputLayout::default().with_full_output(full);
            let text = crate::output::rendered(Stream::Stdout, layout, |output| {
                render_added(output, &outcome)
            });
            let plain = crate::output::strip_ansi(&text);
            assert!(
                plain.ends_with("   a/      1 file\n   \"日 \"/  1 file\n"),
                "{plain}"
            );
        }
    }

    #[test]
    fn mutation_reports_count_once_and_distinguish_working_file_effects() {
        let path = GatPath::parse_canonical("data.bin").unwrap();
        for (outcome, expected) in [
            (
                Outcome::Added(gat_command::AddOutcome {
                    rows: vec![gat_command::AddedRow {
                        path: gat_core::lexical_path::GatSubpath::Path(path.clone()),
                        file_count: None,
                    }],
                    added_count: 1,
                    exclusions: Vec::new(),
                }),
                "✓ Add: processed 1 file\n\n   data.bin\n",
            ),
            (
                Outcome::Added(gat_command::AddOutcome {
                    rows: vec![gat_command::AddedRow {
                        path: gat_core::lexical_path::GatSubpath::Path(
                            GatPath::parse_canonical("data").unwrap(),
                        ),
                        file_count: Some(24),
                    }],
                    added_count: 24,
                    exclusions: Vec::new(),
                }),
                "✓ Add: processed 24 files\n\n   data/\n",
            ),
            (
                Outcome::Added(gat_command::AddOutcome {
                    rows: vec![gat_command::AddedRow {
                        path: gat_core::lexical_path::GatSubpath::Root,
                        file_count: Some(12),
                    }],
                    added_count: 12,
                    exclusions: Vec::new(),
                }),
                "✓ Add: processed 12 files from the repository root\n",
            ),
            (
                Outcome::Removed(gat_command::RemoveOutcome {
                    paths: vec![path.clone()],
                    cached: true,
                }),
                "✓ Untracked: 1 file\n  Working files were left untouched.\n\nD  data.bin\n",
            ),
            (
                Outcome::Removed(gat_command::RemoveOutcome {
                    paths: vec![path],
                    cached: false,
                }),
                "✓ Untracked: 1 file\n  Removed any working copies that were present.\n\nD  data.bin\n",
            ),
            (
                Outcome::Added(gat_command::AddOutcome {
                    rows: Vec::new(),
                    added_count: 0,
                    exclusions: Vec::new(),
                }),
                "✓ Add: processed 0 files\n\nhint: No eligible files found.\n",
            ),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            render(&mut Output::new(&mut stdout, &mut stderr), outcome).unwrap();
            assert_eq!(
                crate::output::strip_ansi(&String::from_utf8(stdout).unwrap()),
                expected
            );
            assert!(stderr.is_empty());
        }
    }

    #[derive(Clone)]
    struct StatusRow {
        path: GatPath,
        change: gat_command::StatusChange,
        mount: Option<MountName>,
    }

    impl StatusRow {
        fn view(&self) -> gat_command::StatusRow<'_> {
            gat_command::StatusRow {
                path: &self.path,
                change: self.change,
            }
        }

        fn tracked(&self) -> TrackedRow<'_> {
            status_row(self.view(), self.mount.as_ref())
        }

        fn render(
            rows: &[Self],
            output: &mut Output<'_>,
            scope: gat_command::SelectionScope,
        ) -> Result<(), WriteFailure> {
            let lookups = std::cell::Cell::new(0);
            render_status_entries(output, scope, rows.iter().map(Self::view), |path| {
                lookups.set(lookups.get() + 1);
                rows.iter().find(|row| row.path == *path)?.mount.as_ref()
            })?;
            let mut budget = output.layout(Stream::Stdout).budget(rows.len());
            assert_eq!(lookups.get(), budget.take(rows.len()).visible);
            Ok(())
        }
    }

    fn status_text(
        rows: Vec<StatusRow>,
        scope: gat_command::SelectionScope,
        width: usize,
        full: bool,
    ) -> String {
        let layout = crate::output::OutputLayout::bounded(width).with_full_output(full);
        let styled = crate::output::rendered(Stream::Stdout, layout, |output| {
            StatusRow::render(&rows, output, scope)
        });
        crate::output::strip_ansi(&styled)
    }

    #[test]
    fn compact_status_prioritizes_changes_then_uncached_paths_and_full_keeps_path_order() {
        use gat_command::{CachePresence, SelectionScope, StatusChange};
        let oid = gat_core::oid::Oid::from_bytes([0xaa; 32]);
        for total in [19, 20, 21, 24] {
            let rows: Vec<_> = (0..total)
                .map(|index| StatusRow {
                    path: GatPath::parse_canonical(&format!("file-{index:02}.bin")).unwrap(),
                    change: match total - index {
                        1 => StatusChange::Added {
                            oid,
                            cache: CachePresence::Missing,
                        },
                        2 => StatusChange::Modified {
                            oid,
                            cache: CachePresence::Present,
                        },
                        3 => StatusChange::Removed,
                        4 => StatusChange::Unchanged {
                            oid,
                            cache: CachePresence::Missing,
                        },
                        _ => StatusChange::Unchanged {
                            oid,
                            cache: CachePresence::Present,
                        },
                    },
                    mount: None,
                })
                .collect();
            for full in [false, true] {
                let text = status_text(rows.clone(), SelectionScope::Unrestricted, 100, full);
                assert!(text.starts_with(&format!(
                    "! gat.lock: 3 changes across {total} files, 2 uncached"
                )));
                let visible = if full || total <= 20 { total } else { 19 };
                let order: Vec<_> = if full {
                    (0..total).collect()
                } else {
                    (total - 3..total)
                        .chain([total - 4])
                        .chain(0..total - 4)
                        .collect()
                };
                let files: Vec<_> = text.lines().filter(|line| line.contains(".bin")).collect();
                assert_eq!(files.len(), visible);
                for (line, index) in files.iter().zip(order) {
                    assert!(line.contains(&format!("file-{index:02}.bin")), "{text}");
                }
                if total > visible {
                    assert!(text.contains(&format!(
                        "(... {} more rows, use -o to show all)",
                        total - visible
                    )));
                } else {
                    assert!(!text.contains("more rows"));
                }
            }
        }
    }

    #[test]
    fn many_cached_changes_leave_room_for_the_uncached_path_and_scoped_recovery() {
        use gat_command::{CachePresence, SelectionScope, StatusChange};
        for scope in [
            SelectionScope::Unrestricted,
            SelectionScope::Configured,
            SelectionScope::Explicit,
        ] {
            let rows = (0..24)
                .map(|index| StatusRow {
                    path: GatPath::parse_canonical(&format!("file-{index:02}.bin")).unwrap(),
                    change: StatusChange::Added {
                        oid: gat_core::oid::Oid::from_bytes([0xaa; 32]),
                        cache: if index == 23 {
                            CachePresence::Missing
                        } else {
                            CachePresence::Present
                        },
                    },
                    mount: None,
                })
                .collect();
            let text = status_text(rows, scope, 100, false);
            assert!(text.starts_with("! gat.lock: 24 changes across 24 files, 1 uncached"));
            assert!(text.contains("A  file-23.bin  new, uncached"), "{text}");
            assert!(!text.contains("file-18.bin"));
            assert_eq!(text.matches(".bin").count(), 19);
            assert!(text.contains("(... 5 more rows, use -o to show all)"));
            assert_eq!(
                text.matches(
                    "Run `gat fetch` from the same directory with the same selection options"
                )
                .count(),
                1
            );
            if scope != SelectionScope::Unrestricted {
                assert!(text.find("hint:").unwrap() < text.find("file-00.bin").unwrap());
            }
        }
    }

    #[test]
    fn streamed_full_rows_match_group_alignment_and_escape_dynamic_paths() {
        let oid = gat_core::oid::Oid::from_bytes([7; 32]);
        let added = gat_command::StatusChange::Added {
            oid,
            cache: gat_command::CachePresence::Missing,
        };
        let removed = gat_command::StatusChange::Removed;
        let source = [
            ("a", added, None),
            ("unmounted-deletion-does-not-pad-other-rows", removed, None),
            ("日本語/line\n\u{202e}", removed, Some("models".into())),
            ("é", added, Some("models".into())),
        ]
        .map(|(path, change, mount)| StatusRow {
            path: GatPath::parse_canonical(path).unwrap(),
            change,
            mount,
        });
        let mut streamed = Vec::new();
        let mut grouped = Vec::new();
        let mut stderr = Vec::new();
        let mut out = Output::new(&mut streamed, &mut stderr);
        out.set_full_output(true);
        render_tracked_rows(&mut out, source.iter(), |row| &row.path, StatusRow::tracked).unwrap();
        let mut out = Output::new(&mut grouped, &mut stderr);
        out.set_full_output(true);
        render_projected_rows(
            &mut out,
            source.iter(),
            Stream::Stdout,
            |row| Some(ui::path_width(&row.path)),
            |row| row.tracked().project(),
        )
        .unwrap();
        assert_eq!(streamed, grouped);
        let text = String::from_utf8(streamed).unwrap();
        assert_eq!(text.lines().count(), source.len());
        assert!(text.contains(r"line\n\u{202e}"));
    }

    #[test]
    fn uncached_files_have_a_warning_and_visible_cache_status_in_both_layouts() {
        for width in [39, 40] {
            let text = status_text(
                vec![StatusRow {
                    path: GatPath::parse_canonical("data.bin").unwrap(),
                    change: gat_command::StatusChange::Unchanged {
                        oid: gat_core::oid::Oid::from_bytes([0xaa; 32]),
                        cache: gat_command::CachePresence::Missing,
                    },
                    mount: None,
                }],
                gat_command::SelectionScope::Unrestricted,
                width,
                false,
            );
            assert!(
                text.split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .contains("! data.bin uncached"),
                "{text}"
            );
        }
    }

    #[test]
    fn diff_renders_every_constructible_change() {
        let oid = gat_core::oid::Oid::from_bytes([7; 32]);
        for (change, label) in [
            (gat_command::DiffChange::Added { oid }, "new"),
            (gat_command::DiffChange::Removed, "removed"),
            (gat_command::DiffChange::Modified { oid }, "changed"),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            render(
                &mut Output::new(&mut stdout, &mut stderr),
                Outcome::Diff(DiffOutcome::Changes {
                    scope: gat_command::SelectionScope::Unrestricted,
                    from: gat_core::git::GitRevisionSpec::from_string("HEAD".into()),
                    to: DiffTarget::WorkingLock,
                    rows: vec![gat_command::DiffRow {
                        path: GatPath::parse_canonical("data.bin").unwrap(),
                        change,
                        mount: None,
                    }],
                }),
            )
            .unwrap();
            let text = String::from_utf8(stdout).unwrap();
            assert!(text.contains("data.bin"));
            assert!(text.contains(label));
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn status_separates_cache_and_mount_context_from_changes_and_missing_content() {
        use gat_command::{SelectionScope, StatusChange};
        let oid = gat_core::oid::Oid::from_bytes([0; 32]);
        for full in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            let rows = [("a", CachePresence::Present), ("b", CachePresence::Missing)].map(
                |(path, cache)| StatusRow {
                    path: GatPath::parse_canonical(path).unwrap(),
                    change: StatusChange::Modified { oid, cache },
                    mount: Some("vendor".into()),
                },
            );
            StatusRow::render(&rows, &mut output, SelectionScope::Explicit).unwrap();
            let text = String::from_utf8(stdout).unwrap();
            assert_eq!(
                text.matches("Results cover selected paths only.").count(),
                1
            );
            assert!(stderr.is_empty());
            let mount = ui::dim("(mount vendor)");
            assert!(
                text.contains(&format!(
                    "2 changes {}, 1 uncached",
                    ui::dim("across 2 files")
                )),
                "{text:?}"
            );
            assert!(text.contains(&format!("a  changed, {} {mount}", ui::dim("cached"))));
            assert!(text.contains(&format!("b  changed, uncached {mount}")));
            assert!(
                text.lines()
                    .filter(|line| line.starts_with("hint:"))
                    .all(|line| !line.contains('\u{1b}'))
            );
        }
    }

    #[test]
    fn full_status_distinguishes_adjacent_mounts_and_changes() {
        use gat_command::{SelectionScope, StatusChange};
        let rows = [
            ("a/1", Some("a"), StatusChange::Removed),
            ("a/2", Some("a"), StatusChange::Removed),
            ("b/3", Some("b"), StatusChange::Removed),
            (
                "b/4",
                Some("b"),
                StatusChange::Modified {
                    oid: gat_core::oid::Oid::from_bytes([0; 32]),
                    cache: gat_command::CachePresence::Present,
                },
            ),
            ("c/5", None, StatusChange::Removed),
        ]
        .into_iter()
        .map(|(path, mount, change)| StatusRow {
            path: GatPath::parse_canonical(path).unwrap(),
            mount: mount.map(Into::into),
            change,
        })
        .collect();
        let text = status_text(rows, SelectionScope::Unrestricted, 80, true);
        assert!(
            text.ends_with(concat!(
                "D  a/1  removed (mount a)\n",
                "D  a/2  removed (mount a)\n",
                "D  b/3  removed (mount b)\n",
                "M  b/4  changed, cached (mount b)\n",
                "D  c/5  removed\n",
            )),
            "{text}"
        );
    }

    #[test]
    fn mount_metadata_follows_existing_status_details() {
        let path = GatPath::parse_canonical("vendor/data.bin").unwrap();
        let oid = gat_core::oid::Oid::from_bytes([0xaa; 32]);
        for (change, expected) in [
            (
                gat_command::StatusChange::Added {
                    oid,
                    cache: gat_command::CachePresence::Present,
                },
                "new, cached (mount models)",
            ),
            (
                gat_command::StatusChange::Unchanged {
                    oid,
                    cache: gat_command::CachePresence::Missing,
                },
                "uncached (mount models)",
            ),
            (
                gat_command::StatusChange::Modified {
                    oid,
                    cache: gat_command::CachePresence::Present,
                },
                "changed, cached (mount models)",
            ),
            (gat_command::StatusChange::Removed, "removed (mount models)"),
        ] {
            let row = StatusRow {
                path: path.clone(),
                change,
                mount: Some("models".into()),
            }
            .tracked()
            .project();
            let mut stdout = Vec::new();
            render_projected_rows(
                &mut Output::new(&mut stdout, &mut Vec::new()),
                std::iter::once(row),
                Stream::Stdout,
                |_| None,
                |row| row,
            )
            .unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            assert!(crate::output::strip_ansi(&styled).ends_with(&format!("{expected}\n")));
        }
        assert_eq!(
            with_mount_metadata(UserLine::authored("new"), Some(&"models".into())).as_str(),
            "new (mount models)"
        );
        assert_eq!(
            with_mount_metadata(UserLine::authored("new"), None).as_str(),
            "new"
        );
    }
}
