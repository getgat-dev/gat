//! Single-use observations between recovery and checkout. Only edits and
//! refuted proofs need to survive losing the optional scratch database.

use super::{FileIdentity, WorktreeCheck};
use crate::cache::VERIFY_WINDOW;
use crate::file_state::{CoherentObservation, decode_stat_proof, encode_stat_proof};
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
    files: HashMap<GatPath, Observation>,
    overflow: OnceCell<Option<Box<Connection>>>,
}

struct Observation {
    target: Oid,
    read: CoherentObservation<Oid>,
    edited: bool,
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
        // A confirmed previous version is as safe to reread as a target
        // match. Neither should turn a large checkout into a list of edits.
        let edited = read.value != oid && prior.is_none_or(|file| file.oid != read.value);
        if self.files.len() < VERIFY_WINDOW
            || edited
            || prior.is_some_and(|file| file.contradicted_by(read.value, read.proof))
            || self.files.contains_key(&path)
        {
            self.files.insert(
                path,
                Observation {
                    target: oid,
                    read,
                    edited,
                },
            );
            return;
        }

        // These matches only save a second read. If temporary storage is
        // unavailable, discard it and let validation establish identity.
        if let Some(db) = self
            .overflow
            .get_or_init(|| open_scratch().ok().map(Box::new))
            && save_match(db, &path, &oid, &read).is_err()
        {
            self.overflow = OnceCell::from(None);
        }
    }

    pub(super) fn mismatches(&self) -> impl Iterator<Item = &GatPath> {
        self.files
            .iter()
            .filter_map(|(path, observation)| observation.edited.then_some(path))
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
                && let Some(observation) = self.files.remove(&entry.path)
            {
                *slot = (observation.target == entry.oid).then_some(observation.read);
            }
        }
        files
    }
}

fn open_scratch() -> rusqlite::Result<Connection> {
    crate::sql::scratch_database(
        "CREATE TABLE matches (
             path TEXT PRIMARY KEY, target BLOB NOT NULL, previous BLOB, proof BLOB NOT NULL
         ) WITHOUT ROWID;",
    )
}

fn save_match(
    db: &Connection,
    path: &GatPath,
    oid: &Oid,
    read: &CoherentObservation<Oid>,
) -> rusqlite::Result<()> {
    let previous = (read.value != *oid).then_some(read.value.as_bytes());
    db.prepare_cached("INSERT OR REPLACE INTO matches VALUES (?1, ?2, ?3, ?4)")?
        .execute((
            path.as_str(),
            oid.as_bytes(),
            previous,
            encode_stat_proof(&read.proof),
        ))?;
    Ok(())
}

// The scratch database is private to this operation. Two prepared statements
// avoid SQLite's per-row RETURNING buffer. Consume even a mismatched target
// and only expose a read once it cannot be replayed.
fn take_matches(
    db: &Connection,
    checks: &[WorktreeCheck<'_>],
    files: &mut [Option<CoherentObservation<Oid>>],
) -> rusqlite::Result<()> {
    let mut lookup = db.prepare_cached(
        "SELECT target, coalesce(previous, target), proof FROM matches WHERE path=?1",
    )?;
    let mut remove = db.prepare_cached("DELETE FROM matches WHERE path=?1")?;
    for (check, slot) in checks.iter().zip(files) {
        let WorktreeCheck::Desired { entry, .. } = check else {
            continue;
        };
        let path = [entry.path.as_str()];
        let read = lookup
            .query_row(path, |row| {
                let target: [u8; 32] = row.get(0)?;
                let value = Oid::from_bytes(row.get(1)?);
                let bytes: [u8; crate::file_state::ENCODED_LEN] = row.get(2)?;
                Ok(decode_stat_proof(&bytes)
                    .filter(|_| &target == entry.oid.as_bytes())
                    .map(|proof| CoherentObservation { value, proof }))
            })
            .optional()?;
        if let Some(read) = read {
            remove.execute(path)?;
            *slot = read;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_state::StatProof;
    use gat_core::lock::Entry;

    #[test]
    fn a_failed_scratch_removal_cannot_replay_an_observation() {
        let entry = Entry {
            path: GatPath::parse_canonical("file").unwrap(),
            oid: Oid::from_bytes([7; 32]),
        };
        let read = CoherentObservation {
            value: entry.oid,
            proof: StatProof::for_test(100, 42, 0),
        };
        let db = open_scratch().unwrap();
        save_match(&db, &entry.path, &entry.oid, &read).unwrap();
        db.execute_batch("PRAGMA query_only = ON").unwrap();
        let root: Arc<Path> = Path::new("repo").into();
        let mut proofs = WorktreeProofs {
            root: Some(Arc::clone(&root)),
            overflow: OnceCell::from(Some(Box::new(db))),
            ..WorktreeProofs::default()
        };
        let checks = [WorktreeCheck::Desired {
            entry: &entry,
            prior: None,
        }];
        assert_eq!(proofs.take(&root, &checks), [None]);
        assert!(proofs.overflow.get().unwrap().is_none());
        assert!(proofs.take(&root, &checks).is_empty());
    }

    #[test]
    fn confirmed_previous_versions_remain_bounded_and_keep_their_actual_digest() {
        let root: Arc<Path> = Path::new("repo").into();
        let target = Oid::from_bytes([1; 32]);
        let previous = Oid::from_bytes([2; 32]);
        let prior = FileIdentity {
            oid: previous,
            proof: Some(StatProof::for_test(10, 4, 0)),
        };
        let read = CoherentObservation {
            value: previous,
            proof: StatProof::for_test(10, 5, 0),
        };
        let mut proofs = WorktreeProofs::default();
        let entry = |index| Entry {
            path: GatPath::parse_canonical(&format!("data/{index}")).unwrap(),
            oid: target,
        };
        for i in 0..2 * VERIFY_WINDOW {
            proofs.record(&root, entry(i).path, target, Some(prior), read);
        }
        assert_eq!(proofs.files.len(), VERIFY_WINDOW);
        assert_eq!(proofs.mismatches().count(), 0);

        let sample = [entry(0), entry(VERIFY_WINDOW)];
        let checks = sample
            .each_ref()
            .map(|entry| WorktreeCheck::Desired { entry, prior: None });
        assert_eq!(proofs.take(&root, &checks), [Some(read); 2]);
        assert_eq!(proofs.take(&root, &checks), [None; 2]);
    }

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
