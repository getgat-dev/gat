//! Best-effort repair orchestration.

use super::transfer_routes::TransferRoutes;
use gat_core::lexical_path::GatPath;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use gat_engine::{
    Operation, ProgressUpdates, ReceiveError, RepairObject, UnknownRemoteOverrideError, repair,
};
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

    // Work is per OID, attempted for its first path. Progress counts every
    // original path entry, so entry counts exist only when it is shown.
    let entries = progress.is_enabled().then(|| {
        let mut entries = HashMap::<Oid, u64>::new();
        for (_, oid) in request.corrupted {
            *entries.entry(*oid).or_insert(0) += 1;
        }
        entries
    });
    let mut seen = HashSet::new();
    let mut errors = HashMap::new();
    let mut reporting = ProgressUpdates::new(progress.clone());
    let mut routes = TransferRoutes::new(request.remote);
    let mut objects = Vec::new();
    for (path, oid) in request.corrupted {
        if !seen.insert(*oid) {
            continue;
        }
        let count = entries.as_ref().map_or(1, |entries| entries[oid]);
        match routes.resolve(operation.policy(), operation.remotes_catalog(), path) {
            Ok(remote) => objects.push(RepairObject::new(*oid, path.clone(), remote, count)),
            Err(error) => {
                reporting.inc(count);
                errors.insert(*oid, Arc::new(error));
            }
        }
    }
    for gat_engine::RepairResult { oid, result } in repair(operation, &objects, &mut reporting) {
        if let Err(error) = result {
            errors.insert(oid, Arc::new(error.into()));
        }
    }

    reporting.flush();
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
