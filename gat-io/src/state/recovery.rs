//! Outstanding checks on a cache hit. A recovery and its checkout can
//! occur in different commands, including after an interrupted transfer.

use super::{Result, Schema, StateResultExt, StateStore, StateStoreError};
use crate::oid_filter::OidFilter;
use rusqlite::{Connection, types::ValueRef};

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

    pub(super) fn save(&self, conn: &Connection) -> Result<()> {
        let (status, targets) = match self {
            Self::None => (0, None),
            Self::Replacements(ids) => (0, Some(ids.encode(TARGETS))),
            Self::Cache => (1, None),
            Self::Files => (2, None),
        };
        conn.execute(
            "UPDATE reconciliation_meta SET pending_recovery = ?1, pending_replacements = ?2
             WHERE id = 1",
            (status, targets),
        )
        .state_context("checkpointing working file recovery")?;
        Ok(())
    }
}

/// The two independent validation obligations carried across an upgrade.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct RecoveryCheckpoint {
    pub(super) validation_required: bool,
    pub(super) pending: PendingRecovery,
}

impl RecoveryCheckpoint {
    pub(super) fn load(conn: &Connection, schema: Schema) -> Result<Self> {
        let mut statement = schema.checkpoint(conn)?;
        let mut rows = statement.query([])?;
        let row = rows.next()?.ok_or_else(|| StateStoreError::InvalidRow {
            detail: "missing reconciliation metadata".to_owned(),
        })?;
        let validation_required = match row.get_ref(0)? {
            ValueRef::Integer(0) => false,
            ValueRef::Integer(1) => true,
            _ => {
                return Err(StateStoreError::InvalidRow {
                    detail: "invalid working file validation flag".to_owned(),
                });
            }
        };
        let pending = match (row.get_ref(1)?, row.get_ref(2)?) {
            (ValueRef::Integer(0), ValueRef::Null) => PendingRecovery::None,
            (ValueRef::Integer(0), ValueRef::Blob(bytes)) => {
                ReplacementTargets::decode(bytes, TARGETS)
                    .filter(|ids| !ids.is_empty())
                    .map_or(PendingRecovery::Files, PendingRecovery::Replacements)
            }
            (ValueRef::Integer(1), _) => PendingRecovery::Cache,
            (ValueRef::Integer(2), _) => PendingRecovery::Files,
            _ => {
                return Err(StateStoreError::InvalidRow {
                    detail: "invalid working file recovery checkpoint".to_owned(),
                });
            }
        };
        Ok(Self {
            validation_required,
            pending,
        })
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
        pending.save(&self.conn)?;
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
        reopened
            .conn
            .execute(
                "UPDATE reconciliation_meta SET pending_recovery = 0, pending_replacements = 'text'",
                [],
            )
            .unwrap();
        assert!(matches!(
            StateStore::open(&repo),
            Err(StateStoreError::InvalidRow { .. })
        ));
    }
}
