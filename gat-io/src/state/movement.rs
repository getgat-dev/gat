//! Move both halves of repository state together, retaining source rows before
//! clearing either scope so overlapping prefixes are remapped exactly once.

use std::collections::BTreeSet;

use super::{
    CanonicalShardId, Connection, DesiredStateWrite, GatPath, Oid, Result, ShardIdDecoder,
    StateResultExt, decode_oid, decode_path, descendant_range, encode_stat_proof,
    execute_in_subtree, optional_blob_column, text_column,
};
use crate::lock::{LockShardId, LockShardLevels};
use crate::worktree::FileIdentity;

struct MovedRow {
    path: GatPath,
    desired: Option<Oid>,
    materialized: Option<FileIdentity>,
}

pub(super) struct RepositoryMoveRows {
    src: GatPath,
    dst: GatPath,
    moved: Vec<MovedRow>,
    touched: BTreeSet<LockShardId>,
}

impl RepositoryMoveRows {
    /// The rows at or below `src`, or none if the lock tracks nothing there.
    pub(super) fn read(conn: &Connection, src: &GatPath, dst: &GatPath) -> Result<Option<Self>> {
        let (lower, upper) = descendant_range(src.as_str());
        let mut statement = conn
            .prepare(
                "SELECT path, desired_oid, materialized_oid, materialized_proof, desired_shard_id
             FROM state WHERE path = ?1 OR (path >= ?2 AND path < ?3)",
            )
            .state_context("preparing repository move")?;
        let mut source = statement
            .query((src.as_str(), &lower, &upper))
            .state_context("reading repository move source")?;
        let mut moved = Vec::new();
        let mut touched = BTreeSet::new();
        let mut shards = ShardIdDecoder::default();
        while let Some(row) = source.next().state_context("reading repository move row")? {
            let path = row
                .get(0)
                .state_context("reading a moved path")
                .and_then(|path| decode_path(path, "repository move row"))?;
            let desired = optional_blob_column(row, 1)
                .state_context("reading a moved desired ID")?
                .map(|oid| decode_oid(oid, path.as_borrowed(), "repository move row"))
                .transpose()?;
            if desired.is_some() {
                let shard = text_column(row, 4).state_context("reading a moved shard ID")?;
                touched.insert(shards.decode(shard)?);
            }
            moved.push(MovedRow {
                materialized: super::materialized::prior_identity(row, &path)?,
                path,
                desired,
            });
        }
        Ok((!touched.is_empty()).then(|| Self {
            src: src.clone(),
            dst: dst.clone(),
            moved,
            touched,
        }))
    }

    pub(super) fn source_paths(&self) -> impl Iterator<Item = &GatPath> {
        self.moved
            .iter()
            .filter(|row| row.desired.is_some())
            .map(|row| &row.path)
    }

    pub(super) fn apply(
        self,
        write: &DesiredStateWrite<'_>,
        levels: LockShardLevels,
    ) -> Result<BTreeSet<LockShardId>> {
        let Self {
            src,
            dst,
            moved,
            mut touched,
        } = self;
        touched.extend(super::desired::desired_shard_ids_for_scope(
            &write.tx, &dst,
        )?);
        execute_in_subtree(
            &write.tx,
            "DELETE FROM state WHERE",
            &src,
            "removing repository move source",
        )?;
        // Replaced tracked destinations lose both halves. Materialized-only
        // destinations survive unless an incoming observation replaces them.
        execute_in_subtree(
            &write.tx,
            "DELETE FROM state WHERE desired_oid IS NOT NULL AND",
            &dst,
            "clearing repository move destination",
        )?;
        let mut insert = write
            .tx
            .prepare(
                "INSERT INTO state (path, target_oid, desired_shard_id, stored_oid, materialized_proof)
                 VALUES (?1, ?2, ?3, iif(?2 = ?4, X'', ?4), ?5)
                 ON CONFLICT(path) DO UPDATE SET
                     target_oid = excluded.target_oid,
                     desired_shard_id = excluded.desired_shard_id,
                     stored_oid = coalesce(excluded.stored_oid,
                         iif(state.materialized_oid = excluded.target_oid, X'', state.materialized_oid)),
                     materialized_proof = CASE WHEN excluded.stored_oid IS NOT NULL
                         THEN excluded.materialized_proof ELSE state.materialized_proof END",
            )
            .state_context("preparing moved repository rows")?;
        for row in moved {
            let path = row.path.with_replaced_prefix(&src, &dst);
            let shard = row.desired.map(|_| {
                let shard = LockShardId::for_path(&path, levels);
                touched.insert(shard);
                shard.canonical()
            });
            let materialized = row.materialized.as_ref();
            let proof = materialized
                .and_then(|file| file.proof.as_ref())
                .map(encode_stat_proof);
            insert
                .execute(rusqlite::params![
                    path.as_str(),
                    row.desired.as_ref().map(Oid::as_bytes),
                    shard.as_ref().map(CanonicalShardId::as_str),
                    materialized.map(|file| file.oid.as_bytes()),
                    proof.as_ref(),
                ])
                .state_context("writing moved repository rows")?;
        }
        Ok(touched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_state::StatProof;
    use crate::state::{MaterializedRow, StateStore};
    use gat_core::lock::Entry;

    fn path(value: &str) -> GatPath {
        GatPath::parse_canonical(value).unwrap()
    }

    /// Apply the row half of a move, without the checks and lock publication
    /// of a mutation session.
    fn move_rows(
        store: &mut StateStore,
        src: &str,
        dst: &str,
        levels: LockShardLevels,
    ) -> Result<BTreeSet<LockShardId>> {
        store.desired_write(|write| {
            RepositoryMoveRows::read(&write.tx, &path(src), &path(dst))?
                .expect("the source is tracked")
                .apply(write, levels)
        })
    }

    #[test]
    fn late_move_write_failure_rolls_back_both_halves() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let mut entries = (0_u32..513)
            .map(|index| Entry {
                path: path(&format!("source/{index:04}")),
                oid: Oid::from_bytes(*blake3::hash(&index.to_le_bytes()).as_bytes()),
            })
            .collect::<Vec<_>>();
        let levels = LockShardLevels::new(1).unwrap();
        store.upsert_desired_for_test(&entries, levels).unwrap();
        let mut rows = entries
            .iter()
            .enumerate()
            .filter(|(index, _)| index % 3 != 0)
            .map(|(index, entry)| MaterializedRow {
                path: entry.path.clone(),
                oid: entry.oid,
                proof: (index % 2 == 0).then(|| StatProof::for_test(42, -7, 123)),
            })
            .collect::<Vec<_>>();
        store.upsert_rows(&rows).unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_late_move AFTER INSERT ON state
             WHEN NEW.path >= 'target/' AND NEW.path < 'target0'
               AND (SELECT COUNT(*) FROM state WHERE path >= 'target/' AND path < 'target0') >= 300
             BEGIN SELECT RAISE(ABORT, 'late move failure'); END;",
            )
            .unwrap();
        let result = move_rows(&mut store, "source", "target", levels);
        assert!(result.is_err());
        assert_eq!(store.load_desired_as_lock().unwrap().entries, entries);
        assert_eq!(store.load_all_raw().unwrap(), rows);
        store
            .conn
            .execute_batch("DROP TRIGGER fail_late_move")
            .unwrap();
        move_rows(&mut store, "source", "target", levels).unwrap();
        for entry in &mut entries {
            entry.path = entry
                .path
                .with_replaced_prefix(&path("source"), &path("target"));
        }
        for row in &mut rows {
            row.path = row
                .path
                .with_replaced_prefix(&path("source"), &path("target"));
        }
        assert_eq!(store.load_desired_as_lock().unwrap().entries, entries);
        assert_eq!(store.load_all_raw().unwrap(), rows);
    }

    #[test]
    fn an_untracked_source_has_no_rows_to_move() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let rows = [MaterializedRow {
            path: path("source/a"),
            oid: Oid::from_bytes([7; 32]),
            proof: Some(StatProof::for_test(42, -7, 123)),
        }];
        store.upsert_rows(&rows).unwrap();
        let read = RepositoryMoveRows::read(&store.conn, &path("source"), &path("target"));
        assert!(read.unwrap().is_none());
    }

    #[test]
    fn invalid_source_path_rolls_back_the_move() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let entries = [Entry {
            path: path("source/a"),
            oid: Oid::from_bytes([1; 32]),
        }];
        store
            .upsert_desired_for_test(&entries, LockShardLevels::FLAT)
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO state(path, stored_oid) VALUES ('source//invalid', ?1)",
                [Oid::from_bytes([2; 32]).as_bytes()],
            )
            .unwrap();
        let result = move_rows(&mut store, "source", "target", LockShardLevels::FLAT);
        assert!(result.is_err());
        assert_eq!(store.load_desired_as_lock().unwrap().entries, entries);
        let paths = store
            .conn
            .prepare("SELECT path FROM state ORDER BY path")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(paths, ["source//invalid", "source/a"]);
    }

    #[test]
    fn complete_row_moves_preserve_overlaps_and_recompute_shards() {
        for (src, dst, expected) in [
            (
                "tree",
                "tree/sub",
                vec![
                    "outside",
                    "tree/sub/a",
                    "tree/sub/sub/b",
                    "tree/sub/sub/deep/c",
                ],
            ),
            ("tree/sub", "tree", vec!["outside", "tree/b", "tree/deep/c"]),
            (
                "tree/a",
                "outside",
                vec!["outside", "tree/sub/b", "tree/sub/deep/c"],
            ),
            (
                "tree/a",
                "new",
                vec!["new", "outside", "tree/sub/b", "tree/sub/deep/c"],
            ),
            (
                "tree",
                "移動\u{1}先",
                vec![
                    "outside",
                    "移動\u{1}先/a",
                    "移動\u{1}先/sub/b",
                    "移動\u{1}先/sub/deep/c",
                ],
            ),
            (
                "tree",
                "tree",
                vec!["outside", "tree/a", "tree/sub/b", "tree/sub/deep/c"],
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
            let mut store = StateStore::open(&layout).unwrap();
            let entries = ["outside", "tree/a", "tree/sub/b", "tree/sub/deep/c"].map(|p| Entry {
                path: path(p),
                oid: Oid::from_bytes([1; 32]),
            });
            let levels = LockShardLevels::new(2).unwrap();
            store.upsert_desired_for_test(&entries, levels).unwrap();
            let proof = StatProof::for_test(42, -7, 123);
            let rows = entries
                .iter()
                .map(|entry| MaterializedRow {
                    path: entry.path.clone(),
                    oid: Oid::from_bytes([2; 32]),
                    proof: Some(proof),
                })
                .collect::<Vec<_>>();
            store.upsert_rows(&rows).unwrap();
            move_rows(&mut store, src, dst, levels).unwrap();
            let desired = store.load_desired_as_lock().unwrap();
            assert_eq!(
                desired
                    .entries
                    .iter()
                    .map(|entry| entry.path.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            let materialized = store.load_all_raw().unwrap();
            assert_eq!(
                materialized
                    .iter()
                    .map(|row| row.path.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
            assert!(
                materialized
                    .iter()
                    .all(|row| row.oid == Oid::from_bytes([2; 32]) && row.proof == Some(proof))
            );
            let ids = super::super::desired::desired_shard_ids_for_paths(
                &store.conn,
                desired.entries.iter().map(|entry| &entry.path),
            )
            .unwrap();
            assert_eq!(
                ids,
                desired
                    .entries
                    .iter()
                    .map(|entry| LockShardId::for_path(&entry.path, levels))
                    .collect()
            );
        }
    }

    #[test]
    fn a_desired_only_source_preserves_an_untracked_destination_observation() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        store
            .upsert_desired_for_test(
                &[Entry {
                    path: path("source"),
                    oid: Oid::from_bytes([1; 32]),
                }],
                LockShardLevels::FLAT,
            )
            .unwrap();
        let proof = StatProof::for_test(42, -7, 123);
        store
            .upsert_rows(&[MaterializedRow {
                path: path("target"),
                oid: Oid::from_bytes([2; 32]),
                proof: Some(proof),
            }])
            .unwrap();
        move_rows(&mut store, "source", "target", LockShardLevels::FLAT).unwrap();
        let desired = store.load_desired_as_lock().unwrap();
        assert_eq!(
            desired.entries,
            vec![Entry {
                path: path("target"),
                oid: Oid::from_bytes([1; 32])
            }]
        );
        let materialized = store.load_all_raw().unwrap();
        assert_eq!(materialized.len(), 1);
        assert_eq!(materialized[0].oid, Oid::from_bytes([2; 32]));
        assert_eq!(materialized[0].proof, Some(proof));
    }

    #[test]
    fn moving_mixed_rows_preserves_absent_halves_and_proofs() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_path_buf());
        let mut store = StateStore::open(&layout).unwrap();
        let desired = ["source/a", "source/b"].map(|value| Entry {
            path: path(value),
            oid: Oid::from_bytes([1; 32]),
        });
        store
            .upsert_desired_for_test(&desired, LockShardLevels::FLAT)
            .unwrap();
        let materialized = [
            // A stale file observation can coexist with desired descendants.
            MaterializedRow {
                path: path("source"),
                oid: Oid::from_bytes([4; 32]),
                proof: Some(StatProof::for_test(8, 9, 10)),
            },
            MaterializedRow {
                path: path("source/b"),
                oid: Oid::from_bytes([2; 32]),
                proof: Some(StatProof::for_test(42, -7, 123)),
            },
            MaterializedRow {
                path: path("source/c"),
                oid: Oid::from_bytes([3; 32]),
                proof: None,
            },
        ];
        store.upsert_rows(&materialized).unwrap();
        move_rows(&mut store, "source", "target", LockShardLevels::FLAT).unwrap();
        assert_eq!(
            store.load_desired_as_lock().unwrap().entries,
            desired.map(|entry| Entry {
                path: entry
                    .path
                    .with_replaced_prefix(&path("source"), &path("target")),
                oid: entry.oid,
            })
        );
        let actual = store.load_all_raw().unwrap();
        assert_eq!(actual.len(), materialized.len());
        for (actual, expected) in actual.iter().zip(&materialized) {
            assert_eq!(
                actual.path,
                expected
                    .path
                    .with_replaced_prefix(&path("source"), &path("target"))
            );
            assert_eq!(actual.oid, expected.oid);
            assert_eq!(actual.proof, expected.proof);
        }
    }
}
