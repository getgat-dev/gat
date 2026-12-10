use super::ReceiveError;
use super::receive::{WorkerError, receive};
use crate::ProgressUpdates;
use crate::operation::Operation;
use crate::path_policy::ResolvedRemote;
use crate::remote_executor::RemoteJob;
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_core::progress::ProgressActivity;
use gat_io::{CacheError, CachePublication, ObjectVerification};
use std::sync::Arc;

/// One route-resolved object in an already-bounded download window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadObject {
    oid: Oid,
    representative_path: GatPath,
    remote: ResolvedRemote,
}

impl DownloadObject {
    #[must_use]
    pub const fn new(oid: Oid, representative_path: GatPath, remote: ResolvedRemote) -> Self {
        Self {
            oid,
            representative_path,
            remote,
        }
    }
}

/// The number of objects actually downloaded by one bounded window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DownloadOutcome {
    pub downloaded: usize,
}

enum WindowError {
    Cache(CacheError),
    Receive(ReceiveError),
}

impl From<CacheError> for WindowError {
    fn from(source: CacheError) -> Self {
        Self::Cache(source)
    }
}

impl From<ReceiveError> for WindowError {
    fn from(source: ReceiveError) -> Self {
        Self::Receive(source)
    }
}

/// Downloads one already-bounded window through an operation's shared cache,
/// remote session, and remote executor.
///
/// # Errors
///
/// Fails fast with the first object's [`ReceiveError`]; a cache verification
/// failure is attributed to the window's first object.
pub fn download_window(
    operation: &mut Operation<'_>,
    objects: &[DownloadObject],
    progress: &mut ProgressUpdates,
) -> Result<DownloadOutcome, ReceiveError> {
    if objects.is_empty() {
        return Ok(DownloadOutcome::default());
    }
    for object in objects {
        operation
            .remotes_catalog()
            .validate_id(object.remote.id())
            .and_then(|()| operation.policy().validate_remote(&object.remote))
            .map_err(ReceiveError::Identity)?;
    }
    progress.set_activity(ProgressActivity::Working);
    let services = operation.window_services();
    let cache_writer = services.cache_root.writer();
    let window_oids: Vec<Oid> = objects.iter().map(|object| object.oid).collect();
    debug_assert!(window_oids.len() <= services.limits.transfer.window.get());

    let mut verified_offset = 0;
    let mut downloaded = 0;
    let result: Result<(), WindowError> = services.cache_session.verify_windows_unmemoized(
        services.cache_root,
        &window_oids,
        |verify_oids, status_window| {
            let object_window = &objects[verified_offset..verified_offset + verify_oids.len()];
            verified_offset += verify_oids.len();

            let missing = status_window
                .iter()
                .filter(|status| **status != ObjectVerification::Valid)
                .count();
            if missing == 0 {
                return Ok(Vec::new());
            }
            let mut jobs = Vec::with_capacity(missing);
            for (index, status) in status_window.iter().enumerate() {
                if *status == ObjectVerification::Valid {
                    continue;
                }
                let object = &object_window[index];
                let handle = services
                    .remotes
                    .open_handle(
                        services.remotes_catalog,
                        object.remote.id(),
                        Some(progress.task()),
                    )
                    .map_err(|source| {
                        ReceiveError::remote_open(
                            services.remotes_catalog,
                            services.policy,
                            &object.remote,
                            &object.representative_path,
                            Arc::new(source),
                        )
                    })?;
                jobs.push(RemoteJob::new(handle, index));
            }
            progress.set_activity(ProgressActivity::Working);
            let mut observer =
                progress.observe(|_, result: &Result<_, WorkerError>| u64::from(result.is_ok()));
            let results = services.remote_executor.run_download_window(
                &jobs,
                |handle, index| {
                    let object = &object_window[*index];
                    let oid = object.oid;
                    let client = handle.client().clone();
                    let cache_writer = cache_writer.clone();
                    async move {
                        receive(services.remote_executor, client, cache_writer, oid).await
                    }
                },
                || WorkerError::Cancelled,
                &mut observer,
            );

            let mut publications = Vec::<CachePublication>::with_capacity(jobs.len());
            for (job, result) in jobs.iter().zip(results) {
                let Some(result) = result else { continue };
                match result {
                    Ok(publication) => {
                        downloaded += 1;
                        publications.push(publication);
                    }
                    Err(source) => {
                        let object = &object_window[job.payload];
                        return Err(ReceiveError::from_worker(
                            services.remotes_catalog,
                            services.policy,
                            &object.remote,
                            &object.representative_path,
                            object.oid,
                            source,
                        )
                        .into());
                    }
                }
            }
            Ok(publications)
        },
    );

    progress.flush();
    match result {
        Ok(()) => Ok(DownloadOutcome { downloaded }),
        Err(WindowError::Receive(source)) => Err(source),
        Err(WindowError::Cache(source)) => {
            Err(ReceiveError::cache(&objects[0].representative_path, source))
        }
    }
}
