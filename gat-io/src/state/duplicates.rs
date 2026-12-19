//! Negative evidence for a transfer that has already tried one desired
//! path. The summary cannot locate a file or establish its identity.
//! Unavailable or inconclusive evidence leaves the selected search intact.

use super::{Result, StateStore};
use crate::oid_filter::OidFilter;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use rusqlite::Transaction;

// Fits alongside the other reconciliation metadata on one SQLite page.
// Only possible repeats reach this filter. A collision in either filter
// can cause an extra search but cannot discard a second copy.
pub(super) type Repeats = OidFilter<2048>;

#[derive(Default)]
pub(super) struct DuplicateSummary {
    seen: OidFilter<{ 1 << 20 }>,
    repeats: Repeats,
}

impl DuplicateSummary {
    pub(super) fn observe(&mut self, oid: &Oid) {
        if !self.seen.insert(oid) {
            self.repeats.insert(oid);
        }
    }

    /// Only probe as many catalog entries as the caller already visited.
    /// In particular, changing one shard must never scan all the others.
    pub(super) fn save_shards<'a>(
        tx: &Transaction<'_>,
        shards: impl ExactSizeIterator<Item = &'a [Entry]>,
    ) -> Result<()> {
        if shards.len() == 0
            || tx
                .prepare_cached("SELECT 1 FROM lock_shards LIMIT 1 OFFSET ?1")?
                .exists([shards.len() as i64])?
        {
            return Ok(());
        }
        let mut summary = Self::default();
        for entry in shards.flatten() {
            summary.observe(&entry.oid);
        }
        summary.save(tx)
    }

    /// Only complete desired generations may supply negative evidence.
    /// A sparse update can leave this blob untouched. Its tag will no
    /// longer match, including after an update by an older Gat binary.
    pub(super) fn save(self, tx: &Transaction<'_>) -> Result<()> {
        let fingerprint = super::reconciliation::read_desired_fingerprint(tx)?;
        let bytes = self.repeats.encode(&fingerprint);
        tx.execute(
            "UPDATE reconciliation_meta SET duplicate_summary = ?1 WHERE id = 1",
            [bytes],
        )?;
        Ok(())
    }

    /// Older stores have no summary. Build it once during the same
    /// transaction that upgrades their metadata.
    pub(super) fn backfill(tx: &Transaction<'_>) -> Result<()> {
        let mut summary = Self::default();
        let mut stmt = tx.prepare("SELECT desired_oid FROM state WHERE desired_oid IS NOT NULL")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            summary.observe(&Oid::from_bytes(row.get(0)?));
        }
        summary.save(tx)
    }

    pub(super) fn load(store: &StateStore) -> Option<Repeats> {
        let (fingerprint, bytes): ([u8; 32], Vec<u8>) = store
            .conn
            .query_row(
                "SELECT desired_fingerprint, duplicate_summary FROM reconciliation_meta WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok()?;
        Repeats::decode(&bytes, &fingerprint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{ChangedShard, ShardIdentity};
    use gat_core::lexical_path::GatPath;
    use gat_core::lock::LockShardId;

    #[test]
    fn incomplete_or_damaged_summaries_do_not_rule_out_another_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let mut store = StateStore::open(&repo).unwrap();
        let oid = Oid::from_bytes([1; 32]);
        let shard = |id, path: &str, byte| ChangedShard {
            shard_id: LockShardId::parse_canonical(id).unwrap(),
            prior_identity: None,
            identity: ShardIdentity::from_bytes([byte; 32]),
            proof: None,
            entries: vec![Entry {
                path: GatPath::parse_canonical(path).unwrap(),
                oid,
            }],
        };
        let a = shard("gat.lock/aa.tsv", "a", 1);
        let b = shard("gat.lock/bb.tsv", "b", 2);
        store.apply_shard_refresh(&[a], &[], &[]).unwrap();
        assert!(!DuplicateSummary::load(&store).unwrap().may_contain(&oid));

        // A sparse refresh introduces a second copy, invalidating the
        // earlier summary even though the first shard was left alone.
        store.apply_shard_refresh(&[b], &[], &[]).unwrap();
        assert!(DuplicateSummary::load(&store).is_none());
        store
            .conn
            .execute(
                "UPDATE reconciliation_meta SET duplicate_summary=zeroblob(2080)",
                [],
            )
            .unwrap();
        assert!(DuplicateSummary::load(&store).is_none());
    }
}
