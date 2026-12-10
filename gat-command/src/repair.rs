//! Bounded best-effort repair orchestration.

use super::transfer_routes::TransferRoutes;
use gat_core::lexical_path::GatPath;
use gat_core::name::RemoteName;
use gat_core::oid::Oid;
use gat_core::progress::ProgressHandle;
use gat_engine::{
    Operation, ProgressUpdates, RepairError as EngineRepairError, RepairObject, StreamingWindow,
    UnknownRemoteOverrideError, repair_window,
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
    DataPlane(#[from] EngineRepairError),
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

    let mut window = StreamingWindow::new(operation.limits().transfer.window);
    let mut pending = progress.is_enabled().then(|| {
        let mut counts = HashMap::new();
        for (_, oid) in request.corrupted {
            *counts.entry(*oid).or_insert(0) += 1;
        }
        counts
    });
    let mut errors = HashMap::new();
    let mut reporting = ProgressUpdates::new(progress.clone());
    let mut objects = Vec::new();
    let mut routes = TransferRoutes::new(request.remote);

    let mut run_window = |batch: gat_engine::WindowBatch<'_, &(GatPath, Oid)>| {
        run_repair_window(
            operation,
            batch.as_slice(),
            &mut routes,
            pending.as_mut(),
            &mut errors,
            &mut objects,
            &mut reporting,
        );
        Ok::<(), std::convert::Infallible>(())
    };
    for candidate in request.corrupted {
        let _ = window.record(candidate.1, || candidate, &mut run_window);
    }
    let _ = window.finish(run_window);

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

fn run_repair_window(
    operation: &mut Operation<'_>,
    window: &[&(GatPath, Oid)],
    routes: &mut TransferRoutes<'_>,
    mut pending: Option<&mut HashMap<Oid, u64>>,
    errors: &mut HashMap<Oid, Arc<RepairError>>,
    objects: &mut Vec<RepairObject>,
    progress: &mut ProgressUpdates,
) {
    objects.clear();
    objects.reserve(window.len());
    for &(path, oid) in window {
        let count = pending
            .as_mut()
            .and_then(|counts| counts.remove(oid))
            .unwrap_or(1);
        let remote = routes
            .resolve(operation.policy(), operation.remotes_catalog(), path)
            .map_err(RepairError::from)
            .and_then(|resolved| {
                resolved.ok_or_else(|| {
                    RepairError::from(super::MissingRemoteConfigError { path: path.clone() })
                })
            });
        match remote {
            Ok(remote) => objects.push(RepairObject::new(*oid, path.clone(), remote, count)),
            Err(error) => {
                progress.inc(count);
                errors.insert(*oid, Arc::new(error));
            }
        }
    }

    for gat_engine::RepairResult { oid, result } in repair_window(operation, objects, progress) {
        if let Err(error) = result {
            errors.insert(oid, Arc::new(error.into()));
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    pub use gat_engine::test_support::{
        repair_attempts as repair_oid_calls, repair_window_high_water,
    };
}
