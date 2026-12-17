//! Best-effort repair orchestration.

use super::transfer_routes::TransferRoutes;
use gat_core::lexical_path::GatPath;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use gat_engine::{Operation, ReceiveError, RepairObject, UnknownRemoteOverrideError, repair};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Clone, Copy, Debug)]
pub struct RepairRequest<'a> {
    pub corrupted: &'a [(GatPath, Oid)],
    pub remote: Option<&'a RemoteName>,
}

#[derive(Debug, thiserror::Error)]
pub enum RepairError {
    #[error(transparent)]
    UnknownRemoteOverride(#[from] UnknownRemoteOverrideError),
    #[error(transparent)]
    MissingRemoteConfig(#[from] super::MissingRemoteConfigError),
    #[error(transparent)]
    DataPlane(#[from] ReceiveError),
}

#[derive(Debug)]
pub struct RepairFailure {
    pub path: GatPath,
    pub oid: Oid,
    pub error: Arc<RepairError>,
}

#[derive(Debug, Default)]
pub struct RepairOutcome {
    pub repaired: usize,
    pub failures: Vec<RepairFailure>,
}

/// Repairs corrupted objects through an existing desired-free operation.
///
/// Work and route resolution are deduplicated globally by OID using the first
/// path. Progress and final outcomes account for every original path entry.
pub fn repair_with_operation(
    operation: &mut Operation<'_>,
    request: RepairRequest<'_>,
    progress: &ProgressHandle,
) -> RepairOutcome {
    if request.corrupted.is_empty() {
        return RepairOutcome::default();
    }

    let mut errors = HashMap::new();
    let mut routes = TransferRoutes::new(request.remote);
    let mut objects = Vec::new();
    for (path, oid, count) in distinct_objects(request.corrupted, progress.is_enabled()) {
        match routes.resolve(operation.policy(), operation.remotes_catalog(), path) {
            Ok(remote) => objects.push(RepairObject::new(oid, path.clone(), remote, count)),
            Err(error) => {
                progress.inc(count);
                errors.insert(oid, Arc::new(error));
            }
        }
    }
    let results = repair(operation, &objects, progress);
    // Release representative paths before expanding failures to all paths.
    drop(objects);
    for gat_engine::RepairResult { oid, result } in results {
        if let Err(error) = result {
            errors.insert(oid, Arc::new(error.into()));
        }
    }

    if errors.is_empty() {
        return RepairOutcome {
            repaired: request.corrupted.len(),
            failures: Vec::new(),
        };
    }

    let failures: Vec<_> = request
        .corrupted
        .iter()
        .filter_map(|(path, oid)| {
            let error = errors.get(oid)?;
            Some(RepairFailure {
                path: path.clone(),
                oid: *oid,
                error: Arc::clone(error),
            })
        })
        .collect();
    RepairOutcome {
        repaired: request.corrupted.len() - failures.len(),
        failures,
    }
}

/// Yield the first path for each object in input order. With progress enabled
/// the per-object counts double as the deduplication set. Both modes release
/// their table before the transfers start.
fn distinct_objects(
    corrupted: &[(GatPath, Oid)],
    count_entries: bool,
) -> impl Iterator<Item = (&GatPath, Oid, u64)> {
    let mut remaining = count_entries.then(|| {
        let mut counts = HashMap::new();
        for (_, oid) in corrupted {
            *counts.entry(oid).or_insert(0) += 1;
        }
        counts
    });
    let mut seen = HashSet::new();
    corrupted.iter().filter_map(move |(path, oid)| {
        let count = match &mut remaining {
            Some(counts) => counts.remove(oid),
            None => seen.insert(oid).then_some(1),
        }?;
        Some((path, *oid, count))
    })
}
