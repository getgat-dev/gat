use super::query::{DesiredQuery, IN_NESTED_SHARD};
use super::reconciliation::{
    ChangedShard, ChangedShardMeta, apply_shard_catalog_tx, shard_identities_query,
};
use super::repository::{DesiredPublicationError, LockOutcome, PreparedMaterialization};
use super::schema::{BulkImport, RETIRE_DESIRED};
use super::{
    Connection, DesiredStateWrite, Entry, GatPath, Lock, RemovedShard, Result, StateResultExt,
    StateStore, StateStoreError, StoredShard, decode_shard_id, descendant_range,
    execute_in_subtree, for_sql_chunks, params_from_iter, sql_chunk_size, sql_placeholders,
};
use crate::lock::{
    LockError, LockShardId, LockShardLevels, LockStore, LockWriteGuard, SparseShardPublish,
};
use gat_core::lock::EntryBuffer;
use rusqlite::types::ValueRef;
use std::collections::{BTreeMap, BTreeSet};

/// Rows held while rendering sharded files. A group always takes whole
/// shards, so one shard larger than the budget is published alone.
const PUBLISH_ROW_BUDGET: usize = 1 << 18;

/// The largest add into an empty ledger that keeps the indexes in place.
pub(super) const BULK_ADD_ROWS: usize = 7_500;

/// The largest refresh that never considers rebuilding the indexes.
const INDEXED_CHANGES: usize = 10_000;

/// Reuse a short statement across ordered writes. Preparing and retaining
/// a large VALUES list costs more than a few extra executions in the same
/// transaction. A mixed-shard row uses the most variables.
const UPSERT_ROWS: usize = 256;
const _: () = assert!(UPSERT_ROWS <= sql_chunk_size(3));

impl DesiredStateWrite<'_> {
    /// Publish the rows staged in this transaction and record the resulting
    /// files. Only the touched shards of a lock already in its configured
    /// shape are rewritten. Any other lock is rewritten in that shape.
    /// The error says what became of the lock files.
    pub(super) fn publish(
        &self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        levels: LockShardLevels,
        touched: &BTreeSet<LockShardId>,
    ) -> std::result::Result<(), DesiredPublicationError> {
        if !shape_lock.can_publish_incrementally() {
            let lock = Lock {
                entries: super::query::desired_rows_on(&self.tx, DesiredQuery::all())?,
            };
            let evidence = LockStore::publish_complete_with_evidence(layout, &lock, levels)
                .map_err(|error| {
                    // A reshape swaps the complete lock, and the shape tells
                    // which one is live. It is missing if neither is.
                    let outcome = match LockStore::current_repository_shard_levels(layout) {
                        Ok(Some(live)) if live == levels => LockOutcome::Published,
                        Ok(Some(_)) => LockOutcome::Unchanged,
                        Ok(None) | Err(_) => LockOutcome::Uncertain,
                    };
                    DesiredPublicationError::new(outcome, error)
                })?;
            return super::reconciliation::apply_full_lock_evidence_tx(&self.tx, evidence)
                .map_err(|error| DesiredPublicationError::new(LockOutcome::Published, error));
        }
        if levels.is_flat() {
            self.publish_flat_streaming(layout)
        } else {
            self.publish_shards(layout, touched, PUBLISH_ROW_BUDGET)
        }
    }

    /// Publish the current contents of the touched shards, holding about
    /// `row_budget` rows at a time while rendering them.
    fn publish_shards(
        &self,
        layout: &crate::RepositoryLayout,
        touched: &BTreeSet<LockShardId>,
        row_budget: usize,
    ) -> std::result::Result<(), DesiredPublicationError> {
        let priors = self.shard_identities(touched)?;
        let publish_priors = Self::sparse_publish_priors(&priors);
        let mut publication = LockStore::begin_sparse_publication(layout)?;
        let mut pending = touched.iter().copied().peekable();
        while pending.peek().is_some() {
            let mut group = BTreeMap::new();
            let mut retained = 0;
            while retained < row_budget
                && let Some(id) = pending.next()
            {
                let mut rows = EntryBuffer::new();
                super::query::visit_shard_rows(&self.tx, id, |row| rows.push(row.as_borrowed()))?;
                retained += rows.len();
                group.insert(id, rows);
            }
            #[cfg(any(test, feature = "test-support"))]
            super::test_support::record_retained_publish_rows(retained);
            publication.stage(&group, &publish_priors)?;
        }
        let published = publication
            .publish()
            .map_err(|error| DesiredPublicationError::new(LockOutcome::Uncertain, error))?;
        self.record_published_shards(&published, &priors)
            .map_err(|error| DesiredPublicationError::new(LockOutcome::Published, error))
    }

    /// Stream the complete desired state into one flat file, so its size
    /// never determines how much memory a small edit needs.
    fn publish_flat_streaming(
        &self,
        layout: &crate::RepositoryLayout,
    ) -> std::result::Result<(), DesiredPublicationError> {
        let priors = self.shard_identities(&BTreeSet::from([LockShardId::flat()]))?;
        let published = self.with_desired_rows(DesiredQuery::all(), |mut rows| {
            LockStore::publish_flat_streaming(layout, |emit| {
                while let Some(written) = rows
                    .map_next(|row| emit(row.as_borrowed()))
                    .map_err(|source| LockError::RowSource(Box::new(source)))?
                {
                    written?;
                }
                Ok(())
            })
            .map_err(DesiredPublicationError::from)
        })?;
        self.record_published_shards(&published, &priors)
            .map_err(|error| DesiredPublicationError::new(LockOutcome::Published, error))
    }

    fn sparse_publish_priors(
        priors: &std::collections::HashMap<LockShardId, StoredShard>,
    ) -> std::collections::BTreeMap<
        LockShardId,
        (
            crate::lock::ShardContentIdentity,
            crate::file_state::StatProof,
        ),
    > {
        priors
            .iter()
            .filter_map(|(shard_id, stored)| {
                stored
                    .proof
                    .map(|proof| (*shard_id, (stored.identity, proof)))
            })
            .collect()
    }

    /// Clear the desired half of the exact paths and of every row at or
    /// below each prefix. Returns the shards that contained them.
    pub(super) fn stage_removals(
        &self,
        exact: &[GatPath],
        prefixes: &[GatPath],
    ) -> Result<BTreeSet<LockShardId>> {
        let mut touched = desired_shard_ids_for_paths(&self.tx, exact)?;
        if !exact.is_empty() {
            #[cfg(any(test, feature = "test-support"))]
            super::test_support::record_remove_paths_call();
            clear_desired_exact_tx(&self.tx, exact)?;
        }
        for prefix in prefixes {
            self.stage_subtree_removal(prefix, &mut touched)?;
        }
        Ok(touched)
    }

    /// Clear one desired subtree and return how many rows it had.
    pub(super) fn stage_subtree_removal(
        &self,
        path: &GatPath,
        touched: &mut BTreeSet<LockShardId>,
    ) -> Result<usize> {
        touched.append(&mut desired_shard_ids_for_scope(&self.tx, path)?);
        clear_desired_prefix_tx(&self.tx, path)
    }

    /// Update the touched shard catalog (`lock_shards`) and whole-lock-set
    /// identity after the corresponding shard files were successfully
    /// published from this transaction's desired rows. Unlike
    /// [`StateStore::apply_shard_refresh`], this assumes the caller has
    /// already applied the desired-row mutation in the same transaction, so it
    /// only records shard identity/stat metadata and the incremental
    /// identity update.
    ///
    /// `prior_catalog` must already be scoped to (at least) every shard
    /// named in `publication` -- callers obtain
    /// it via [`Self::shard_identities`] *before* publishing to disk, and
    /// reuse that exact same map both to accelerate publication's own
    /// unchanged-content fast path and here, rather than this function
    /// re-querying the identical touched-shard-scoped rows a second time.
    /// A changed/new shard whose id isn't found in `prior_catalog` (a
    /// never-seen shard) simply has no prior identity to XOR out.
    pub(crate) fn record_published_shards(
        &self,
        publication: &SparseShardPublish,
        prior_catalog: &std::collections::HashMap<LockShardId, StoredShard>,
    ) -> Result<()> {
        let changed_or_new: Vec<ChangedShardMeta> = publication
            .published
            .iter()
            .map(|shard| {
                let shard_id = shard.shard_id();
                let prior = prior_catalog.get(&shard_id).map(|stored| stored.identity);
                ChangedShardMeta {
                    shard_id,
                    prior_identity: prior,
                    identity: shard.identity(),
                    proof: Some(shard.proof()),
                }
            })
            .collect();
        let removed: Vec<RemovedShard> = publication
            .removed
            .iter()
            .filter_map(|shard_id| {
                prior_catalog.get(shard_id).map(|stored| RemovedShard {
                    shard_id: *shard_id,
                    prior_identity: stored.identity,
                })
            })
            .collect();
        apply_shard_catalog_tx(&self.tx, &changed_or_new, &[], &removed)
    }

    /// Fetch the `lock_shards` catalog rows for exactly `shard_ids`.
    /// Callers that both need a publish-time prior-proof accelerator and
    /// must later record the same shards' prior identity (e.g.
    /// [`Self::record_published_shards`]) should call this once, before
    /// publishing to disk, and reuse the same map for both, rather than
    /// querying twice.
    pub(crate) fn shard_identities(
        &self,
        shard_ids: &BTreeSet<LockShardId>,
    ) -> Result<std::collections::HashMap<LockShardId, StoredShard>> {
        shard_identities_query(&self.tx, Some(shard_ids))
    }

    /// Add has already verified the content and the lock generation. Write
    /// both halves together, so no transient dirty path or duplicate OID
    /// enters the indexes. An unchanged path keeps its canonical shard.
    pub(super) fn stage_add(
        &self,
        entries: &[PreparedMaterialization],
        levels: LockShardLevels,
    ) -> Result<BTreeSet<LockShardId>> {
        let write = || self.upsert_prepared(entries, levels);
        // An add can be scoped. Only an empty ledger makes it a complete
        // import, and small batches are cheaper with the indexes in place.
        if entries.len() > BULK_ADD_ROWS && BulkImport::is_empty(&self.tx)? {
            BulkImport::Merge.run(&self.tx, !levels.is_flat(), write)
        } else {
            write()
        }
    }

    fn upsert_prepared(
        &self,
        entries: &[PreparedMaterialization],
        levels: LockShardLevels,
    ) -> Result<BTreeSet<LockShardId>> {
        // A target assignment rewrites the content index even when its
        // value is unchanged. Record matching files just like checkout.
        let matched = entries
            .iter()
            .filter(|file| file.unchanged_desired())
            .map(|file| {
                let entry = file.entry();
                (&entry.path, &entry.oid, file.proof())
            });
        super::materialized::bulk_upsert_materialized(&self.tx, matched)?;

        let mut touched = BTreeSet::new();
        let changed = entries
            .iter()
            .filter(|file| !file.unchanged_desired())
            .map(|file| {
                let entry = file.entry();
                let shard = LockShardId::for_path(&entry.path, levels);
                touched.insert(shard);
                (
                    entry,
                    shard.canonical(),
                    file.proof().map(super::encode_stat_proof),
                )
            });
        for_sql_chunks(changed, sql_chunk_size(4), |rows| {
            let placeholders = sql_placeholders("(?, ?, ?, X'', ?)", rows.len());
            let sql = format!(
                "INSERT INTO state (path, target_oid, desired_shard_id, stored_oid, materialized_proof)
                 VALUES {placeholders}
                 ON CONFLICT(path) DO UPDATE SET
                    target_oid = excluded.target_oid,
                    desired_shard_id = excluded.desired_shard_id,
                    stored_oid = excluded.stored_oid,
                    materialized_proof = excluded.materialized_proof"
            );
            let params = rows.iter().flat_map(|(entry, shard, proof)| {
                [
                    ValueRef::from(entry.path.as_str()),
                    ValueRef::Blob(entry.oid.as_bytes()),
                    ValueRef::from(shard.as_str()),
                    proof
                        .as_ref()
                        .map_or(ValueRef::Null, |value| ValueRef::Blob(value)),
                ]
            });
            self.tx
                .prepare_cached(&sql)
                .state_context("preparing add state rows")?
                .execute(params_from_iter(params))
                .state_context("recording desired and materialized add rows")
                .map(|_| ())
        })?;
        Ok(touched)
    }

    /// The write guard pins a layout whose paths have already passed
    /// shard validation. The old and new shard of a path are the same,
    /// so collect affected shards as we bind each desired row.
    pub(super) fn stage_entries(
        &self,
        entries: &[Entry],
        levels: LockShardLevels,
        touched: &mut BTreeSet<LockShardId>,
    ) -> Result<()> {
        upsert_rows(
            &self.tx,
            entries.iter().map(|entry| {
                let shard = LockShardId::for_path(&entry.path, levels);
                touched.insert(shard);
                (shard, entry.path.as_str(), entry.oid)
            }),
        )
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn upsert_entries(&self, entries: &[Entry], levels: LockShardLevels) -> Result<()> {
        self.stage_entries(entries, levels, &mut BTreeSet::new())
    }
}

/// Write a path-ordered stream whose rows can belong to different shards.
fn upsert_rows<'a>(
    tx: &rusqlite::Transaction<'_>,
    rows: impl Iterator<Item = ShardRow<'a>>,
) -> Result<()> {
    let rows = rows.map(|(shard, path, oid)| (shard.canonical(), path, oid));
    for_sql_chunks(rows, UPSERT_ROWS, |chunk| {
        let params = chunk.iter().flat_map(|(shard, path, oid)| {
            [
                ValueRef::from(shard.as_str()),
                ValueRef::from(*path),
                ValueRef::Blob(oid.as_bytes()),
            ]
        });
        upsert_desired_chunk(tx, "(?, ?, ?)", chunk.len(), params)
    })
}

/// A full single-shard import shares the first bind. A merged stream
/// supplies a shard per row. Both skip assignments to unchanged targets.
fn upsert_desired_chunk<'a>(
    tx: &rusqlite::Transaction<'_>,
    tuple: &'static str,
    count: usize,
    params: impl Iterator<Item = ValueRef<'a>>,
) -> Result<()> {
    let placeholders = sql_placeholders(tuple, count);
    let sql = format!(
        "INSERT INTO state (desired_shard_id, path, target_oid)
         VALUES {placeholders}
         ON CONFLICT(path) DO UPDATE SET
             stored_oid = iif(state.materialized_oid = excluded.target_oid, X'', state.materialized_oid),
             target_oid = excluded.target_oid,
             desired_shard_id = excluded.desired_shard_id
         WHERE state.desired_oid IS NOT excluded.target_oid
            OR state.desired_shard_id IS NOT excluded.desired_shard_id"
    );
    tx.prepare_cached(&sql)
        .state_context("preparing desired-state upsert")?
        .execute(params_from_iter(params))
        .with_state_context(|| format!("upserting desired-state rows ({count})"))?;
    Ok(())
}

type ShardRow<'a> = (LockShardId, &'a str, super::Oid);

/// A complete lock can be compared and written in primary-key order.
/// An incremental refresh must never retire another shard's rows. The flat
/// shard is the whole lock, so its refresh is always complete.
pub(super) enum RefreshRows<'a> {
    Complete(Vec<ChangedShard<'a>>),
    Shard(ChangedShard<'a>),
}

/// What the previous rows say about the incoming rows that sort up to the
/// last of them.
struct DesiredDelta<'a> {
    stale: Vec<GatPath>,
    /// `None` above [`Self::LIMIT`], which bounds this second list. The
    /// source rows are replayed instead.
    edits: Option<Vec<ShardRow<'a>>>,
    unchanged: usize,
}

impl<'a> DesiredDelta<'a> {
    const LIMIT: usize = 1 << 16;

    fn record(&mut self, edit: ShardRow<'a>) {
        self.edits.take_if(|edits| edits.len() == Self::LIMIT);
        if let Some(edits) = &mut self.edits {
            edits.push(edit);
        }
    }

    /// Return `None` if enough removals justify replacing the complete
    /// mirror. Drop the cursor and the partial delta before rebuilding.
    fn compare(
        mut previous: rusqlite::Rows<'_>,
        incoming: &mut std::iter::Peekable<impl Iterator<Item = ShardRow<'a>>>,
        should_replace: impl Fn() -> Result<bool>,
    ) -> Result<Option<Self>> {
        let mut delta = Self {
            stale: Vec::new(),
            edits: Some(Vec::new()),
            unchanged: 0,
        };
        while let Some(row) = previous
            .next()
            .state_context("reading prior desired rows")?
        {
            let path = super::text_column(row, 0)?;
            while let Some(edit) = incoming.next_if(|&(_, next, _)| next < path) {
                delta.record(edit);
            }
            match incoming.next_if(|&(_, next, _)| next == path) {
                Some((shard, _, oid))
                    if super::blob_column(row, 1)? == oid.as_bytes()
                        && super::text_column(row, 2)? == shard.canonical().as_str() =>
                {
                    delta.unchanged += 1;
                }
                Some(edit) => delta.record(edit),
                None => {
                    delta
                        .stale
                        .push(super::decode_path(path.to_owned(), "desired-shard row")?);
                    if delta.stale.len() == BulkImport::MIN_REMOVALS && should_replace()? {
                        return Ok(None);
                    }
                }
            }
        }
        Ok(Some(delta))
    }
}

impl RefreshRows<'_> {
    const fn shards(&self) -> &[ChangedShard<'_>] {
        match self {
            Self::Complete(shards) => shards.as_slice(),
            Self::Shard(shard) => std::slice::from_ref(shard),
        }
    }

    fn ordered(&self) -> impl Iterator<Item = ShardRow<'_>> {
        let shards = self.shards();
        crate::lock::merged_rows(shards.iter().map(|shard| shard.entries.rows()))
            .map(|(path, oid, owner)| (shards[owner].meta.shard_id, path.as_str(), oid))
    }

    fn compare<'a>(
        &self,
        tx: &rusqlite::Transaction<'_>,
        count: usize,
        incoming: &mut std::iter::Peekable<impl Iterator<Item = ShardRow<'a>>>,
    ) -> Result<Option<DesiredDelta<'a>>> {
        match self {
            Self::Complete(_) => {
                let source = if super::query::prefer_primary(tx)? {
                    "state NOT INDEXED"
                } else {
                    "state"
                };
                let mut stmt = tx.prepare_cached(&format!(
                    "SELECT path, desired_oid, desired_shard_id FROM {source}
                     WHERE desired_oid IS NOT NULL ORDER BY path"
                ))?;
                DesiredDelta::compare(stmt.query([])?, incoming, || {
                    BulkImport::should_replace(tx, count)
                })
            }
            Self::Shard(shard) => {
                debug_assert!(!shard.meta.shard_id.is_flat());
                let id = shard.meta.shard_id.canonical();
                let mut stmt = tx.prepare_cached(&format!(
                    "SELECT path, desired_oid, desired_shard_id FROM state
                     WHERE {IN_NESTED_SHARD} ORDER BY path"
                ))?;
                DesiredDelta::compare(stmt.query([id.as_str()])?, incoming, || Ok(false))
            }
        }
    }

    /// Drop the source rows before SQLite builds secondary indexes.
    fn import(self, tx: &rusqlite::Transaction<'_>) -> Result<()> {
        if let [shard] = self.shards() {
            upsert_shard_rows(
                tx,
                shard.meta.shard_id,
                shard.entries.rows().map(|(path, oid)| (path.as_str(), oid)),
            )
        } else {
            upsert_rows(tx, self.ordered())
        }
    }

    pub(super) fn apply(self, tx: &rusqlite::Transaction<'_>) -> Result<()> {
        let complete = matches!(self, Self::Complete(_));
        let multiple = self.shards().len() > 1;
        let count = self.shards().iter().map(|s| s.entries.len()).sum();
        if complete && BulkImport::is_empty(tx)? {
            return BulkImport::Merge.run(tx, multiple, || self.import(tx));
        }
        let mut incoming = self.ordered().peekable();
        let Some(delta) = self.compare(tx, count, &mut incoming)? else {
            drop(incoming);
            return BulkImport::Replace.run(tx, multiple, || self.import(tx));
        };
        let changes = count - delta.unchanged + delta.stale.len();
        let rebuild = complete
            && changes > INDEXED_CHANGES
            && BulkImport::should_rebuild(tx, changes, delta.unchanged)?;
        let DesiredDelta { stale, edits, .. } = delta;
        if rebuild {
            drop((edits, incoming));
            return BulkImport::Merge.run(tx, multiple, || {
                clear_desired_exact_tx(tx, &stale)?;
                self.import(tx)
            });
        }
        clear_desired_exact_tx(tx, &stale)?;
        if let Some(edits) = edits {
            // The comparison ends at the last existing path. The rest of
            // the ordered input contains only new paths.
            return upsert_rows(tx, edits.into_iter().chain(incoming));
        }
        drop(incoming);
        self.import(tx)
    }
}

/// Clear the desired half of each exact path, preserving materialized state.
/// Rows without a materialized half are deleted directly.
fn clear_desired_exact_tx(tx: &rusqlite::Transaction<'_>, paths: &[GatPath]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    super::clear_exact_paths_tx(
        tx,
        paths,
        "DELETE FROM state WHERE path = ?1 AND materialized_oid IS NULL",
        &format!("{RETIRE_DESIRED} AND path = ?1"),
    )
}

/// Clear the desired half of a lexical subtree and return how many rows had
/// one. Every row keeps at least one half, so a row without a materialized
/// half counts exactly once.
fn clear_desired_prefix_tx(tx: &rusqlite::Transaction<'_>, path: &GatPath) -> Result<usize> {
    let pruned = execute_in_subtree(
        tx,
        "DELETE FROM state WHERE materialized_oid IS NULL AND",
        path,
        "pruning emptied state rows",
    )?;
    let retired = execute_in_subtree(
        tx,
        &format!("{RETIRE_DESIRED} AND"),
        path,
        "clearing desired-state rows",
    )?;
    Ok(pruned + retired)
}

pub(super) fn desired_shard_ids_for_paths<'a>(
    conn: &Connection,
    paths: impl IntoIterator<Item = &'a GatPath>,
) -> Result<BTreeSet<LockShardId>> {
    let mut shard_ids = BTreeSet::new();
    for_sql_chunks(paths, sql_chunk_size(1), |chunk| {
        let placeholders = sql_placeholders("?", chunk.len());
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT DISTINCT desired_shard_id FROM state
                 WHERE path IN ({placeholders}) AND desired_shard_id IS NOT NULL"
            ))
            .state_context("preparing desired-shard-id lookup")?;
        query_shard_ids(
            &mut stmt,
            params_from_iter(chunk.iter().map(|p| p.as_str())),
            &mut shard_ids,
        )
    })?;
    Ok(shard_ids)
}

/// Discover destination publication work without materializing displaced rows.
pub(super) fn desired_shard_ids_for_scope(
    conn: &Connection,
    scope: &GatPath,
) -> Result<BTreeSet<LockShardId>> {
    let (lower, upper) = descendant_range(scope.as_str());
    let mut stmt = conn
        .prepare(
            "SELECT DISTINCT desired_shard_id FROM state
             WHERE desired_shard_id IS NOT NULL
             AND (path = ?1 OR (path >= ?2 AND path < ?3))",
        )
        .state_context("preparing desired-shard-id lookup")?;
    let mut shard_ids = BTreeSet::new();
    query_shard_ids(&mut stmt, (scope.as_str(), lower, upper), &mut shard_ids)?;
    Ok(shard_ids)
}

fn query_shard_ids(
    stmt: &mut rusqlite::Statement<'_>,
    params: impl rusqlite::Params,
    shard_ids: &mut BTreeSet<LockShardId>,
) -> Result<()> {
    let mut rows = stmt
        .query(params)
        .state_context("querying desired-shard-id lookup")?;
    while let Some(row) = rows.next().state_context("reading desired-shard-id row")? {
        let text = super::text_column(row, 0).state_context("reading desired-shard-id row")?;
        shard_ids.insert(decode_shard_id(text, "desired_shard_id")?);
    }
    Ok(())
}

/// Clear the desired half of every row currently attributed to the nested
/// `shard_id` -- used when a shard file disappears entirely. Rows without a
/// materialized half are deleted directly.
pub(super) fn clear_shard_desired_tx(
    tx: &rusqlite::Transaction<'_>,
    shard_id: LockShardId,
) -> Result<()> {
    debug_assert!(!shard_id.is_flat());
    let shard_id = shard_id.canonical();
    tx.prepare_cached(&format!(
        "DELETE FROM state WHERE {IN_NESTED_SHARD} AND materialized_oid IS NULL"
    ))
    .state_context("preparing desired-shard row pruning")?
    .execute([shard_id.as_str()])
    .state_context("pruning desired-shard rows")?;
    tx.prepare_cached(&format!("{RETIRE_DESIRED} AND {IN_NESTED_SHARD}"))
        .state_context("preparing desired-shard row cleanup")?
        .execute([shard_id.as_str()])
        .state_context("clearing desired-shard rows")?;
    Ok(())
}

fn upsert_shard_rows<'a>(
    tx: &rusqlite::Transaction<'_>,
    shard_id: LockShardId,
    rows: impl Iterator<Item = (&'a str, super::Oid)>,
) -> Result<()> {
    let shard_buf = shard_id.canonical();
    for_sql_chunks(rows, UPSERT_ROWS, |chunk| {
        // Bind the shared value first. A high-numbered parameter in the first
        // tuple makes SQLite search its growing variable list for subsequent
        // lower-numbered parameters, causing quadratic statement preparation.
        // Anonymous row parameters advance monotonically; repeated ?1 lookups
        // always find the first variable.
        let params = std::iter::once(ValueRef::from(shard_buf.as_str())).chain(
            chunk
                .iter()
                .flat_map(|(path, oid)| [ValueRef::from(*path), ValueRef::Blob(oid.as_bytes())]),
        );
        upsert_desired_chunk(tx, "(?1, ?, ?)", chunk.len(), params)
    })
}

impl StateStore {
    /// Test-support seam for seeding desired rows without exposing the
    /// transaction that owns their `SQLite` mutation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn upsert_desired_for_test(
        &mut self,
        entries: &[Entry],
        shard_levels: LockShardLevels,
    ) -> Result<()> {
        self.desired_write(|write| write.upsert_entries(entries, shard_levels))
    }

    /// Run `f` inside one explicit desired-state transaction, committing only
    /// if `f` returns `Ok`.
    pub(crate) fn desired_write<T, E>(
        &mut self,
        f: impl FnOnce(&DesiredStateWrite<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        let write = self.begin_desired_write()?;
        let out = f(&write)?;
        write.commit()?;
        Ok(out)
    }

    pub(super) fn begin_desired_write(&mut self) -> Result<DesiredStateWrite<'_>> {
        self.begin_write().map(|tx| DesiredStateWrite { tx })
    }

    /// The complete desired mirror as a [`Lock`], sorted by path.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_desired_as_lock(&self) -> Result<Lock> {
        Ok(Lock {
            entries: self.desired_rows(DesiredQuery::all())?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed_shard(shard_id: LockShardId, entries: &[Entry]) -> ChangedShard<'_> {
        ChangedShard {
            meta: ChangedShardMeta {
                shard_id,
                prior_identity: None,
                identity: crate::lock::ShardContentIdentity::from_bytes([1; 32]),
                proof: None,
            },
            entries: crate::lock::EvidenceRows::Shard(entries.iter().collect()),
        }
    }

    fn refresh_rows(shard_id: LockShardId, entries: &[Entry]) -> RefreshRows<'_> {
        let shard = changed_shard(shard_id, entries);
        if shard_id.is_flat() {
            RefreshRows::Complete(vec![shard])
        } else {
            RefreshRows::Shard(shard)
        }
    }

    fn apply_shard_entries_tx(
        tx: &rusqlite::Transaction<'_>,
        shard_id: LockShardId,
        entries: &[Entry],
    ) -> Result<()> {
        refresh_rows(shard_id, entries).apply(tx)
    }

    fn schema_revision(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA main.schema_version", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn sparse_refresh_merges_interleaved_shards_and_submits_only_edits() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let entry = |path, byte| Entry {
            path: GatPath::parse_canonical(path).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([byte; 32]),
        };
        let left = LockShardId::parse_canonical("gat.lock/01.tsv").unwrap();
        let right = LockShardId::parse_canonical("gat.lock/02.tsv").unwrap();
        let original = [entry("a", 1), entry("b", 2), entry("c", 3), entry("d", 4)];
        let tx = store.conn.transaction().unwrap();
        let refresh = |first: &[Entry], second: &[Entry]| {
            RefreshRows::Complete(vec![
                changed_shard(left, first),
                changed_shard(right, second),
            ])
            .apply(&tx)
        };
        refresh(
            &[original[0].clone(), original[2].clone()],
            &[original[1].clone(), original[3].clone()],
        )
        .unwrap();
        tx.execute_batch(
            "UPDATE state SET stored_oid = X'';
             CREATE TEMP TRIGGER reject_unchanged BEFORE INSERT ON state
             WHEN NEW.path IN ('a', 'd')
             BEGIN SELECT RAISE(ABORT, 'unexpected resubmission'); END;",
        )
        .unwrap();
        let revision = schema_revision(&tx);
        refresh(
            &[entry("a", 1), entry("a!", 5), entry("z", 6)],
            &[entry("0", 7), entry("b", 8), entry("d", 4)],
        )
        .unwrap();
        tx.commit().unwrap();
        assert_eq!(schema_revision(&store.conn), revision);
        assert_eq!(store.load_all().unwrap().entries, original);
        assert_eq!(
            store.load_desired_as_lock().unwrap().entries,
            [
                entry("0", 7),
                entry("a", 1),
                entry("a!", 5),
                entry("b", 8),
                entry("d", 4),
                entry("z", 6)
            ]
        );
    }

    #[test]
    fn only_a_large_complete_contraction_probes_for_replacement() {
        let half = BulkImport::MIN_REMOVALS;
        let original: Vec<_> = (0..2 * half)
            .map(|index| Entry {
                path: GatPath::parse_canonical(&format!("file-{index:06}")).unwrap(),
                oid: gat_core::oid::Oid::from_bytes([1; 32]),
            })
            .collect();
        let flat = LockShardId::flat();
        let nested = LockShardId::parse_canonical("gat.lock/01.tsv").unwrap();
        for (shard, retained, replace) in [
            (flat, half + 1, false),
            (flat, half, true),
            (flat, 0, true),
            (nested, half, false),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
            let mut store = StateStore::open(&layout).unwrap();
            let tx = store.conn.transaction().unwrap();
            apply_shard_entries_tx(&tx, shard, &original).unwrap();
            tx.execute_batch("UPDATE state SET stored_oid = X''")
                .unwrap();
            let revision = schema_revision(&tx);
            let next = &original[..retained];
            apply_shard_entries_tx(&tx, shard, next).unwrap();
            assert_eq!(schema_revision(&tx) > revision, replace);
            if !replace {
                let probe = tx
                    .prepare_cached(
                        "SELECT 1 FROM state WHERE desired_oid IS NOT NULL LIMIT 1 OFFSET ?1",
                    )
                    .unwrap();
                assert_eq!(probe.get_status(rusqlite::StatementStatus::VmStep), 0);
            }
            tx.commit().unwrap();
            assert_eq!(store.load_desired_as_lock().unwrap().entries, next);
            assert_eq!(store.load_all().unwrap().entries, original);
        }
    }

    #[test]
    fn dense_refresh_rolls_back_the_indexes_and_preserves_every_previous_identity() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let flat = LockShardId::flat();
        let count = u32::try_from(INDEXED_CHANGES).unwrap() + 1;
        let rows = |byte| {
            (0..count)
                .map(|index| Entry {
                    path: GatPath::parse_canonical(&format!("file-{index:06}")).unwrap(),
                    oid: gat_core::oid::Oid::from_bytes([byte; 32]),
                })
                .collect::<Vec<_>>()
        };
        let old = rows(1);
        let new = rows(2);
        let refresh = |conn: &mut Connection, entries: &[Entry]| -> Result<()> {
            let tx = conn.transaction()?;
            RefreshRows::Complete(vec![changed_shard(flat, entries)]).apply(&tx)?;
            tx.commit()?;
            Ok(())
        };
        let indexed_count = |conn: &Connection, entry: &Entry| -> u32 {
            conn.query_row(
                "SELECT count(*) FROM state INDEXED BY state_by_oid_prefix
                 WHERE substr(desired_oid, 1, 6) = substr(?1, 1, 6) AND desired_oid = ?1",
                [entry.oid.as_bytes()],
                |row| row.get(0),
            )
            .unwrap()
        };
        refresh(&mut store.conn, &old).unwrap();
        store
            .conn
            .execute_batch(&format!(
                "UPDATE state SET stored_oid = X'';
                 CREATE TEMP TRIGGER reject_last BEFORE INSERT ON state
                 WHEN NEW.path = '{}'
                 BEGIN SELECT RAISE(ABORT, 'last row'); END;",
                new.last().unwrap().path.as_str()
            ))
            .unwrap();
        let original = schema_revision(&store.conn);
        assert!(refresh(&mut store.conn, &new).is_err());
        assert_eq!(schema_revision(&store.conn), original);
        assert_eq!(indexed_count(&store.conn, &old[0]), count);
        assert_eq!(store.load_all().unwrap().entries, old);

        store
            .conn
            .execute_batch("DROP TRIGGER reject_last")
            .unwrap();
        refresh(&mut store.conn, &new).unwrap();
        assert!(schema_revision(&store.conn) > original);
        assert_eq!(indexed_count(&store.conn, &new[0]), count);
        assert_eq!(indexed_count(&store.conn, &old[0]), 0);
        assert_eq!(store.load_all().unwrap().entries, old);
        refresh(&mut store.conn, &old).unwrap();
        assert_eq!(indexed_count(&store.conn, &old[0]), count);
        assert_eq!(
            store.load_all().unwrap(),
            store.load_desired_as_lock().unwrap()
        );
    }

    #[test]
    fn a_refresh_applies_every_edit_whether_or_not_it_can_collect_them() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let shard = LockShardId::parse_canonical("gat.lock/01.tsv").unwrap();
        let entry = |path: &str, byte| Entry {
            path: GatPath::parse_canonical(path).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([byte; 32]),
        };
        let tx = store.conn.transaction().unwrap();
        apply_shard_entries_tx(&tx, shard, &[entry("a", 1), entry("z", 1)]).unwrap();
        tx.execute_batch(
            "CREATE TEMP TRIGGER reject_unchanged BEFORE INSERT ON state
             WHEN NEW.path IN ('a', 'z')
             BEGIN SELECT RAISE(ABORT, 'unexpected resubmission'); END;",
        )
        .unwrap();
        // Every edit sorts before the last existing row, so none of them is
        // left for the appended rest of the input.
        let rows = |edits: usize, byte| {
            std::iter::once(entry("a", 1))
                .chain((0..edits).map(|index| entry(&format!("m/{index:06}"), byte)))
                .chain(std::iter::once(entry("z", 1)))
                .collect::<Vec<_>>()
        };
        let collected = rows(DesiredDelta::LIMIT, 2);
        apply_shard_entries_tx(&tx, shard, &collected).unwrap();
        tx.execute_batch("DROP TRIGGER reject_unchanged").unwrap();
        let replayed = rows(DesiredDelta::LIMIT + 1, 3);
        apply_shard_entries_tx(&tx, shard, &replayed).unwrap();
        tx.commit().unwrap();
        assert_eq!(store.load_desired_as_lock().unwrap().entries, replayed);
    }

    #[test]
    fn sharded_publication_retains_whole_shards_up_to_the_row_budget() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let levels = LockShardLevels::new(1).unwrap();
        let entries: Vec<_> = (0..400)
            .map(|index| Entry {
                path: GatPath::parse_canonical(&format!("file-{index:03}")).unwrap(),
                oid: gat_core::oid::Oid::from_bytes([1; 32]),
            })
            .collect();
        let mut rows = BTreeMap::new();
        for entry in &entries {
            *rows
                .entry(LockShardId::for_path(&entry.path, levels))
                .or_insert(0) += 1;
        }
        let largest = rows.values().copied().max().unwrap();
        let budget = 16;
        let probe = super::super::test_support::take_max_retained_publish_rows;
        probe();
        let owned = gat_core::lock::test_probes::owned_entries();
        store
            .desired_write(|write| {
                let mut touched = BTreeSet::new();
                write.stage_entries(&entries, levels, &mut touched)?;
                write.publish_shards(&layout, &touched, budget)
            })
            .unwrap();
        assert!((budget..budget + largest).contains(&probe()));
        assert_eq!(gat_core::lock::test_probes::owned_entries(), owned);
        let mut published = LockStore::load_repository(&layout).unwrap().entries;
        published.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(published, entries);
        assert_eq!(
            crate::lock::current_desired_identity(layout.root_path()).unwrap(),
            store.desired_identity().unwrap()
        );
    }

    #[test]
    fn shard_scope_lookup_includes_exact_and_nested_paths_but_not_prefix_siblings() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let cases = [
            ("target", "gat.lock/01.tsv"),
            ("target/child", "gat.lock/02.tsv"),
            ("target/deep/child", "gat.lock/02.tsv"),
            ("target.other", "gat.lock/03.tsv"),
            ("target0/child", "gat.lock/04.tsv"),
        ];
        for (path, shard) in cases {
            let tx = store.conn.transaction().unwrap();
            apply_shard_entries_tx(
                &tx,
                LockShardId::parse_canonical(shard).unwrap(),
                &[Entry {
                    path: GatPath::parse_canonical(path).unwrap(),
                    oid: gat_core::oid::Oid::from_bytes([0; 32]),
                }],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        let actual =
            desired_shard_ids_for_scope(&store.conn, &GatPath::parse_canonical("target").unwrap())
                .unwrap();
        let expected = ["gat.lock/01.tsv", "gat.lock/02.tsv"]
            .into_iter()
            .map(|raw| LockShardId::parse_canonical(raw).unwrap())
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn clearing_a_shard_preserves_materialized_halves_and_other_shards() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let entry = |path: &str, byte| Entry {
            path: GatPath::parse_canonical(path).unwrap(),
            oid: gat_core::oid::Oid::from_bytes([byte; 32]),
        };
        let cleared = LockShardId::parse_canonical("gat.lock/01.tsv").unwrap();
        let kept = LockShardId::parse_canonical("gat.lock/02.tsv").unwrap();
        let materialized = entry("materialized", 1);
        let other = entry("other", 3);
        let tx = store.conn.transaction().unwrap();
        apply_shard_entries_tx(
            &tx,
            cleared,
            &[materialized.clone(), entry("desired-only", 2)],
        )
        .unwrap();
        apply_shard_entries_tx(&tx, kept, std::slice::from_ref(&other)).unwrap();
        tx.commit().unwrap();
        store
            .upsert_many(std::slice::from_ref(&materialized))
            .unwrap();

        let tx = store.conn.transaction().unwrap();
        clear_shard_desired_tx(&tx, cleared).unwrap();
        tx.commit().unwrap();

        assert_eq!(store.load_desired_as_lock().unwrap().entries, [other]);
        assert_eq!(store.load_all().unwrap().entries, [materialized]);
        let rows: i64 = store
            .conn
            .query_row("SELECT count(*) FROM state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn stale_paths_merge_stops_at_the_last_existing_row() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        for shard in [
            LockShardId::flat(),
            LockShardId::parse_canonical("gat.lock/01.tsv").unwrap(),
        ] {
            let tx = store.conn.transaction().unwrap();
            let oid = gat_core::oid::Oid::from_bytes([1; 32]);
            let rows = ["a", "a!", "b", "c", "d"].map(|path| Entry {
                path: GatPath::parse_canonical(path).unwrap(),
                oid,
            });
            apply_shard_entries_tx(&tx, shard, &rows).unwrap();
            let mut incoming = ["0", "a!", "a-", "b", "d"]
                .into_iter()
                .map(|path| (shard, path, oid))
                .chain(std::iter::once_with(|| {
                    panic!("read past the comparison range")
                }))
                .peekable();
            let source = refresh_rows(shard, &rows);
            let delta = source
                .compare(&tx, rows.len(), &mut incoming)
                .unwrap()
                .unwrap();
            assert_eq!(delta.stale, ["a", "c"]);
            assert_eq!(
                delta.edits.unwrap(),
                [(shard, "0", oid), (shard, "a-", oid)]
            );
            assert_eq!(delta.unchanged, 3);
        }
    }

    #[test]
    fn shard_refresh_binds_shared_id_across_chunks_and_clears_stale_rows() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let entries = (0..UPSERT_ROWS + 3)
            .map(|index| Entry {
                path: GatPath::parse_canonical(&format!("file-{index:06}")).unwrap(),
                oid: gat_core::oid::Oid::from_bytes(*blake3::hash(&index.to_le_bytes()).as_bytes()),
            })
            .collect::<Vec<_>>();
        for shard in [
            LockShardId::flat(),
            LockShardId::parse_canonical("gat.lock/01.tsv").unwrap(),
        ] {
            for expected in [entries.as_slice(), &entries[..3], &entries[..0]] {
                let tx = store.conn.transaction().unwrap();
                apply_shard_entries_tx(&tx, shard, expected).unwrap();
                let changes = tx.total_changes();
                apply_shard_entries_tx(&tx, shard, expected).unwrap();
                assert_eq!(tx.total_changes(), changes);
                tx.commit().unwrap();
                assert_eq!(store.load_desired_as_lock().unwrap().entries, expected);
            }
        }
    }
}
