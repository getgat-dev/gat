use super::query::DesiredQuery;
use super::reconciliation::{ChangedShard, apply_shard_catalog_tx, shard_identities_for_tx};
use super::repository::PreparedMaterialization;
use super::schema::{BulkImport, RETIRE_DESIRED};
use super::{
    CanonicalShardIdBuf, Connection, DesiredStateWrite, Entry, GatPath, Lock, RemovedShard, Result,
    StateResultExt, StateStore, StateStoreError, StoredShard, decode_row_raw, decode_shard_id,
    descendant_range, for_sql_chunks, params_from_iter, sql_chunk_size,
    sql_chunk_size_with_shared_binds, sql_placeholders,
};
use crate::lock::{
    LockError, LockShardId, LockShardLevels, LockStore, LockWriteGuard, SparseShardPublish,
};
use rusqlite::types::ValueRef;
use std::collections::BTreeSet;

/// One semantic desired-state removal to apply before publishing the
/// resulting touched lock shards.
pub enum DesiredRemoval<'a> {
    /// Clear exactly the selected paths.
    Exact(&'a [GatPath]),
    /// Clear the selected path and every desired row nested beneath it.
    Prefix(&'a GatPath),
}

impl DesiredStateWrite<'_> {
    fn incremental_shard_levels(shape_lock: &LockWriteGuard) -> LockShardLevels {
        shape_lock
            .shard_levels()
            .expect("desired sparse publication requires an incremental LockWriteGuard")
    }

    fn remove_and_publish<E>(
        &self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        removals: &[DesiredRemoval<'_>],
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        let mut touched = BTreeSet::new();
        for removal in removals {
            match removal {
                DesiredRemoval::Exact(paths) => {
                    touched.extend(
                        self.desired_shard_ids_for_paths(paths.iter())
                            .map_err(E::from)?,
                    );
                    self.remove_paths(paths).map_err(E::from)?;
                }
                DesiredRemoval::Prefix(path) => {
                    touched.extend(
                        desired_shard_ids_for_scope_inner(&self.tx, path).map_err(E::from)?,
                    );
                    clear_desired_prefix_tx(&self.tx, path).map_err(E::from)?;
                }
            }
        }
        if touched.is_empty() {
            return Ok(());
        }
        self.publish_touched(layout, shape_lock, &touched)
    }

    fn publish_touched_windows<E>(
        &self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        touched: BTreeSet<LockShardId>,
        window_size: usize,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        assert!(window_size > 0);
        let mut shards = touched.into_iter();
        loop {
            let group: BTreeSet<_> = shards.by_ref().take(window_size).collect();
            if group.is_empty() {
                return Ok(());
            }
            self.publish_touched::<E>(layout, shape_lock, &group)?;
        }
    }

    /// Publish the post-mutation contents of exactly `touched_shard_ids` and
    /// update the desired-state shard catalog from the resulting opaque
    /// publication receipt. Physical shape dispatch, proof adaptation, and
    /// receipt interpretation remain entirely inside `gat-io`.
    pub(crate) fn publish_touched<E>(
        &self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        touched_shard_ids: &BTreeSet<LockShardId>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        if touched_shard_ids.is_empty() {
            return Ok(());
        }
        if shape_lock.is_flat() {
            return self.publish_flat_streaming(layout);
        }
        let rows_by_shard = self
            .desired_rows_by_shard_ids(touched_shard_ids)
            .map_err(E::from)?;
        let priors = self.shard_identities(touched_shard_ids).map_err(E::from)?;
        let publish_priors = Self::sparse_publish_priors(&priors);
        let SparseShardPublish { published, removed } = LockStore::publish_touched(
            layout,
            shape_lock,
            touched_shard_ids,
            &rows_by_shard,
            &publish_priors,
        )
        .map_err(E::from)?;
        self.record_published_shards(&published, &removed, &priors)
            .map_err(E::from)
    }

    /// Stream the complete post-mutation desired state into one flat
    /// publication and update the shard catalog from its opaque receipt.
    /// Used by bounded batched replay so destination memory stays constant.
    pub(crate) fn publish_flat_streaming<E>(
        &self,
        layout: &crate::RepositoryLayout,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        let touched = BTreeSet::from([LockShardId::flat()]);
        let priors = self.shard_identities(&touched).map_err(E::from)?;
        let SparseShardPublish { published, removed } =
            self.with_desired_rows(DesiredQuery::all(), |mut rows| {
                LockStore::publish_flat_streaming(layout, || match rows.next() {
                    Ok(Some(row)) => Ok(Some(row.into_entry())),
                    Ok(None) => Ok(None),
                    Err(source) => Err(LockError::RowSource(Box::new(source))),
                })
                .map_err(E::from)
            })?;
        self.record_published_shards(&published, &removed, &priors)
            .map_err(E::from)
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

    /// Clear the desired half of an explicit set of exact paths, the
    /// counterpart of prefix removal for a selector that has no
    /// lexical locality (a glob): the caller has already streamed the
    /// desired cursor and knows exactly which rows matched, so the delete
    /// is keyed by those paths instead of a range.
    pub fn remove_paths(&self, paths: &[GatPath]) -> Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        super::query::test_support::record_remove_paths_call();
        clear_desired_exact_tx(&self.tx, paths)
    }

    /// Every distinct `desired_shard_id` currently attached to `paths` in
    /// this transaction's view of `state`. Used before and after a scoped
    /// mutation to identify exactly which on-disk shard files may now differ.
    ///
    /// Accepts any borrowed-`GatPath` iterator so callers whose paths live
    /// inside `Entry` rows (or any other owner) never need to clone them
    /// into a standalone `Vec<GatPath>` just to satisfy this lookup.
    pub fn desired_shard_ids_for_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a GatPath>,
    ) -> Result<BTreeSet<LockShardId>> {
        desired_shard_ids_for_paths_inner(&self.tx, paths)
    }

    /// The complete current row set for each touched shard ID, from this
    /// transaction's post-mutation `SQLite` view. Sparse sharded publication
    /// uses this instead of ever materializing the full desired lock: only
    /// the shard files named in `shard_ids` are re-derived, rendered, and
    /// potentially rewritten.
    pub(crate) fn desired_rows_by_shard_ids(
        &self,
        shard_ids: &BTreeSet<LockShardId>,
    ) -> Result<std::collections::BTreeMap<LockShardId, Vec<Entry>>> {
        desired_rows_by_shard_ids_inner(&self.tx, shard_ids)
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
    /// named in `changed_or_new` and `removed_shard_ids` -- callers obtain
    /// it via [`Self::shard_identities`] *before* publishing to disk, and
    /// reuse that exact same map both to accelerate publication's own
    /// unchanged-content fast path and here, rather than this function
    /// re-querying the identical touched-shard-scoped rows a second time.
    /// A changed/new shard whose id isn't found in `prior_catalog` (a
    /// never-seen shard) simply has no prior identity to XOR out.
    pub(crate) fn record_published_shards(
        &self,
        changed_or_new: &[crate::lock::ShardEvidence],
        removed_shard_ids: &[LockShardId],
        prior_catalog: &std::collections::HashMap<LockShardId, StoredShard>,
    ) -> Result<()> {
        let changed_or_new: Vec<super::reconciliation::ChangedShardMeta> = changed_or_new
            .iter()
            .map(|shard| {
                let shard_id = shard.shard_id();
                let prior = prior_catalog.get(&shard_id).map(|stored| stored.identity);
                super::reconciliation::ChangedShardMeta {
                    shard_id,
                    prior_identity: prior,
                    identity: shard.identity(),
                    proof: Some(shard.proof()),
                }
            })
            .collect();
        let removed: Vec<RemovedShard> = removed_shard_ids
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

    /// Fetch the `lock_shards` catalog rows for exactly `shard_ids`, in one
    /// chunked query scoped to that set -- never the entire catalog
    /// (proportional to the total shard count `Q`), regardless of how
    /// large the rest of it is. Callers that both need a publish-time
    /// prior-proof accelerator and must later record the same shards'
    /// prior identity (e.g. [`Self::record_published_shards`]) should
    /// call this once, before publishing to disk, and reuse the same map
    /// for both, rather than querying twice.
    pub(crate) fn shard_identities(
        &self,
        shard_ids: &BTreeSet<LockShardId>,
    ) -> Result<std::collections::HashMap<LockShardId, StoredShard>> {
        shard_identities_for_tx(&self.tx, shard_ids)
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
        if entries.len() > sql_chunk_size(4) && BulkImport::is_empty(&self.tx)? {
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
                    CanonicalShardIdBuf::encode(shard),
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
    fn stage_entries(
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
    let rows = rows.map(|(shard, path, oid)| (CanonicalShardIdBuf::encode(shard), path, oid));
    for_sql_chunks(rows, sql_chunk_size(3), |chunk| {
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

// Only non-flat shards can use the partial shard index. Keep this term
// explicit even for equality seeks since the shard ID is a parameter.
const fn shard_predicate(shard: LockShardId) -> &'static str {
    if shard.is_flat() {
        "desired_shard_id = ?1"
    } else {
        "desired_shard_id <> 'gat.lock' AND desired_shard_id = ?1"
    }
}

type ShardRow<'a> = (LockShardId, &'a str, super::Oid);

/// A complete lock can be compared and written in primary-key order.
/// An incremental refresh must never retire another shard's rows.
pub(super) enum RefreshRows<'a> {
    Complete(Vec<ChangedShard<'a>>),
    Shard(ChangedShard<'a>),
}

/// Collect at most one SQL statement of edits while finding retired paths.
/// Above that bound, replay the original rows instead of keeping a second copy.
#[derive(Default)]
struct DesiredDelta<'a> {
    stale: Vec<GatPath>,
    edits: Vec<ShardRow<'a>>,
    unchanged: usize,
}

impl<'a> DesiredDelta<'a> {
    const LIMIT: usize = sql_chunk_size(3);

    fn record(&mut self, edit: ShardRow<'a>) {
        if self.edits.len() < Self::LIMIT {
            self.edits.push(edit);
        }
    }

    fn compare(
        mut previous: rusqlite::Rows<'_>,
        incoming: &mut std::iter::Peekable<impl Iterator<Item = ShardRow<'a>>>,
    ) -> Result<Self> {
        let mut delta = Self::default();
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
                        && super::text_column(row, 2)?
                            == CanonicalShardIdBuf::encode(shard).as_str() =>
                {
                    delta.unchanged += 1;
                }
                Some(edit) => delta.record(edit),
                None => delta
                    .stale
                    .push(super::decode_path(path.to_owned(), "desired-shard row")?),
            }
        }
        Ok(delta)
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
            .map(|(path, oid, owner)| (shards[owner].shard_id, path.as_str(), oid))
    }

    fn compare<'a>(
        &self,
        tx: &rusqlite::Transaction<'_>,
        incoming: &mut std::iter::Peekable<impl Iterator<Item = ShardRow<'a>>>,
    ) -> Result<DesiredDelta<'a>> {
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
                DesiredDelta::compare(stmt.query([])?, incoming)
            }
            Self::Shard(shard) => {
                let id = CanonicalShardIdBuf::encode(shard.shard_id);
                let predicate = shard_predicate(shard.shard_id);
                let mut stmt = tx.prepare_cached(&format!(
                    "SELECT path, desired_oid, desired_shard_id FROM state WHERE {predicate} ORDER BY path"
                ))?;
                DesiredDelta::compare(stmt.query([id.as_str()])?, incoming)
            }
        }
    }

    /// Drop the source rows before SQLite builds secondary indexes.
    fn import(self, tx: &rusqlite::Transaction<'_>) -> Result<()> {
        if let [shard] = self.shards() {
            upsert_shard_rows(
                tx,
                shard.shard_id,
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
        if complete && let Some(import) = BulkImport::plan(tx, count)? {
            return import.run(tx, multiple, || self.import(tx));
        }
        let mut incoming = self.ordered().peekable();
        let delta = self.compare(tx, &mut incoming)?;
        let changes = count - delta.unchanged + delta.stale.len();
        if changes <= DesiredDelta::LIMIT {
            // The comparison ends at the last existing path. The rest of
            // the ordered input contains only new paths.
            clear_desired_exact_tx(tx, &delta.stale)?;
            return upsert_rows(tx, delta.edits.into_iter().chain(incoming));
        }
        drop(incoming);
        let stale = delta.stale;
        let rebuild = complete && BulkImport::should_rebuild(tx, changes, delta.unchanged)?;
        let update = || {
            clear_desired_exact_tx(tx, &stale)?;
            self.import(tx)
        };
        if rebuild {
            BulkImport::Merge.run(tx, multiple, update)
        } else {
            update()
        }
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

/// Clear the desired half of the row at `path` and every desired row nested
/// under it (`path/...`) within an already-open transaction, returning the
/// paths whose desired half was actually cleared. This is the desired-side
/// counterpart of `materialized::remove_prefix_tx`: same lexical,
/// case-sensitive exact-or-descendant matching, same "prune the row entirely
/// if both halves are now NULL" rule, just against `desired_*` instead of
/// `materialized_*`.
#[cfg(any(test, feature = "test-support"))]
fn remove_desired_prefix_tx(
    tx: &rusqlite::Transaction<'_>,
    path: &GatPath,
) -> Result<Vec<GatPath>> {
    let path_str = path.as_str();
    let (lower, upper) = descendant_range(path_str);
    let removed: Vec<String> = tx
        .prepare(
            "SELECT path FROM state
             WHERE desired_oid IS NOT NULL
               AND (path = ?1 OR (path >= ?2 AND path < ?3))",
        )
        .state_context("preparing desired-state prefix query")?
        .query_map((path_str, &lower, &upper), |row| row.get(0))
        .state_context("querying desired-state rows to remove")?
        .collect::<rusqlite::Result<_>>()
        .state_context("reading desired-state rows to remove")?;
    if !removed.is_empty() {
        clear_desired_prefix_tx(tx, path)?;
    }
    removed
        .into_iter()
        .map(|s| super::decode_path(s, "removed desired-state row"))
        .collect()
}

fn clear_desired_prefix_tx(tx: &rusqlite::Transaction<'_>, path: &GatPath) -> Result<()> {
    let path = path.as_str();
    let (lower, upper) = descendant_range(path);
    tx.execute(
        "DELETE FROM state WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
         AND materialized_oid IS NULL",
        (path, &lower, &upper),
    )
    .state_context("pruning emptied state rows")?;
    tx.execute(
        &format!("{RETIRE_DESIRED} AND (path = ?1 OR (path >= ?2 AND path < ?3))"),
        (path, &lower, &upper),
    )
    .state_context("clearing desired-state rows")?;
    Ok(())
}

fn desired_shard_ids_for_paths_inner<'a>(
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
pub(super) fn desired_shard_ids_for_scope_inner(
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

fn desired_rows_by_shard_ids_inner(
    conn: &Connection,
    shard_ids: &BTreeSet<LockShardId>,
) -> Result<std::collections::BTreeMap<LockShardId, Vec<Entry>>> {
    let mut rows_by_shard: std::collections::BTreeMap<LockShardId, Vec<Entry>> =
        std::collections::BTreeMap::new();
    // Never materializes a textual collection proportional to the
    // complete requested shard-ID set: `bufs` is a small, reused buffer
    // filled directly from the caller's `BTreeSet` iterator, one bounded
    // chunk at a time, without first collecting the whole set into a
    // `Vec<&LockShardId>`.
    let chunk_size = sql_chunk_size(1);
    let mut bufs: Vec<CanonicalShardIdBuf> = Vec::with_capacity(shard_ids.len().min(chunk_size));
    let mut ids = shard_ids.iter();
    loop {
        bufs.clear();
        bufs.extend(
            ids.by_ref()
                .take(chunk_size)
                .copied()
                .map(CanonicalShardIdBuf::encode),
        );
        if bufs.is_empty() {
            break;
        }
        let placeholders = sql_placeholders("?", bufs.len());
        let predicate = if bufs.iter().any(|id| id.as_str() == "gat.lock") {
            ""
        } else {
            "desired_shard_id <> 'gat.lock' AND "
        };
        let sql = format!(
            "SELECT desired_shard_id, path, desired_oid FROM state
             WHERE {predicate}desired_shard_id IN ({placeholders})
             ORDER BY desired_shard_id, path"
        );
        let mut stmt = conn
            .prepare_cached(&sql)
            .state_context("preparing desired-shard row query")?;
        let mut rows = stmt
            .query(params_from_iter(
                bufs.iter().map(CanonicalShardIdBuf::as_str),
            ))
            .state_context("querying desired-shard rows")?;
        let mut decoder = super::ShardIdDecoder::default();
        while let Some(row) = rows.next().state_context("reading desired-shard row")? {
            let raw = row
                .get_ref(0)
                .state_context("reading desired-shard row")?
                .as_str()
                .map_err(rusqlite::Error::from)
                .state_context("reading desired-shard row")?;
            let shard_id = decoder.decode(raw)?;
            let path: String = row.get(1).state_context("reading desired-shard row")?;
            let oid = super::blob_column(row, 2).state_context("reading desired-shard row")?;
            rows_by_shard
                .entry(shard_id)
                .or_default()
                .push(decode_row_raw(path, oid, None)?.into_entry());
        }
    }
    Ok(rows_by_shard)
}

/// Clear the desired half of every row currently attributed to
/// `shard_id` -- used when a shard file disappears entirely. Rows without a
/// materialized half are deleted directly.
pub(super) fn clear_shard_desired_tx(
    tx: &rusqlite::Transaction<'_>,
    shard_id: LockShardId,
) -> Result<()> {
    let predicate = shard_predicate(shard_id);
    let shard_id = CanonicalShardIdBuf::encode(shard_id);
    tx.prepare_cached(&format!(
        "DELETE FROM state WHERE {predicate} AND materialized_oid IS NULL"
    ))
    .state_context("preparing desired-shard row pruning")?
    .execute([shard_id.as_str()])
    .state_context("pruning desired-shard rows")?;
    tx.prepare_cached(&format!("{RETIRE_DESIRED} AND {predicate}"))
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
    let shard_buf = CanonicalShardIdBuf::encode(shard_id);
    for_sql_chunks(rows, sql_chunk_size_with_shared_binds(2, 1), |chunk| {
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

    /// Publish a complete logical desired state at the configured shard
    /// depth and update this store's desired mirror from the publication
    /// receipt under one repository lock.
    pub fn publish_desired_complete<E>(
        &mut self,
        layout: &crate::RepositoryLayout,
        lock: &Lock,
        shard_levels: LockShardLevels,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError> + From<crate::atomic::AtomicError>,
    {
        let _guard = crate::atomic::RepoLock::acquire_repository(layout).map_err(E::from)?;
        let evidence = LockStore::publish_complete_with_evidence(layout, lock, shard_levels)
            .map_err(E::from)?;
        self.apply_full_lock_evidence(evidence).map_err(E::from)
    }

    /// Publish the affected shards from one window of desired entries.
    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_desired_upsert<E>(
        &mut self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        entries: &[Entry],
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        self.desired_write(|desired| {
            let levels = DesiredStateWrite::incremental_shard_levels(shape_lock);
            let mut touched = BTreeSet::new();
            desired
                .stage_entries(entries, levels, &mut touched)
                .map_err(E::from)?;
            desired.publish_touched(layout, shape_lock, &touched)
        })
    }

    /// Apply exact and indexed-prefix desired removals, then publish the
    /// affected shards once from the transaction's post-mutation view.
    pub fn publish_desired_removals<E>(
        &mut self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        removals: &[DesiredRemoval<'_>],
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        self.desired_write(|desired| desired.remove_and_publish(layout, shape_lock, removals))
    }

    /// Clear a desired subtree and publish each affected shard once, loading
    /// at most `window_size` shards together. The caller holds the shape lock
    /// and recovers any partially published filesystem state before retrying.
    pub(crate) fn publish_desired_prefix_removal<E>(
        &mut self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        target: &GatPath,
        window_size: usize,
    ) -> std::result::Result<usize, E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        self.desired_write(|desired| {
            let (lower, upper) = descendant_range(target.as_str());
            let removed = desired
                .tx
                .query_row(
                    "SELECT COUNT(*) FROM state WHERE desired_oid IS NOT NULL
                 AND (path = ?1 OR (path >= ?2 AND path < ?3))",
                    (target.as_str(), lower, upper),
                    |row| {
                        let count = row.get::<_, i64>(0)?;
                        usize::try_from(count)
                            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, count))
                    },
                )
                .state_context("counting desired subtree removals")
                .map_err(E::from)?;
            let touched =
                desired_shard_ids_for_scope_inner(&desired.tx, target).map_err(E::from)?;
            clear_desired_prefix_tx(&desired.tx, target).map_err(E::from)?;
            desired.publish_touched_windows::<E>(layout, shape_lock, touched, window_size)?;
            Ok(removed)
        })
    }

    /// Move a desired prefix and publish the union of its prior source,
    /// overwritten destination, and resulting destination shards.
    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_desired_move<E>(
        &mut self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        src: &GatPath,
        dst: &GatPath,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        self.desired_write(|desired| {
            let touched = desired
                .move_repository_rows(
                    src,
                    dst,
                    DesiredStateWrite::incremental_shard_levels(shape_lock),
                )
                .map_err(E::from)?;
            desired.publish_touched(layout, shape_lock, &touched)
        })
    }

    /// Apply bounded input windows in one transaction, then publish every
    /// affected shard once. Publication groups contain no more shard IDs than
    /// the largest input window contains rows; only touched IDs span windows.
    pub fn publish_desired_upsert_windows<E>(
        &mut self,
        layout: &crate::RepositoryLayout,
        shape_lock: &LockWriteGuard,
        mut next_window: impl FnMut() -> std::result::Result<Option<Vec<Entry>>, E>,
        result: &mut super::repository::MountReplayResult,
        mut after_commit: impl FnMut() -> std::result::Result<(), E>,
        after_publish: impl FnOnce() -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        let imported_here = self.desired_write(|desired| {
            let levels = DesiredStateWrite::incremental_shard_levels(shape_lock);
            let mut count = 0usize;
            let mut publication_window = 0usize;
            let mut touched = BTreeSet::new();
            while let Some(batch) = next_window()? {
                if batch.is_empty() {
                    continue;
                }
                publication_window = publication_window.max(batch.len());
                desired
                    .stage_entries(&batch, levels, &mut touched)
                    .map_err(E::from)?;
                count += batch.len();
            }
            if count == 0 {
                return Ok::<usize, E>(0);
            }
            result.publication_may_have_landed = true;
            desired.publish_touched_windows::<E>(
                layout,
                shape_lock,
                touched,
                publication_window,
            )?;
            after_publish()?;
            Ok::<usize, E>(count)
        })?;
        result.imported += imported_here;
        if imported_here != 0 {
            after_commit()?;
        }
        Ok(())
    }

    /// Clear the desired half of the row at `path` and every desired row
    /// nested under it (`path/...`), returning the paths whose desired half
    /// was actually cleared. Like the materialized-side
    /// [`Self::remove_prefix`], this is a single scoped mutation backed by one
    /// lexical range query and one transaction, not a full desired-lock scan
    /// followed by `Vec::retain`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_desired_prefix(&mut self, path: &GatPath) -> Result<Vec<GatPath>> {
        let tx = self
            .conn
            .transaction()
            .state_context("beginning desired-state transaction")?;
        let removed = remove_desired_prefix_tx(&tx, path)?;
        tx.commit()
            .state_context("committing desired-state removal")?;
        Ok(removed)
    }

    /// Every distinct `desired_shard_id` currently attached to `paths`,
    /// deduplicated in `SQLite` rather than by loading and bucketing the whole
    /// desired mirror in Rust. Sharded `gat rm`/`gat mv` use the before/after
    /// sets from this query to know exactly which shard files might need
    /// rewriting.
    #[cfg(any(test, feature = "test-support"))]
    pub fn desired_shard_ids_for_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a GatPath>,
    ) -> Result<BTreeSet<LockShardId>> {
        desired_shard_ids_for_paths_inner(&self.conn, paths)
    }

    /// The full current row set for each shard in `shard_ids`, grouped by
    /// `desired_shard_id`. Sparse sharded publication asks `SQLite` for exactly
    /// these touched shards' post-mutation contents and no others, then
    /// renders only those shard files.
    #[cfg(any(test, feature = "test-support"))]
    pub fn desired_rows_by_shard_ids(
        &self,
        shard_ids: &BTreeSet<LockShardId>,
    ) -> Result<std::collections::BTreeMap<LockShardId, Vec<Entry>>> {
        desired_rows_by_shard_ids_inner(&self.conn, shard_ids)
    }

    /// Run `f` inside one explicit desired-state transaction, committing only
    /// if `f` returns `Ok`. Sharded `gat rm`/`gat mv` use this to keep the
    /// `SQLite` desired mirror and the sparse touched-shard filesystem publish
    /// on one failure boundary: if writing any shard file fails, the SQL
    /// mutation rolls back instead of leaving `SQLite` claiming a desired state
    /// the on-disk `gat.lock/` tree never actually reached.
    pub(crate) fn desired_write<T, E>(
        &mut self,
        f: impl FnOnce(&DesiredStateWrite<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        let tx = self
            .conn
            .transaction()
            .state_context("beginning desired-state transaction")
            .map_err(E::from)?;
        let desired = DesiredStateWrite { tx };
        let out = f(&desired)?;
        desired
            .tx
            .commit()
            .state_context("committing desired-state mutation")
            .map_err(E::from)?;
        Ok(out)
    }

    /// The complete desired mirror as a [`Lock`], sorted by path -- reads
    /// straight from `SQLite` instead of reparsing/sorting `gat.lock` from
    /// disk. The caller must first refresh the mirror from every current shard.
    ///
    /// **Full materialization is deliberate here and only here.** This is
    /// the persistence/interchange representation: use it for
    /// an operation whose actual result *is* the complete desired state
    /// (a flat-shape full rewrite, a reshape, an explicit cross-shape
    /// fallback). Every other reader -- selection-aware or not -- should
    /// express its intent as a [`DesiredQuery`] and stream/collect through
    /// [`Self::with_desired_rows`]/[`Self::desired_rows`] instead.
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
            shard_id,
            prior_identity: None,
            identity: crate::lock::ShardContentIdentity::from_bytes([1; 32]),
            proof: None,
            entries: crate::lock::EvidenceRows::Shard(entries.iter().collect()),
        }
    }

    fn apply_shard_entries_tx(
        tx: &rusqlite::Transaction<'_>,
        shard_id: LockShardId,
        entries: &[Entry],
    ) -> Result<()> {
        RefreshRows::Shard(changed_shard(shard_id, entries)).apply(tx)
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
    fn dense_refresh_rolls_back_the_indexes_and_preserves_every_previous_identity() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let flat = LockShardId::flat();
        let count = u32::try_from(sql_chunk_size_with_shared_binds(2, 1)).unwrap() + 1;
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
        let actual = desired_shard_ids_for_scope_inner(
            &store.conn,
            &GatPath::parse_canonical("target").unwrap(),
        )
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
            let source = RefreshRows::Shard(changed_shard(shard, &rows));
            let delta = source.compare(&tx, &mut incoming).unwrap();
            assert_eq!(delta.stale, ["a", "c"]);
            assert_eq!(delta.edits, [(shard, "0", oid), (shard, "a-", oid)]);
            assert_eq!(delta.unchanged, 3);
        }
    }

    #[test]
    fn shard_refresh_binds_shared_id_across_chunks_and_clears_stale_rows() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let shard = LockShardId::flat();
        let entries = (0..sql_chunk_size_with_shared_binds(2, 1) + 3)
            .map(|index| Entry {
                path: GatPath::parse_canonical(&format!("file-{index:06}")).unwrap(),
                oid: gat_core::oid::Oid::from_bytes(*blake3::hash(&index.to_le_bytes()).as_bytes()),
            })
            .collect::<Vec<_>>();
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
