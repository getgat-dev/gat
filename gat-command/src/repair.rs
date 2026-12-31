//! Best-effort repair orchestration.

use super::transfer_routes::TransferRoutes;
use gat_core::lexical_path::GatPath;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use gat_engine::{
    Operation, ReceiveError, ReceiveObject, SyncError, UnknownRemoteOverrideError, repair,
};
use std::collections::HashMap;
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
///
/// # Errors
/// Returns an error if garbage collection keeps the cache in use.
pub fn repair_with_operation(
    operation: &mut Operation<'_>,
    request: RepairRequest<'_>,
    progress: &ProgressHandle,
) -> Result<RepairOutcome, SyncError> {
    if request.corrupted.is_empty() {
        return Ok(RepairOutcome::default());
    }

    let mut errors = HashMap::new();
    let routing = gat_engine::Routing {
        policy: operation.policy(),
        remotes_catalog: operation.remotes_catalog(),
    };
    let mut routes = TransferRoutes::new(routing, request.remote);
    let mut objects = Vec::new();
    for (path, oid, count) in
        gat_engine::TransferFiles::new(request.corrupted, progress).distinct_objects()
    {
        match routes.resolve(path.as_borrowed()) {
            Ok(remote) => {
                objects.push(ReceiveObject::new(oid, path.clone(), remote).for_paths(count));
            }
            Err(error) => {
                progress.inc(count);
                errors.insert(oid, Arc::new(error));
            }
        }
    }
    let results = repair(operation, &objects, progress)?;
    // Release representative paths before expanding failures to all paths.
    drop(objects);
    for gat_engine::RepairResult { oid, result } in results {
        if let Err(error) = result {
            errors.insert(oid, Arc::new(error.into()));
        }
    }

    if errors.is_empty() {
        return Ok(RepairOutcome {
            repaired: request.corrupted.len(),
            failures: Vec::new(),
        });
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
    Ok(RepairOutcome {
        repaired: request.corrupted.len() - failures.len(),
        failures,
    })
}
