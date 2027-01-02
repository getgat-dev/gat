//! The operation's one mutable runtime `Session`.
//!
//! [`Session`] owns exactly the mutable/lazy runtime services an operation
//! needs, kept deliberately separate from the immutable
//! [`super::operation_config::OperationConfig`]: a lazily opened cache (via [`super::cache_session::CacheSession`]),
//! remote operator reuse ([`super::remote_session::RemoteSession`]), the
//! remote-I/O executor, and typed [`ExecutionLimits`]. It owns no
//! repository, config, or desired-state reference -- those live on
//! [`super::operation_config::OperationConfig`] and
//! [`super::operation::Operation`] and the higher-level desired operation
//! instead.
//!
//! Constructing a session performs no side-effecting resource
//! initialization: no `cache.sqlite3` open, no remote operator creation. Both stay lazy.
//!
//! Cache access takes `&mut self`: the lazily opened `CacheClient` is ordinary owned
//! state, not an `AtomicBool`/`RefCell` interior-mutability convention, so
//! the coordinator thread must hold `&mut Session`/`&mut Operation` to use
//! them.

use super::cache_session::CacheSession;
use super::limits::ExecutionLimits;
use super::remote_session::RemoteSession;

/// The operation's one mutable runtime session:
/// remote operator reuse, the remote-I/O executor, typed execution
/// limits, and the operation's [`CacheSession`].
pub(crate) struct Session {
    pub(crate) remotes: RemoteSession,
    pub(crate) remote_executor: super::remote_executor::RemoteExecutor,
    pub(crate) limits: ExecutionLimits,
    pub(crate) cache: CacheSession,
}

impl Session {
    pub(crate) fn new(repo: &crate::Repository, config: &gat_core::config::Config) -> Self {
        let limits = ExecutionLimits::from_network(config.network.resolve());
        Self::for_repository(repo, config, limits)
    }
    pub(crate) fn for_repository(
        repo: &crate::Repository,
        config: &gat_core::config::Config,
        limits: ExecutionLimits,
    ) -> Self {
        Self::configured(
            limits,
            repo.inputs.templates(),
            config.network.resolve(),
            repo.cancellation.clone(),
        )
    }
    fn configured(
        limits: ExecutionLimits,
        resolver: gat_io::TemplateResolver,
        options: gat_core::settings::NetworkOptions,
        cancellation: crate::TransferCancellation,
    ) -> Self {
        let remote_executor =
            super::remote_executor::RemoteExecutor::with_cancellation(limits.remote, cancellation);
        Self {
            remotes: RemoteSession::with_executor(remote_executor.clone(), resolver, options),
            remote_executor,
            limits,
            cache: CacheSession::default(),
        }
    }
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::with_limits(ExecutionLimits::default())
    }
    #[cfg(test)]
    pub(crate) fn with_limits(limits: ExecutionLimits) -> Self {
        Self::configured(
            limits,
            gat_io::InvocationInputs::from_pairs([] as [(&str, &str); 0])
                .unwrap()
                .templates(),
            gat_core::settings::NetworkOptions::default(),
            crate::TransferCancellation::default(),
        )
    }
}

#[cfg(test)]
mod structural_tests {
    use super::Session;

    /// A shared session reference must not be capturable by a `Send` worker
    /// closure. This does not assert whether an owned session is `Send`.
    #[test]
    fn session_is_not_sync_so_workers_cannot_capture_a_shared_reference() {
        struct Check<T: ?Sized>(std::marker::PhantomData<T>);
        #[allow(dead_code)]
        trait AmbiguousIfSync<A> {
            fn some_item() {}
        }
        impl<T: ?Sized> AmbiguousIfSync<()> for Check<T> {}
        impl<T: ?Sized + Sync> AmbiguousIfSync<u8> for Check<T> {}
        // Resolve at the concrete type: a generic helper without a `T: Sync`
        // bound would select the blanket implementation even for `Sync` types.
        let _ = <Check<Session> as AmbiguousIfSync<_>>::some_item;
    }
}
