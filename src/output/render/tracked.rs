//! Tracked-file reports: `add`, `rm`, `status`, `diff` and `ls-files`.

use super::resource::resource_heading;
use super::{no_changes_summary, render_scope_note, selection_scope_note};
use crate::output::list::{render_paths, render_projected_rows};
use crate::output::records::render_records;
use crate::output::rows;
use crate::output::rows::RowDetail;
use crate::output::terminal as ui;
use crate::output::{FileListing, Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::{DiffOutcome, DiffTarget};

pub(super) fn render_added(
    output: &mut Output<'_>,
    outcome: &gat_command::AddOutcome,
) -> Result<(), WriteFailure> {
    ui::success_heading(
        output,
        Stream::Stdout,
        &UserLine::authored("Added"),
        &UserLine::counted(outcome.added_count, "file", "files"),
    )?;
    let mut eligible = outcome
        .rows
        .iter()
        .filter(|row| row.file_count != Some(0))
        .peekable();
    if eligible.peek().is_some() {
        ui::section(output, Stream::Stdout)?;
    }
    render_projected_rows(output, eligible, Stream::Stdout, |row| {
        let path = UserLine::gat_subpath(&row.path);
        match row.file_count {
            Some(count) => rows::ListRow::with_metadata(
                rows::ListStatus::Added,
                path,
                RowDetail::message(UserLine::counted(count, "file", "files")),
            ),
            None => rows::ListRow::new(rows::ListStatus::Added, path),
        }
    })?;
    let hints = add_hints(outcome);
    ui::hints(output, Stream::Stdout, &hints)?;
    ui::section(output, Stream::Stdout)?;
    ui::list_footer(
        output,
        Stream::Stdout,
        &UserLine::counted(outcome.added_count, "file", "files"),
    )?;
    Ok(())
}

/// Optional explanations of selection behavior, shown before the final count.
fn add_hints(outcome: &gat_command::AddOutcome) -> Vec<UserLine> {
    let mut hints = Vec::new();
    if outcome.added_count == 0 && outcome.exclusions.is_empty() {
        hints.push(UserLine::authored("No eligible files found."));
    }
    let mut ignored = false;
    for exclusion in &outcome.exclusions {
        let reason = match exclusion.reason {
            gat_engine::AddExclusionReason::GitIgnore => "ignored by Git",
            gat_engine::AddExclusionReason::GatIgnore => "ignored by .gatignore",
            gat_engine::AddExclusionReason::GitTracked => "tracked by Git",
            gat_engine::AddExclusionReason::Infrastructure => "reserved for Gat/Git infrastructure",
        };
        if exclusion.files != 0 {
            hints.push(UserLine::compose([
                UserLine::authored("Skipped "),
                UserLine::counted(exclusion.files, "file", "files"),
                UserLine::authored(" "),
                UserLine::authored(reason),
                UserLine::authored("."),
            ]));
        }
        if exclusion.directories != 0 {
            let git_ignored = exclusion.reason == gat_engine::AddExclusionReason::GitIgnore;
            hints.push(UserLine::compose([
                UserLine::authored(if git_ignored {
                    "Did not search "
                } else {
                    "Skipped "
                }),
                UserLine::counted(exclusion.directories, "directory", "directories"),
                UserLine::authored(" "),
                UserLine::authored(reason),
                UserLine::authored(if git_ignored {
                    " for additional files (may contain matches)."
                } else {
                    "; contents were not scanned (may contain glob matches)."
                }),
            ]));
            if git_ignored {
                hints.push(UserLine::authored(
                    "Eligible Gat-tracked files were considered separately.",
                ));
            }
        }
        ignored |= matches!(
            exclusion.reason,
            gat_engine::AddExclusionReason::GitIgnore | gat_engine::AddExclusionReason::GatIgnore
        );
    }
    if ignored {
        hints.push(UserLine::authored("Use --force to include ignored files."));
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
        &UserLine::authored("Removed"),
        &UserLine::counted(outcome.paths.len(), "file", "files"),
    )?;
    if !outcome.paths.is_empty() {
        ui::section(output, Stream::Stdout)?;
        render_paths(
            output,
            &outcome.paths,
            outcome.paths.len(),
            Stream::Stdout,
            rows::ListStatus::Deleted,
        )?;
    }
    ui::section(output, Stream::Stdout)?;
    ui::list_footer(
        output,
        Stream::Stdout,
        &UserLine::counted(outcome.paths.len(), "file", "files"),
    )?;
    Ok(())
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
                &UserLine::authored("Gat lock"),
                &UserLine::authored("no gat-tracked files"),
            );
        }
        gat_command::StatusOutcome::WorkingTree { scope, rows } => (*scope, rows),
    };
    let mut changes = 0;
    let mut missing = false;
    for row in rows {
        if !matches!(row.change, gat_command::StatusChange::Unchanged { .. }) {
            changes += 1;
        }
        missing |= row.change.cache_presence() == Some(gat_command::CachePresence::Missing);
    }
    if changes > 0 {
        ui::action_heading(
            output,
            Stream::Stdout,
            &UserLine::authored("Gat lock"),
            &UserLine::counted(changes, "change", "changes"),
        )
    } else {
        ui::success_heading(
            output,
            Stream::Stdout,
            &UserLine::authored("Gat lock"),
            &no_changes_summary(scope),
        )
    }?;
    if !rows.is_empty() {
        ui::section(output, Stream::Stdout)?;
    }
    render_tracked_rows(output, rows.iter().map(status_row))?;
    let mut hints: Vec<_> = selection_scope_note(scope).into_iter().collect();
    if missing {
        hints.push(UserLine::run_hint(
            "gat fetch",
            " to retrieve missing cache objects.",
        ));
    }
    ui::hints(output, Stream::Stdout, &hints)?;
    ui::section(output, Stream::Stdout)?;
    ui::list_footer(output, Stream::Stdout, &changes_footer(changes, rows.len()))
}

fn changes_footer(changes: usize, files: usize) -> UserLine {
    UserLine::compose([
        UserLine::counted(changes, "change", "changes"),
        UserLine::authored(" across "),
        UserLine::counted(files, "file", "files"),
    ])
}

struct TrackedRow<'a> {
    path: &'a gat_core::lexical_path::GatPath,
    status: rows::ListStatus,
    detail: &'static str,
    mount: Option<&'a gat_core::name::MountName>,
}

impl TrackedRow<'_> {
    const fn has_detail(&self) -> bool {
        !self.detail.is_empty() || self.mount.is_some()
    }

    fn project(self) -> rows::ListRow {
        let path = UserLine::gat_path(self.path);
        if self.has_detail() {
            let metadata = with_mount_metadata(UserLine::authored(self.detail), self.mount);
            rows::ListRow::with_metadata(self.status, path, RowDetail::message(metadata))
        } else {
            rows::ListRow::new(self.status, path)
        }
    }
}

fn render_tracked_rows<'a>(
    output: &mut Output<'_>,
    rows: impl Iterator<Item = TrackedRow<'a>> + Clone,
) -> Result<(), WriteFailure> {
    if output.layout(Stream::Stdout).columns().is_some() {
        return render_projected_rows(output, rows, Stream::Stdout, TrackedRow::project);
    }
    let aligned = rows
        .clone()
        .filter(TrackedRow::has_detail)
        .map(|row| row.path);
    for line in ui::full_path_lines(aligned, rows.map(TrackedRow::project)) {
        output.line(Stream::Stdout, format_args!("{line}"))?;
    }
    Ok(())
}

fn status_row(row: &gat_command::StatusRow) -> TrackedRow<'_> {
    use gat_command::{CachePresence, StatusChange};
    use rows::ListStatus;

    let cache_label = |cache| match cache {
        CachePresence::Present => "cached",
        CachePresence::Missing => "uncached",
    };
    let (status, detail) = match row.change {
        StatusChange::Added { cache, .. } => (
            ListStatus::Added,
            match cache {
                CachePresence::Present => "new, cached",
                CachePresence::Missing => "new, uncached",
            },
        ),
        StatusChange::Modified { cache, .. } => (ListStatus::Modified, cache_label(cache)),
        StatusChange::Unchanged { cache, .. } => (ListStatus::Success, cache_label(cache)),
        StatusChange::Removed => (ListStatus::Deleted, ""),
    };
    TrackedRow {
        path: &row.path,
        status,
        detail,
        mount: row.mount.as_ref(),
    }
}

fn with_mount_metadata(metadata: UserLine, mount: Option<&gat_core::name::MountName>) -> UserLine {
    match mount {
        None => metadata,
        Some(name) => {
            let prefix = if metadata.as_str().is_empty() {
                "(mount "
            } else {
                " (mount "
            };
            UserLine::compose([
                metadata,
                UserLine::authored(prefix),
                UserLine::identifier(name.as_str()),
                UserLine::authored(")"),
            ])
        }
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
        ui::success_heading(output, Stream::Stdout, &label, &no_changes_summary(scope))?;
        return render_scope_note(output, Stream::Stdout, scope);
    };
    ui::action_heading(
        output,
        Stream::Stdout,
        &label,
        &UserLine::counted(rows.len(), "change", "changes"),
    )?;
    ui::section(output, Stream::Stdout)?;
    render_tracked_rows(
        output,
        rows.iter().map(|row| {
            let (status, detail) = diff_row_metadata(&row.change);
            TrackedRow {
                path: &row.path,
                status,
                detail,
                mount: row.mount.as_ref(),
            }
        }),
    )?;
    render_scope_note(output, Stream::Stdout, scope)?;
    ui::section(output, Stream::Stdout)?;
    ui::list_footer(
        output,
        Stream::Stdout,
        &changes_footer(rows.len(), rows.len()),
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
    listing: &FileListing,
) -> Result<(), WriteFailure> {
    let paths = match listing {
        FileListing::Report(paths) => paths,
        FileListing::Records { format, entries } => {
            render_records(output, *format, entries)?;
            // Stdout carries only records; the coverage note still reaches
            // the caller on stderr.
            return render_scope_note(output, Stream::Stderr, scope);
        }
    };
    let total = paths.total();
    resource_heading(output, "Tracked files", UserLine::count(total))?;
    if total > 0 {
        ui::section(output, Stream::Stdout)?;
        render_paths(
            output,
            paths.retained(),
            total,
            Stream::Stdout,
            rows::ListStatus::Success,
        )?;
    }
    let mut hints = Vec::new();
    if total == 0 && scope != gat_command::SelectionScope::Unrestricted {
        hints.push(UserLine::authored(
            "No tracked files match the current selection.",
        ));
    }
    hints.extend(selection_scope_note(scope));
    ui::hints(output, Stream::Stdout, &hints)?;
    ui::section(output, Stream::Stdout)?;
    ui::list_footer(
        output,
        Stream::Stdout,
        &UserLine::counted(total, "file", "files"),
    )?;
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
    fn ignored_selection_has_dim_hints_before_the_count_without_zero_or_sample_rows() {
        let outcome = gat_command::AddOutcome {
            rows: vec![gat_command::AddedRow {
                path: gat_core::lexical_path::GatSubpath::Path(
                    gat_core::lexical_path::GatPath::parse_canonical("small-files").unwrap(),
                ),
                file_count: Some(0),
            }],
            added_count: 0,
            exclusions: vec![gat_engine::AddExclusion {
                reason: gat_engine::AddExclusionReason::GitIgnore,
                files: 1000,
                directories: 0,
                samples: vec![
                    gat_core::lexical_path::GatPath::parse_canonical("small-files/file-000000.bin")
                        .unwrap(),
                ],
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
        assert!(hints.iter().all(|line| line.starts_with("\x1b[2mhint:")));
        assert_eq!(
            crate::output::strip_ansi(&styled),
            "✓ Added: 0 files\n\nhint: Skipped 1000 files ignored by Git.\nhint: Use --force to include ignored files.\n\n0 files\n"
        );
    }

    #[test]
    fn force_hint_is_shared_across_ignore_sources() {
        let outcome = gat_command::AddOutcome {
            rows: Vec::new(),
            added_count: 0,
            exclusions: [
                gat_engine::AddExclusionReason::GitIgnore,
                gat_engine::AddExclusionReason::GatIgnore,
            ]
            .into_iter()
            .map(|reason| gat_engine::AddExclusion {
                reason,
                files: 1,
                directories: 0,
                samples: Vec::new(),
            })
            .collect(),
        };
        let hints = add_hints(&outcome);
        assert_eq!(hints.len(), 3);
        assert_eq!(
            hints
                .iter()
                .filter(|line| line.as_str().contains("--force"))
                .count(),
            1
        );
    }

    #[test]
    fn hints_summarize_exclusions_without_sample_paths() {
        let outcome = gat_command::AddOutcome {
            rows: Vec::new(),
            added_count: 0,
            exclusions: vec![gat_engine::AddExclusion {
                reason: gat_engine::AddExclusionReason::GitIgnore,
                files: 9,
                directories: 2,
                samples: vec![
                    gat_core::lexical_path::GatPath::parse_canonical("unsafe\x1b[31m.bin").unwrap(),
                ],
            }],
        };
        let lines: Vec<_> = add_hints(&outcome)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(lines.iter().any(|line| {
            line.contains("Did not search 2 directories ignored by Git for additional files")
        }));
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("samples") && !line.contains("unsafe"))
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("may contain matches"))
        );
        assert!(
            lines
                .iter()
                .any(|line| line == "Eligible Gat-tracked files were considered separately.")
        );
        assert!(lines.iter().any(|line| line.contains("--force")));
        assert!(lines.iter().all(|line| !line.contains('\x1b')));
    }

    #[test]
    fn empty_selection_is_distinct_from_infrastructure_exclusion() {
        let mut outcome = gat_command::AddOutcome {
            rows: Vec::new(),
            added_count: 0,
            exclusions: Vec::new(),
        };
        let lines: Vec<_> = add_hints(&outcome)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(lines, ["No eligible files found."]);
        outcome.exclusions.push(gat_engine::AddExclusion {
            reason: gat_engine::AddExclusionReason::Infrastructure,
            files: 1,
            directories: 0,
            samples: Vec::new(),
        });
        let lines: Vec<_> = add_hints(&outcome)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("--force") && !line.contains("No eligible"))
        );
    }

    #[test]
    fn mutation_reports_keep_counts_last_and_omit_empty_row_sections() {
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
                "✓ Added: 1 file\n\nA  data.bin\n\n1 file\n",
            ),
            (
                Outcome::Removed(gat_command::RemoveOutcome { paths: vec![path] }),
                "✓ Removed: 1 file\n\nD  data.bin\n\n1 file\n",
            ),
            (
                Outcome::Added(gat_command::AddOutcome {
                    rows: Vec::new(),
                    added_count: 0,
                    exclusions: Vec::new(),
                }),
                "✓ Added: 0 files\n\nhint: No eligible files found.\n\n0 files\n",
            ),
            (
                Outcome::Removed(gat_command::RemoveOutcome { paths: Vec::new() }),
                "✓ Removed: 0 files\n\n0 files\n",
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

    #[test]
    fn hidden_status_rows_still_contribute_recovery_hints_and_totals() {
        let oid = gat_core::oid::Oid::from_bytes([0xaa; 32]);
        let rows = (0..25)
            .map(|index| gat_command::StatusRow {
                path: GatPath::parse_canonical(&format!("file-{index:02}.bin")).unwrap(),
                change: match index {
                    22 => gat_command::StatusChange::Removed,
                    23 => gat_command::StatusChange::Modified {
                        oid,
                        cache: gat_command::CachePresence::Present,
                    },
                    24 => gat_command::StatusChange::Added {
                        oid,
                        cache: gat_command::CachePresence::Missing,
                    },
                    _ => gat_command::StatusChange::Unchanged {
                        oid,
                        cache: gat_command::CachePresence::Present,
                    },
                },
                mount: None,
            })
            .collect();
        let mut stdout = Vec::new();
        render(
            &mut Output::new(&mut stdout, &mut Vec::new()),
            Outcome::Status(gat_command::StatusOutcome::WorkingTree {
                scope: gat_command::SelectionScope::Unrestricted,
                rows,
            }),
        )
        .unwrap();
        let text = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
        assert!(text.contains("(... 6 more rows)"));
        assert!(!text.contains("file-24.bin"));
        assert_eq!(text.matches("Run `gat fetch`").count(), 1);
        assert!(text.ends_with("3 changes across 25 files\n"));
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
        .map(|(path, change, mount)| gat_command::StatusRow {
            path: GatPath::parse_canonical(path).unwrap(),
            change,
            mount,
        });
        let mut streamed = Vec::new();
        let mut grouped = Vec::new();
        let mut stderr = Vec::new();
        let mut out = Output::new(&mut streamed, &mut stderr);
        out.set_full_output(true);
        render_tracked_rows(&mut out, source.iter().map(status_row)).unwrap();
        let mut out = Output::new(&mut grouped, &mut stderr);
        out.set_full_output(true);
        render_projected_rows(&mut out, source.iter(), Stream::Stdout, |row| {
            status_row(row).project()
        })
        .unwrap();
        assert_eq!(streamed, grouped);
        let text = String::from_utf8(streamed).unwrap();
        assert_eq!(text.lines().count(), source.len());
        assert!(text.contains(r"line\n\u{202e}"));
    }

    #[test]
    fn cache_metadata_is_dimmed_on_unchanged_files() {
        let outcome = Outcome::Status(gat_command::StatusOutcome::WorkingTree {
            scope: gat_command::SelectionScope::Unrestricted,
            rows: vec![gat_command::StatusRow {
                path: GatPath::parse_canonical("data.bin").unwrap(),
                change: gat_command::StatusChange::Unchanged {
                    oid: gat_core::oid::Oid::from_bytes([0xaa; 32]),
                    cache: gat_command::CachePresence::Missing,
                },
                mount: None,
            }],
        });
        let mut stdout = Vec::new();
        render(&mut Output::new(&mut stdout, &mut Vec::new()), outcome).unwrap();
        let styled = String::from_utf8(stdout).unwrap();
        let row = styled
            .lines()
            .find(|line| line.contains("data.bin"))
            .unwrap();
        assert!(row.contains("\x1b[2muncached"));
        assert_eq!(crate::output::strip_ansi(row), "✓  data.bin  uncached");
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
    fn mount_metadata_follows_existing_status_details_and_is_dimmed() {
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
                "cached (mount models)",
            ),
            (gat_command::StatusChange::Removed, "(mount models)"),
        ] {
            let row = status_row(&gat_command::StatusRow {
                path: path.clone(),
                change,
                mount: Some("models".into()),
            })
            .project();
            let mut stdout = Vec::new();
            render_projected_rows(
                &mut Output::new(&mut stdout, &mut Vec::new()),
                std::iter::once(row),
                Stream::Stdout,
                |row| row,
            )
            .unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            assert!(styled.ends_with(&format!("{}\n", ui::dim(expected))));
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
