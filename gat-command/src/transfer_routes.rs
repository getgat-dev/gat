//! Resolve transfer destinations within one operation's catalog and policy.

use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::name::RemoteName;
use gat_engine::{EffectivePathPolicy, RemoteCatalog, ResolvedRemote, UnknownRemoteOverrideError};

/// No explicit remote, route, or default remote applies to a transferred path.
#[derive(Debug, thiserror::Error)]
#[error("no remote configured for `{path}`")]
pub struct MissingRemoteConfigError {
    pub path: GatPath,
}

pub(crate) struct TransferRoutes<'a> {
    remote_override: Option<&'a RemoteName>,
    resolved_override: Option<ResolvedRemote>,
}

impl<'a> TransferRoutes<'a> {
    pub(crate) const fn new(remote_override: Option<&'a RemoteName>) -> Self {
        Self {
            remote_override,
            resolved_override: None,
        }
    }

    /// Resolves the destination for `path` in the calling command's error type.
    pub(crate) fn resolve<E>(
        &mut self,
        policy: &EffectivePathPolicy,
        catalog: &RemoteCatalog,
        path: GatPathRef<'_>,
    ) -> Result<ResolvedRemote, E>
    where
        E: From<UnknownRemoteOverrideError> + From<MissingRemoteConfigError>,
    {
        if let Some(remote) = self.resolved_override {
            return Ok(remote);
        }
        // Resolve an override on first use to retain the calling command's
        // validation order for empty selections and per-path failures.
        let remote = policy
            .resolved_remote_for_path(catalog, self.remote_override, path)?
            .ok_or_else(|| MissingRemoteConfigError {
                path: path.to_owned(),
            })?;
        if self.remote_override.is_some() {
            self.resolved_override = Some(remote);
        }
        Ok(remote)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RepairError;
    use gat_core::config::{Config, RemoteConfig, RouteConfig};

    fn resolve(
        routes: &mut TransferRoutes<'_>,
        policy: &EffectivePathPolicy,
        catalog: &RemoteCatalog,
        path: &GatPath,
    ) -> Result<ResolvedRemote, RepairError> {
        routes.resolve(policy, catalog, path.as_borrowed())
    }

    #[test]
    fn an_explicit_override_is_resolved_once_and_configured_routes_still_follow_each_path() {
        let origin = RemoteName::from("origin");
        let alternate = RemoteName::from("alternate");
        let mut config = Config::default();
        config.remotes.default = Some(origin.clone());
        for name in [&origin, &alternate] {
            // hygiene-ok: synthetic URL used only to build an in-memory catalog; never dialed.
            config.remotes.by_name.insert(
                name.clone(),
                RemoteConfig::from("s3://bucket/models".to_string()),
            );
        }
        config.routes.by_name.insert(
            "models".into(),
            RouteConfig {
                path: GatPath::parse_canonical("models").unwrap(),
                remote: alternate.clone(),
            },
        );
        let catalog = RemoteCatalog::from_config(&config.remotes).unwrap();
        let policy = EffectivePathPolicy::from_config(&config, &catalog).unwrap();
        let paths =
            ["models/a.bin", "other/b.bin"].map(|path| GatPath::parse_canonical(path).unwrap());

        let before = gat_engine::test_support::remote_route_resolutions();
        let mut routes = TransferRoutes::new(Some(&origin));
        for path in &paths {
            let resolved = resolve(&mut routes, &policy, &catalog, path).unwrap();
            assert_eq!(catalog.remote_name(resolved.id()).unwrap(), origin);
            assert_eq!(policy.route_name(&resolved).unwrap(), None);
        }
        assert_eq!(
            gat_engine::test_support::remote_route_resolutions() - before,
            1
        );

        let mut routes = TransferRoutes::new(None);
        for (path, expected) in paths.iter().zip([alternate, origin]) {
            let resolved = resolve(&mut routes, &policy, &catalog, path).unwrap();
            assert_eq!(catalog.remote_name(resolved.id()).unwrap(), expected);
        }
    }

    #[test]
    fn a_path_without_an_override_route_or_default_is_a_missing_remote() {
        let mut config = Config::default();
        // hygiene-ok: synthetic URL used only to build an in-memory catalog; never dialed.
        config.remotes.by_name.insert(
            RemoteName::from("origin"),
            RemoteConfig::from("s3://bucket/models".to_string()),
        );
        let catalog = RemoteCatalog::from_config(&config.remotes).unwrap();
        let policy = EffectivePathPolicy::from_config(&config, &catalog).unwrap();
        let path = GatPath::parse_canonical("data/a.bin").unwrap();

        let error = resolve(&mut TransferRoutes::new(None), &policy, &catalog, &path).unwrap_err();
        assert!(matches!(
            error,
            RepairError::MissingRemoteConfig(MissingRemoteConfigError { path: missing })
                if missing == path
        ));
    }
}
