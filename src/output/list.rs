//! Shared list orchestration: select rows, project visible domain values, then
//! write terminal rows and their omission marker. Command wording and report
//! hints belong to `render`; width measurement and styling belong to `terminal`.

use super::layout::{DetailMode, RowSelection};
use super::{Output, Stream, WriteFailure, rows, terminal as ui};
use crate::presentation::UserLine;
use gat_core::lexical_path::GatPathRef;

fn row_items(
    rows: &[rows::ListRow],
    mode: DetailMode,
) -> impl ExactSizeIterator<Item = ui::ListItem<'_>> + Clone {
    rows.iter().map(move |row| match row.metadata(mode) {
        Some(detail) => ui::ListItem::with_metadata(row.status(), row.path(), detail),
        None => ui::ListItem::new(row.status(), row.path()),
    })
}

/// Count domain rows before projecting the selected prefix. A cloneable
/// iterator supports both slices and filters without duplicating eligibility
/// policy. Cloning and counting must not perform presentation work.
///
/// A full report streams instead: `aligned` first gives the label width of
/// each row that has a detail to align, then rows are projected one by one.
pub(super) fn render_projected_rows<T>(
    output: &mut Output<'_>,
    source: impl Iterator<Item = T> + Clone,
    stream: Stream,
    aligned: impl FnMut(T) -> Option<usize>,
    project: impl FnMut(T) -> rows::ListRow,
) -> Result<(), WriteFailure> {
    let layout = output.layout(stream);
    if layout.detail_mode() == DetailMode::Full {
        let widths = source.clone().filter_map(aligned);
        return render_full_rows(output, stream, widths, source.map(project));
    }
    let total = source.clone().count();
    let selection = layout.budget(total).take(total);
    render_selected_rows(output, source.map(project), stream, selection)
}

/// Project only the selected prefix of owned rows. Selection already carries
/// report counts; skipped rows are never formatted or escaped.
pub(super) fn render_selected_rows(
    output: &mut Output<'_>,
    rows: impl Iterator<Item = rows::ListRow>,
    stream: Stream,
    selection: RowSelection,
) -> Result<(), WriteFailure> {
    let layout = output.layout(stream);
    // Alignment and collision detection require the visible group only.
    let visible: Vec<_> = rows.take(selection.visible).collect();
    let mut list = ListSummary::default();
    list.render_group(
        output,
        row_items(&visible, layout.detail_mode()),
        stream,
        selection,
    )?;
    list.finish(output, stream)
}

/// One full-output hint per report, even across several groups. A row
/// omission marker already explains how to see the complete report.
#[derive(Default)]
pub(super) struct ListSummary {
    shortened: bool,
    omitted: bool,
}

impl ListSummary {
    pub(super) fn render_group<'a>(
        &mut self,
        output: &mut Output<'_>,
        items: impl Iterator<Item = ui::ListItem<'a>> + Clone,
        stream: Stream,
        selection: RowSelection,
    ) -> Result<(), WriteFailure> {
        let columns = output.layout(stream).columns();
        let RowSelection { visible, omitted } = selection;
        let mut rendered = 0;
        for row in ui::list_items(items.take(visible), columns) {
            output.line(stream, format_args!("{}", row.text))?;
            self.shortened |= row.shortened;
            rendered += 1;
        }
        debug_assert_eq!(
            rendered, visible,
            "selected rows must be supplied to the renderer"
        );
        self.omitted |= omitted > 0;
        render_omission(output, stream, omitted)
    }

    pub(super) fn finish(
        self,
        output: &mut Output<'_>,
        stream: Stream,
    ) -> Result<(), WriteFailure> {
        if self.shortened && !self.omitted {
            ui::hints(
                output,
                stream,
                &[UserLine::use_hint("-o", " to show full names.")],
            )?;
        }
        Ok(())
    }
}

/// Stream a full report without collecting projected rows. `label_widths`
/// covers the rows with adjacent details, which alone take part in alignment
/// (see [`ui::path_width`] and [`ui::label_width`]).
pub(super) fn render_full_rows(
    output: &mut Output<'_>,
    stream: Stream,
    label_widths: impl Iterator<Item = usize>,
    rows: impl Iterator<Item = rows::ListRow>,
) -> Result<(), WriteFailure> {
    let columns = ui::FullColumns::measure(label_widths);
    output.lines(stream, |lines| {
        for row in rows {
            columns.row(lines, &row)?;
        }
        Ok(())
    })
}

/// Write detail-free rows from a prefix of `total` paths. Callers may select
/// full output after a compact collection has already limited the prefix.
pub(super) fn render_paths<'a>(
    output: &mut Output<'_>,
    paths: impl Iterator<Item = GatPathRef<'a>>,
    total: usize,
    stream: Stream,
    status: rows::ListStatus,
) -> Result<(), WriteFailure> {
    let layout = output.layout(stream);
    if layout.detail_mode() == DetailMode::Full {
        let columns = ui::FullColumns::default();
        let mut written = 0;
        output.lines(stream, |lines| {
            for path in paths {
                columns.path(lines, status, path, None)?;
                written += 1;
            }
            Ok(())
        })?;
        return render_omission(output, stream, total - written);
    }
    let selection = layout.budget(total).take(total);
    let rows = paths.map(|path| rows::ListRow::new(status, UserLine::path_text(path.as_str())));
    render_selected_rows(output, rows, stream, selection)
}

pub(super) fn render_omission(
    output: &mut Output<'_>,
    stream: Stream,
    omitted: usize,
) -> Result<(), WriteFailure> {
    if omitted > 0 {
        let marker = UserLine::compose([
            UserLine::authored("(... "),
            UserLine::counted(omitted, "more row", "more rows"),
            UserLine::authored(", use -o to show all)"),
        ]);
        ui::paragraph(output, stream, &marker, 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::rows::RowDetail;
    use gat_core::lexical_path::GatPath;

    #[test]
    fn full_output_reports_paths_omitted_during_compact_collection() {
        let paths: Vec<_> = (0..20)
            .map(|index| GatPath::parse_canonical(&format!("{index}.bin")).unwrap())
            .collect();
        let text = crate::output::rendered(
            Stream::Stdout,
            crate::output::OutputLayout::default().with_full_output(true),
            |output| {
                render_paths(
                    output,
                    paths.iter().map(Into::into),
                    25,
                    Stream::Stdout,
                    rows::ListStatus::Neutral,
                )
            },
        );
        assert_eq!(text.matches(".bin").count(), paths.len());
        assert!(text.contains("5 more rows"), "{text}");
    }

    #[test]
    fn full_rows_reach_stderr_as_one_flushed_block() {
        #[derive(Default)]
        struct Flushes {
            text: String,
            flushed: Vec<usize>,
        }
        impl std::io::Write for Flushes {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.text.push_str(std::str::from_utf8(bytes).unwrap());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.flushed.push(self.text.lines().count());
                Ok(())
            }
        }
        let paths: Vec<_> = (0..1000)
            .map(|index| GatPath::parse_canonical(&format!("{index}.bin")).unwrap())
            .collect();
        for projected in [false, true] {
            let mut stderr = Flushes::default();
            let mut stdout = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(true);
            let status = rows::ListStatus::Neutral;
            if projected {
                render_projected_rows(
                    &mut output,
                    paths.iter(),
                    Stream::Stderr,
                    |_| None,
                    |path| rows::ListRow::new(status, path.into()),
                )
            } else {
                render_paths(
                    &mut output,
                    paths.iter().map(Into::into),
                    paths.len(),
                    Stream::Stderr,
                    status,
                )
            }
            .unwrap();
            assert_eq!(stderr.flushed, [1000]);
        }
    }

    #[test]
    fn full_output_guidance_requires_actual_shortening_and_appears_once() {
        let long = "models/very-long-name-that-needs-shortening.bin";
        let similar = "models/very-long-text-that-needs-shortening.bin";
        for (paths, full, expected) in [
            (vec![long], false, 1),
            (vec![long], true, 0),
            (vec!["literal...name"], false, 0),
            (vec![long, similar], false, 0), // Colliding previews expand.
            (vec![long; 21], false, 1),      // Omission marker has its own hint.
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_layouts(
                Default::default(),
                crate::output::OutputLayout::bounded(32).with_full_output(full),
            );
            render_projected_rows(
                &mut output,
                paths.into_iter(),
                Stream::Stderr,
                |_| None,
                |name| rows::ListRow::new(rows::ListStatus::Neutral, UserLine::identifier(name)),
            )
            .unwrap();
            assert!(stdout.is_empty());
            let text = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
            assert_eq!(text.matches("-o").count(), expected, "{text}");
            assert_eq!(text.contains(long), full, "{text}");
        }
    }

    #[test]
    fn a_failed_row_write_never_attempts_the_omission_marker() {
        struct RejectWrites(usize);
        impl std::io::Write for RejectWrites {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                self.0 += 1;
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        for stream in [Stream::Stdout, Stream::Stderr] {
            let mut writer = RejectWrites(0);
            let mut unused = Vec::new();
            let mut output = match stream {
                Stream::Stdout => Output::new(&mut writer, &mut unused),
                Stream::Stderr => Output::new(&mut unused, &mut writer),
            };
            let layout = crate::output::OutputLayout::bounded(30);
            output.set_layouts(layout, layout);
            let mut projected = 0;
            let failure = render_projected_rows(
                &mut output,
                [0; 1000].iter(),
                stream,
                |_| None,
                |_| {
                    projected += 1;
                    rows::ListRow::new(rows::ListStatus::Success, UserLine::authored("file.bin"))
                },
            )
            .unwrap_err();
            assert_eq!(failure.stream, stream);
            assert_eq!(failure.source.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(writer.0, 1);
            assert_eq!(projected, layout.budget(1000).take(1000).visible);
            assert!(unused.is_empty());
        }
    }

    #[test]
    fn full_path_alignment_does_not_project_unwritten_rows() {
        let path = GatPath::parse_canonical("file.bin").unwrap();
        let mut projected = 0;
        let rows = (0..100).map(|_| {
            projected += 1;
            rows::ListRow::with_metadata(
                rows::ListStatus::Success,
                UserLine::gat_path(&path),
                RowDetail::authored("cached"),
            )
        });
        let mut destination = &mut [][..];
        let error = render_full_rows(
            &mut Output::new(&mut destination, &mut Vec::new()),
            Stream::Stdout,
            std::iter::once(ui::path_width(&path)),
            rows,
        )
        .unwrap_err();
        assert_eq!(error.stream, Stream::Stdout);
        assert_eq!(projected, 1);
    }

    #[test]
    fn projection_constructs_only_visible_rows_and_preserves_full_mode() {
        let source: Vec<_> = (0..1000).collect();
        for (full, expected) in [(false, 19), (true, 1000)] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            let mut projected = 0;
            render_projected_rows(
                &mut output,
                source.iter(),
                Stream::Stdout,
                |_| None,
                |index| {
                    projected += 1;
                    rows::ListRow::new(rows::ListStatus::Success, UserLine::number(*index))
                },
            )
            .unwrap();
            assert_eq!(projected, expected);
            let text = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
            assert_eq!(
                text.contains("(... 981 more rows, use -o to show all)"),
                !full
            );
        }
    }

    #[test]
    fn filtering_counts_without_projecting_excluded_or_hidden_rows() {
        for total in [0, 1, 20, 25] {
            for full in [false, true] {
                let mut bytes = Vec::new();
                let mut stderr = Vec::new();
                let mut output = Output::new(&mut bytes, &mut stderr);
                output.set_full_output(full);
                let mut source = (0..total * 2).filter(|index| index % 2 == 0).peekable();
                // Report assembly can inspect emptiness without consuming the
                // first row or changing the count used for omission.
                assert_eq!(source.peek().is_some(), total > 0);
                let mut projected = Vec::new();
                render_projected_rows(
                    &mut output,
                    source,
                    Stream::Stdout,
                    |_| None,
                    |index| {
                        projected.push(index);
                        rows::ListRow::new(rows::ListStatus::Added, UserLine::number(index))
                    },
                )
                .unwrap();
                let visible = if !full && total > 20 { 19 } else { total };
                assert_eq!(
                    projected,
                    (0..visible).map(|index| index * 2).collect::<Vec<_>>()
                );
                let text = crate::output::strip_ansi(&String::from_utf8(bytes).unwrap());
                assert_eq!(text.is_empty(), total == 0);
                assert_eq!(
                    text.contains("(... 6 more rows, use -o to show all)"),
                    total == 25 && !full
                );
                assert!(stderr.is_empty());
            }
        }
    }

    #[test]
    fn full_output_preserves_problem_details() {
        let row = rows::ListRow::with_metadata(
            rows::ListStatus::Conflict,
            UserLine::authored("data.bin"),
            RowDetail::authored("a complete explanation for this particular failure")
                .with_annotation("failed"),
        );
        for full in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            render_projected_rows(
                &mut output,
                std::iter::once(row.clone()),
                Stream::Stdout,
                |_| None,
                |row| row,
            )
            .unwrap();
            let text = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
            assert_eq!(text.contains("complete explanation"), full);
            assert_eq!(text.contains("failed"), !full);
        }
    }
}
