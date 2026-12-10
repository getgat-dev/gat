//! Shared streaming transfer primitives.

mod cache_source;
mod download;
mod planner;
mod presence;
mod publish;
mod receive;
mod repair;
mod selection;
mod upload;

pub use ReceiveCacheFailureKind as DownloadCacheFailureKind;
pub use ReceiveCacheFailureKind as RepairCacheFailureKind;
pub use ReceiveRemoteFailureKind as DownloadRemoteFailureKind;
pub use ReceiveRemoteFailureKind as RepairRemoteFailureKind;
pub use cache_source::TransferCacheSource;
pub use download::{DownloadError, DownloadObject, DownloadOutcome, download_window};
#[doc(hidden)]
pub use planner::{StreamingWindow, WindowBatch};
pub(crate) use presence::check_remote_presence_streaming;
pub use presence::{RemotePresenceError, RemotePresenceObligation, RemotePresenceResult};
pub use publish::{PublishError, PublishObject, PublishOutcome, PublishStatus, publish_window};
pub use repair::{RepairError, RepairObject, RepairResult, repair_window};
#[doc(hidden)]
pub use selection::{SelectedObject, visit_current_state_objects, visit_history_objects};
pub use upload::{
    FileUploadFailure, UploadCacheFailureKind, UploadError, UploadRemoteFailureKind,
    UploadWriteFailureKind,
};

/// User-relevant classification of a remote object-read failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveRemoteFailureKind {
    PermissionDenied,
    NotFound,
    Unavailable,
    OperationFailed,
}

impl ReceiveRemoteFailureKind {
    const fn from_remote(source: &gat_io::RemoteError) -> Self {
        use gat_io::RemoteError;
        match source {
            RemoteError::PermissionDenied { .. } => Self::PermissionDenied,
            RemoteError::NotFound { .. } => Self::NotFound,
            RemoteError::Unavailable { .. } | RemoteError::ReadinessTimedOut { .. } => {
                Self::Unavailable
            }
            RemoteError::MalformedUrl { .. }
            | RemoteError::UnsupportedScheme { .. }
            | RemoteError::InvalidFileRemotePath { .. }
            | RemoteError::DisallowedScheme
            | RemoteError::UnsupportedCapability { .. }
            | RemoteError::PayloadLimitExceeded { .. }
            | RemoteError::CleanupTimedOut
            | RemoteError::OperationFailed { .. } => Self::OperationFailed,
        }
    }

    const fn from_io(kind: std::io::ErrorKind) -> Self {
        use std::io::ErrorKind;
        match kind {
            ErrorKind::PermissionDenied => Self::PermissionDenied,
            ErrorKind::NotFound => Self::NotFound,
            ErrorKind::ConnectionAborted
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::NotConnected
            | ErrorKind::TimedOut
            | ErrorKind::UnexpectedEof => Self::Unavailable,
            _ => Self::OperationFailed,
        }
    }
}

/// User-relevant classification of a local cache failure while receiving an object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveCacheFailureKind {
    PermissionDenied,
    Unavailable,
}

impl ReceiveCacheFailureKind {
    fn classify(source: &gat_io::CacheError) -> Self {
        if cache_io_kind(source) == Some(std::io::ErrorKind::PermissionDenied) {
            Self::PermissionDenied
        } else {
            Self::Unavailable
        }
    }
}

fn cache_io_kind(source: &gat_io::CacheError) -> Option<std::io::ErrorKind> {
    use gat_io::CacheError;
    match source {
        CacheError::DirectoryUnavailable { source, .. }
        | CacheError::TempFileUnavailable { source, .. }
        | CacheError::PathUnreadable { source, .. }
        | CacheError::SourceUnreadable { source }
        | CacheError::EntryUnwritable { source, .. }
        | CacheError::EntryUnreadable { source, .. } => Some(source.kind()),
        CacheError::Atomic(source) => source.io_kind(),
        CacheError::MaterializationFailed { .. } | CacheError::State(_) | CacheError::Oid(_) => {
            None
        }
    }
}

/// The complete route context attached to a transfer failure.
/// A route always has both its configured name and its canonical path.
///
/// ```compile_fail
/// use gat_engine::TransferRoute;
/// let route = TransferRoute { name: "assets".into() };
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TransferRoute {
    pub name: gat_core::name::RouteName,
    pub path: gat_core::lexical_path::GatPath,
}

fn write_remote_context(
    f: &mut std::fmt::Formatter<'_>,
    remote_name: &str,
    route: Option<&TransferRoute>,
) -> std::fmt::Result {
    write!(f, "remote `{remote_name}`")?;
    if let Some(route) = route {
        write!(f, " via route `{}` (`{}`)", route.name, route.path)?;
    }
    Ok(())
}

fn diagnostic_remote(
    catalog: &crate::remote_catalog::RemoteCatalog,
    policy: &crate::path_policy::EffectivePathPolicy,
    remote: &crate::path_policy::ResolvedRemote,
) -> (std::sync::Arc<str>, Option<TransferRoute>) {
    let route = remote.route().map(|id| {
        let descriptor = policy.route_descriptor(id);
        TransferRoute {
            name: descriptor.name.clone(),
            path: descriptor.path.clone(),
        }
    });
    (catalog.name(remote.id()), route)
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    pub use super::presence::test_support::{
        remote_check_window_sizes, reset_remote_check_window_sizes,
    };
    pub use super::repair::test_support::{
        attempts as repair_attempts, window_high_water as repair_window_high_water,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProgressUpdates;
    use crate::{RemoteCatalog, RemoteIdentityError, ResolvedRemote};
    use gat_core::config::{RemoteConfig, RemotesConfig};
    use gat_core::lexical_path::GatPath;
    use gat_core::name::RemoteName;
    use gat_core::oid::Oid;
    use gat_core::progress::{NoopProgress, ProgressOperation, ProgressReporter, ProgressSpec};

    #[test]
    fn atomic_cache_failures_preserve_the_io_classification() {
        let source = gat_io::CacheError::Atomic(gat_io::AtomicError::PublishFailed {
            path: std::path::PathBuf::from("PRIVATE_PATH_SENTINEL"),
            source: std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "PRIVATE_IO_SENTINEL",
            ),
        });
        assert_eq!(
            cache_io_kind(&source),
            Some(std::io::ErrorKind::PermissionDenied)
        );
        assert_eq!(
            upload::cache_error_kind(&source),
            UploadCacheFailureKind::PermissionDenied
        );
        let source = gat_io::CacheError::Atomic(gat_io::AtomicError::LockTimedOut {
            path: std::path::PathBuf::from("PRIVATE_PATH_SENTINEL"),
        });
        assert_eq!(cache_io_kind(&source), None);
    }

    #[test]
    fn repair_keeps_open_and_worker_failures_aligned_with_input() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let tmp = crate::test_harness::test_repo();
        let file_remote = tempfile::tempdir().unwrap();
        let repo = crate::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());
        let unavailable = RemoteName::from("unavailable");
        let available = RemoteName::from("available");
        let mut config = gat_core::config::Config::default();
        config.remotes.by_name.insert(
            available.clone(),
            RemoteConfig::from(gat_io::remote_file_url_for_test(file_remote.path())),
        );
        config.remotes.by_name.insert(
            unavailable.clone(),
            RemoteConfig::from("unsupported://unavailable".to_owned()),
        );
        repo.write_config_fixture(&config).unwrap();
        let mut operation =
            crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
        let objects = [&unavailable, &available, &unavailable, &available].map(|remote| {
            ResolvedRemote::for_test(operation.remotes_catalog().id_of(remote).unwrap())
        });
        let path = GatPath::parse_canonical("data").unwrap();
        let objects = std::array::from_fn::<_, 4, _>(|index| {
            let oid = Oid::from_bytes([u8::try_from(index).unwrap(); 32]);
            RepairObject::new(oid, path.clone(), objects[index], 1)
        });
        let task = NoopProgress.begin(ProgressSpec::indeterminate(ProgressOperation::Repairing));
        let results = repair_window(
            &mut operation,
            &objects,
            &mut ProgressUpdates::new(task.handle()),
        );
        assert_eq!(results.len(), objects.len());
        for (index, result) in results.into_iter().enumerate() {
            assert_eq!(
                result.oid,
                Oid::from_bytes([u8::try_from(index).unwrap(); 32])
            );
            match index {
                0 | 2 => assert!(matches!(result.result, Err(RepairError::RemoteOpen { .. }))),
                _ => assert!(matches!(result.result, Err(RepairError::RemoteRead { .. }))),
            }
        }
    }

    #[test]
    fn foreign_obligations_fail_all_public_windows_before_io() {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(tmp.path().to_path_buf());
        let mut operation =
            crate::acquire_operation_without_desired_state(&repo, &NoopProgress).unwrap();
        let mut config = RemotesConfig::default();
        let name = RemoteName::from("foreign");
        config.by_name.insert(
            name.clone(),
            RemoteConfig::from("unsupported://SYNTHETIC-SECRET".to_owned()),
        );
        let catalog = RemoteCatalog::from_config(&config).unwrap();
        let remote = ResolvedRemote::for_test(catalog.id_of(&name).unwrap());
        let oid = Oid::from_bytes([1; 32]);
        let path = GatPath::parse_canonical("data").unwrap();
        let task = NoopProgress.begin(ProgressSpec::indeterminate(ProgressOperation::Repairing));
        let progress = task.handle();
        let opens = crate::remote_session::test_support::remote_opens();
        let downloads = [DownloadObject::new(oid, path.clone(), remote)];
        assert!(matches!(
            download_window(
                &mut operation,
                &downloads,
                &mut ProgressUpdates::new(progress.clone())
            ),
            Err(DownloadError::Identity(RemoteIdentityError::ForeignOwner))
        ));
        let objects = vec![PublishObject::new(oid, path.clone(), remote)];
        assert!(matches!(
            operation.check_remote_presence_streaming(
                &objects,
                |_| panic!("foreign object reported"),
                &mut ProgressUpdates::new(progress.clone())
            ),
            Err(RemotePresenceError::Identity(
                RemoteIdentityError::ForeignOwner
            ))
        ));
        assert!(matches!(
            publish_window(
                &mut operation,
                &objects,
                &mut ProgressUpdates::new(progress.clone())
            ),
            Err(PublishError::Presence(RemotePresenceError::Identity(
                RemoteIdentityError::ForeignOwner
            )))
        ));
        let second_oid = Oid::from_bytes([17; 32]);
        let repairs = vec![
            RepairObject::new(oid, path.clone(), remote, 1),
            RepairObject::new(second_oid, path, remote, 1),
        ];
        let outcome = repair_window(
            &mut operation,
            &repairs,
            &mut ProgressUpdates::new(progress),
        );
        assert_eq!(
            outcome.iter().map(|result| result.oid).collect::<Vec<_>>(),
            [oid, second_oid]
        );
        assert!(outcome.iter().all(|result| matches!(
            result.result,
            Err(RepairError::Identity(RemoteIdentityError::ForeignOwner))
        )));
        assert_eq!(crate::remote_session::test_support::remote_opens(), opens);
    }
}
