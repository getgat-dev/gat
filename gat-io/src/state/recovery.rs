//! Outstanding checks on a cache hit. A recovery and its checkout can
//! occur in different commands, including after an interrupted transfer.

use super::{Result, StateResultExt, StateStore, StateStoreError};
use crate::oid_filter::OidFilter;
use rusqlite::Connection;

// Keep the replacement checkpoint within one SQLite metadata page.
// A false positive only asks checkout to read an additional older version.
pub(crate) type ReplacementTargets = OidFilter<1024>;
const TARGETS: &[u8] = b"pending replacements";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum PendingRecovery {
    #[default]
    None,
    /// A publication can precede checkout of another path with this ID.
    Replacements(ReplacementTargets),
    /// The namespace exists again, but some objects may still need sources.
    Cache,
    /// An interrupted pass may have published before checking every copy.
    Files,
}

impl PendingRecovery {
    pub(crate) fn with_replacements(self, targets: ReplacementTargets) -> Self {
        match self {
            Self::None if !targets.is_empty() => Self::Replacements(targets),
            Self::Replacements(mut previous) => {
                previous.merge(targets);
                Self::Replacements(previous)
            }
            // Both broader checkpoints already cover every replacement.
            other => other,
        }
    }

    pub(super) fn load(conn: &Connection, version: i64) -> Result<(bool, Self)> {
        // Only a preview can precede the first writable open of a v2 store.
        let legacy = version == super::schema::LEGACY_VERSION;
        let has = |column| conn.column_exists(None, "reconciliation_meta", column);
        let query = if legacy && !has("pending_recovery")? {
            "SELECT validation_required, 0, NULL FROM reconciliation_meta WHERE id = 1"
        } else if legacy && !has("pending_replacements")? {
            "SELECT validation_required, pending_recovery, NULL FROM reconciliation_meta WHERE id = 1"
        } else {
            "SELECT validation_required, pending_recovery, pending_replacements
             FROM reconciliation_meta WHERE id = 1"
        };
        let (required, pending, targets): (bool, i64, Option<Vec<u8>>) = conn
            .query_row(query, [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .state_context("reading materialized-state validation flags")?;
        let pending = match pending {
            0 => targets.map_or(Self::None, |bytes| {
                ReplacementTargets::decode(&bytes, TARGETS)
                    .filter(|ids| !ids.is_empty())
                    .map_or(Self::Files, Self::Replacements)
            }),
            1 => Self::Cache,
            2 => Self::Files,
            _ => {
                return Err(StateStoreError::InvalidRow {
                    detail: format!("invalid pending recovery value {pending}"),
                });
            }
        };
        Ok((required, pending))
    }
}

impl StateStore {
    pub(crate) fn pending_recovery(&self) -> PendingRecovery {
        self.pending_recovery.borrow().clone()
    }

    pub(crate) fn set_pending_recovery(&self, pending: PendingRecovery) -> Result<()> {
        if *self.pending_recovery.borrow() == pending {
            return Ok(());
        }
        let (status, targets) = match &pending {
            PendingRecovery::None => (0, None),
            PendingRecovery::Replacements(ids) => (0, Some(ids.encode(TARGETS))),
            PendingRecovery::Cache => (1, None),
            PendingRecovery::Files => (2, None),
        };
        self.conn
            .execute(
                "UPDATE reconciliation_meta SET pending_recovery = ?1, pending_replacements = ?2
                 WHERE id = 1",
                (status, targets),
            )
            .state_context("checkpointing working file recovery")?;
        self.pending_recovery.replace(pending);
        Ok(())
    }

    /// An exact retry after fetching can complete a cache rebuild, but
    /// cannot vouch for unvisited files from an interrupted validation.
    pub fn finish_cache_rebuild(&self) -> Result<()> {
        if matches!(*self.pending_recovery.borrow(), PendingRecovery::Cache) {
            self.set_pending_recovery(PendingRecovery::None)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::oid::Oid;

    #[test]
    fn successive_publications_keep_both_targets_and_damaged_evidence_requires_a_check() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = crate::RepositoryLayout::at(tmp.path().to_owned());
        let first = Oid::from_bytes([1; 32]);
        let second = Oid::from_bytes([2; 32]);
        for oid in [first, second] {
            let store = StateStore::open(&repo).unwrap();
            let mut ids = ReplacementTargets::default();
            ids.insert(&oid);
            let pending = store.pending_recovery().with_replacements(ids);
            store.set_pending_recovery(pending).unwrap();
            store.finish_cache_rebuild().unwrap();
        }

        let store = StateStore::open(&repo).unwrap();
        let PendingRecovery::Replacements(ids) = store.pending_recovery() else {
            panic!("a cache-only retry must keep outstanding replacement checks");
        };
        assert!(ids.may_contain(&first));
        assert!(ids.may_contain(&second));
        assert!(!ids.may_contain(&Oid::from_bytes([3; 32])));

        store.conn.execute(
            "UPDATE reconciliation_meta SET pending_replacements=zeroblob(length(pending_replacements))",
            [],
        ).unwrap();
        let reopened = StateStore::open(&repo).unwrap();
        assert_eq!(reopened.pending_recovery(), PendingRecovery::Files);
    }
}
