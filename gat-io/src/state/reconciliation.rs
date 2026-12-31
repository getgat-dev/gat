use super::desired::{RefreshRows, clear_shard_desired_tx};
use super::{
    CanonicalShardId, Connection, DesiredPublicationError, Result, StateResultExt, StateStore,
    StateStoreError, decode_shard_id, descendant_range, for_sql_chunks, params_from_iter,
    sql_chunk_size, sql_placeholders,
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

    /// The catalog of a lock that was read in full.
    pub(super) fn from_evidence(
        shards: &[crate::lock::ShardEvidence],
    ) -> std::result::Result<Self, LockError> {
        let mut identity = CanonicalDesiredIdentity::empty();
        for shard in shards {
            identity = identity.toggle_shard(shard.shard_id(), &shard.identity());
        }
        Ok(Self {
            identity,
            shard_levels: crate::lock::shard_levels_for_ids(
                shards.iter().map(crate::lock::ShardEvidence::shard_id),
            )?,
            catalog: shards
                .iter()
                .map(|shard| {
                    let stored = StoredShard {
                        identity: shard.identity(),
                        proof: Some(shard.proof()),
                    };
                    (shard.shard_id(), stored)
                })
                .collect(),
        })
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

/// Only a refresh containing every live shard may replace the whole mirror.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshScope {
    Incremental,
    Complete,
}

/// Catalog delta shared by refresh and publication. The prior identity
/// lets the writer update the lock fingerprint without re-reading the catalog.
#[derive(Clone, Copy)]
pub(crate) struct ChangedShardMeta {
    pub shard_id: LockShardId,
    pub prior_identity: Option<ShardContentIdentity>,
    pub identity: ShardContentIdentity,
    pub proof: Option<StatProof>,
}

/// Coherently observed contents of one new or changed shard.
pub(crate) struct ChangedShard<'a> {
    pub meta: ChangedShardMeta,
    pub entries: EvidenceRows<'a>,
}

impl<'a> ChangedShard<'a> {
    fn from_evidence(
        shard: FullShardEvidence<'a>,
        prior_identity: Option<ShardContentIdentity>,
    ) -> Self {
        Self {
            meta: ChangedShardMeta {
                shard_id: shard.shard_id(),
                prior_identity,
                identity: shard.identity(),
                proof: Some(shard.proof()),
            },
            entries: shard.into_rows(),
        }
    }
}

/// `(shard_id, prior_identity)`: a shard absent from the new catalog. Its
/// identity is always its prior one (there is no "new" identity for a
/// removal) -- carried so [`apply_shard_catalog_tx`] can XOR its
/// contribution back out of the persisted whole-lock identity.
pub(crate) struct RemovedShard {
    pub shard_id: LockShardId,
    pub prior_identity: ShardContentIdentity,
}

/// Bound the paths and deduplicated ancestors retained for indexed checks.
/// Small changes always fit in a single batch.
const CONFLICT_BATCH_PATHS: usize = 500;

fn prefer_indexed_checks(changed: &[ChangedShard<'_>], catalog: &ShardCatalog) -> bool {
    let paths: usize = changed.iter().map(|shard| shard.entries.len()).sum();
    let incoming = changed
        .iter()
        .filter_map(|s| s.meta.proof)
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

/// Read the whole catalog, or only the shards a sparse mutation touched.
fn shard_identities_query(
    conn: &Connection,
    shard_ids: Option<&BTreeSet<LockShardId>>,
) -> Result<ShardCatalog> {
    const ALL: &str = "SELECT shard_id, identity, proof FROM lock_shards";
    fn run(
        conn: &Connection,
        out: &mut ShardCatalog,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_sql_statement_prepared();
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
            let identity = ShardContentIdentity::decode(identity).map_err(|source| {
                StateStoreError::InvalidRow {
                    detail: format!(
                        "decoding stored shard identity for shard {shard_id:?}: {source}"
                    ),
                }
            })?;
            // An unrecognized proof counts as absent. The next refresh then
            // re-establishes the identity from bytes.
            let proof = proof.and_then(crate::file_state::decode_stat_proof);
            out.insert(shard_id, StoredShard { identity, proof });
        }
        Ok(())
    }

    let mut out = ShardCatalog::new();
    let Some(ids) = shard_ids else {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_full_shard_identities_call();
        run(conn, &mut out, ALL, ())?;
        return Ok(out);
    };
    #[cfg(any(test, feature = "test-support"))]
    super::test_support::record_scoped_shard_identities_call();
    let ids = ids.iter().map(LockShardId::canonical);
    for_sql_chunks(ids, sql_chunk_size(1), |chunk| {
        let placeholders = sql_placeholders("?", chunk.len());
        run(
            conn,
            &mut out,
            &format!("{ALL} WHERE shard_id IN ({placeholders})"),
            params_from_iter(chunk.iter().map(CanonicalShardId::as_str)),
        )
    })?;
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
/// reconciliation. Absent before the first one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitIgnoreRecord {
    /// `H(CanonicalDesiredIdentity, git.ignore_patterns, mount targets)` of
    /// the inputs.
    pub fingerprint: [u8; 32],
    /// How many rules the managed block has.
    pub count: usize,
    /// `BLAKE3` of the managed block's lines, never of the whole file nor
    /// of its line endings. `None` if there were no rules to write.
    pub block: Option<[u8; 32]>,
    /// The stat of `.gitignore` under which that block was last seen in
    /// place. `None` means only a read can establish it again.
    pub proof: Option<StatProof>,
}

/// The schema requires a block identity beside every fingerprint. This value
/// stands for a reconciliation that left no block.
const NO_BLOCK: [u8; 32] = [0; 32];

impl StateStore {
    // Reconciliation tracks which paths' desired state, mirrored from
    // `gat.lock`, disagrees with their materialized state. It never inspects
    // working files: it only decides from recorded identities and proofs
    // whether a lock file needs parsing again.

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

        let identity = self.desired_identity()?;
        if pin_snapshot {
            self.pin_snapshot()?;
        }

        for removed in removed_ids {
            catalog.remove(&removed.shard_id);
        }
        for (id, proof) in stat_only {
            if let Some(stored) = catalog.get_mut(&id) {
                stored.proof = Some(proof);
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

    /// The catalog of the generation this database mirrors, without
    /// comparing it with the live lock.
    pub(super) fn stored_catalog(
        &self,
    ) -> std::result::Result<DesiredRefresh, DesiredRefreshError> {
        let catalog = self.all_shard_identities()?;
        Ok(DesiredRefresh {
            identity: self.desired_identity()?,
            shard_levels: crate::lock::shard_levels_for_ids(catalog.keys().copied())?,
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
        let indexed = prefer_indexed_checks(changed_or_new, catalog);
        let shards = changed_or_new.iter().map(|shard| shard.entries.rows());
        // Independent index probes work in shard order. Only the merge
        // with the ordered SQLite cursor needs a globally sorted stream.
        let paths = if indexed {
            rayon::iter::Either::Left(shards.flatten().map(|(path, _)| path))
        } else {
            rayon::iter::Either::Right(crate::lock::merged_paths(shards))
        };
        let mut exclude: HashSet<LockShardId> = changed_or_new
            .iter()
            .map(|shard| shard.meta.shard_id)
            .collect();
        exclude.extend(removed_ids.iter().map(|removed| removed.shard_id));
        self.check_directory_conflicts(paths, &exclude, indexed)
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
        )
    }

    /// Check the validated incoming names against the rows publication
    /// will retain. The bulk plan requires incoming names in path order.
    fn check_directory_conflicts<'a, E>(
        &self,
        paths: impl Iterator<Item = GatPathRef<'a>>,
        exclude: &HashSet<LockShardId>,
        indexed: bool,
    ) -> std::result::Result<(), E>
    where
        E: From<StateStoreError> + From<LockError>,
    {
        let check = |conflict: Option<(GatPath, GatPath)>| {
            if let Some((ancestor, descendant)) = conflict {
                return Err(E::from(LockError::from(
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
        paths: &[GatPathRef<'_>],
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
        super::test_support::record_sql_statement_prepared();
        for &path in paths {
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
        for &path in paths {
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
            super::test_support::record_sql_statement_prepared();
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
        super::test_support::record_sql_statement_prepared();
        let mut rows = stmt
            .query([])
            .state_context("querying directory-conflict merge-walk")?;

        let mut lookup = self
            .conn
            .prepare_cached("SELECT desired_shard_id FROM state WHERE path = ?1")
            .state_context("preparing conflict shard lookup")?;
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_sql_statement_prepared();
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
            super::test_support::record_existing_row_visited();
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

    /// Commit rows and catalog together. Unchanged checkouts open no writer.
    pub(super) fn apply_shard_refresh(
        &mut self,
        scope: RefreshScope,
        changed: Vec<ChangedShard<'_>>,
        stat_only_updates: &[(LockShardId, StatProof)],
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

    /// The identity of the whole desired lock, maintained incrementally by
    /// `Self::apply_shard_refresh`.
    /// With `git.ignore_patterns` and the mount targets it decides whether
    /// `.gitignore` needs reconciling, without loading the full desired
    /// lock.
    pub fn desired_identity(&self) -> Result<CanonicalDesiredIdentity> {
        read_desired_identity(&self.conn)
    }

    /// See [`GitIgnoreRecord`].
    pub(crate) fn gitignore_record(&self) -> Result<Option<GitIgnoreRecord>> {
        if !self.schema.records_gitignore() {
            // A read-only preview has no record for the root .gitignore.
            return Ok(None);
        }
        self.conn
            .query_row(
                "SELECT gitignore_fingerprint, gitignore_count, gitignore_block_identity, gitignore_proof
                 FROM reconciliation_meta WHERE id = 1",
                [],
                |row| {
                    let digest = |index| -> rusqlite::Result<Option<[u8; 32]>> {
                        Ok(super::optional_blob_column(row, index)?
                            .and_then(|bytes| bytes.try_into().ok()))
                    };
                    let Some(fingerprint) = digest(0)? else {
                        return Ok(None);
                    };
                    let count: i64 = row.get(1)?;
                    Ok(Some(GitIgnoreRecord {
                        fingerprint,
                        count: usize::try_from(count).unwrap_or(0),
                        block: digest(2)?.filter(|block| *block != NO_BLOCK),
                        // Malformed proofs force identity verification from content.
                        proof: super::optional_blob_column(row, 3)?
                            .and_then(crate::file_state::decode_stat_proof),
                    }))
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
    /// inputs and output unchanged instead of reconciling again. A record
    /// that already says so is not written again.
    pub(crate) fn record_gitignore_output(
        &self,
        fingerprint: [u8; 32],
        count: usize,
        update: crate::git::GitIgnoreUpdate,
    ) -> Result<()> {
        let record = GitIgnoreRecord {
            fingerprint,
            count,
            block: update.block_identity(),
            proof: update.proof(),
        };
        if self.gitignore_record()?.as_ref() == Some(&record) {
            return Ok(());
        }
        self.conn
            .execute(
                "UPDATE reconciliation_meta
                 SET gitignore_fingerprint = ?1, gitignore_count = ?2,
                     gitignore_block_identity = ?3, gitignore_proof = ?4
                 WHERE id = 1",
                (
                    record.fingerprint,
                    i64::try_from(record.count).unwrap_or(i64::MAX),
                    record.block.unwrap_or(NO_BLOCK),
                    record
                        .proof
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
    super::test_support::record_existing_row_visited();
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

/// One `lock_shards` row. `proof: None` means the identity must be
/// re-established from bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoredShard {
    pub identity: ShardContentIdentity,
    pub proof: Option<StatProof>,
}

fn read_desired_identity(conn: &Connection) -> Result<CanonicalDesiredIdentity> {
    conn.prepare_cached("SELECT desired_fingerprint FROM reconciliation_meta WHERE id = 1")
        .state_context("preparing desired fingerprint query")?
        .query_row([], |row| {
            Ok(super::blob_column(row, 0)?
                .try_into()
                .map(CanonicalDesiredIdentity::from_bytes)
                .map_err(|_| StateStoreError::InvalidRow {
                    detail: "invalid desired fingerprint length".to_string(),
                }))
        })
        .state_context("reading desired fingerprint")?
}

fn write_desired_identity_tx(
    tx: &rusqlite::Transaction<'_>,
    identity: CanonicalDesiredIdentity,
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
/// persisted whole-lock [`gat_core::lock::CanonicalDesiredIdentity`]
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
    stat_only_updates: &[(LockShardId, StatProof)],
    removed_shards: &[RemovedShard],
) -> Result<()> {
    // A `stat_only`-only refresh never touches shard identities at all,
    // so the persisted whole-lock identity is provably unchanged and
    // doesn't need reading back, toggling, or rewriting.
    let touches_identity = !changed_or_new.is_empty() || !removed_shards.is_empty();
    let mut identity = if touches_identity {
        Some(read_desired_identity(tx)?)
    } else {
        None
    };

    if !removed_shards.is_empty() {
        let mut delete = tx
            .prepare_cached("DELETE FROM lock_shards WHERE shard_id = ?1")
            .state_context("preparing shard-catalog removal")?;
        for removed in removed_shards {
            let encoded = removed.shard_id.canonical();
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
            let encoded = shard.shard_id.canonical();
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
            let encoded = shard_id.canonical();
            update_proof
                .execute((
                    encoded.as_str(),
                    crate::file_state::encode_stat_proof(proof),
                ))
                .state_context("refreshing shard stat cache")?;
        }
    }

    if let Some(identity) = identity {
        write_desired_identity_tx(tx, identity)?;
    }
    Ok(())
}

fn apply_shard_refresh_tx(
    tx: &rusqlite::Transaction<'_>,
    scope: RefreshScope,
    changed: Vec<ChangedShard<'_>>,
    stat_only_updates: &[(LockShardId, StatProof)],
    removed_shards: &[RemovedShard],
) -> Result<Vec<ChangedShardMeta>> {
    let meta: Vec<_> = changed.iter().map(|shard| shard.meta).collect();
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
            meta: ChangedShardMeta {
                shard_id,
                prior_identity: None,
                identity: ShardContentIdentity::from_bytes([byte; 32]),
                proof: Some(StatProof::for_test(
                    entries.len() as u64,
                    i64::from(byte),
                    0,
                )),
            },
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
            oid: gat_core::oid::Oid::from_bytes([byte; 32]),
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
        let before = crate::state::test_support::snapshot().statements;
        assert_eq!(
            store
                .find_directory_conflict_sparse(&[path.as_borrowed()], &exclude)
                .unwrap(),
            expected
        );
        let after_sparse = crate::state::test_support::snapshot().statements;
        assert_eq!(after_sparse - before, 1);
        assert_eq!(
            store
                .find_directory_conflict_bulk(std::iter::once(path.as_borrowed()), &exclude)
                .unwrap(),
            expected
        );
        assert_eq!(
            crate::state::test_support::snapshot().statements - after_sparse,
            2
        );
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
        let changed = [
            changed_shard(sid("gat.lock/bb.tsv"), 2, vec![entry("new/z.bin", 2)]),
            changed_shard(
                sid("gat.lock/cc.tsv"),
                2,
                (0..20)
                    .map(|i| entry(&format!("new/{i:02}.bin"), 2))
                    .collect(),
            ),
        ];
        let catalog = store.all_shard_identities().unwrap();
        let before = crate::state::test_support::snapshot();
        let comparisons = crate::lock::test_support::merge_head_comparisons();
        store.check_indexed_paths(&changed, &[], &catalog).unwrap();
        assert_eq!(
            crate::lock::test_support::merge_head_comparisons(),
            comparisons
        );
        let after = crate::state::test_support::snapshot();
        assert_eq!(
            after.statements - before.statements,
            2,
            "one statement per lookup direction"
        );
        assert_eq!(
            after.conflict_rows - before.conflict_rows,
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
            after.conflict_rows - before.conflict_rows,
            1,
            "only the conflicting ancestor is read"
        );
        assert_eq!(
            after.statements - before.statements,
            4,
            "two statements per batch"
        );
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

        let before = crate::state::test_support::snapshot().statements;
        let error = store
            .check_indexed_paths(&[changed], &[], &catalog)
            .unwrap_err();
        assert_conflict(error, "nested/deep/path", "nested/deep/path/leaf");
        assert_eq!(
            crate::state::test_support::snapshot().statements - before,
            2
        );
    }
}
