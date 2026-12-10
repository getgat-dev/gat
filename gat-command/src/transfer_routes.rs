//! Resolve transfer destinations within one operation's catalog and policy.

use gat_core::{lexical_path::GatPath, name::RemoteName};
use gat_engine::{EffectivePathPolicy, RemoteCatalog, ResolvedRemote, UnknownRemoteOverrideError};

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

    pub(crate) fn resolve(
        &mut self,
        policy: &EffectivePathPolicy,
        catalog: &RemoteCatalog,
        path: &GatPath,
    ) -> Result<Option<ResolvedRemote>, UnknownRemoteOverrideError> {
        if self.resolved_override.is_some() {
            return Ok(self.resolved_override);
        }
        // Resolve an override on first use to retain the calling command's
        // validation order for empty selections and per-path failures.
        let remote = policy.resolved_remote_for_path(catalog, self.remote_override, path)?;
        if self.remote_override.is_some() {
            self.resolved_override = remote;
        }
        Ok(remote)
    }
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;
    use gat_core::config::{Config, RemoteConfig, RouteConfig};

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
            let resolved = routes.resolve(&policy, &catalog, path).unwrap().unwrap();
            assert_eq!(catalog.remote_name(resolved.id()).unwrap(), origin);
            assert_eq!(policy.route_name(&resolved).unwrap(), None);
        }
        assert_eq!(
            gat_engine::test_support::remote_route_resolutions() - before,
            1
        );

        let mut routes = TransferRoutes::new(None);
        for (path, expected) in paths.iter().zip([alternate, origin]) {
            let resolved = routes.resolve(&policy, &catalog, path).unwrap().unwrap();
            assert_eq!(catalog.remote_name(resolved.id()).unwrap(), expected);
        }
    }
}
