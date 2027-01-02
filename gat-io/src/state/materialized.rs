use crate::worktree::FileIdentity;
use gat_core::oid::Oid;
use rusqlite::types::ValueRef;

use super::{
    Connection, GatPath, MaterializedRow, Result, StatProof, StateMutation, StateMutationKind,
    StateResultExt, StateStore, StateStoreError, encode_stat_proof, execute_in_subtree,
    for_sql_chunks, params_from_iter, sql_chunk_size, sql_placeholders,
};
#[cfg(any(test, feature = "test-support"))]
use super::{Entry, Lock, load_materialized_rows};

/// A bounded cursor over the selected ledger entries of a single snapshot.
pub struct MaterializedRows<'a> {
    conn: &'a Connection,
    pages: super::query::RangeScan<'a>,
    buffer: std::vec::IntoIter<MaterializedRow>,
}

impl MaterializedRows<'_> {
    /// Return the next selected materialization in path order.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<MaterializedRow>> {
        const SQL: (&str, &str) = ordered_range_sql!(
            "state",
            "path, materialized_oid, materialized_proof",
            "materialized_oid IS NOT NULL"
        );
        while self.buffer.len() == 0 && self.pages.lower_bound().is_some() {
            self.buffer = self
                .pages
                .read_page(self.conn, SQL, super::decode_materialized_row)?;
        }
        Ok(self.buffer.next())
    }
}

/// The desired ID can change independently of the working file. Keep the
/// proof attached to the identity it actually preserves.
#[derive(Clone, Copy)]
pub(super) struct ReuseCandidate {
    pub oid: Oid,
    pub prior: Option<FileIdentity>,
}

pub(super) fn prior_identity(
    row: &rusqlite::Row<'_>,
    path: &GatPath,
) -> Result<Option<FileIdentity>> {
    let Some(bytes) =
        super::optional_blob_column(row, 2).state_context("reading materialized content ID")?
    else {
        return Ok(None);
    };
    Ok(Some(FileIdentity {
        oid: super::decode_oid(bytes, path.as_borrowed(), "materialized-state row")?,
        proof: super::optional_blob_column(row, 3)
            .state_context("reading materialized proof")?
            .and_then(super::decode_stat_proof),
    }))
}

impl MaterializedRow {
    const fn values(&self) -> (&GatPath, &Oid, Option<&StatProof>) {
        (&self.path, &self.oid, self.proof.as_ref())
    }
}

/// Insert or update the *materialized* half of `rows` inside `tx`
/// using chunked, multi-row `INSERT ... ON CONFLICT DO UPDATE` statements
/// instead of one prepared-statement `execute()` per row. Never touches
/// `desired_oid`/`desired_shard_id` -- a fresh row gets them as `NULL`, an
/// existing row keeps whatever it already had.
pub(super) fn bulk_upsert_materialized<'a>(
    tx: &rusqlite::Transaction<'_>,
    rows: impl Iterator<Item = (&'a GatPath, &'a Oid, Option<&'a StatProof>)>,
) -> Result<()> {
    let rows = rows.map(|(path, oid, proof)| (path, oid, proof.map(encode_stat_proof)));
    for_sql_chunks(rows, sql_chunk_size(3), |chunk| {
        let placeholders = sql_placeholders("(?, ?, ?)", chunk.len());
        let sql = format!(
            "INSERT INTO state (
                 path,
                 stored_oid,
                 materialized_proof
             ) VALUES {placeholders}
             ON CONFLICT(path) DO UPDATE SET
                 stored_oid = iif(state.desired_oid = excluded.stored_oid, X'', excluded.stored_oid),
                 materialized_proof = excluded.materialized_proof
             WHERE state.materialized_oid IS NOT excluded.stored_oid
                OR state.materialized_proof IS NOT excluded.materialized_proof"
        );
        let params = chunk.iter().flat_map(|(path, oid, proof)| {
            [
                ValueRef::from(path.as_str()),
                ValueRef::Blob(oid.as_bytes()),
                proof
                    .as_ref()
                    .map_or(ValueRef::Null, |proof| ValueRef::Blob(proof)),
            ]
        });
        tx.prepare_cached(&sql)
            .state_context("preparing materialized-state upsert")?
            .execute(params_from_iter(params))
            .with_state_context(|| format!("upserting materialized-state rows ({})", chunk.len()))
            .map(|_| ())
    })
}

/// Refresh only `materialized_proof` for already-materialized rows, in
/// chunked set-based `UPDATE`s rather than one statement per row. Rows
/// whose `materialized_oid` is `NULL` remain untouched.
fn bulk_refresh_materialized_proofs<T>(
    tx: &rusqlite::Transaction<'_>,
    refreshes: &[T],
    refresh: impl Fn(&T) -> (&GatPath, &StatProof),
) -> Result<()> {
    for chunk in refreshes.chunks(sql_chunk_size(2)) {
        let values = sql_placeholders("(?, ?)", chunk.len());
        // `UPDATE ... FROM v` (rather than a `SET x = (SELECT ... WHERE
        // v.path = state.path)` correlated subquery) lets SQLite plan
        // this as a single scan-of-`v`-then-indexed-lookup-into-`state`
        // join: the correlated-subquery form re-scanned all of `v` once
        // per matched `state` row (no index on the ephemeral `v` table),
        // making one chunk's cost quadratic in chunk size.
        let sql = format!(
            "WITH v(path, proof) AS (VALUES {values})
             UPDATE state
             SET materialized_proof = v.proof
             FROM v
             WHERE state.path = v.path AND state.materialized_oid IS NOT NULL"
        );
        let rows = chunk.iter().map(&refresh);
        let encoded: Vec<_> = rows
            .clone()
            .map(|(_, proof)| encode_stat_proof(proof))
            .collect();
        let params = rows.zip(&encoded).flat_map(|((path, _), proof)| {
            [
                ValueRef::Text(path.as_str().as_bytes()),
                ValueRef::Blob(proof),
            ]
        });
        tx.prepare_cached(&sql)
            .state_context("preparing materialized stat-cache refresh")?
            .execute(params_from_iter(params))
            .with_state_context(|| {
                format!("refreshing materialized stat cache rows ({})", chunk.len())
            })?;
    }
    Ok(())
}

/// Clear the materialized half of each exact path, preserving desired state.
/// Rows without a desired half are deleted directly.
fn clear_materialized_exact_tx<'path>(
    tx: &rusqlite::Transaction<'_>,
    paths: impl IntoIterator<Item = &'path GatPath>,
) -> Result<()> {
    super::clear_exact_paths_tx(
        tx,
        paths,
        "DELETE FROM state WHERE path = ?1 AND desired_oid IS NULL",
        "UPDATE state SET stored_oid = NULL, materialized_proof = NULL
         WHERE path = ?1 AND materialized_oid IS NOT NULL",
    )
}

/// Clear the materialized half of a lexical subtree without first
/// collecting its paths.
///
/// Mount recovery repeats this even when an earlier attempt already removed
/// the desired rows, making derived-state cleanup independently idempotent.
fn clear_materialized_prefix_tx(tx: &rusqlite::Transaction<'_>, path: &GatPath) -> Result<()> {
    execute_in_subtree(
        tx,
        "DELETE FROM state WHERE desired_oid IS NULL AND",
        path,
        "pruning emptied state rows",
    )?;
    execute_in_subtree(
        tx,
        "UPDATE state SET stored_oid = NULL, materialized_proof = NULL
         WHERE materialized_oid IS NOT NULL AND",
        path,
        "clearing materialized-state rows",
    )
    .map(drop)
}

impl StateStore {
    /// Every materialized entry in path order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_all(&self) -> Result<Lock> {
        Ok(Lock {
            entries: self
                .load_all_raw()?
                .into_iter()
                .map(MaterializedRow::into_entry)
                .collect(),
        })
    }

    /// Every materialized row in path order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_all_raw(&self) -> Result<Vec<MaterializedRow>> {
        load_materialized_rows(
            &self.conn,
            "SELECT path, materialized_oid, materialized_proof
             FROM state WHERE materialized_oid IS NOT NULL ORDER BY path",
            [],
        )
    }

    /// Fetch only the named materialized paths in bounded batches.
    /// Returns unique rows in path order, even across batch boundaries.
    pub fn materialized_rows_for<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a GatPath>,
    ) -> Result<Vec<MaterializedRow>> {
        let mut entries = Vec::new();
        self.visit_exact_rows(
            paths,
            "SELECT path, materialized_oid, materialized_proof FROM state WHERE materialized_oid IS NOT NULL",
            |row| {
                entries.push(super::decode_materialized_row(row)?);
                Ok(())
            },
        )?;
        Ok(entries)
    }

    /// One slot per input path, including gaps and repeats. Keep a prior
    /// checkout's proof attached to its own ID even if the target changed.
    pub(super) fn reuse_candidates(
        &self,
        paths: &[GatPath],
    ) -> Result<Vec<Option<ReuseCandidate>>> {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_desired_rows_call();
        let mut candidates = vec![None; paths.len()];
        self.load_matches(
            paths.iter().zip(&mut candidates),
            "SELECT path, desired_oid, materialized_oid, materialized_proof FROM state
             WHERE desired_oid IS NOT NULL",
            |row, path| {
                #[cfg(any(test, feature = "test-support"))]
                super::test_support::record_candidate_row_visited();
                let bytes =
                    super::blob_column(row, 1).state_context("reading desired-state row")?;
                Ok(Some(ReuseCandidate {
                    oid: super::decode_oid(bytes, path.as_borrowed(), "desired-state row")?,
                    prior: prior_identity(row, path)?,
                }))
            },
        )?;
        Ok(candidates)
    }

    /// One unreadable accelerator must not hide valid proofs for the
    /// remaining repair sources.
    pub(crate) fn load_recovery_priors<'a>(
        &self,
        files: impl Iterator<Item = (&'a GatPath, &'a mut Option<FileIdentity>)>,
    ) -> Result<()> {
        self.load_matches(
            files,
            "SELECT path, desired_oid, materialized_oid, materialized_proof FROM state
             WHERE materialized_proof IS NOT NULL",
            |row, path| Ok(prior_identity(row, path).ok().flatten()),
        )
    }

    /// Merge exact ledger rows with borrowed, validated input names. Sort
    /// the references alone so callers keep their original processing order.
    fn load_matches<'a, T: Copy + 'a>(
        &self,
        files: impl Iterator<Item = (&'a GatPath, &'a mut Option<T>)>,
        select: &'static str,
        decode: impl Fn(&rusqlite::Row<'_>, &GatPath) -> Result<Option<T>>,
    ) -> Result<()> {
        let mut files: Vec<_> = files.collect();
        files.sort_unstable_by_key(|&(path, _)| path);
        let mut paths: Vec<_> = files.iter().map(|&(path, _)| path.as_str()).collect();
        paths.dedup();
        let mut groups = files
            .chunk_by_mut(|left, right| left.0 == right.0)
            .peekable();
        self.visit_ordered_rows(&paths, select, |row| {
            let name = super::text_column(row, 0)?;
            // Merge in path order, decoding a hit once for all its slots.
            while let Some(group) = groups.next_if(|group| group[0].0.as_str() <= name) {
                let path = group[0].0;
                if path.as_str() == name {
                    let value = decode(row, path)?;
                    for (_, slot) in group {
                        **slot = value;
                    }
                }
            }
            Ok(())
        })
    }

    fn visit_exact_rows<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a GatPath>,
        select: &'static str,
        visit: impl FnMut(&rusqlite::Row<'_>) -> Result<()>,
    ) -> Result<()> {
        self.visit_ordered_rows(&super::sorted_unique_paths(paths), select, visit)
    }

    fn visit_ordered_rows(
        &self,
        paths: &[&str],
        select: &'static str,
        mut visit: impl FnMut(&rusqlite::Row<'_>) -> Result<()>,
    ) -> Result<()> {
        for chunk in paths.chunks(sql_chunk_size(1)) {
            let placeholders = sql_placeholders("?", chunk.len());
            let sql = format!("{select} AND path IN ({placeholders}) ORDER BY path");
            #[cfg(any(test, feature = "test-support"))]
            super::test_support::record_sql_statement_prepared();
            let mut statement = self
                .conn
                .prepare_cached(&sql)
                .state_context("preparing exact state lookup")?;
            let mut rows = statement
                .query(params_from_iter(chunk))
                .state_context("querying exact state rows")?;
            while let Some(row) = rows.next().state_context("reading exact state row")? {
                visit(row)?;
            }
        }
        Ok(())
    }

    /// Keep a preview's ledger view consistent across disjoint includes
    /// and page boundaries, including inside an already pinned operation.
    pub fn with_materialized_rows<T, E>(
        &self,
        selection: &gat_core::selection::Selection,
        f: impl FnOnce(MaterializedRows<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        let _snapshot = self.read_snapshot()?;
        f(MaterializedRows {
            conn: &self.conn,
            pages: super::query::RangeScan::for_selection(selection),
            buffer: std::vec::IntoIter::default(),
        })
    }

    /// Insert or update the materialized half of rows for `entries` in
    /// one explicit transaction. `dirty` for each affected path is
    /// recomputed by `SQLite` itself (the `GENERATED ALWAYS` column) as
    /// part of this very same statement/transaction -- no separate
    /// dirty-recompute pass or second commit follows this.
    #[cfg(any(test, feature = "test-support"))]
    pub fn upsert_many(&mut self, entries: &[Entry]) -> Result<()> {
        let rows = entries
            .iter()
            .cloned()
            .map(|entry| MaterializedRow::from_entry(entry, None))
            .collect::<Vec<_>>();
        self.upsert_rows(&rows)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn upsert_rows(&mut self, rows: &[MaterializedRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.write(|tx| bulk_upsert_materialized(tx, rows.iter().map(MaterializedRow::values)))
    }

    /// Discard metadata disproved by a coherent read. Keep both identities
    /// so the next checkout can still recognize the old and new content.
    pub fn invalidate_proofs(&mut self, rows: &[MaterializedRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.write(|tx| {
            // The observing reader can still be pinned to an earlier
            // snapshot. A concurrent checkout may have replaced its proof.
            let mut invalidate = tx
                .prepare_cached(
                    "UPDATE state SET materialized_proof = NULL
                 WHERE path = ?1 AND materialized_oid = ?2 AND materialized_proof = ?3",
                )
                .state_context("preparing materialized stat invalidation")?;
            for row in rows {
                if let Some(proof) = row.proof() {
                    invalidate
                        .execute((
                            row.path().as_str(),
                            row.oid().as_bytes(),
                            encode_stat_proof(proof).as_slice(),
                        ))
                        .state_context("invalidating materialized stat proofs")?;
                }
            }
            Ok(())
        })
    }

    /// Clear the materialized half of exactly the rows for `paths` (no
    /// prefix expansion -- callers resolve directory scopes against
    /// `gat.lock` first and pass the concrete rows affected), inside one
    /// transaction. `dirty` updates
    /// (and, if a row's desired half was already `NULL` too, deletion of
    /// the now-empty row) happen in the same transaction.
    pub fn remove_exact(&mut self, paths: &[GatPath]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        self.write(|tx| clear_materialized_exact_tx(tx, paths))
    }

    /// Clear materialized state for one lexical subtree without collecting
    /// the matching paths.
    pub(crate) fn clear_materialized_prefix(&mut self, path: &GatPath) -> Result<()> {
        self.write(|tx| clear_materialized_prefix_tx(tx, path))
    }

    /// Persist a bounded batch of materialized-state mutations, in one
    /// transaction, applied in the exact order given in `ops`. This is
    /// a single commit for the whole batch rather than one per mutation:
    /// callers (the sync executor) only push a filesystem mutation's
    /// corresponding [`StateMutation`] here *after* that mutation has
    /// already succeeded, then flush a bounded group of them together --
    /// so a single fresh/large sync durably commits state on the order of
    /// `ops.len()` many mutations divided by the caller's batch size,
    /// rather than once per path.
    ///
    /// Preserving order matters: the same path can be upserted, refreshed,
    /// and removed within one batch (e.g. a file replaced by a directory
    /// and back), and applying every upsert before every removal (or vice
    /// versa) would persist the wrong final state. Each contiguous run of
    /// the same variant is batched independently.
    pub fn apply_batch(&mut self, ops: &[StateMutation]) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let tx = self.begin_write()?;
        let runs = ops.chunk_by(|left, right| {
            std::mem::discriminant(&left.0) == std::mem::discriminant(&right.0)
        });
        for run in runs {
            match &run[0].0 {
                StateMutationKind::Upsert(_) => bulk_upsert_materialized(
                    &tx,
                    run.iter().map(|op| {
                        let StateMutationKind::Upsert(row) = &op.0 else {
                            unreachable!("run contains only upserts");
                        };
                        row.values()
                    }),
                )?,
                StateMutationKind::RefreshStat { .. } => {
                    bulk_refresh_materialized_proofs(&tx, run, |op| {
                        let StateMutationKind::RefreshStat { path, proof } = &op.0 else {
                            unreachable!("run contains only proof refreshes");
                        };
                        (path, proof)
                    })?;
                }
                StateMutationKind::Rename { .. } => {
                    // The new name can sort before the old one and already
                    // have been materialized in this very transaction.
                    let mut transfer = tx.prepare_cached(
                        "UPDATE state AS dest SET
                            stored_oid = (SELECT iif(materialized_oid = dest.desired_oid, X'', materialized_oid)
                                          FROM state WHERE path = ?1)
                         WHERE dest.path = ?2 AND dest.materialized_oid IS NULL",
                    )?;
                    let mut retired = Vec::with_capacity(run.len());
                    for mutation in run {
                        let StateMutationKind::Rename { old, new, .. } = &mutation.0 else {
                            unreachable!("run contains only renames");
                        };
                        transfer.execute((old.as_str(), new.as_str()))?;
                        retired.push(old);
                    }
                    clear_materialized_exact_tx(&tx, retired)?;
                }
                StateMutationKind::RemoveExact(_) => {
                    let paths = run.iter().map(|op| {
                        let StateMutationKind::RemoveExact(path) = &op.0 else {
                            unreachable!("run contains only removals");
                        };
                        path
                    });
                    clear_materialized_exact_tx(&tx, paths)?;
                }
            }
        }
        super::commit(tx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_preserves_input_order_and_priors_across_sql_chunks() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let path = |name: &str| GatPath::parse_canonical(name).unwrap();
        let oid = |byte| Oid::from_bytes([byte; 32]);
        let entries = [("a", 1), ("z", 2)].map(|(name, byte)| Entry {
            path: path(name),
            oid: oid(byte),
        });
        store
            .desired_write(|write| {
                write.upsert_entries(&entries, crate::lock::LockShardLevels::FLAT)
            })
            .unwrap();
        let old = MaterializedRow {
            path: path("z"),
            oid: oid(3),
            proof: Some(StatProof::for_test(4, 1, 0)),
        };
        store.upsert_rows(std::slice::from_ref(&old)).unwrap();
        let mut files = vec![path("z"), path("a")];
        files.extend((0..sql_chunk_size(1)).map(|i| path(&format!("missing-{i}"))));
        files.push(path("z"));

        let before = crate::state::test_support::snapshot();
        let candidates = store.reuse_candidates(&files).unwrap();
        let after = crate::state::test_support::snapshot();
        assert_eq!(after.statements - before.statements, 2);
        assert_eq!(after.candidate_rows - before.candidate_rows, 2);
        assert_eq!(candidates.len(), files.len());
        for (file, candidate) in files.iter().zip(candidates) {
            match file.as_str() {
                "z" => {
                    let candidate = candidate.unwrap();
                    assert_eq!(candidate.oid, oid(2));
                    assert!(candidate.prior == Some(FileIdentity::from(&old)));
                }
                "a" => {
                    let candidate = candidate.unwrap();
                    assert_eq!(candidate.oid, oid(1));
                    assert!(candidate.prior.is_none());
                }
                _ => assert!(candidate.is_none()),
            }
        }
    }

    #[test]
    fn recovery_attaches_only_matching_proofs_across_gaps_and_repeated_paths() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let path = |name| GatPath::parse_canonical(name).unwrap();
        let entries = [("a", 1), ("b", 2), ("c", 3)].map(|(name, byte)| MaterializedRow {
            path: path(name),
            oid: Oid::from_bytes([byte; 32]),
            proof: (byte != 2).then(|| StatProof::for_test(4, 1, 0)),
        });
        store.upsert_rows(&entries).unwrap();
        let files = ["c", "a", "missing", "b", "c"].map(path);
        let mut priors = [None; 5];
        store
            .load_recovery_priors(files.iter().zip(&mut priors))
            .unwrap();
        let actual = priors.map(|prior| prior.map(|identity| identity.oid));
        let [a, _, c] = entries.map(|row| Some(row.oid()));
        assert_eq!(actual, [c, a, None, None, c]);
    }

    #[test]
    fn stat_invalidation_only_clears_the_observed_version() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let observed = ["a", "b", "c"].map(|name| MaterializedRow {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes([1; 32]),
            proof: Some(StatProof::for_test(4, 1, 0)),
        });
        let mut current = observed.clone();
        current[1].oid = Oid::from_bytes([2; 32]);
        current[2].proof = Some(StatProof::for_test(4, 2, 0));
        store.upsert_rows(&current).unwrap();
        store.invalidate_proofs(&observed).unwrap();
        current[0].proof = None;
        assert_eq!(store.load_all_raw().unwrap(), current);
    }

    #[test]
    fn materialized_bindings_preserve_paths_oids_and_optional_proofs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&repo).unwrap();
        let proof = StatProof::for_test(42, -7, 123);
        let mut rows: Vec<_> = ["a'quoted.bin", "b\nline.bin", "é.bin"]
            .into_iter()
            .enumerate()
            .map(|(index, path)| MaterializedRow {
                path: GatPath::parse_canonical(path).unwrap(),
                oid: gat_core::oid::Oid::from_bytes([u8::try_from(index).unwrap(); 32]),
                proof: (index != 1).then_some(proof),
            })
            .collect();
        for _ in 0..2 {
            store.upsert_rows(&rows).unwrap();
            let loaded = store.load_all_raw().unwrap();
            for (actual, expected) in loaded.iter().zip(&rows) {
                assert_eq!(actual.path, expected.path);
                assert_eq!(actual.oid, expected.oid);
                assert_eq!(actual.proof, expected.proof);
            }
            assert_eq!(loaded.len(), rows.len());
            for row in &mut rows {
                row.proof = row.proof.is_none().then_some(proof);
            }
        }
    }

    #[test]
    fn a_spelling_change_transfers_only_the_previous_oid_until_publication() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_owned());
        let mut store = StateStore::open(&layout).unwrap();
        let path = |name| GatPath::parse_canonical(name).unwrap();
        let row = |name, version| MaterializedRow {
            path: path(name),
            oid: Oid::from_bytes([version; 32]),
            proof: Some(StatProof::for_test(u64::from(version), 0, 0)),
        };
        store.upsert_rows(&[row("A", 1), row("B", 2)]).unwrap();
        store
            .upsert_desired_for_test(
                &[row("a", 3).into_entry(), row("b", 4).into_entry()],
                crate::lock::LockShardLevels::FLAT,
            )
            .unwrap();
        store
            .apply_batch(&[
                StateMutation::upsert(row("b", 4)),
                StateMutation::transfer_ownership(path("A"), path("a")),
                StateMutation::transfer_ownership(path("B"), path("b")),
            ])
            .unwrap();
        let mut edited = row("a", 1);
        edited.proof = None;
        assert_eq!(store.load_all_raw().unwrap(), [edited, row("b", 4)]);
    }

    #[test]
    fn materialized_batch_applies_runs_in_input_order() {
        let temp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(temp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let path = GatPath::parse_canonical("file").unwrap();
        let initial_proof = StatProof::for_test(10, 0, 0);
        let final_proof = StatProof::for_test(20, 1, 0);
        let first = MaterializedRow {
            path: path.clone(),
            oid: gat_core::oid::Oid::from_bytes([1; 32]),
            proof: None,
        };
        let final_row = MaterializedRow {
            path: path.clone(),
            oid: gat_core::oid::Oid::from_bytes([2; 32]),
            proof: Some(final_proof),
        };
        store
            .apply_batch(&[
                StateMutation::upsert(first),
                StateMutation::refresh_stat(path.clone(), initial_proof),
                StateMutation::remove_exact(path.clone()),
                StateMutation::upsert(MaterializedRow {
                    proof: None,
                    ..final_row.clone()
                }),
                StateMutation::refresh_stat(path, final_proof),
            ])
            .unwrap();
        assert_eq!(store.load_all_raw().unwrap(), vec![final_row]);
    }
}
