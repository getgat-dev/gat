//! One operation's captured configuration.
//!
//! [`OperationConfig`] owns the effective config together with the values
//! compiled from it once. Building one performs no I/O and nothing changes it
//! afterwards. Mutable and lazy services live on `Session` instead.

use super::path_policy::EffectivePathPolicy;
use crate::remote_catalog::RemoteCatalog;
use gat_core::config::Config;

/// Everything compiling an [`OperationConfig`] can fail with.
#[derive(Debug, thiserror::Error)]
pub(crate) enum OperationConfigError {
    #[error(transparent)]
    RemoteCatalog(#[from] crate::remote_catalog::RemoteCatalogError),
    #[error(transparent)]
    PathPolicy(#[from] crate::path_policy::PathPolicyError),
}

type Result<T> = std::result::Result<T, OperationConfigError>;

pub(crate) struct OperationConfig {
    config: Config,
    cache_root: gat_io::CacheRoot,
    policy: EffectivePathPolicy,
    remotes: RemoteCatalog,
}

impl OperationConfig {
    pub(crate) fn compile(repo: &crate::Repository, config: Config) -> Result<Self> {
        let cache_root = repo.resolved_cache_root_from(&config);
        let (remotes, policy) = Self::compile_policy(&config)?;
        Ok(Self {
            config,
            cache_root,
            policy,
            remotes,
        })
    }

    /// Apply the same configuration checks to operations and read-only
    /// previews. The catalog compiles first, so an invalid `remotes.default`
    /// fails here instead of leaving a policy without a default route.
    pub(crate) fn compile_policy(config: &Config) -> Result<(RemoteCatalog, EffectivePathPolicy)> {
        let remotes = RemoteCatalog::from_config(&config.remotes)?;
        let policy = EffectivePathPolicy::from_config(config, &remotes)?;
        Ok((remotes, policy))
    }

    pub(crate) const fn config(&self) -> &Config {
        &self.config
    }

    /// Physical cache location retained for engine-owned services. Command
    /// orchestration uses semantic operation services instead.
    pub(crate) const fn cache_root(&self) -> &gat_io::CacheRoot {
        &self.cache_root
    }

    pub(crate) const fn policy(&self) -> &EffectivePathPolicy {
        &self.policy
    }

    pub(crate) const fn remotes_catalog(&self) -> &RemoteCatalog {
        &self.remotes
    }
}
