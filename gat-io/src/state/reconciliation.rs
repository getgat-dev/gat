use super::desired::{RefreshRows, clear_shard_desired_tx};
use super::{
    CanonicalShardIdBuf, Connection, DesiredPublicationError, Oid, Result, StateResultExt,
    StateStore, StateStoreError, decode_shard_id, descendant_range, for_sql_chunks,
    params_from_iter, sql_chunk_size, sql_placeholders,
};
use crate::atomic::{AtomicError, RepoLock};
use crate::file_state::StatProof;
use crate::lock::{
    EvidenceRows, FullShardEvidence, LockError, LockShardId, LockShardLevels, LockStore,
    ObservedShards, ShardContentIdentity,
};
use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::lock::validated::{exceeds_directory_upper_bound, is_directory_prefix};
use gat_core::lock::{CanonicalDesiredIdentity, LockDomainError};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

type ShardCatalog = HashMap<LockShardId, StoredShard>;

/// Failures while coherently observing the live desired lock and applying
/// its incremental mirror refresh.
#[derive(Debug, thiserror::Error)]
pub enum DesiredRefreshError {
    #[error(transparent)]
    Atomic(#[from] AtomicError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    State(#[from] StateStoreError),
}

/// Identity, layout and catalog from one validated observation of the live lock.
#[derive(Debug)]
pub struct DesiredRefresh {
    identity: CanonicalDesiredIdentity,
    shard_levels: LockShardLevels,
    pub(super) catalog: ShardCatalog,
}

impl DesiredRefresh {
    #[must_use]
    pub const fn identity(&self) -> CanonicalDesiredIdentity {
        self.identity
    }

    #[must_use]
    pub const fn shard_levels(&self) -> LockShardLevels {
        self.shard_levels
    }

    pub(crate) fn shard_identity(&self, id: LockShardId) -> Option<ShardContentIdentity> {
        self.catalog.get(&id).map(|stored| stored.identity)
    }

    /// The content identities that established this revision, in arbitrary order.
    pub fn shard_identities(
        &self,
    ) -> impl ExactSizeIterator<Item = (LockShardId, ShardContentIdentity)> {
        self.catalog
            .iter()
            .map(|(&id, stored)| (id, stored.identity))
    }
}

impl super::PinnedDesired {
    /// Compare the changed Git files with just the current shards that
    /// the snapshot reused. Both sets are already internally valid.
    pub(crate) fn check_snapshot_changes<E: From<StateStoreError>>(
        &self,
        changed: &crate::ValidatedLock,
        unmatched: &HashSet<LockShardId>,
        incoming: u128,
        invalid: impl Fn(LockError) -> E,
    ) -> std::result::Result<(), E> {
        let indexed = prefer_indexed_paths(changed.len(), incoming, &self.refresh().catalog);
        self.store()
            .check_directory_conflicts(changed.ordered_paths(), unmatched, indexed, invalid)
    }
}

/// Only a refresh containing every live shard may replace the whole mirror.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshScope {
    Incremental,
    Complete,
}

/// Coherently observed contents of one new or changed shard.
pub(crate) struct ChangedShard<'a> {
    pub shard_id: LockShardId,
    pub prior_identity: Option<ShardIdentity>,
    pub identity: ShardIdentity,
    pub proof: Option<StatProof>,
    pub entries: EvidenceRows<'a>,
}

impl<'a> ChangedShard<'a> {
    fn from_evidence(shard: FullShardEvidence<'a>, prior_identity: Option<ShardIdentity>) -> Self {
        Self {
            shard_id: shard.shard_id(),
            prior_identity,
            identity: shard.identity(),
            proof: Some(shard.proof()),
            entries: shard.into_rows(),
        }
    }
}

/// Catalog delta shared by refresh and publication. The prior identity
/// lets the writer update the lock fingerprint without re-reading the catalog.
pub(crate) struct ChangedShardMeta {
    pub shard_id: LockShardId,
    pub prior_identity: Option<ShardIdentity>,
    pub identity: ShardIdentity,
    pub proof: Option<StatProof>,
}

impl From<&ChangedShard<'_>> for ChangedShardMeta {
    fn from(shard: &ChangedShard<'_>) -> Self {
        Self {
            shard_id: shard.shard_id,
            prior_identity: shard.prior_identity,
            identity: shard.identity,
            proof: shard.proof,
        }
    }
}
/// `(shard_id, prior_identity)`: a shard absent from the new catalog. Its
/// identity is always its prior one (there is no "new" identity for a
/// removal) -- carried so [`apply_shard_catalog_tx`] can XOR its
/// contribution back out of the persisted whole-lock identity.
pub(crate) struct RemovedShard {
    pub shard_id: LockShardId,
    pub prior_identity: ShardIdentity,
}

/// Bound the paths and deduplicated ancestors retained for indexed checks.
/// Small changes always fit in a single batch.
const CONFLICT_BATCH_PATHS: usize = 500;

fn prefer_indexed_checks(changed: &[ChangedShard<'_>], catalog: &ShardCatalog) -> bool {
    let paths: usize = changed.iter().map(|shard| shard.entries.len()).sum();
    let incoming = changed
        .iter()
        .filter_map(|s| s.proof)
        .map(|p| u128::from(p.size))
        .sum();
    prefer_indexed_paths(paths, incoming, catalog)
}

fn prefer_indexed_paths(paths: usize, incoming: u128, catalog: &ShardCatalog) -> bool {
    if paths <= CONFLICT_BATCH_PATHS {
        return true;
    }

    // Beyond one batch, prefer seeks when fewer than about one path in
    // sixteen changed. The catalog gives us a size estimate without a
    // separate scan. Stale or missing sizes can only affect the query
    // plan. Both strategies check every incoming path.
    let bytes = |proof: Option<StatProof>| proof.map_or(0, |stat| u128::from(stat.size));
    let indexed: u128 = catalog.values().map(|shard| bytes(shard.proof)).sum();
    incoming > 0 && incoming * 16 < indexed
}

// The partial path index covers this scan, even after a large removal.
// Fetch a shard ID only for a possible cross-source conflict.
const CONFLICT_PATHS: &str = "SELECT path FROM state WHERE desired_oid IS NOT NULL ORDER BY path";

/// Shared row-decoding for `lock_shards` catalog reads, run either over
/// the whole table (`shard_ids: None`, [`StateStore::all_shard_identities`])
/// or scoped to an exact, chunked set of shard ids (`Some`, used by sparse
/// mutation publication so a touched-shard-only lookup never pays for the
/// full catalog). Takes `&Connection` rather than `&StateStore` so it
/// also works against an open [`DesiredStateWrite`](super::DesiredStateWrite)'s transaction, which
/// derefs to the same connection.
fn shard_identities_query(
    conn: &Connection,
    shard_ids: Option<&BTreeSet<LockShardId>>,
) -> Result<ShardCatalog> {
    let mut out = ShardCatalog::new();
    // Instrumentation distinguishes a touched-shard-scoped
    // catalog fetch from a whole-catalog one, so a test can prove a
    // sparse mutation's single prior-lookup call site never falls back
    // to (or duplicates into) the unscoped whole-catalog path.
    #[cfg(any(test, feature = "test-support"))]
    match shard_ids {
        Some(_) => super::query::test_support::record_scoped_shard_identities_call(),
        None => super::query::test_support::record_full_shard_identities_call(),
    }
    // A free `fn` (not a closure) so it can stay generic over `params`'s
    // exact `Params` implementor: the unscoped branch binds no
    // parameters at all (`()`), while the scoped branch binds a chunk of
    // borrowed canonical shard-id strings (`ParamsFromIter`) -- neither
    // needs a `Vec<&dyn ToSql>` allocation or a `CanonicalShardIdBuf: ToSql`
    // impl to reach `rusqlite`.
    fn run(
        conn: &Connection,
        out: &mut ShardCatalog,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<()> {
        // Instrumentation lets tests prove
        // a scoped, touched-shard-only lookup (`shard_ids: Some(..)`,
        // used by sparse mutation publication) never falls back to
        // preparing as many statements as an unscoped full-catalog scan
        // over the same total shard count would need.
        #[cfg(any(test, feature = "test-support"))]
        super::query::test_support::record_sql_statement_prepared();
        let mut stmt = conn
            .prepare(sql)
            .state_context("preparing shard catalog query")?;
        let mut rows = stmt.query(params).state_context("querying shard catalog")?;
        while let Some(row) = rows.next().state_context("reading shard catalog")? {
            let shard_id = super::text_column(row, 0).state_context("reading shard catalog")?;
            let identity = super::blob_column(row, 1).state_context("reading shard catalog")?;
            let proof =
                super::optional_blob_column(row, 2).state_context("reading shard catalog")?;
            let shard_id = decode_shard_id(shard_id, "stored shard id")?;
            let identity =
                ShardIdentity::decode(identity).map_err(|source| StateStoreError::InvalidRow {
                    detail: format!(
                        "decoding stored shard identity for shard {shard_id:?}: {source}"
                    ),
                })?;
            // A malformed/unrecognized encoded proof is never trusted as
            // state -- it decodes to `None`, exactly like a `NULL` row,
            // which just forces the next refresh to re-establish the
            // identity from bytes instead of reusing a stat-only match.
            let proof = proof.and_then(crate::file_state::decode_stat_proof);
            out.insert(shard_id, StoredShard { identity, proof });
        }
        Ok(())
    }
    const BASE_SQL: &str = "SELECT shard_id, identity, proof FROM lock_shards";
    match shard_ids {
        None => run(conn, &mut out, BASE_SQL, ())?,
        Some(ids) => {
            // Never materializes a textual collection proportional to the
            // complete requested shard-ID set: `bufs` is a small, reused
            // buffer filled directly from the caller's `BTreeSet`
            // iterator, one bounded chunk at a time, without first
            // collecting the whole set into a `Vec<&LockShardId>`.
            let chunk_size = sql_chunk_size(1);
            let mut bufs: Vec<CanonicalShardIdBuf> = Vec::with_capacity(ids.len().min(chunk_size));
            let mut ids = ids.iter();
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
                let sql = format!("{BASE_SQL} WHERE shard_id IN ({placeholders})");
                run(
                    conn,
                    &mut out,
                    &sql,
                    params_from_iter(bufs.iter().map(CanonicalShardIdBuf::as_str)),
                )?;
            }
        }
    }
    Ok(out)
}

/// The exact-shard-id-scoped counterpart of [`StateStore::all_shard_identities`],
/// run against an open [`DesiredStateWrite`](super::DesiredStateWrite) transaction so sparse mutation
/// publication (`gat add`/`rm`/`mv`) can look up only the shards it already
/// knows it touched, instead of first materializing the entire `lock_shards`
/// catalog (proportional to the total shard count `Q`).
pub(crate) fn shard_identities_for_tx(
    tx: &rusqlite::Transaction<'_>,
    shard_ids: &BTreeSet<LockShardId>,
) -> Result<ShardCatalog> {
    shard_identities_query(tx, Some(shard_ids))
}

/// What `reconciliation_meta` records of the managed block's last
/// reconciliation, read in one query: the fingerprint of its inputs, its
/// rule count, the block's content identity and the file's stat proof.
#[derive(Debug, Clone, Default)]
pub struct GitIgnoreRecord {
    /// `H(CanonicalDesiredIdentity, git.ignore_patterns, mount targets)` at the time the
    /// managed block was last reconciled. `None` before it ever was.
    fingerprint: Option<[u8; 32]>,
    /// How many rules the managed block was last reconciled to.
    count: usize,
    /// `BLAKE3` of the managed block's lines, never of the whole file nor
    /// of its line endings. `None` before the block was ever reconciled.
    block_identity: Option<[u8; 32]>,
    /// The stat of `.gitignore` under which that block was last seen in
    /// place. `None` means only a read can establish it again.
    proof: Option<StatProof>,
}

impl GitIgnoreRecord {
    pub(crate) const fn fingerprint(&self) -> Option<[u8; 32]> {
        self.fingerprint
    }

    pub(crate) const fn count(&self) -> usize {
        self.count
    }

    pub(crate) const fn block_identity(&self) -> Option<[u8; 32]> {
        self.block_identity
    }

    pub(crate) const fn proof(&self) -> Option<StatProof> {
        self.proof
    }
}

impl StateStore {
    // -- Desired-state mirror / dirty index (reconciliation) --
    //
    // Everything below is the *reconciliation* half of incremental sync
    // planning (see `gat-engine` desired-state indexing): it tracks
    // which paths' desired state (mirrored here from `gat.lock`) disagrees
    // with materialized state, using a persisted stat-cache accelerator
    // for deciding whether a shard needs reparsing. It never inspects the
    // working-tree file content itself -- that remains `Validation`'s job
    // in `sync::plan`, kept deliberately separate from reconciliation.

    /// Refresh the desired-state mirror from the live canonical lock and
    /// return the identity and topology established by that one live-lock
    /// observation.
    ///
    /// The repository lock covers one prior-catalog read, one live shard
    /// observation, invariant validation, and the conditional `SQLite`
    /// update. The returned identity is read from the incrementally
    /// maintained catalog, avoiding a second shard enumeration/stat/hash
    /// pass after the refresh.
    pub fn refresh_desired_state(
        &mut self,
        layout: &crate::RepositoryLayout,
    ) -> std::result::Result<DesiredRefresh, DesiredRefreshError> {
        self.refresh_desired_state_inner(layout, false)
    }

    /// Refresh and pin the corresponding `SQLite` read snapshot before
    /// releasing the repository lock. Later row reads and the returned
    /// catalog describe the same generation. Use the store only for reads
    /// until it is dropped. A write could fail with `SQLITE_BUSY_SNAPSHOT`.
    pub(super) fn refresh_and_pin_desired_state(
        &mut self,
        layout: &crate::RepositoryLayout,
    ) -> std::result::Result<DesiredRefresh, DesiredRefreshError> {
        self.refresh_desired_state_inner(layout, true)
    }

    /// Refresh under the repository lock, optionally pinning the read
    /// snapshot before the lock is released, and return the post-refresh
    /// shard catalog (the prior catalog with this refresh's changes applied).
    fn refresh_desired_state_inner(
        &mut self,
        layout: &crate::RepositoryLayout,
        pin_snapshot: bool,
    ) -> std::result::Result<DesiredRefresh, DesiredRefreshError> {
        let _guard = RepoLock::acquire_repository(layout)?;
        let mut catalog = self.all_shard_identities()?;
        let ObservedShards {
            current_ids,
            changed,
            stat_only,
        } = LockStore::observe_shards(layout.root_path(), |shard_id| {
            catalog
                .get(&shard_id)
                .map(|stored| (stored.identity, stored.proof))
        })?;
        let shard_levels = crate::lock::shard_levels_for_ids(current_ids.iter().copied())?;
        let changed_or_new: Vec<_> = changed
            .into_iter()
            .map(|shard| {
                let prior = catalog.get(&shard.shard_id()).map(|stored| stored.identity);
                ChangedShard::from_evidence(shard, prior)
            })
            .collect();

        let removed_ids: Vec<RemovedShard> = catalog
            .iter()
            .filter(|(id, _)| !current_ids.contains(id))
            .map(|(id, stored)| RemovedShard {
                shard_id: *id,
                prior_identity: stored.identity,
            })
            .collect();

        let scope = if changed_or_new.len() == current_ids.len() {
            RefreshScope::Complete
        } else {
            self.check_indexed_paths(&changed_or_new, &removed_ids, &catalog)?;
            RefreshScope::Incremental
        };
        let changed = self.apply_shard_refresh(scope, changed_or_new, &stat_only, &removed_ids)?;

        let identity = CanonicalDesiredIdentity::from_bytes(self.desired_fingerprint()?);
        if pin_snapshot {
            self.pin_snapshot()?;
        }

        for removed in removed_ids {
            catalog.remove(&removed.shard_id);
        }
        for (id, proof) in stat_only {
            if let Some(stored) = catalog.get_mut(&id) {
                stored.proof = proof;
            }
        }
        for changed in changed {
            catalog.insert(
                changed.shard_id,
                StoredShard {
                    identity: changed.identity,
                    proof: changed.proof,
                },
            );
        }
        Ok(DesiredRefresh {
            identity,
            shard_levels,
            catalog,
        })
    }

    /// The entire shard catalog, keyed by `shard_id`, in one query --
    /// used by [`Self::refresh_desired_state`] instead of a per-shard lookup,
    /// so leaf enumeration over a large shard set costs one `SQLite`
    /// round trip rather than one per shard.
    pub(crate) fn all_shard_identities(&self) -> Result<ShardCatalog> {
        shard_identities_query(&self.conn, None)
    }

    /// The lock reader certified the changed files together. At a uniform
    /// depth a correctly placed path can only belong to one shard. A partial
    /// refresh must still rule out directory conflicts with untouched rows.
    fn check_indexed_paths(
        &self,
        changed_or_new: &[ChangedShard<'_>],
        removed_ids: &[RemovedShard],
        catalog: &ShardCatalog,
    ) -> std::result::Result<(), DesiredRefreshError> {
        if changed_or_new.is_empty() {
            return Ok(());
        }
        let paths =
            crate::lock::merged_paths(changed_or_new.iter().map(|shard| shard.entries.rows()));
        let mut exclude: HashSet<LockShardId> =
            changed_or_new.iter().map(|shard| shard.shard_id).collect();
        exclude.extend(removed_ids.iter().map(|removed| removed.shard_id));
        self.check_directory_conflicts(
            paths,
            &exclude,
            prefer_indexed_checks(changed_or_new, catalog),
            Into::into,
        )
    }

    /// Validate the complete set of new names before splitting it into SQL
    /// batches. A file in one batch can be a parent of a file in another.
    pub(super) fn check_new_paths<'a>(
        &self,
        paths: impl Iterator<Item = &'a GatPath>,
    ) -> std::result::Result<(), DesiredPublicationError> {
        let mut paths: Vec<_> = paths.collect();
        if paths.is_empty() {
            return Ok(());
        }
        paths.sort_unstable();
        paths.dedup();
        crate::lock::validate_sorted_paths(paths.iter().map(|path| path.as_str()))
            .map_err(LockError::from)?;
        if super::query::at_most_desired(&self.conn, 0)? {
            return Ok(());
        }
        // A sparse edit should never count or walk the entire mirror. For
        // large imports, bound both the probe and the merge by the input size.
        let indexed = paths.len() <= CONFLICT_BATCH_PATHS
            || !super::query::at_most_desired(&self.conn, paths.len())?;
        self.check_directory_conflicts(
            paths.into_iter().map(GatPath::as_borrowed),
            &HashSet::new(),
            indexed,
            Into::into,
        )
    }

    /// Both streams are individually valid and ordered. Check for conflicts
    /// between the incoming files and the rows that publication will retain.
    fn check_directory_conflicts<'a, E>(
        &self,
        paths: impl Iterator<Item = GatPathRef<'a>>,
        exclude: &HashSet<LockShardId>,
        indexed: bool,
        invalid: impl Fn(LockError) -> E,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError>,
    {
        let check = |conflict: Option<(GatPath, GatPath)>| {
            if let Some((ancestor, descendant)) = conflict {
                return Err(invalid(LockError::from(
                    LockDomainError::DirectoryPrefixConflict {
                        ancestor: ancestor.to_string(),
                        descendant: descendant.to_string(),
                    },
                )));
            }
            Ok(())
        };
        if indexed {
            for_sql_chunks(paths, CONFLICT_BATCH_PATHS, |batch| {
                check(self.find_directory_conflict_sparse(batch, exclude)?)
            })
        } else {
            check(self.find_directory_conflict_bulk(paths, exclude)?)
        }
    }

    /// Check both directions within one batch. Seek the descendant range
    /// of each changed file, then look up its deduplicated ancestors in
    /// SQL chunks. Both queries filter excluded shard IDs in Rust so even
    /// a large set of removed shards fits within the SQL parameter limit.
    fn find_directory_conflict_sparse(
        &self,
        sorted_paths: &[GatPathRef<'_>],
        exclude_shard_ids: &HashSet<LockShardId>,
    ) -> Result<Option<(GatPath, GatPath)>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT path, desired_shard_id FROM state
                 WHERE desired_oid IS NOT NULL AND path >= ?1 AND path < ?2
                 ORDER BY path",
            )
            .state_context("preparing sparse directory-conflict descendant query")?;
        #[cfg(any(test, feature = "test-support"))]
        super::query::test_support::record_sql_statement_prepared();
        for &path in sorted_paths {
            let (lower, upper) = descendant_range(path.as_str());
            let mut rows = stmt
                .query((&lower, &upper))
                .state_context("querying sparse directory-conflict descendants")?;
            while let Some(row) = rows
                .next()
                .state_context("reading sparse directory-conflict descendant row")?
            {
                let Some(existing_path) = included_path(row, exclude_shard_ids)? else {
                    continue;
                };
                let existing_path = super::decode_path(
                    existing_path.to_owned(),
                    "sparse directory-conflict descendant row",
                )?;
                return Ok(Some((path.to_owned(), existing_path)));
            }
        }

        // Deduplicated proper ancestors of every changed path (not the
        // path itself), mapped back to one changed path nested under
        // each -- used both to build the `IN (...)` lookup and to
        // report which changed path a hit conflicts with.
        let mut ancestor_to_descendant = BTreeMap::new();
        for &path in sorted_paths {
            for ancestor in path.ancestors().skip(1) {
                ancestor_to_descendant
                    .entry(ancestor.as_str())
                    .or_insert(path);
            }
        }
        let ancestor_paths: Vec<_> = ancestor_to_descendant.keys().copied().collect();
        for chunk in ancestor_paths.chunks(sql_chunk_size(1)) {
            let placeholders = sql_placeholders("?", chunk.len());
            let mut stmt = self
                .conn
                .prepare(&format!(
                    "SELECT path, desired_shard_id FROM state
                     WHERE desired_oid IS NOT NULL AND path IN ({placeholders})"
                ))
                .state_context("preparing sparse directory-conflict ancestor query")?;
            #[cfg(any(test, feature = "test-support"))]
            super::query::test_support::record_sql_statement_prepared();
            let mut rows = stmt
                .query(params_from_iter(chunk.iter()))
                .state_context("querying sparse directory-conflict ancestors")?;
            while let Some(row) = rows
                .next()
                .state_context("reading sparse directory-conflict ancestor row")?
            {
                let Some(existing_path) = included_path(row, exclude_shard_ids)? else {
                    continue;
                };
                if let Some(&descendant) = ancestor_to_descendant.get(existing_path) {
                    let existing_path = super::decode_path(
                        existing_path.to_owned(),
                        "sparse directory-conflict ancestor row",
                    )?;
                    return Ok(Some((existing_path, descendant.to_owned())));
                }
            }
        }

        Ok(None)
    }

    /// For a large change, merge the incoming paths with one ordered
    /// `SQLite` cursor. Both sources are valid separately. Only an ancestor
    /// from the other source can conflict with the current path.
    fn find_directory_conflict_bulk<'a>(
        &self,
        sorted_paths: impl Iterator<Item = GatPathRef<'a>>,
        exclude_shard_ids: &HashSet<LockShardId>,
    ) -> Result<Option<(GatPath, GatPath)>> {
        let mut stmt = self
            .conn
            .prepare(CONFLICT_PATHS)
            .state_context("preparing directory-conflict merge-walk")?;
        #[cfg(any(test, feature = "test-support"))]
        super::query::test_support::record_sql_statement_prepared();
        let mut rows = stmt
            .query([])
            .state_context("querying directory-conflict merge-walk")?;

        let mut lookup = self
            .conn
            .prepare_cached("SELECT desired_shard_id FROM state WHERE path = ?1")
            .state_context("preparing conflict shard lookup")?;
        #[cfg(any(test, feature = "test-support"))]
        super::query::test_support::record_sql_statement_prepared();
        let mut retained = |path: &str| -> Result<bool> {
            if exclude_shard_ids.is_empty() {
                return Ok(true);
            }
            let id = lookup
                .query_row([path], |row| {
                    Ok(decode_shard_id(
                        super::text_column(row, 0)?,
                        "desired_shard_id",
                    ))
                })
                .state_context("reading conflict shard ID")??;
            Ok(!exclude_shard_ids.contains(&id))
        };

        let mut paths = sorted_paths.peekable();
        let mut indexed_parents = Vec::new();
        let mut changed_parents = Vec::new();
        while let Some(row) = rows
            .next()
            .state_context("reading directory-conflict merge-walk row")?
        {
            #[cfg(any(test, feature = "test-support"))]
            super::query::test_support::record_existing_row_visited();
            let name = super::text_column(row, 0)?;
            let current = super::decode_path_ref(name, "directory-conflict merge-walk row")?;
            // On a tie the stored row may be in a replaced shard. The
            // incoming name must still be checked against retained rows.
            while let Some(path) = paths.next_if(|&path| path <= current) {
                if let Some(parent) = open_ancestor(&mut indexed_parents, path, GatPath::as_str) {
                    return Ok(Some((parent.clone(), path.to_owned())));
                }
                if !exceeds_directory_upper_bound(name, path.as_str()) {
                    changed_parents.push(path);
                }
            }

            if let Some(&parent) = open_ancestor(&mut changed_parents, current, |p| p.as_str()) {
                if retained(name)? {
                    return Ok(Some((parent.to_owned(), current.to_owned())));
                }
            } else if let Some(next) = paths.peek() {
                if !exceeds_directory_upper_bound(next.as_str(), name) && retained(name)? {
                    indexed_parents.push(current.to_owned());
                }
            } else if changed_parents.is_empty() {
                return Ok(None);
            }
        }

        // A parent on the last indexed row can still have a new child.
        for path in paths {
            if let Some(parent) = open_ancestor(&mut indexed_parents, path, GatPath::as_str) {
                return Ok(Some((parent.clone(), path.to_owned())));
            }
            if indexed_parents.is_empty() {
                break;
            }
        }
        Ok(None)
    }

    /// Every `shard_id` currently in the catalog, for detecting shards
    /// that disappeared since the last refresh (reshape, or every path in
    /// that shard removed). Production code derives this set from
    /// `Self::all_shard_identities`'s already-fetched catalog map
    /// instead (see `desired_index::refresh`) to avoid a second full
    /// `lock_shards` scan; this remains test-only.
    #[cfg(any(test, feature = "test-support"))]
    pub fn all_shard_ids(&self) -> Result<Vec<LockShardId>> {
        let mut stmt = self
            .conn
            .prepare("SELECT shard_id FROM lock_shards")
            .state_context("preparing shard catalog query")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .state_context("querying shard catalog")?
            .collect::<rusqlite::Result<Vec<String>>>()
            .state_context("reading shard catalog")?;
        ids.into_iter()
            .map(|id| {
                LockShardId::parse_canonical(&id).map_err(|source| StateStoreError::InvalidRow {
                    detail: format!("corrupt shard_id {id:?} in lock_shards: {source}"),
                })
            })
            .collect()
    }

    /// Commit rows and catalog together. Unchanged checkouts open no writer.
    pub(super) fn apply_shard_refresh(
        &mut self,
        scope: RefreshScope,
        changed: Vec<ChangedShard<'_>>,
        stat_only_updates: &[(LockShardId, Option<StatProof>)],
        removed_shards: &[RemovedShard],
    ) -> Result<Vec<ChangedShardMeta>> {
        if changed.is_empty() && stat_only_updates.is_empty() && removed_shards.is_empty() {
            return Ok(Vec::new());
        }

        self.desired_write(|write| {
            apply_shard_refresh_tx(&write.tx, scope, changed, stat_only_updates, removed_shards)
        })
    }

    /// Rebuild the desired mirror and shard catalog from certified lock evidence.
    pub(crate) fn apply_full_lock_evidence(
        &mut self,
        evidence: crate::lock::FullLockEvidence<'_>,
    ) -> Result<()> {
        self.desired_write(|write| apply_full_lock_evidence_tx(&write.tx, evidence))
    }

    /// The current whole-desired-lock-set [`crate::lock::CanonicalDesiredIdentity`]
    /// (as raw bytes), maintained incrementally by `Self::apply_shard_refresh`.
    /// With `git.ignore_patterns` and the mount targets it decides whether
    /// `.gitignore` needs reconciling, without loading the full desired
    /// lock.
    pub fn desired_fingerprint(&self) -> Result<[u8; 32]> {
        read_desired_fingerprint(&self.conn)
    }

    /// See [`GitIgnoreRecord`].
    pub(crate) fn gitignore_record(&self) -> Result<GitIgnoreRecord> {
        if !self.schema.records_gitignore() {
            // A read-only preview has no record for the root .gitignore.
            return Ok(GitIgnoreRecord::default());
        }
        self.conn
            .query_row(
                "SELECT gitignore_fingerprint, gitignore_count, gitignore_block_identity, gitignore_proof
                 FROM reconciliation_meta WHERE id = 1",
                [],
                |row| {
                    let fingerprint = super::optional_blob_column(row, 0)?;
                    let count: i64 = row.get(1)?;
                    let block_identity = super::optional_blob_column(row, 2)?;
                    let proof = super::optional_blob_column(row, 3)?;
                    Ok(GitIgnoreRecord {
                        fingerprint: fingerprint.and_then(|bytes| bytes.try_into().ok()),
                        count: usize::try_from(count).unwrap_or(0),
                        block_identity: block_identity.and_then(|bytes| bytes.try_into().ok()),
                        // Malformed proofs force identity verification from content.
                        proof: proof.and_then(crate::file_state::decode_stat_proof),
                    })
                },
            )
            .state_context("reading .gitignore output identity")
    }

    /// Replace only the recorded stat proof, after a read of `.gitignore`
    /// found the recorded block still in place.
    pub(crate) fn refresh_gitignore_proof(&self, proof: StatProof) -> Result<()> {
        self.conn
            .execute(
                "UPDATE reconciliation_meta SET gitignore_proof = ?1 WHERE id = 1",
                (crate::file_state::encode_stat_proof(&proof),),
            )
            .state_context("refreshing .gitignore output proof")?;
        Ok(())
    }

    /// Record that `.gitignore`'s managed block was reconciled with the
    /// inputs `fingerprint` identifies and now holds `count` rules. `update`
    /// is the receipt of that publication: the block it left and the file's
    /// stat proof. With both on record, the next reconciliation can prove
    /// inputs and output unchanged instead of reconciling again.
    pub(crate) fn record_gitignore_output(
        &self,
        fingerprint: [u8; 32],
        count: usize,
        update: crate::git::GitIgnoreUpdate,
    ) -> Result<()> {
        self.conn
            .execute(
                "UPDATE reconciliation_meta
                 SET gitignore_fingerprint = ?1, gitignore_count = ?2,
                     gitignore_block_identity = ?3, gitignore_proof = ?4
                 WHERE id = 1",
                (
                    fingerprint,
                    i64::try_from(count).unwrap_or(i64::MAX),
                    // All zeroes stand for no block. Verification never
                    // takes an absent block as matching by content.
                    update.block_identity().unwrap_or_default(),
                    update
                        .proof()
                        .map(|p| crate::file_state::encode_stat_proof(&p)),
                ),
            )
            .state_context("recording .gitignore output identity")?;
        Ok(())
    }

    /// One seek in the partial index tells validation whether the lock
    /// could be replacing a previously materialized version.
    pub fn has_dirty(&self) -> Result<bool> {
        self.conn
            .prepare_cached("SELECT 1 FROM state WHERE dirty = 1 LIMIT 1")
            .and_then(|mut probe| probe.exists([]))
            .state_context("checking dirty state")
    }

    /// Every dirty path in order, for tests of the ledger.
    #[cfg(any(test, feature = "test-support"))]
    pub fn dirty_rows(&self) -> Result<Vec<DirtyRow>> {
        self.dirty_rows_in_scope(None)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn dirty_rows_in_scope(&self, scope: Option<&GatPath>) -> Result<Vec<DirtyRow>> {
        let mut pages = super::query::CheckoutScan::new(super::DesiredQuery::in_scope(scope));
        pages.read(&self.conn, DIRTY_ROWS, usize::MAX, decode_dirty_row)
    }

    /// Stream selected dirty paths in order, closing the index cursor before
    /// the caller can apply each bounded batch.
    pub fn visit_dirty_pages<E>(
        &self,
        selection: &gat_core::selection::Selection,
        limit: std::num::NonZeroUsize,
        mut visit: impl FnMut(Vec<DirtyRow>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError>,
    {
        let mut pages =
            super::query::CheckoutScan::new(super::DesiredQuery::for_selection(selection));
        loop {
            let rows = pages.read(&self.conn, DIRTY_ROWS, limit.get(), decode_dirty_row)?;
            if rows.is_empty() {
                return Ok(());
            }
            visit(rows)?;
        }
    }
}

/// Check the sparse query's shard before copying a path out of SQLite.
fn included_path<'row>(
    row: &'row rusqlite::Row<'_>,
    excluded: &HashSet<LockShardId>,
) -> Result<Option<&'row str>> {
    let path = super::text_column(row, 0)?;
    let shard_id = match row.get_ref(1)? {
        rusqlite::types::ValueRef::Null => None,
        _ => Some(decode_shard_id(
            super::text_column(row, 1)?,
            "desired_shard_id",
        )?),
    };
    #[cfg(any(test, feature = "test-support"))]
    super::query::test_support::record_existing_row_visited();
    Ok((!shard_id.is_some_and(|id| excluded.contains(&id))).then_some(path))
}

/// Open prefixes are nested, so expired ranges form a suffix. Only the
/// longest remaining prefix can be a parent in a valid source. Keep it
/// available in case the current child belongs to an excluded shard.
fn open_ancestor<'a, T>(
    open: &'a mut Vec<T>,
    next: GatPathRef<'_>,
    path: impl Fn(&T) -> &str,
) -> Option<&'a T> {
    while open
        .last()
        .is_some_and(|parent| exceeds_directory_upper_bound(next.as_str(), path(parent)))
    {
        open.pop();
    }
    open.last()
        .filter(|parent| is_directory_prefix(path(parent), next.as_str()))
}

/// One row of a shard's content identity as stored in `lock_shards`:
/// `identity` is always known; `proof` is the shared, optional
/// `StatProof` this identity may be reused from without reading the
/// file again -- `None` means the identity is known but must be
/// re-established from bytes before any stat-only reuse (stat-proof
/// `lock_shards` does not persist a
/// separate, richer stat/racy shape of its own -- the shared
/// `StatProof` is the sole persisted proof type).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredShard {
    pub identity: ShardIdentity,
    pub proof: Option<StatProof>,
}

/// A shard file's canonical content identity -- see
/// `crate::lock::ShardContentIdentity`, the shared type this is an
/// alias for: `BLAKE3(raw shard file bytes)`, always
/// computed the same way whether it comes from publication, refresh, or
/// full live observation (see `desired_index`). It never overrides
/// worktree content -- only to decide whether a shard needs reparsing, and
/// to XOR-accumulate (via `crate::lock::CanonicalDesiredIdentity::toggle_shard`)
/// into the whole-lock [`crate::lock::CanonicalDesiredIdentity`].
pub(crate) type ShardIdentity = ShardContentIdentity;

fn read_desired_identity_tx(
    tx: &rusqlite::Transaction<'_>,
) -> Result<crate::lock::CanonicalDesiredIdentity> {
    read_desired_fingerprint(tx).map(crate::lock::CanonicalDesiredIdentity::from_bytes)
}

pub(super) fn read_desired_fingerprint(conn: &Connection) -> Result<[u8; 32]> {
    conn.prepare_cached("SELECT desired_fingerprint FROM reconciliation_meta WHERE id = 1")
        .state_context("preparing desired fingerprint query")?
        .query_row([], |row| {
            Ok(super::blob_column(row, 0)?
                .try_into()
                .map_err(|_| StateStoreError::InvalidRow {
                    detail: "invalid desired fingerprint length".to_string(),
                }))
        })
        .state_context("reading desired fingerprint")?
}

fn write_desired_identity_tx(
    tx: &rusqlite::Transaction<'_>,
    identity: crate::lock::CanonicalDesiredIdentity,
) -> Result<()> {
    tx.prepare_cached("UPDATE reconciliation_meta SET desired_fingerprint = ?1 WHERE id = 1")
        .state_context("preparing desired fingerprint update")?
        .execute((identity.as_bytes(),))
        .state_context("updating desired fingerprint")?;
    Ok(())
}

/// Apply one refresh/publish cycle's catalog changes: upsert each changed
/// or new shard's identity/stat, refresh stat-only updates without
/// touching content identity, drop removed shards, and maintain the
/// persisted whole-lock [`crate::lock::CanonicalDesiredIdentity`]
/// incrementally in the same transaction --
/// reading it once, then `toggle_shard`-ing out every removed/replaced
/// prior contribution and `toggle_shard`-ing in every new one. This never
/// rereads or re-derives the identity from the whole `lock_shards`
/// catalog: cost here is strictly proportional to `changed_or_new.len() +
/// removed_shards.len()`, never to the total shard count, regardless of
/// how large the rest of the catalog is.
pub(super) fn apply_shard_catalog_tx(
    tx: &rusqlite::Transaction<'_>,
    changed_or_new: &[ChangedShardMeta],
    stat_only_updates: &[(LockShardId, Option<StatProof>)],
    removed_shards: &[RemovedShard],
) -> Result<()> {
    // A `stat_only`-only refresh never touches shard identities at all,
    // so the persisted whole-lock identity is provably unchanged and
    // doesn't need reading back, toggling, or rewriting.
    let touches_identity = !changed_or_new.is_empty() || !removed_shards.is_empty();
    let mut identity = if touches_identity {
        Some(read_desired_identity_tx(tx)?)
    } else {
        None
    };

    if !removed_shards.is_empty() {
        let mut delete = tx
            .prepare_cached("DELETE FROM lock_shards WHERE shard_id = ?1")
            .state_context("preparing shard-catalog removal")?;
        for removed in removed_shards {
            let encoded = CanonicalShardIdBuf::encode(removed.shard_id);
            delete
                .execute([encoded.as_str()])
                .state_context("removing shard-catalog row for a disappeared shard")?;
            if let Some(acc) = identity.as_mut() {
                *acc = acc.toggle_shard(removed.shard_id, &removed.prior_identity);
            }
        }
    }
    if !changed_or_new.is_empty() {
        let mut upsert = tx
            .prepare_cached(
                "INSERT INTO lock_shards (shard_id, identity, proof)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(shard_id) DO UPDATE SET
                     identity = excluded.identity,
                     proof = excluded.proof",
            )
            .state_context("preparing shard identity upsert")?;
        for shard in changed_or_new {
            let encoded = CanonicalShardIdBuf::encode(shard.shard_id);
            upsert
                .execute((
                    encoded.as_str(),
                    shard.identity.as_bytes(),
                    shard
                        .proof
                        .map(|p| crate::file_state::encode_stat_proof(&p)),
                ))
                .state_context("upserting shard identity")?;
            if let Some(acc) = identity.as_mut() {
                if let Some(prior_identity) = &shard.prior_identity {
                    *acc = acc.toggle_shard(shard.shard_id, prior_identity);
                }
                *acc = acc.toggle_shard(shard.shard_id, &shard.identity);
            }
        }
    }
    if !stat_only_updates.is_empty() {
        let mut update_proof = tx
            .prepare_cached("UPDATE lock_shards SET proof = ?2 WHERE shard_id = ?1")
            .state_context("preparing shard stat cache refresh")?;
        for (shard_id, proof) in stat_only_updates {
            let encoded = CanonicalShardIdBuf::encode(*shard_id);
            update_proof
                .execute((
                    encoded.as_str(),
                    proof.map(|p| crate::file_state::encode_stat_proof(&p)),
                ))
                .state_context("refreshing shard stat cache")?;
        }
    }

    if let Some(identity) = identity {
        write_desired_identity_tx(tx, identity)?;
    }
    Ok(())
}

/// A dirty path with its current desired/materialized halves, as
/// produced by [`StateStore::visit_dirty_pages`]. Reconciliation identity
/// is OID-only, so a dirty row carries just the desired/materialized OIDs
/// (no size); the optional stat proof is a worktree acceleration recorded
/// per-path in `materialized_proof` and consulted during full planning,
/// not part of dirty-row identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyRow {
    pub path: gat_core::lexical_path::GatPath,
    pub desired: Option<Oid>,
    pub materialized: Option<Oid>,
}

const DIRTY_ROWS: (&str, &str) =
    ordered_range_sql!("path, desired_oid, materialized_oid", "dirty = 1");

fn decode_dirty_row(row: &rusqlite::Row<'_>) -> Result<DirtyRow> {
    Ok(DirtyRow {
        path: super::decode_path(row.get(0)?, "dirty-row join")?,
        desired: decode_optional_oid(super::optional_blob_column(row, 1)?)?,
        materialized: decode_optional_oid(super::optional_blob_column(row, 2)?)?,
    })
}

fn decode_optional_oid(oid: Option<&[u8]>) -> Result<Option<Oid>> {
    match oid {
        Some(oid) => {
            let oid: [u8; 32] = oid.try_into().map_err(|_| StateStoreError::InvalidRow {
                detail: format!("invalid oid length {} in dirty-row join", oid.len()),
            })?;
            Ok(Some(Oid::from_bytes(oid)))
        }
        None => Ok(None),
    }
}

fn apply_shard_refresh_tx(
    tx: &rusqlite::Transaction<'_>,
    scope: RefreshScope,
    changed: Vec<ChangedShard<'_>>,
    stat_only_updates: &[(LockShardId, Option<StatProof>)],
    removed_shards: &[RemovedShard],
) -> Result<Vec<ChangedShardMeta>> {
    let meta: Vec<_> = changed.iter().map(ChangedShardMeta::from).collect();
    if scope == RefreshScope::Complete {
        RefreshRows::Complete(changed).apply(tx)?;
    } else {
        for removed in removed_shards {
            clear_shard_desired_tx(tx, removed.shard_id)?;
        }
        for shard in changed {
            RefreshRows::Shard(shard).apply(tx)?;
        }
    }
    apply_shard_catalog_tx(tx, &meta, stat_only_updates, removed_shards)?;
    Ok(meta)
}

pub(super) fn apply_full_lock_evidence_tx(
    tx: &rusqlite::Transaction<'_>,
    evidence: crate::lock::FullLockEvidence<'_>,
) -> Result<()> {
    let mut prior = shard_identities_query(tx, None)?;
    let changed = evidence
        .into_shards()
        .into_iter()
        .map(|shard| {
            let previous = prior
                .remove(&shard.shard_id())
                .map(|stored| stored.identity);
            ChangedShard::from_evidence(shard, previous)
        })
        .collect();
    let removed: Vec<_> = prior
        .into_iter()
        .map(|(shard_id, stored)| RemovedShard {
            shard_id,
            prior_identity: stored.identity,
        })
        .collect();
    apply_shard_refresh_tx(tx, RefreshScope::Complete, changed, &[], &removed)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{Entry, fixture_rows};
    use super::*;
    use crate::repository_layout::RepositoryLayout as Repo;

    fn state_directory() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn sid(raw: &str) -> LockShardId {
        LockShardId::parse_canonical(raw).unwrap()
    }

    /// A depth-3 [`LockShardId`] derived deterministically from `i`,
    /// distinct for every distinct `i` in `0..16_777_216` -- for
    /// fixtures that just need many unique shard ids and don't care
    /// about the id's relationship to any real path.
    fn nsid(i: u32) -> LockShardId {
        debug_assert!(i < 1 << 24, "nsid only covers 0..16_777_216 at depth 3");
        let b = i.to_be_bytes();
        sid(&format!(
            "gat.lock/{:02x}/{:02x}/{:02x}.tsv",
            b[1], b[2], b[3]
        ))
    }

    fn changed_shard(
        shard_id: LockShardId,
        byte: u8,
        entries: Vec<Entry>,
    ) -> ChangedShard<'static> {
        ChangedShard {
            shard_id,
            prior_identity: None,
            identity: ShardIdentity::from_bytes([byte; 32]),
            proof: Some(StatProof::for_test(
                entries.len() as u64,
                i64::from(byte),
                0,
            )),
            entries: fixture_rows(entries),
        }
    }

    fn seed_shard(store: &mut StateStore, shard_id: LockShardId, byte: u8, entries: Vec<Entry>) {
        store
            .apply_shard_refresh(
                RefreshScope::Incremental,
                vec![changed_shard(shard_id, byte, entries)],
                &[],
                &[],
            )
            .unwrap();
    }

    fn assert_conflict(error: DesiredRefreshError, parent: &str, child: &str) {
        let DesiredRefreshError::Lock(LockError::Domain(
            LockDomainError::DirectoryPrefixConflict {
                ancestor,
                descendant,
            },
        )) = error
        else {
            panic!("expected a directory conflict, got {error:?}");
        };
        assert_eq!(ancestor, parent);
        assert_eq!(descendant, child);
    }

    fn entry(path: &str, byte: u8) -> Entry {
        Entry {
            path: gat_core::lexical_path::GatPath::parse_canonical(path).unwrap(),
            oid: Oid::from_bytes([byte; 32]),
        }
    }

    #[test]
    fn both_conflict_plans_see_ancestors_across_punctuation_and_excluded_shards() {
        for (stored, changed) in [
            // The input containing the parent can run out before the child.
            (vec!["a"], vec!["a!", "a.b", "a/child"]),
            (vec!["a!", "a.b", "a/child"], vec!["a"]),
            (vec!["a", "a!", "a!x", "a.b"], vec!["a-", "a/child"]),
            (vec!["a-", "a/child"], vec!["a", "a!", "a!x", "a.b"]),
        ] {
            let tmp = state_directory();
            let repo = Repo::at(tmp.path().to_path_buf());
            let mut store = StateStore::open(&repo).unwrap();
            let shard = sid("gat.lock/aa.tsv");
            seed_shard(
                &mut store,
                shard,
                10,
                stored.into_iter().map(|name| entry(name, 10)).collect(),
            );
            let paths: Vec<_> = changed
                .into_iter()
                .map(|name| entry(name, 11).path)
                .collect();
            let changed: Vec<_> = paths.iter().map(GatPath::as_borrowed).collect();
            for exclude in [HashSet::new(), HashSet::from([shard])] {
                let expected = exclude
                    .is_empty()
                    .then(|| (entry("a", 10).path, entry("a/child", 11).path));
                assert_eq!(
                    store
                        .find_directory_conflict_bulk(changed.iter().copied(), &exclude)
                        .unwrap(),
                    expected
                );
                assert_eq!(
                    store
                        .find_directory_conflict_sparse(&changed, &exclude)
                        .unwrap(),
                    expected
                );
            }
        }
    }

    #[test]
    fn scoped_shard_identity_lookup_spans_bounded_sql_chunks() {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let store = StateStore::open(&repo).unwrap();
        let ids = (0..(u32::try_from(sql_chunk_size(1)).unwrap() + 3))
            .map(nsid)
            .collect::<BTreeSet<_>>();

        assert!(
            shard_identities_query(&store.conn, Some(&ids))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn both_conflict_plans_handle_more_excluded_shards_than_one_sql_chunk() {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let excluded = sid("gat.lock/aa.tsv");
        seed_shard(&mut store, excluded, 1, vec![entry("foo/0-excluded", 1)]);
        seed_shard(
            &mut store,
            sid("gat.lock/bb.tsv"),
            2,
            vec![entry("foo/bar", 2)],
        );

        let mut exclude = HashSet::from([excluded]);
        exclude.extend((0..u32::try_from(sql_chunk_size(1) * 2 + 3).unwrap()).map(nsid));
        let path = GatPath::parse_canonical("foo").unwrap();
        let expected = Some((path.clone(), entry("foo/bar", 2).path));
        let before = crate::state::test_support::snapshot().0;
        assert_eq!(
            store
                .find_directory_conflict_sparse(&[path.as_borrowed()], &exclude)
                .unwrap(),
            expected
        );
        let after_sparse = crate::state::test_support::snapshot().0;
        assert_eq!(after_sparse - before, 1);
        assert_eq!(
            store
                .find_directory_conflict_bulk(std::iter::once(path.as_borrowed()), &exclude)
                .unwrap(),
            expected
        );
        assert_eq!(crate::state::test_support::snapshot().0 - after_sparse, 2);
    }

    #[test]
    fn small_changes_reuse_index_queries_without_reading_unrelated_rows() {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let unrelated = (0..5_000)
            .map(|i| entry(&format!("earlier/{i:05}.bin"), 1))
            .collect();
        seed_shard(&mut store, sid("gat.lock/aa.tsv"), 1, unrelated);
        let changed = changed_shard(
            sid("gat.lock/bb.tsv"),
            2,
            (0..20)
                .map(|i| entry(&format!("new/{i:02}.bin"), 2))
                .collect(),
        );
        let catalog = store.all_shard_identities().unwrap();
        let before = crate::state::test_support::snapshot();
        store
            .check_indexed_paths(&[changed], &[], &catalog)
            .unwrap();
        let after = crate::state::test_support::snapshot();
        assert_eq!(after.0 - before.0, 2, "one statement per lookup direction");
        assert_eq!(
            after.4 - before.4,
            0,
            "an ordered scan would read every prior row"
        );
    }

    #[test]
    fn a_sparse_refresh_checks_the_last_batch_without_scanning_the_mirror() {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let prior = (0..10_000)
            .map(|i| entry(&format!("earlier/{i:05}.bin"), 1))
            .chain([entry("tail", 1)])
            .collect();
        seed_shard(&mut store, sid("gat.lock/aa.tsv"), 1, prior);
        let mut entries: Vec<_> = (0..CONFLICT_BATCH_PATHS)
            .map(|i| entry(&format!("new/{i:05}.bin"), 2))
            .collect();
        entries.push(entry("tail/child", 2));
        let changed = changed_shard(sid("gat.lock/bb.tsv"), 2, entries);
        let catalog = store.all_shard_identities().unwrap();

        let before = crate::state::test_support::snapshot();
        let error = store
            .check_indexed_paths(&[changed], &[], &catalog)
            .unwrap_err();
        assert_conflict(error, "tail", "tail/child");
        let after = crate::state::test_support::snapshot();
        assert_eq!(
            after.4 - before.4,
            1,
            "only the conflicting ancestor is read"
        );
        assert_eq!(after.0 - before.0, 4, "two statements per batch");
    }

    #[test]
    fn bulk_conflicts_scan_only_the_covering_live_path_index() {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let store = StateStore::open(&repo).unwrap();
        let plan: String = store
            .conn
            .query_row(&format!("EXPLAIN QUERY PLAN {CONFLICT_PATHS}"), [], |row| {
                row.get(3)
            })
            .unwrap();
        assert!(plan.contains("COVERING INDEX state_desired_path"), "{plan}");
    }

    #[test]
    fn bulk_conflicts_ignore_retirements_and_keep_a_parent_across_excluded_children() {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let excluded = sid("gat.lock/aa.tsv");
        seed_shard(
            &mut store,
            excluded,
            1,
            vec![entry("common", 1), entry("old", 1), entry("root/first", 1)],
        );
        seed_shard(
            &mut store,
            sid("gat.lock/bb.tsv"),
            2,
            vec![
                entry("old-", 2),
                entry("root.bin", 2),
                entry("root/last", 2),
            ],
        );
        store
            .conn
            .execute(
                "INSERT INTO state(path,stored_oid) VALUES('gone/child',zeroblob(32))",
                [],
            )
            .unwrap();
        let incoming = ["common", "gone", "old/child", "root"].map(|name| entry(name, 3));
        let result = store
            .find_directory_conflict_bulk(
                incoming.iter().map(|row| row.path.as_borrowed()),
                &HashSet::from([excluded]),
            )
            .unwrap();
        assert_eq!(
            result,
            Some((entry("root", 3).path, entry("root/last", 2).path))
        );
    }

    #[test]
    fn replacing_an_indexed_name_still_checks_retained_parents_and_children() {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let parent = sid("gat.lock/aa.tsv");
        let child = sid("gat.lock/bb.tsv");
        seed_shard(&mut store, parent, 1, vec![entry("a!", 1)]);
        seed_shard(&mut store, child, 2, vec![entry("a!/0", 2)]);

        // A stale index can contain both names. Replacing either shard
        // must still expose the conflict with the retained name.
        for (replaced, path) in [(parent, "a!"), (child, "a!/0")] {
            let incoming = entry(path, 3);
            let conflict = store
                .find_directory_conflict_bulk(
                    std::iter::once(incoming.path.as_borrowed()),
                    &HashSet::from([replaced]),
                )
                .unwrap();
            assert_eq!(conflict, Some((entry("a!", 1).path, entry("a!/0", 2).path)));
        }
    }

    #[test]
    fn large_changes_use_one_path_scan_and_reuse_the_shard_lookup() {
        let tmp = state_directory();
        let repo = Repo::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        seed_shard(
            &mut store,
            sid("gat.lock/aa.tsv"),
            1,
            vec![entry("nested/deep/path/leaf", 1)],
        );
        let entries = std::iter::once(entry("nested/deep/path", 2))
            .chain((0..2_000).map(|i| entry(&format!("other-{i:05}.bin"), 2)))
            .collect();
        let changed = changed_shard(sid("gat.lock/bb.tsv"), 2, entries);
        let catalog = store.all_shard_identities().unwrap();

        let before = crate::state::test_support::snapshot().0;
        let error = store
            .check_indexed_paths(&[changed], &[], &catalog)
            .unwrap_err();
        assert_conflict(error, "nested/deep/path", "nested/deep/path/leaf");
        assert_eq!(crate::state::test_support::snapshot().0 - before, 2);
    }
}
