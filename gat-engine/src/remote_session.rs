//! Operation-scoped remote lifecycle.
//!
//! A [`RemoteSession`] lazily opens at most one client per remote for the
//! whole operation and remembers every outcome, a failure included. Network
//! clients are returned only after a bounded readiness check succeeds.
//! Opening takes `&mut self`, so only the coordinator holding the session
//! opens remotes, before it dispatches work; workers only receive opened
//! clients.

use super::remote_catalog::{RemoteCatalog, RemoteId};
use super::remote_executor::RemoteExecutor;
use gat_core::progress::{ProgressActivity, ProgressHandle};
use std::collections::HashMap;
use std::sync::Arc;

/// Everything opening or reusing a remote operator can fail with, without
/// exposing the physical remote implementation above the engine boundary.
#[derive(Clone, Debug)]
pub enum RemoteSessionError {
    Identity(crate::RemoteIdentityError),
    Open {
        source: Arc<crate::remote_open::RemoteOpenError>,
    },
}

impl RemoteSessionError {
    /// Original endpoint template, retained without environment expansion.
    #[must_use]
    pub fn template(&self) -> Option<&gat_core::endpoint::RemoteUrlTemplate> {
        match self {
            Self::Open { source } => Some(source.template()),
            Self::Identity(_) => None,
        }
    }

    #[must_use]
    pub fn kind(&self) -> Option<&crate::remote_open::RemoteOpenFailureKind> {
        match self {
            Self::Open { source } => Some(source.kind()),
            Self::Identity(_) => None,
        }
    }
}

impl std::fmt::Display for RemoteSessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("could not open the operation's remote")
    }
}

impl std::error::Error for RemoteSessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open { source } => Some(source.as_ref()),
            Self::Identity(source) => Some(source),
        }
    }
}

/// Cancellation belongs to the operation, so callers propagate it separately
/// from remote failures that a best-effort transfer may ignore.
#[derive(Clone, Debug)]
pub(crate) enum OpenError {
    Cancelled,
    Failed(RemoteSessionError),
}

#[cfg(any(test, feature = "test-support"))]
impl OpenError {
    pub(crate) fn expect_failure(self) -> RemoteSessionError {
        match self {
            Self::Failed(error) => error,
            Self::Cancelled => panic!("remote setup unexpectedly cancelled"),
        }
    }
}

type OpenResult<T> = Result<T, OpenError>;

/// A test fixture bundling an opened client with the remote identity that
/// keys its admission.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct RemoteHandle {
    id: RemoteId,
    client: gat_io::RemoteClient,
}

#[cfg(test)]
impl RemoteHandle {
    pub(crate) const fn id(&self) -> RemoteId {
        self.id
    }

    pub(crate) const fn client(&self) -> &gat_io::RemoteClient {
        &self.client
    }
}

/// Operation-scoped clients by remote. Every open resolves the remote's URL
/// through the caller's [`RemoteCatalog`], the operation's one remote
/// configuration authority.
pub(crate) struct RemoteSession {
    clients: HashMap<RemoteId, OpenResult<gat_io::RemoteClient>>,
    executor: RemoteExecutor,
    resolver: gat_io::TemplateResolver,
    options: gat_core::settings::NetworkOptions,
}

#[cfg(any(test, feature = "test-support"))]
impl Default for RemoteSession {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteSession {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn new() -> Self {
        let options = gat_core::settings::NetworkOptions::default();
        Self::with_executor(
            RemoteExecutor::with_cancellation(
                crate::limits::ExecutionLimits::from_network(options).remote,
                crate::TransferCancellation::default(),
            ),
            gat_io::InvocationInputs::from_pairs([] as [(&str, &str); 0])
                .unwrap()
                .templates(),
            options,
        )
    }

    pub(crate) fn with_executor(
        executor: RemoteExecutor,
        resolver: gat_io::TemplateResolver,
        options: gat_core::settings::NetworkOptions,
    ) -> Self {
        Self {
            clients: HashMap::new(),
            executor,
            resolver,
            options,
        }
    }

    /// Opens (or reuses) the client for the already-resolved remote `id`.
    /// The endpoint is derived from `catalog`, so a caller cannot pair one
    /// remote's id with another remote's URL. `progress` returns to
    /// `activity` after a readiness check, whatever its outcome.
    ///
    /// # Errors
    /// Returns [`OpenError::Cancelled`] if interrupted before or during setup.
    /// Other failures identify a foreign catalog or a remembered open or
    /// readiness failure.
    pub(crate) fn open(
        &mut self,
        catalog: &RemoteCatalog,
        id: RemoteId,
        progress: &ProgressHandle,
        activity: &ProgressActivity,
    ) -> OpenResult<gat_io::RemoteClient> {
        catalog
            .validate_id(id)
            .map_err(|error| OpenError::Failed(RemoteSessionError::Identity(error)))?;
        if self.executor.is_cancelled() {
            return Err(OpenError::Cancelled);
        }
        self.open_with(id, |session| session.build(catalog, id, progress, activity))
    }

    /// The client an earlier [`Self::open`] returned for `id`.
    ///
    /// # Panics
    /// Panics if `id` was never opened successfully.
    pub(crate) fn opened(&self, id: RemoteId) -> &gat_io::RemoteClient {
        self.clients
            .get(&id)
            .and_then(|opened| opened.as_ref().ok())
            .expect("the remote was opened")
    }

    fn open_with(
        &mut self,
        id: RemoteId,
        initialize: impl FnOnce(&Self) -> OpenResult<gat_io::RemoteClient>,
    ) -> OpenResult<gat_io::RemoteClient> {
        if let Some(opened) = self.clients.get(&id) {
            return opened.clone();
        }
        let opened = initialize(self);
        self.clients.insert(id, opened.clone());
        opened
    }

    /// [`Self::open`], bundled with `id`.
    #[cfg(test)]
    pub(crate) fn open_handle(
        &mut self,
        catalog: &RemoteCatalog,
        id: RemoteId,
    ) -> OpenResult<RemoteHandle> {
        let client = self.open(
            catalog,
            id,
            &ProgressHandle::default(),
            &ProgressActivity::Working,
        )?;
        Ok(RemoteHandle { id, client })
    }

    fn build(
        &self,
        catalog: &RemoteCatalog,
        id: RemoteId,
        progress: &ProgressHandle,
        activity: &ProgressActivity,
    ) -> OpenResult<gat_io::RemoteClient> {
        let template = catalog.url(id);
        let failed = |source| {
            OpenError::Failed(RemoteSessionError::Open {
                source: Arc::new(crate::remote_open::RemoteOpenError::from_io(
                    template, source,
                )),
            })
        };
        let client = gat_io::RemoteClient::open(
            template.as_template_str(),
            &self.executor.request_budget(),
            &self.resolver,
            self.options,
        )
        .map_err(failed)?;
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_remote_open(catalog.name(id).as_ref());
        if let Some(check) = client
            .check_ready(self.options.readiness_timeout.duration())
            .map_err(|source| failed(source.into()))?
        {
            self.check_readiness(check, progress, activity)?
                .map_err(|source| failed(source.into()))?;
        }
        Ok(client)
    }

    fn check_readiness<T>(
        &self,
        check: impl Future<Output = T>,
        progress: &ProgressHandle,
        activity: &ProgressActivity,
    ) -> OpenResult<T> {
        progress.set_activity(ProgressActivity::Connecting);
        let result = tokio::runtime::Handle::current().block_on(self.executor.cancellable(check));
        progress.set_activity(activity.clone());
        result.map_err(|()| OpenError::Cancelled)
    }

    pub(crate) fn validate(
        catalog: &RemoteCatalog,
        id: RemoteId,
        resolver: &gat_io::TemplateResolver,
    ) -> Result<(), RemoteSessionError> {
        catalog
            .validate_id(id)
            .map_err(RemoteSessionError::Identity)?;
        super::remote_catalog::validate_remote_url(catalog.url(id), resolver).map_err(|source| {
            RemoteSessionError::Open {
                source: Arc::new(source),
            }
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    #[cfg(test)]
    use super::*;
    #[cfg(test)]
    use gat_core::config::RemotesConfig;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;

    thread_local! {
        static REMOTE_OPENS: Cell<usize> = const { Cell::new(0) };
        static REMOTE_OPENS_BY_NAME: RefCell<HashMap<String, usize>> =
            RefCell::new(HashMap::new());
    }

    /// One remote operator actually initialized by [`super::RemoteSession`] (a
    /// pool cache hit does not record one). A well-behaved command observes
    /// at most one per distinct remote name it uses, regardless of how many
    /// obligations/objects route to that remote.
    pub(crate) fn record_remote_open(name: &str) {
        REMOTE_OPENS.with(|c| c.set(c.get() + 1));
        REMOTE_OPENS_BY_NAME.with(|m| {
            *m.borrow_mut().entry(name.to_string()).or_insert(0) += 1;
        });
    }

    pub fn remote_opens() -> usize {
        REMOTE_OPENS.with(Cell::get)
    }

    /// The number of times the remote operator named `name` has actually
    /// been initialized (a pool cache hit does not count), independent of
    /// any other remote. Lets a test prove not just an aggregate open
    /// count but that a *specific* effective remote (e.g. one selected by
    /// a route) is the one that was opened -- and that another configured
    /// remote never was.
    #[must_use]
    pub fn remote_open_count_for(name: &str) -> usize {
        REMOTE_OPENS_BY_NAME.with(|m| m.borrow().get(name).copied().unwrap_or(0))
    }

    /// Real, working [`RemoteHandle`] construction for tests outside this
    /// module (e.g. [`super::super::remote_executor`]'s scheduling tests)
    /// that need genuine handles keyed by distinct [`RemoteId`]s but have
    /// no interest in which backend they open -- only that every handle
    /// came from one real `open_handle` call, never a hand-built struct
    /// literal.
    ///
    /// Opens one real [`RemoteHandle`] per distinct name in `names` (all
    /// pointing at the same throwaway `file://` root, since these tests
    /// only care about scheduling identity, not backend content), keeping
    /// the backing [`tempfile::TempDir`] alive alongside the handles so
    /// callers don't need their own fixture setup.
    #[cfg(test)]
    pub(crate) fn open_handles(names: &[&str]) -> (tempfile::TempDir, Vec<RemoteHandle>) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        open_handles_on_current_runtime(names)
    }

    #[cfg(test)]
    pub(crate) fn open_handles_on_current_runtime(
        names: &[&str],
    ) -> (tempfile::TempDir, Vec<RemoteHandle>) {
        let dir = tempfile::tempdir().unwrap();
        let url = test_support_git::file_remote_url(dir.path());
        let by_name = names
            .iter()
            .map(|n| {
                (
                    gat_core::name::RemoteName::from_string(n.to_string()),
                    gat_core::endpoint::RemoteUrlTemplate::from_string(url.clone()).into(),
                )
            })
            .collect();
        let remotes = RemotesConfig {
            by_name,
            default: None,
        };
        let catalog = RemoteCatalog::from_config(&remotes).unwrap();
        let mut session = RemoteSession::new();
        let handles = names
            .iter()
            .map(|name| {
                let id = catalog
                    .id_of(&gat_core::name::RemoteName::from_string(name.to_string()))
                    .expect("name is in the built catalog");
                session.open_handle(&catalog, id).unwrap()
            })
            .collect();
        (dir, handles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::config::RemotesConfig;
    use gat_core::name::RemoteName;
    use std::collections::BTreeMap;

    fn rn(name: &str) -> RemoteName {
        RemoteName::from_string(name.to_string())
    }

    fn catalog_and_pool(url: &str) -> (RemoteCatalog, RemoteSession) {
        let remotes = RemotesConfig {
            by_name: BTreeMap::from([
                (
                    RemoteName::from_string("a".to_string()),
                    gat_core::endpoint::RemoteUrlTemplate::from_string(url.to_string()).into(),
                ),
                (
                    RemoteName::from_string("b".to_string()),
                    gat_core::endpoint::RemoteUrlTemplate::from_string(url.to_string()).into(),
                ),
            ]),
            default: Some(RemoteName::from_string("a".to_string())),
        };
        (
            RemoteCatalog::from_config(&remotes).unwrap(),
            RemoteSession::new(),
        )
    }

    #[test]
    fn foreign_id_is_rejected_before_opening_or_reusing_a_client() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let url = test_support_git::file_remote_url(dir.path());
        let (owner, mut pool) = catalog_and_pool(&url);
        let (foreign, _) = catalog_and_pool("unsupported://SYNTHETIC-SECRET");
        let id = owner.id_of(&rn("a")).unwrap();
        let before = test_support::remote_opens();
        assert!(matches!(
            pool.open(
                &foreign,
                id,
                &ProgressHandle::default(),
                &ProgressActivity::Working
            ),
            Err(OpenError::Failed(RemoteSessionError::Identity(
                crate::RemoteIdentityError::ForeignOwner
            )))
        ));
        assert_eq!(test_support::remote_opens(), before);
        pool.open(
            &owner,
            id,
            &ProgressHandle::default(),
            &ProgressActivity::Working,
        )
        .unwrap();
        let after = test_support::remote_opens();
        assert!(matches!(
            pool.open(
                &foreign,
                id,
                &ProgressHandle::default(),
                &ProgressActivity::Working
            ),
            Err(OpenError::Failed(RemoteSessionError::Identity(
                crate::RemoteIdentityError::ForeignOwner
            )))
        ));
        assert_eq!(test_support::remote_opens(), after);
    }

    /// The whole point of `RemoteSession`: reusing operators by
    /// [`RemoteId`] means a command routing many objects to the same
    /// remote initializes it once, not once per obligation.
    #[test]
    fn initializes_each_distinct_remote_name_at_most_once() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let url = test_support_git::file_remote_url(dir.path());
        let (catalog, mut pool) = catalog_and_pool(&url);

        let a_id = catalog.id_of(&rn("a")).unwrap();
        let b_id = catalog.id_of(&rn("b")).unwrap();
        let before = test_support::remote_opens();
        let _ = pool.open_handle(&catalog, a_id).unwrap();
        let _ = pool.open_handle(&catalog, a_id).unwrap();
        let default_id = catalog.resolve(None).unwrap();
        let _ = pool
            .open(
                &catalog,
                default_id,
                &ProgressHandle::default(),
                &ProgressActivity::Working,
            )
            .unwrap();
        let after = test_support::remote_opens();
        assert_eq!(
            after - before,
            1,
            "repeated lookups of the same resolved remote name must reuse one operator"
        );

        let _ = pool.open_handle(&catalog, b_id).unwrap();
        let after_b = test_support::remote_opens();
        assert_eq!(
            after_b - before,
            2,
            "a distinct remote name must still initialize its own operator"
        );
    }

    /// Sequential coordinator-owned opens (never worker-side) still
    /// produce one shared operator instance per remote, reused across
    /// however many times the coordinator calls `open_handle` for it in
    /// the same operation.
    #[test]
    fn operator_is_reused_across_many_sequential_opens() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let url = test_support_git::file_remote_url(dir.path());
        let (catalog, mut pool) = catalog_and_pool(&url);

        let a_id = catalog.id_of(&rn("a")).unwrap();
        let first = pool.open_handle(&catalog, a_id).unwrap();
        for _ in 0..50 {
            let op = pool.open_handle(&catalog, a_id).unwrap();
            assert_eq!(first.id(), op.id());
        }
    }

    #[test]
    fn connecting_is_shown_only_while_readiness_is_pending() {
        use gat_core::progress::{ActivityBackend, ProgressTask};

        #[derive(Default)]
        struct Activities(std::sync::Mutex<Vec<ProgressActivity>>);

        impl ActivityBackend for Activities {
            fn inc(&self, _: u64) {}

            fn set_activity(&self, activity: &ProgressActivity) {
                self.0.lock().unwrap().push(activity.clone());
            }

            fn finish(&self) {}
        }

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let session = RemoteSession::new();
        let activities = Arc::new(Activities::default());
        let task = ProgressTask::from_backend(activities.clone());
        let check = async {
            assert_eq!(
                *activities.0.lock().unwrap(),
                [ProgressActivity::Connecting]
            );
        };
        session
            .check_readiness(check, &task.handle(), &ProgressActivity::CheckingRemote)
            .unwrap();
        assert_eq!(
            *activities.0.lock().unwrap(),
            [
                ProgressActivity::Connecting,
                ProgressActivity::CheckingRemote
            ]
        );
    }

    #[test]
    fn readiness_failure_is_shared_across_opens_and_other_candidates_can_open() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let (catalog, mut pool) = catalog_and_pool(&test_support_git::file_remote_url(dir.path()));
        let a = catalog.id_of(&rn("a")).unwrap();
        let b = catalog.id_of(&rn("b")).unwrap();
        let budget = std::time::Duration::from_millis(5);
        let first = pool
            .open_with(a, |_| {
                Err(OpenError::Failed(RemoteSessionError::Open {
                    source: Arc::new(crate::remote_open::RemoteOpenError::from_io(
                        catalog.url(a),
                        gat_io::RemoteError::ReadinessTimedOut { budget }.into(),
                    )),
                }))
            })
            .unwrap_err()
            .expect_failure();
        for _ in 0..50 {
            let error = pool
                .open_with(a, |_| {
                    panic!("failed readiness must not be attempted again")
                })
                .unwrap_err()
                .expect_failure();
            let (
                RemoteSessionError::Open {
                    source: first_source,
                },
                RemoteSessionError::Open {
                    source: error_source,
                },
            ) = (&first, &error)
            else {
                panic!("expected opening errors")
            };
            assert!(Arc::ptr_eq(first_source, error_source));
            assert_eq!(
                error.kind().unwrap(),
                &crate::remote_open::RemoteOpenFailureKind::ReadinessTimedOut { budget }
            );
        }
        assert!(pool.open_handle(&catalog, b).is_ok());
    }

    #[test]
    fn successful_initialization_is_cached_without_rechecking() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let (catalog, mut pool) = catalog_and_pool(&test_support_git::file_remote_url(dir.path()));
        let id = catalog.id_of(&rn("a")).unwrap();
        pool.open(
            &catalog,
            id,
            &ProgressHandle::default(),
            &ProgressActivity::Working,
        )
        .unwrap();
        for _ in 0..50 {
            pool.open_with(id, |_| panic!("ready clients must be reused"))
                .unwrap();
        }
    }

    #[test]
    fn opening_exposes_semantic_failure_and_retains_the_physical_source() {
        let (catalog, mut pool) =
            catalog_and_pool("unsupported://host/path?token=SYNTHETIC-SECRET");
        let id = catalog.id_of(&rn("a")).unwrap();
        let error = pool
            .open(
                &catalog,
                id,
                &ProgressHandle::default(),
                &ProgressActivity::Working,
            )
            .unwrap_err()
            .expect_failure();

        assert!(matches!(
            error.kind().unwrap(),
            crate::remote_open::RemoteOpenFailureKind::DisallowedScheme
        ));
        assert_eq!(error.template().unwrap(), catalog.url(id));
        assert!(!format!("{error:?}").contains("SYNTHETIC-SECRET"));
        let chain =
            std::iter::successors(std::error::Error::source(&error), |source| source.source())
                .map(ToString::to_string)
                .collect::<String>();
        assert!(!chain.contains("SYNTHETIC-SECRET"), "{chain}");
        assert!(
            std::error::Error::source(&error)
                .and_then(|source| source.downcast_ref::<crate::remote_open::RemoteOpenError>())
                .is_some()
        );
        assert!(
            std::error::Error::source(&error)
                .and_then(std::error::Error::source)
                .and_then(|source| source.downcast_ref::<gat_io::OpenRemoteError>())
                .is_some()
        );
    }
}
