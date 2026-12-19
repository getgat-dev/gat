//! Single-use observations between recovery and checkout. Keep discrepancies
//! for replay, but bound the working set when recovering an entire checkout
//! whose materialized state is missing.

use super::{FileIdentity, WorktreeCheck};
use crate::cache::VERIFY_WINDOW;
use crate::file_state::{CoherentObservation, StatProof, decode_stat_proof, encode_stat_proof};
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use rusqlite::{Connection, OptionalExtension};
use std::cell::OnceCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

#[derive(Default)]
pub(crate) struct WorktreeProofs {
    root: Option<Arc<Path>>,
    files: HashMap<GatPath, (Oid, CoherentObservation<Oid>)>,
    overflow: OnceCell<Option<Box<Connection>>>,
}

impl WorktreeProofs {
    pub(super) fn record(
        &mut self,
        root: &Arc<Path>,
        path: GatPath,
        oid: Oid,
        prior: Option<FileIdentity>,
        read: CoherentObservation<Oid>,
    ) {
        if self.root.as_ref() != Some(root) {
            *self = Self {
                root: Some(Arc::clone(root)),
                ..Self::default()
            };
        }
        // Never evict a mismatch or a refutation of an old
        // checkout. These can change a decision that needs to be replayed.
        if self.files.len() < VERIFY_WINDOW
            || read.value != oid
            || prior.is_some_and(|file| file.contradicted_by(read.value, read.proof))
            || self.files.contains_key(&path)
        {
            self.files.insert(path, (oid, read));
            return;
        }

        // These matches only save a second read. If temporary storage is
        // unavailable, discard it and let validation establish identity.
        if let Some(db) = self
            .overflow
            .get_or_init(|| open_scratch().ok().map(Box::new))
            && save_match(db, &path, &oid, &read.proof).is_err()
        {
            self.overflow = OnceCell::from(None);
        }
    }

    pub(super) fn mismatches(&self) -> impl Iterator<Item = &GatPath> {
        self.files
            .iter()
            .filter_map(|(path, (oid, read))| (*oid != read.value).then_some(path))
    }

    pub(super) fn needs_replay(&self, path: &GatPath) -> bool {
        self.files.contains_key(path)
    }

    pub(super) fn take(
        &mut self,
        root: &Path,
        checks: &[WorktreeCheck<'_>],
    ) -> Vec<Option<CoherentObservation<Oid>>> {
        let scratch = self.overflow.get().and_then(Option::as_ref);
        if self.root.as_deref() != Some(root) || (self.files.is_empty() && scratch.is_none()) {
            return Vec::new();
        }
        let mut files = vec![None; checks.len()];
        if let Some(db) = scratch
            && take_matches(db, checks, &mut files).is_err()
        {
            self.overflow = OnceCell::from(None);
        }
        for (check, slot) in checks.iter().zip(&mut files) {
            if let WorktreeCheck::Desired { entry, .. } = check
                && let Some((oid, read)) = self.files.remove(&entry.path)
            {
                *slot = (oid == entry.oid).then_some(read);
            }
        }
        files
    }
}

// SQLite chooses a private temporary file and removes it on close. Nothing
// is committed or attached to the repository. Only the coordinator uses it.
fn open_scratch() -> rusqlite::Result<Connection> {
    let db = Connection::open("")?;
    db.execute_batch(
        "PRAGMA cache_size = -1024;
         BEGIN;
         CREATE TABLE matches (
             path TEXT PRIMARY KEY, oid BLOB NOT NULL, proof BLOB NOT NULL
         ) WITHOUT ROWID;",
    )?;
    Ok(db)
}

fn save_match(
    db: &Connection,
    path: &GatPath,
    oid: &Oid,
    proof: &StatProof,
) -> rusqlite::Result<()> {
    db.prepare_cached("INSERT OR REPLACE INTO matches VALUES (?1, ?2, ?3)")?
        .execute((path.as_str(), oid.as_bytes(), encode_stat_proof(proof)))?;
    Ok(())
}

// Read at most one proof per path. An entry with a different target is
// consumed too, so no later checkout can resurrect the earlier observation.
fn take_matches(
    db: &Connection,
    checks: &[WorktreeCheck<'_>],
    files: &mut [Option<CoherentObservation<Oid>>],
) -> rusqlite::Result<()> {
    let mut stmt = db.prepare_cached("DELETE FROM matches WHERE path=?1 RETURNING oid, proof")?;
    for (check, slot) in checks.iter().zip(files) {
        if let WorktreeCheck::Desired { entry, .. } = check {
            *slot = stmt
                .query_row([entry.path.as_str()], |row| {
                    let oid: [u8; 32] = row.get(0)?;
                    let bytes: [u8; crate::file_state::ENCODED_LEN] = row.get(1)?;
                    Ok(decode_stat_proof(&bytes)
                        .filter(|_| &oid == entry.oid.as_bytes())
                        .map(|proof| CoherentObservation {
                            value: entry.oid,
                            proof,
                        }))
                })
                .optional()?
                .flatten();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::lock::Entry;

    #[test]
    fn large_rebuilds_retain_one_use_matches_and_keep_conflicts_available_for_replay() {
        let root: Arc<Path> = Path::new("repo").into();
        let oid = Oid::from_bytes([7; 32]);
        let other = Oid::from_bytes([8; 32]);
        let proof = StatProof::for_test(100, 42, 0);
        let read = CoherentObservation { value: oid, proof };
        let mut proofs = WorktreeProofs::default();
        for index in 0..VERIFY_WINDOW {
            let path = GatPath::parse_canonical(&format!("data/{index}")).unwrap();
            proofs.record(&root, path, oid, None, read);
        }
        assert!(proofs.overflow.get().is_none());

        let [saved, edit, previous, lost, mut changed] =
            ["saved", "edit", "previous", "lost", "changed"].map(|name| Entry {
                path: GatPath::parse_canonical(name).unwrap(),
                oid,
            });
        proofs.record(&root, saved.path.clone(), oid, None, read);
        assert_eq!(proofs.files.len(), VERIFY_WINDOW);
        let mismatch = CoherentObservation {
            value: other,
            proof,
        };
        proofs.record(&root, edit.path.clone(), oid, None, mismatch);
        proofs.record(
            &root,
            previous.path.clone(),
            oid,
            Some(FileIdentity {
                oid: other,
                proof: Some(proof),
            }),
            read,
        );
        assert!(proofs.needs_replay(&previous.path));
        assert_eq!(proofs.mismatches().collect::<Vec<_>>(), [&edit.path]);

        let checks =
            [&saved, &edit, &previous].map(|entry| WorktreeCheck::Desired { entry, prior: None });
        assert!(proofs.take(Path::new("another"), &checks).is_empty());
        assert_eq!(
            proofs.take(&root, &checks),
            [Some(read), Some(mismatch), Some(read)]
        );
        assert_eq!(proofs.take(&root, &checks), [None; 3]);
        assert!(!proofs.needs_replay(&previous.path));

        proofs.record(&root, changed.path.clone(), oid, None, read);
        for target in [other, oid] {
            changed.oid = target;
            let checks = [WorktreeCheck::Desired {
                entry: &changed,
                prior: None,
            }];
            assert_eq!(proofs.take(&root, &checks), [None]);
        }

        // Losing optional scratch storage must only cost another read.
        proofs.record(&root, lost.path.clone(), oid, None, read);
        proofs
            .overflow
            .get()
            .unwrap()
            .as_ref()
            .unwrap()
            .execute_batch("DROP TABLE matches")
            .unwrap();
        let checks = [WorktreeCheck::Desired {
            entry: &lost,
            prior: None,
        }];
        assert_eq!(proofs.take(&root, &checks), [None]);
        proofs.record(&root, lost.path.clone(), oid, None, read);
        assert!(proofs.overflow.get().unwrap().is_none());
    }
}
