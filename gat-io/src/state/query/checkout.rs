//! Every checkout is a path-ordered scan of all rows or of the dirty
//! ones alone. Callers can suspend it without keeping a SQLite statement or row alive.

use super::{DesiredQuery, ExcludedRanges, LexicalRange};
use crate::state::{
    Connection, MaterializedRow, Result, StateResultExt, StateStore, decode_oid, decode_path,
    materialized::prior_identity, optional_blob_column, text_column,
};
use crate::worktree::FileIdentity;
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::selection::Selection;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::ops::ControlFlow;

struct SelectedRow<'a> {
    row: &'a rusqlite::Row<'a>,
    name: Option<&'a str>,
}

impl<'a> SelectedRow<'a> {
    fn name(&mut self) -> Result<&'a str> {
        if let Some(name) = self.name {
            return Ok(name);
        }
        let name = text_column(self.row, 0).state_context("reading checkout path")?;
        self.name = Some(name);
        Ok(name)
    }
}

const CHECKOUT_ROWS: (&str, &str) =
    ordered_range_sql!("path, desired_oid, materialized_oid, materialized_proof");
const DIRTY_ROWS: (&str, &str) = ordered_range_sql!(
    "path, desired_oid, materialized_oid, materialized_proof",
    "dirty = 1"
);

/// Desired and prior identities for one checkout path.
pub enum CheckoutRow {
    Desired {
        entry: Entry,
        prior: Option<FileIdentity>,
    },
    Removed(MaterializedRow),
}

impl CheckoutRow {
    #[must_use]
    pub const fn path(&self) -> &GatPath {
        match self {
            Self::Desired { entry, .. } => &entry.path,
            Self::Removed(prior) => prior.path(),
        }
    }
}

/// A resumable scan of a single desired and materialized generation.
/// The reader can step ahead independently of the connection applying changes.
pub struct CheckoutRows<'a> {
    conn: &'a Connection,
    sql: (&'static str, &'static str),
    scan: CheckoutScan<'a>,
    _snapshot: Option<rusqlite::Transaction<'a>>,
}

impl StateStore {
    /// Keep a single snapshot until the cursor is dropped. Use another
    /// connection for publications while traversing the selected rows.
    pub fn checkout_rows<'a>(&'a self, selection: &'a Selection) -> Result<CheckoutRows<'a>> {
        self.rows(CHECKOUT_ROWS, selection)
    }

    /// Like [`Self::checkout_rows`], but seeks through the dirty index alone.
    /// The cost follows the paths whose desired and recorded content differ,
    /// not the size of the selection.
    pub fn dirty_checkout_rows<'a>(&'a self, selection: &'a Selection) -> Result<CheckoutRows<'a>> {
        self.rows(DIRTY_ROWS, selection)
    }

    fn rows<'a>(
        &'a self,
        sql: (&'static str, &'static str),
        selection: &'a Selection,
    ) -> Result<CheckoutRows<'a>> {
        Ok(CheckoutRows {
            conn: &self.conn,
            sql,
            scan: CheckoutScan::new(DesiredQuery::for_selection(selection)),
            _snapshot: self.read_snapshot()?,
        })
    }

    /// Every selected dirty path in order, for tests of the ledger.
    #[cfg(any(test, feature = "test-support"))]
    pub fn dirty_rows(&self, selection: &Selection) -> Result<Vec<CheckoutRow>> {
        let mut rows = Vec::new();
        self.dirty_checkout_rows(selection)?
            .read(NonZeroUsize::MAX, |row| rows.push(row))?;
        Ok(rows)
    }
}

impl CheckoutRows<'_> {
    /// Emit at most one window in primary-key order. No statement or row
    /// crosses the window boundary, even when the selection has exclusions.
    pub fn read(&mut self, limit: NonZeroUsize, emit: impl FnMut(CheckoutRow)) -> Result<()> {
        self.scan.read_rows(self.conn, self.sql, limit, emit)
    }
}

pub(in crate::state) struct CheckoutScan<'a> {
    ranges: VecDeque<LexicalRange>,
    excluded: ExcludedRanges,
    residual: Option<&'a Selection>,
}

impl<'a> CheckoutScan<'a> {
    pub(in crate::state) fn new(query: DesiredQuery<'a>) -> Self {
        Self {
            ranges: query.span.into_ranges().into(),
            excluded: query.residual.map(ExcludedRanges::new).unwrap_or_default(),
            residual: query.residual,
        }
    }

    fn read_rows(
        &mut self,
        conn: &Connection,
        sql: (&str, &str),
        limit: NonZeroUsize,
        mut emit: impl FnMut(CheckoutRow),
    ) -> Result<()> {
        let mut left = limit.get();
        self.visit(conn, sql, |item| {
            let path = decode_path(item.name()?.to_owned(), "checkout path")?;
            let prior = prior_identity(item.row, &path)?;
            let desired =
                optional_blob_column(item.row, 1).state_context("reading checkout content ID")?;
            emit(if let Some(bytes) = desired {
                let oid = decode_oid(bytes, path.as_borrowed(), "desired-state row")?;
                CheckoutRow::Desired {
                    entry: Entry { path, oid },
                    prior,
                }
            } else if let Some(FileIdentity { oid, proof }) = prior {
                CheckoutRow::Removed(MaterializedRow { path, oid, proof })
            } else {
                return Ok(ControlFlow::Continue(()));
            });
            left -= 1;
            Ok(if left == 0 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })
    }

    /// The caller can safely change the dirty index between pages.
    pub(in crate::state) fn read<T>(
        &mut self,
        conn: &Connection,
        sql: (&str, &str),
        limit: usize,
        decode: impl Fn(&rusqlite::Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut page = Vec::new();
        self.visit(conn, sql, |item| -> Result<_> {
            page.push(decode(item.row)?);
            Ok(if page.len() == limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        })?;
        Ok(page)
    }

    fn visit(
        &mut self,
        conn: &Connection,
        (unbounded, bounded): (&str, &str),
        mut visit: impl FnMut(&mut SelectedRow<'_>) -> Result<ControlFlow<()>>,
    ) -> Result<()> {
        while let Some(range) = self.ranges.front_mut() {
            let mut statement = conn
                .prepare_cached(if range.upper.is_some() {
                    bounded
                } else {
                    unbounded
                })
                .state_context("preparing checkout scan")?;
            'seek: loop {
                let mut rows = match &range.upper {
                    Some(end) => statement.query((&range.lower, end)),
                    None => statement.query([&range.lower]),
                }
                .state_context("starting checkout scan")?;
                while let Some(row) = rows.next().state_context("reading checkout row")? {
                    #[cfg(any(test, feature = "test-support"))]
                    crate::state::test_support::record_candidate_row_visited();
                    let mut item = SelectedRow { row, name: None };
                    if self.residual.is_some()
                        && let Some(end) = self.excluded.skip(item.name()?)
                    {
                        end.clone_into(&mut range.lower);
                        continue 'seek;
                    }
                    if let Some(filter) = self.residual
                        && !filter.matches_str(item.name()?)
                    {
                        continue;
                    }
                    if visit(&mut item)?.is_break() {
                        range.resume_after(item.name()?);
                        if range.upper.as_ref() == Some(&range.lower) {
                            self.ranges.pop_front();
                        }
                        return Ok(());
                    }
                }
                break;
            }
            self.ranges.pop_front();
        }
        Ok(())
    }
}
