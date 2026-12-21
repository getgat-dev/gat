//! Checkout and trusted sync share a path-ordered scan. Callers can
//! suspend it without keeping a SQLite statement or row alive.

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

/// Desired and prior identities for one checkout path.
pub enum CheckoutRow {
    Desired {
        entry: Entry,
        prior: Option<MaterializedRow>,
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
    scan: CheckoutScan<'a>,
    _snapshot: Option<rusqlite::Transaction<'a>>,
}

impl StateStore {
    /// Keep a single snapshot until the cursor is dropped. Use another
    /// connection for publications while traversing the selected rows.
    pub fn checkout_rows<'a>(&'a self, selection: &'a Selection) -> Result<CheckoutRows<'a>> {
        Ok(CheckoutRows {
            conn: &self.conn,
            scan: CheckoutScan::new(DesiredQuery::for_selection(selection)),
            _snapshot: self.read_snapshot()?,
        })
    }
}

impl CheckoutRows<'_> {
    /// Emit at most one window in primary-key order. No statement or row
    /// crosses the window boundary, even when the selection has exclusions.
    pub fn read(&mut self, limit: NonZeroUsize, mut emit: impl FnMut(CheckoutRow)) -> Result<()> {
        let mut left = limit.get();
        self.scan.visit(
            self.conn,
            ordered_range_sql!("path, desired_oid, materialized_oid, materialized_proof"),
            |item| {
                let path = decode_path(item.name()?.to_owned(), "checkout path")?;
                let row = item.row;
                let prior = prior_identity(row, &path)?;
                let desired =
                    optional_blob_column(row, 1).state_context("reading checkout content ID")?;
                let materialized = |path, identity: FileIdentity| MaterializedRow {
                    path,
                    oid: identity.oid,
                    proof: identity.proof,
                };
                if let Some(bytes) = desired {
                    let oid = decode_oid(bytes, path.as_borrowed(), "desired-state row")?;
                    let prior = prior.map(|identity| materialized(path.clone(), identity));
                    emit(CheckoutRow::Desired {
                        entry: Entry { path, oid },
                        prior,
                    });
                } else if let Some(identity) = prior {
                    emit(CheckoutRow::Removed(materialized(path, identity)));
                } else {
                    return Ok(ControlFlow::Continue(()));
                }
                left -= 1;
                Ok(if left == 0 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            },
        )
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
                    super::test_support::record_candidate_row_visited();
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
