//! Shared streaming transfer primitives.
//!
//! [`ObjectDemand`] decides which selected path first needs a given copy.
//! Downloads share one cache destination. Uploads and remote status also
//! distinguish the destination remote. The transfer coordinator associates
//! later paths with the active copy so completing one object can credit
//! many files. Once the copy has finished, later paths can count immediately.

mod cache_error;
mod download;
mod failure;
mod in_flight;
mod presence;
mod publish;
mod receive;
mod receive_error;
mod repair;
mod selection;
mod spawned;
mod upload;

pub(crate) use crate::operation::TransferServices;

/// How a coordinator's objects resolve to remotes: the path policy and
/// remote catalog of the operation it borrows.
#[derive(Clone, Copy)]
pub struct Routing<'op> {
    pub policy: &'op crate::EffectivePathPolicy,
    pub remotes_catalog: &'op crate::RemoteCatalog,
}
pub use cache_error::{TransferCacheError, TransferCacheOperation};
pub use download::{DownloadFailure, DownloadOutcome, Downloader};
pub use presence::RemotePresenceError;
pub use publish::{PresenceCheck, PublishError, PublishStatus, Publisher, RemoteCopy};
pub use receive::ReceiveObject;
pub use receive_error::ReceiveError;
pub use repair::{RepairResult, repair};
pub use selection::{CopyRequest, ObjectDemand, TransferFiles};
#[doc(hidden)]
pub use selection::{visit_history_entries, visit_transfer_entries};
pub use upload::{
    FileUploadFailure, UploadCacheFailureKind, UploadError, UploadPhase, UploadRemoteFailureKind,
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
        use gat_io::RemoteErrorClass;
        match source.class() {
            RemoteErrorClass::PermissionDenied => Self::PermissionDenied,
            RemoteErrorClass::NotFound => Self::NotFound,
            RemoteErrorClass::Unavailable => Self::Unavailable,
            RemoteErrorClass::Failed => Self::OperationFailed,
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

fn remote_context(remote_name: &str, route: Option<&TransferRoute>) -> impl std::fmt::Display {
    std::fmt::from_fn(move |f| {
        write!(f, "remote `{remote_name}`")?;
        if let Some(route) = route {
            write!(f, " via route `{}` (`{}`)", route.name, route.path)?;
        }
        Ok(())
    })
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
    use std::cell::Cell;

    thread_local! {
        static ADMISSIONS: Cell<usize> = const { Cell::new(0) };
        static IN_FLIGHT_HIGH_WATER: Cell<usize> = const { Cell::new(0) };
    }

    /// Records one admitted obligation and the resulting in-flight count.
    pub(crate) fn record_admission(in_flight: usize) {
        ADMISSIONS.with(|count| count.set(count.get() + 1));
        IN_FLIGHT_HIGH_WATER.with(|high_water| high_water.set(high_water.get().max(in_flight)));
    }

    /// Obligations admitted by streaming coordinators on this thread.
    #[must_use]
    pub fn transfer_admissions() -> usize {
        ADMISSIONS.with(Cell::get)
    }

    /// The most obligations a streaming coordinator on this thread retained
    /// at once since the last reset.
    #[must_use]
    pub fn transfer_in_flight_high_water() -> usize {
        IN_FLIGHT_HIGH_WATER.with(Cell::get)
    }

    pub fn reset_transfer_in_flight_high_water() {
        IN_FLIGHT_HIGH_WATER.with(|high_water| high_water.set(0));
    }
}

/// Fixtures shared by the coordinators' unit tests.
#[cfg(test)]
pub(crate) mod fixtures {
    use crate::ResolvedRemote;
    use gat_core::config::{Config, RemoteConfig};
    use gat_core::name::RemoteName;

    /// A repository whose configured remotes are `remotes` (name, URL).
    pub(crate) fn repository(
        remotes: &[(&str, String)],
    ) -> (crate::test_harness::TestRepo, crate::Repository) {
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
        let mut config = Config::default();
        for (name, url) in remotes {
            config
                .remotes
                .by_name
                .insert(RemoteName::from(*name), RemoteConfig::from(url.clone()));
        }
        repo.write_config_fixture(&config).unwrap();
        (tmp, repo)
    }

    /// The configured remote `name`, resolved as a route would.
    pub(crate) fn resolved(operation: &crate::Operation<'_>, name: &str) -> ResolvedRemote {
        ResolvedRemote::for_test(
            operation
                .remotes_catalog()
                .id_of(&RemoteName::from(name))
                .unwrap(),
        )
    }

    /// Stores `payloads` as objects of the file remote at `root`.
    pub(crate) fn remote_objects(
        root: &std::path::Path,
        payloads: impl IntoIterator<Item = String>,
    ) -> Vec<gat_core::oid::Oid> {
        payloads
            .into_iter()
            .map(|payload| {
                let oid =
                    gat_core::oid::Oid::from_bytes(*blake3::hash(payload.as_bytes()).as_bytes());
                let path = root.join(gat_io::object_key_oid(&oid));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, payload).unwrap();
                oid
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RemoteCatalog, RemoteIdentityError, ResolvedRemote};
    use gat_core::config::{RemoteConfig, RemotesConfig};
    use gat_core::lexical_path::GatPath;
    use gat_core::name::RemoteName;
    use gat_core::oid::Oid;
    use gat_core::progress::{NoopProgress, ProgressHandle};

    #[test]
    fn repair_keeps_open_and_worker_failures_aligned_with_input() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let tmp = crate::test_harness::test_repo();
        let file_remote = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(tmp.path());
        let unavailable = RemoteName::from("unavailable");
        let available = RemoteName::from("available");
        let mut config = gat_core::config::Config::default();
        config.remotes.by_name.insert(
            available.clone(),
            RemoteConfig::from(test_support_git::file_remote_url(file_remote.path())),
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
            ReceiveObject::new(oid, path.clone(), objects[index])
        });
        let results = repair(&mut operation, &objects, &ProgressHandle::default()).unwrap();
        assert_eq!(results.len(), objects.len());
        for (index, result) in results.into_iter().enumerate() {
            assert_eq!(
                result.oid,
                Oid::from_bytes([u8::try_from(index).unwrap(); 32])
            );
            match index {
                0 | 2 => assert!(matches!(
                    result.result,
                    Err(ReceiveError::RemoteOpen { .. })
                )),
                _ => assert!(matches!(
                    result.result,
                    Err(ReceiveError::RemoteRead { .. })
                )),
            }
        }
    }

    #[test]
    fn foreign_obligations_fail_every_coordinator_before_io() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let tmp = crate::test_harness::test_repo();
        let repo = crate::test_harness::repository(tmp.path());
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
        let opens = crate::remote_session::test_support::remote_opens();

        assert!(matches!(
            operation
                .downloader(ProgressHandle::default())
                .unwrap()
                .download(ReceiveObject::new(oid, path.clone(), remote))
                .map_err(|error| *error),
            Err(DownloadFailure {
                completed: super::DownloadOutcome {
                    recovered: 0,
                    downloaded: 0
                },
                source: ReceiveError::Identity(RemoteIdentityError::ForeignOwner),
            })
        ));

        let object = RemoteCopy::new(oid, path.clone(), remote);
        assert!(matches!(
            PresenceCheck::new(operation.transfer_services(), ProgressHandle::default())
                .check(CopyRequest::First(object.clone()), &mut |_, _| panic!(
                    "foreign object reported"
                )),
            Err(RemotePresenceError::Identity(
                RemoteIdentityError::ForeignOwner
            ))
        ));

        assert!(matches!(
            Publisher::new(operation.transfer_services(), ProgressHandle::default())
                .publish(CopyRequest::First(object), &mut |_, _| panic!(
                    "foreign object retired"
                )),
            Err(PublishError::Presence(RemotePresenceError::Identity(
                RemoteIdentityError::ForeignOwner
            )))
        ));

        let second_oid = Oid::from_bytes([17; 32]);
        let repairs = vec![
            ReceiveObject::new(oid, path.clone(), remote),
            ReceiveObject::new(second_oid, path, remote),
        ];
        let outcome = repair(&mut operation, &repairs, &ProgressHandle::default()).unwrap();
        assert_eq!(
            outcome.iter().map(|result| result.oid).collect::<Vec<_>>(),
            [oid, second_oid]
        );
        assert!(outcome.iter().all(|result| matches!(
            result.result,
            Err(ReceiveError::Identity(RemoteIdentityError::ForeignOwner))
        )));
        assert_eq!(crate::remote_session::test_support::remote_opens(), opens);
    }
}
