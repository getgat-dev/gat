//! Per-stream durable output policy and report row budgets.

/// Stack field labels and values below this width.
pub(crate) const MIN_TWO_COLUMN_WIDTH: usize = 40;
/// Reserve some detail space when labels are long; short labels can yield more.
pub(crate) const RESERVED_METADATA_COLUMNS: usize = 24;
const MAX_ROW_LINES: usize = 20;
const FALLBACK_COLUMNS: usize = 100;

/// Width and detail policy for durable human output on one stream.
#[derive(Clone, Copy, Debug)]
pub struct OutputLayout {
    columns: usize,
    mode: DetailMode,
}

impl Default for OutputLayout {
    fn default() -> Self {
        Self::bounded(FALLBACK_COLUMNS)
    }
}

impl OutputLayout {
    /// Set physical width; prose caps at 100 and narrow lists stack details.
    #[must_use]
    pub const fn bounded(columns: usize) -> Self {
        Self {
            columns: if columns == 0 { 1 } else { columns },
            mode: DetailMode::Compact,
        }
    }

    /// Complete list output with the default prose width.
    #[must_use]
    pub const fn full() -> Self {
        Self {
            columns: FALLBACK_COLUMNS,
            mode: DetailMode::Full,
        }
    }

    pub(crate) const fn columns(self) -> Option<usize> {
        match self.mode {
            DetailMode::Compact => Some(self.columns),
            DetailMode::Full => None,
        }
    }

    pub(crate) const fn detail_mode(self) -> DetailMode {
        self.mode
    }

    /// Preserve physical width when selecting complete list output.
    #[must_use]
    pub const fn with_full_output(mut self, full: bool) -> Self {
        self.mode = DetailMode::new(full);
        self
    }

    pub(crate) fn prose_width(self) -> usize {
        self.columns.min(FALLBACK_COLUMNS)
    }

    pub(crate) const fn budget(self, total: usize) -> RowBudget {
        let visible = match self.mode.row_limit() {
            Some(limit) if total > limit => limit - 1,
            _ => total,
        };
        RowBudget {
            remaining: visible,
            omitted: total - visible,
        }
    }
}

/// Paths streamed into a single-group list report: only the prefix that the
/// report can show is retained, while the count stays complete.
#[derive(Debug)]
pub struct ReportPaths {
    retained: Vec<gat_core::lexical_path::GatPath>,
    total: usize,
    limit: Option<usize>,
}

impl ReportPaths {
    /// Collect for the same detail mode that `Output::set_full_output` selects.
    #[must_use]
    pub const fn new(full_output: bool) -> Self {
        Self {
            retained: Vec::new(),
            total: 0,
            limit: DetailMode::new(full_output).row_limit(),
        }
    }

    /// Count each path in report order. Take ownership only for visible rows.
    pub fn push(&mut self, path: impl FnOnce() -> gat_core::lexical_path::GatPath) {
        if self.limit.is_none_or(|limit| self.total < limit) {
            self.retained.push(path());
        }
        self.total += 1;
    }

    /// The retained prefix, in report order.
    #[must_use]
    pub fn retained(&self) -> &[gat_core::lexical_path::GatPath] {
        &self.retained
    }

    /// Every pushed path, including ones that were not retained.
    #[must_use]
    pub const fn total(&self) -> usize {
        self.total
    }
}

/// Shared by all row groups in a report. The omission marker consumes the
/// twentieth list line and is emitted once, where the first omission occurs.
pub(crate) struct RowBudget {
    remaining: usize,
    omitted: usize,
}

/// Detail selection is presentation policy, independent of column arithmetic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DetailMode {
    Compact,
    Full,
}

impl DetailMode {
    const fn new(full: bool) -> Self {
        if full { Self::Full } else { Self::Compact }
    }

    /// Report lines available to rows, including a final omission marker.
    const fn row_limit(self) -> Option<usize> {
        match self {
            Self::Compact => Some(MAX_ROW_LINES),
            Self::Full => None,
        }
    }
}

/// The result of consuming one group's share of a report budget. The omission
/// count includes later groups and belongs to this selection alone.
#[derive(Debug)]
#[must_use]
pub(crate) struct RowSelection {
    pub(crate) visible: usize,
    pub(crate) omitted: usize,
}

impl RowBudget {
    /// Consume a complete group's count exactly once, before row projection.
    /// Group counts must partition the total supplied to `OutputLayout::budget`.
    pub(crate) fn take(&mut self, count: usize) -> RowSelection {
        self.take_reserving(count, 0)
    }

    /// Keep a row for each subsequent domain, including after a large first group.
    pub(crate) fn take_reserving(&mut self, count: usize, reserve: usize) -> RowSelection {
        let visible = count.min(self.remaining.saturating_sub(reserve));
        self.remaining -= visible;
        let omitted = if count > visible {
            std::mem::take(&mut self.omitted)
        } else {
            0
        };
        RowSelection { visible, omitted }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_paths_retain_the_visible_prefix_and_count_every_path() {
        for (full, pushed, retained) in [
            (false, 0, 0),
            (false, 20, 20),
            (false, 25, 20),
            (true, 25, 25),
        ] {
            let mut paths = ReportPaths::new(full);
            for index in 0..pushed {
                paths.push(|| {
                    assert!(index < retained);
                    gat_core::lexical_path::GatPath::parse_canonical(&format!("{index:02}.bin"))
                        .unwrap()
                });
            }
            assert_eq!(paths.total(), pushed);
            assert_eq!(paths.retained().len(), retained);
            assert!(
                paths
                    .retained()
                    .iter()
                    .enumerate()
                    .all(|(index, path)| path.as_str() == format!("{index:02}.bin"))
            );
            let visible = OutputLayout::default()
                .with_full_output(full)
                .budget(pushed)
                .take(pushed)
                .visible;
            assert!(visible <= retained);
        }
    }

    #[test]
    fn group_boundaries_preserve_totals_and_emit_one_omission_marker() {
        for total in [0, 1, 19, 20, 21, 50, 1000] {
            for first_group in 0..=total {
                for layout in [OutputLayout::default(), OutputLayout::full()] {
                    let mut budget = layout.budget(total);
                    let groups = [0, first_group, 0, total - first_group, 0];
                    let selections: Vec<_> =
                        groups.into_iter().map(|count| budget.take(count)).collect();
                    let visible: usize = selections.iter().map(|selection| selection.visible).sum();
                    let omitted: usize = selections.iter().map(|selection| selection.omitted).sum();
                    let markers = selections
                        .iter()
                        .filter(|selection| selection.omitted > 0)
                        .count();
                    assert_eq!(visible + omitted, total);
                    if layout.detail_mode() == DetailMode::Full || total <= 20 {
                        assert_eq!(visible, total);
                        assert_eq!(markers, 0);
                    } else {
                        assert_eq!(visible, 19);
                        assert_eq!(markers, 1);
                    }
                    for (count, selection) in groups.into_iter().zip(selections) {
                        assert!(selection.visible <= count);
                        if count == 0 {
                            assert_eq!(selection.omitted, 0);
                        }
                    }
                }
            }
        }
    }
}
