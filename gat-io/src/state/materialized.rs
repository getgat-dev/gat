use gat_core::oid::Oid;
use rusqlite::types::ValueRef;
use std::collections::HashMap;

#[cfg(any(test, feature = "test-support"))]
use super::Entry;
use super::{
    GatPath, Lock, MaterializedRow, MaterializedRows, Result, StatProof, StateMutation,
    StateMutationKind, StateResultExt, StateStore, StateStoreError, descendant_range,
    encode_stat_proof, load_materialized_rows, params_from_iter, sql_chunk_size, sql_placeholders,
};

const MATERIALIZED_SCOPE_SQL: &str = ordered_scope_sql!(
    "SELECT path, materialized_oid, materialized_proof FROM state WHERE materialized_oid IS NOT NULL"
);

/// A desired content ID and any proof that still applies to it.
pub(super) struct ReuseCandidate {
    pub oid: Oid,
    pub proof: Option<StatProof>,
}

/// Insert or update the *materialized* half of `rows` inside `tx`
/// using chunked, multi-row `INSERT ... ON CONFLICT DO UPDATE` statements
/// instead of one prepared-statement `execute()` per row. Never touches
/// `desired_oid`/`desired_shard_id` -- a fresh row gets them as `NULL`, an
/// existing row keeps whatever it already had.
fn bulk_upsert_materialized<T>(
    tx: &rusqlite::Transaction<'_>,
    rows: &[T],
    row: impl Fn(&T) -> &MaterializedRow,
) -> Result<()> {
    for chunk in rows.chunks(sql_chunk_size(3)) {
        let placeholders = sql_placeholders("(?, ?, ?)", chunk.len());
        let sql = format!(
            "INSERT INTO state (
                 path,
                 materialized_oid,
                 materialized_proof
             ) VALUES {placeholders}
             ON CONFLICT(path) DO UPDATE SET
                 materialized_oid = excluded.materialized_oid,
                 materialized_proof = excluded.materialized_proof
             WHERE state.materialized_oid IS NOT excluded.materialized_oid
                OR state.materialized_proof IS NOT excluded.materialized_proof"
        );
        // Borrow paths and OIDs; only encoded proofs need temporary storage.
        // Keep those fixed-size values together instead of allocating per row.
        let rows = chunk.iter().map(&row);
        let proofs: Vec<_> = rows
            .clone()
            .map(|row| row.proof.as_ref().map(encode_stat_proof))
            .collect();
        let params = rows.zip(&proofs).flat_map(|(row, proof)| {
            [
                ValueRef::Text(row.path.as_str().as_bytes()),
                ValueRef::Blob(row.oid.as_bytes()),
                proof
                    .as_ref()
                    .map_or(ValueRef::Null, |proof| ValueRef::Blob(proof)),
            ]
        });
        tx.prepare_cached(&sql)
            .state_context("preparing materialized-state upsert")?
            .execute(params_from_iter(params))
            .with_state_context(|| {
                format!("upserting materialized-state rows ({})", chunk.len())
            })?;
    }
    Ok(())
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
        "UPDATE state SET materialized_oid = NULL, materialized_proof = NULL
         WHERE path = ?1 AND materialized_oid IS NOT NULL",
    )
}

/// Clear the materialized half of a lexical subtree without first
/// collecting its paths.
///
/// Mount recovery repeats this even when an earlier attempt already removed
/// the desired rows, making derived-state cleanup independently idempotent.
fn clear_materialized_prefix_tx(tx: &rusqlite::Transaction<'_>, path: &GatPath) -> Result<()> {
    let path = path.as_str();
    let (lower, upper) = descendant_range(path);
    tx.execute(
        "DELETE FROM state WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
         AND desired_oid IS NULL",
        (path, &lower, &upper),
    )
    .state_context("pruning emptied state rows")?;
    tx.execute(
        "UPDATE state
         SET materialized_oid = NULL,
             materialized_proof = NULL
         WHERE materialized_oid IS NOT NULL
           AND (path = ?1 OR (path >= ?2 AND path < ?3))",
        (path, &lower, &upper),
    )
    .state_context("clearing materialized-state rows")?;
    Ok(())
}

/// Clear the materialized half of the row at `path` and every row
/// nested under it (`path/...`) within an already-open transaction,
/// returning the paths actually cleared. Used by
/// [`StateStore::remove_prefix`], a test-only single-path
/// convenience.
#[cfg(any(test, feature = "test-support"))]
fn remove_prefix_tx(tx: &rusqlite::Transaction<'_>, path: &GatPath) -> Result<Vec<GatPath>> {
    let path_text = path.as_str();
    let (lower, upper) = descendant_range(path_text);
    let removed: Vec<String> = tx
        .prepare(
            "SELECT path FROM state
             WHERE materialized_oid IS NOT NULL
               AND (path = ?1 OR (path >= ?2 AND path < ?3))",
        )
        .state_context("preparing materialized-state prefix query")?
        .query_map((path_text, &lower, &upper), |row| row.get(0))
        .state_context("querying materialized-state rows to remove")?
        .collect::<rusqlite::Result<_>>()
        .state_context("reading materialized-state rows to remove")?;
    clear_materialized_prefix_tx(tx, path)?;
    removed
        .into_iter()
        .map(|s| super::decode_path(s, "removed materialized-state row"))
        .collect()
}

impl StateStore {
    /// Load every materialized row, sorted by path -- the same order a
    /// flat `gat.lock`-format file's rows were always written in. This is
    /// the full-scan path for whole-repo operations; scoped reads should
    /// prefer [`Self::with_rows_in_scope`].
    pub fn load_all(&self) -> Result<Lock> {
        Ok(Lock {
            entries: self
                .load_all_raw()?
                .into_iter()
                .map(MaterializedRow::into_entry)
                .collect(),
        })
    }

    pub fn load_all_raw(&self) -> Result<Vec<MaterializedRow>> {
        load_materialized_rows(
            &self.conn,
            "SELECT path, materialized_oid, materialized_proof
             FROM state WHERE materialized_oid IS NOT NULL ORDER BY path",
            [],
        )
    }

    /// Load exactly the row at `scope` plus every row nested under it,
    /// matching the same exact-file/subtree semantics as
    /// [`gat_core::lexical_path::GatPath::is_or_under`] but expressed as the
    /// lexical byte range from `descendant_range` so `SQLite` work scales
    /// with rows in scope rather than total rows in the state table.
    ///
    /// Test-only `Entry`-typed counterpart to [`Self::load_all`]; production
    /// reads use [`Self::with_rows_in_scope`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_scope(&self, scope: &str) -> Result<Vec<Entry>> {
        Ok(self
            .load_scope_raw(scope)?
            .into_iter()
            .map(MaterializedRow::into_entry)
            .collect())
    }

    /// Test-only collected form of a scoped [`Self::with_rows_in_scope`]
    /// scan.
    #[cfg(any(test, feature = "test-support"))]
    pub fn load_scope_raw(&self, scope: &str) -> Result<Vec<MaterializedRow>> {
        let scope = scope.strip_suffix('/').unwrap_or(scope);
        let (lower, upper) = descendant_range(scope);
        load_materialized_rows(&self.conn, MATERIALIZED_SCOPE_SQL, (scope, &lower, &upper))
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

    /// The desired ID and prior proof share one row. An exact lookup avoids
    /// scanning unrelated rows between sparse matches or revisiting a file
    /// that multiple selectors chose. A missing materialization can still be
    /// verified by hashing. A conflicting one always requires ingestion.
    pub(super) fn reuse_candidates(
        &self,
        paths: &[GatPath],
    ) -> Result<HashMap<GatPath, ReuseCandidate>> {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_desired_rows_call();
        let mut candidates = HashMap::new();
        self.visit_exact_rows(
            paths,
            "SELECT path, desired_oid, materialized_oid, materialized_proof FROM state WHERE desired_oid IS NOT NULL",
            |row| {
                #[cfg(any(test, feature = "test-support"))]
                super::test_support::record_candidate_row_visited();
                let desired = super::decode_desired_row(row)?;
                let materialized = super::optional_blob_column(row, 2)
                    .state_context("reading materialized content ID")?;
                let proof = if let Some(bytes) = materialized {
                    if super::decode_oid(bytes, &desired.path, "materialized-state row")? != desired.oid {
                        return Ok(());
                    }
                    super::optional_blob_column(row, 3)
                        .state_context("reading materialized proof")?
                        .and_then(super::decode_stat_proof)
                } else {
                    None
                };
                candidates.insert(desired.path, ReuseCandidate { oid: desired.oid, proof });
                Ok(())
            },
        )?;
        Ok(candidates)
    }

    fn visit_exact_rows<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a GatPath>,
        select: &'static str,
        mut visit: impl FnMut(&rusqlite::Row<'_>) -> Result<()>,
    ) -> Result<()> {
        let paths = super::sorted_unique_paths(paths);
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

    /// Run `f` against a `path`-ordered cursor over either every
    /// materialized row (`scope = None`) or exactly `scope` plus
    /// everything nested under it (`scope = Some(...)`, same lexical
    /// byte-range semantics as `descendant_range`) -- without first
    /// collecting the scan into a `Vec<MaterializedRow>`.
    ///
    /// This is the production read path for sync planning: the
    /// `rusqlite::Statement`/`Rows` backing
    /// the cursor stay borrowed for the duration of `f` and never escape
    /// this call, so a full-repo plan avoids holding a second
    /// complete materialized snapshot in memory alongside the desired
    /// state. `load_all_raw`/`load_scope_raw` remain for tests/equivalence
    /// assertions and any caller that genuinely wants a `Vec`.
    pub fn with_rows_in_scope<T, E>(
        &self,
        scope: Option<&gat_core::lexical_path::GatPath>,
        f: impl FnOnce(MaterializedRows<'_>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        E: From<StateStoreError>,
    {
        if let Some(scope) = scope {
            let (lower, upper) = descendant_range(scope.as_str());
            let mut stmt = self
                .conn
                .prepare(MATERIALIZED_SCOPE_SQL)
                .state_context("preparing materialized-state scope cursor")
                .map_err(E::from)?;
            let rows = stmt
                .query((scope.as_str(), &lower, &upper))
                .state_context("opening materialized-state scope cursor")
                .map_err(E::from)?;
            f(MaterializedRows { rows })
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT path, materialized_oid, materialized_proof
                     FROM state
                     WHERE materialized_oid IS NOT NULL ORDER BY path",
                )
                .state_context("preparing materialized-state cursor")
                .map_err(E::from)?;
            let rows = stmt
                .query([])
                .state_context("opening materialized-state cursor")
                .map_err(E::from)?;
            f(MaterializedRows { rows })
        }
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

    pub fn upsert_rows(&mut self, rows: &[MaterializedRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn
            .transaction()
            .state_context("beginning materialized-state transaction")?;
        bulk_upsert_materialized(&tx, rows, |row| row)?;
        tx.commit()
            .state_context("committing materialized-state upsert")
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
        let tx = self
            .conn
            .transaction()
            .state_context("beginning materialized-state transaction")?;
        clear_materialized_exact_tx(&tx, paths)?;
        tx.commit()
            .state_context("committing materialized-state removal")
    }

    /// Clear materialized state for one lexical subtree without collecting
    /// the matching paths.
    pub(crate) fn clear_materialized_prefix(&mut self, path: &GatPath) -> Result<()> {
        let tx = self
            .conn
            .transaction()
            .state_context("beginning materialized-state transaction")?;
        clear_materialized_prefix_tx(&tx, path)?;
        tx.commit()
            .state_context("committing materialized-state removal")
    }

    /// Clear the materialized half of the row at `path` and every row
    /// nested under it (`path/...`), returning the paths actually
    /// cleared. See `descendant_range` for the lexical, case-sensitive
    /// matching this uses instead of `LIKE`/`GLOB`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn remove_prefix(&mut self, path: &GatPath) -> Result<Vec<GatPath>> {
        let tx = self
            .conn
            .transaction()
            .state_context("beginning materialized-state transaction")?;
        let removed = remove_prefix_tx(&tx, path)?;
        tx.commit()
            .state_context("committing materialized-state removal")?;
        Ok(removed)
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
        let tx = self
            .conn
            .transaction()
            .state_context("beginning batched materialized-state transaction")?;
        let runs = ops.chunk_by(|left, right| {
            std::mem::discriminant(&left.0) == std::mem::discriminant(&right.0)
        });
        for run in runs {
            match &run[0].0 {
                StateMutationKind::Upsert(_) => bulk_upsert_materialized(&tx, run, |op| {
                    let StateMutationKind::Upsert(row) = &op.0 else {
                        unreachable!("run contains only upserts");
                    };
                    row
                })?,
                StateMutationKind::RefreshStat { .. } => {
                    bulk_refresh_materialized_proofs(&tx, run, |op| {
                        let StateMutationKind::RefreshStat { path, proof } = &op.0 else {
                            unreachable!("run contains only proof refreshes");
                        };
                        (path, proof)
                    })?;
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
        tx.commit()
            .state_context("committing batched materialized-state mutation")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
