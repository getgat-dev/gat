//! Compiled, indexed, operation-scoped path policy.
//!
//! Mount ownership and path-based remote routing are both derived once from
//! a [`Config`] snapshot and resolved cheaply via `PathPrefixMap`, so a
//! per-row lookup in a large operation is a bounded, indexed probe instead
//! of a linear scan over every configured mount/route.

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static POLICY_COMPILATIONS: Cell<usize> = const { Cell::new(0) };
        static REMOTE_ROUTE_RESOLUTIONS: Cell<usize> = const { Cell::new(0) };
    }

    /// One [`super::EffectivePathPolicy::from_config`] compilation. A
    /// well-behaved operation observes exactly one per `Operation`.
    pub fn record_policy_compilation() {
        POLICY_COMPILATIONS.with(|c| c.set(c.get() + 1));
    }

    /// One [`super::EffectivePathPolicy::resolved_remote_for_path`] call --
    /// a pure, side-effect-free policy lookup, never an I/O operation or a
    /// remote-operator initialization.
    pub fn record_remote_route_resolution() {
        REMOTE_ROUTE_RESOLUTIONS.with(|c| c.set(c.get() + 1));
    }

    pub fn policy_compilations() -> usize {
        POLICY_COMPILATIONS.with(Cell::get)
    }

    pub fn remote_route_resolutions() -> usize {
        REMOTE_ROUTE_RESOLUTIONS.with(Cell::get)
    }
}

use super::remote_catalog::{RemoteCatalog, RemoteId};
use gat_core::config::{Config, MountOwner};
use gat_core::lexical_path::{GatPath, GatPathRef};
use gat_core::lock::validated::exceeds_directory_upper_bound;
use std::collections::HashMap;

type Result<T> = std::result::Result<T, PathPolicyError>;

/// Failures validating ownership/routing and resolving configured remotes
/// while compiling an [`EffectivePathPolicy`].
#[derive(Debug, thiserror::Error)]
pub enum PathPolicyError {
    #[error(transparent)]
    Config(#[from] gat_core::config::ConfigError),
    #[error(transparent)]
    Identity(#[from] super::remote_catalog::RemoteIdentityError),
    /// A configured route names a remote that isn't in `remotes.by_name`.
    #[error(
        "route `{route_name}` (`{route_path}`) names remote `{remote}`, which is not configured"
    )]
    UnknownRouteRemote {
        route_name: String,
        route_path: String,
        remote: String,
    },
}

/// An explicit CLI `--remote` override (or `--remote` on a route-derived
/// command) named a remote absent from the configured catalog. Kept as its
/// own structured error rather than an
/// opaque `.with_context()` string -- so the invalid name is a queryable
/// field, not text buried in a message.
#[derive(Debug, thiserror::Error)]
#[error("remote `{name}` is not configured")]
pub struct UnknownRemoteOverrideError {
    pub name: String,
}

/// An indexed, segment-aware, most-specific-prefix map keyed by
/// `gat.lock`-style root-relative, `/`-separated path prefixes.
///
/// Lookups walk the query path's own ancestor prefixes (from most-specific to
/// least) and probe an exact-match index, so a single lookup performs at most
/// `path.depth()` comparisons regardless of how many prefixes are configured.
/// This is the key difference from a linear `find`/`filter` over every
/// configured mount or route.
struct PathPrefixMap<T> {
    entries: HashMap<GatPath, T>,
}

impl<T> PathPrefixMap<T> {
    const fn from_entries(entries: HashMap<GatPath, T>) -> Self {
        Self { entries }
    }

    /// The most-specific (longest) configured prefix that is equal to, or a
    /// segment-wise ancestor of, `path`, together with its value. `None` when
    /// no configured prefix matches.
    fn longest_prefix(&self, path: GatPathRef<'_>) -> Option<(&GatPath, &T)> {
        if self.entries.is_empty() {
            return None;
        }
        for prefix in path.ancestors() {
            if let Some((key, value)) = self.entries.get_key_value(prefix.as_str()) {
                return Some((key, value));
            }
        }
        None
    }
}

/// Indexed mount ownership derived once from an effective configuration.
/// Lookups probe only the query path's ancestors, independent of mount count.
/// This can be used by read-only reports without compiling remote routing.
pub struct MountOwnership {
    mounts: PathPrefixMap<gat_core::name::MountName>,
}

/// A write must also leave every directory leading to a mount available.
/// Only writers need the targets in path order.
pub struct MountFileOwnership<'a> {
    ownership: &'a MountOwnership,
    targets: Vec<MountOwner<'a>>,
}

impl MountFileOwnership<'_> {
    /// A mount owning this file or requiring it to be a directory.
    #[must_use]
    pub fn conflict_for_file(&self, path: &GatPath) -> Option<MountOwner<'_>> {
        self.ownership.owner_for_path(path).or_else(|| {
            // The last target before `a0` is under `a/` if any target is.
            // A punctuation sibling such as `a-` sorts before that range.
            let end = self.targets.partition_point(|owner| {
                !exceeds_directory_upper_bound(owner.target.as_str(), path.as_str())
            });
            self.targets[..end]
                .last()
                .copied()
                .filter(|owner| owner.target.is_or_under(path))
        })
    }

    /// Whether recursive discovery could return an owned or blocking file.
    #[must_use]
    pub fn overlaps_selection(
        &self,
        directory: Option<&GatPath>,
        glob: Option<&gat_core::globs::GatGlobPattern>,
    ) -> bool {
        let Some(glob) = glob else {
            return directory.map_or(!self.targets.is_empty(), |dir| {
                self.conflict_for_file(dir).is_some()
            });
        };
        if directory.is_some_and(|path| self.ownership.owner_for_path(path).is_some()) {
            return true;
        }
        self.targets.iter().any(|owner| {
            let target = owner.target;
            directory.is_none_or(|dir| target.is_or_under(dir))
                && (glob.can_match_descendant(target.as_str())
                    || target.ancestors().any(|path| glob.matches(path.as_str())))
        })
    }
}

impl MountOwnership {
    /// Validate effective mount targets and compile indexed ownership.
    pub fn new(mounts: &gat_core::config::MountsConfig) -> Result<Self> {
        mounts.validate_effective()?;
        Ok(Self {
            mounts: PathPrefixMap::from_entries(
                mounts
                    .by_name
                    .iter()
                    .map(|(name, mount)| (mount.target.clone(), name.clone()))
                    .collect(),
            ),
        })
    }

    /// The mount containing or equal to this path, or none for root ownership.
    #[must_use]
    pub fn owner_for_path<'p>(&self, path: impl Into<GatPathRef<'p>>) -> Option<MountOwner<'_>> {
        self.mounts
            .longest_prefix(path.into())
            .map(|(target, name)| MountOwner { name, target })
    }

    /// Borrow the configured targets for repeated write checks without
    /// copying their names or indexing every parent directory.
    #[must_use]
    pub fn for_file_writes(&self) -> MountFileOwnership<'_> {
        let mut targets: Vec<_> = self
            .mounts
            .entries
            .iter()
            .map(|(target, name)| MountOwner { target, name })
            .collect();
        targets.sort_unstable_by_key(|owner| owner.target);
        MountFileOwnership {
            ownership: self,
            targets,
        }
    }

    /// A move into an otherwise root-owned directory only needs projected
    /// file checks if a mount is nested there.
    #[must_use]
    pub fn has_target_under(&self, directory: &GatPath) -> bool {
        self.mounts
            .entries
            .keys()
            .any(|target| target.is_or_under(directory))
    }
}

/// Mount ownership and path-based remote routing for one operation. The two
/// are independent: ownership decides who may change a path, routing decides
/// where its object is stored.
pub struct EffectivePathPolicy {
    route_identities: super::remote_catalog::IdentityRange,
    mounts: MountOwnership,
    /// Keyed by route path.
    routes: PathPrefixMap<CompiledRoute>,
    /// Every configured route, in [`RouteId`] order, for diagnostics.
    route_descriptors: Vec<TransferRoute>,
    default_remote_id: Option<RemoteId>,
}

/// Identifies a route within the [`EffectivePathPolicy`] that assigned it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct RouteId(usize);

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
    pub path: GatPath,
}

/// What a path under a route resolves to.
struct CompiledRoute {
    id: RouteId,
    remote_id: RemoteId,
}

/// The remote a path's object resolves to, and the route that selected it.
/// There is no route for an explicit `--remote` or the default remote.
/// [`EffectivePathPolicy::route`] names the route.
///
/// `id` is always backed by the catalog: `RemoteCatalog::from_config` rejects
/// an unknown `remotes.default`, `EffectivePathPolicy::from_config` a route
/// naming an unknown remote, and [`Self::for_override`] an unknown `--remote`.
///
/// Only routing policy can pair a remote with its selecting route:
///
/// ```compile_fail
/// use gat_engine::{RemoteId, ResolvedRemote};
/// fn forge(id: RemoteId) -> ResolvedRemote {
///     ResolvedRemote { id, route: None }
/// }
/// ```
///
/// ```compile_fail
/// use gat_engine::ResolvedRemote;
/// fn rewrite(mut remote: ResolvedRemote) {
///     remote.route = None;
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedRemote {
    id: RemoteId,
    route: Option<RouteId>,
}

impl ResolvedRemote {
    /// The configured remote selected by routing policy.
    #[must_use]
    #[inline]
    pub const fn id(&self) -> RemoteId {
        self.id
    }

    #[cfg(test)]
    pub(crate) const fn for_test(id: RemoteId) -> Self {
        Self::from_compiled(id, None)
    }

    /// The remote an explicit `--remote` names, which applies to every path
    /// ahead of routes and the default.
    ///
    /// # Errors
    ///
    /// Fails if `name` is not a configured remote.
    pub fn for_override(
        catalog: &RemoteCatalog,
        name: &gat_core::name::RemoteName,
    ) -> std::result::Result<Self, UnknownRemoteOverrideError> {
        Ok(Self::from_compiled(catalog.override_id(name)?, None))
    }

    const fn from_compiled(remote_id: RemoteId, route: Option<RouteId>) -> Self {
        Self {
            id: remote_id,
            route,
        }
    }
}

impl EffectivePathPolicy {
    /// Compile `config`, resolving every route's remote name in `catalog`.
    ///
    /// # Errors
    ///
    /// Fails on invalid routes or mounts, or on a route naming a remote that
    /// is not configured.
    pub fn from_config(config: &Config, catalog: &RemoteCatalog) -> Result<Self> {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_policy_compilation();
        config.routes.validate_effective()?;
        let route_identities =
            super::remote_catalog::IdentityRange::allocate(config.routes.by_name.len())?;
        let mounts = MountOwnership::new(&config.mounts)?;
        let mut routes = HashMap::with_capacity(config.routes.by_name.len());
        let mut route_descriptors = Vec::with_capacity(config.routes.by_name.len());
        for (name, route) in &config.routes.by_name {
            let remote_id = catalog.id_of(&route.remote).ok_or_else(|| {
                PathPolicyError::UnknownRouteRemote {
                    route_name: name.to_string(),
                    route_path: route.path.to_string(),
                    remote: route.remote.to_string(),
                }
            })?;
            let id = RouteId(route_identities.id(route_descriptors.len()));
            route_descriptors.push(TransferRoute {
                name: name.clone(),
                path: route.path.clone(),
            });
            routes.insert(route.path.clone(), CompiledRoute { id, remote_id });
        }
        Ok(Self {
            route_identities,
            mounts,
            routes: PathPrefixMap::from_entries(routes),
            route_descriptors,
            default_remote_id: catalog.default_id(),
        })
    }

    /// The route that selected `remote`, if any.
    ///
    /// # Errors
    ///
    /// Fails if another policy resolved `remote`, even where both name the
    /// route alike.
    pub fn route(
        &self,
        remote: &ResolvedRemote,
    ) -> std::result::Result<Option<&TransferRoute>, super::remote_catalog::RemoteIdentityError>
    {
        remote
            .route
            .map(|id| {
                let index = self.route_identities.index(id.0)?;
                Ok(&self.route_descriptors[index])
            })
            .transpose()
    }

    pub(crate) fn validate_remote(
        &self,
        remote: &ResolvedRemote,
    ) -> std::result::Result<(), super::remote_catalog::RemoteIdentityError> {
        self.route(remote).map(drop)
    }

    /// The mount that owns `path` (equal to, or nested beneath, its target),
    /// if any. `None` means `path` is root-owned. Mount targets never overlap
    /// (enforced by `MountsConfig::check_target`), so the most-specific match
    /// is the only match.
    #[must_use]
    pub fn owner_for_path<'p>(&self, path: impl Into<GatPathRef<'p>>) -> Option<MountOwner<'_>> {
        self.mounts.owner_for_path(path)
    }

    /// The configured remote for `path`: the most specific route's, else the
    /// repository default, which carries no route. `None` means neither
    /// applies. An explicit `--remote` bypasses this; see
    /// [`ResolvedRemote::for_override`].
    #[must_use]
    pub fn resolved_remote_for_path<'p>(
        &self,
        path: impl Into<GatPathRef<'p>>,
    ) -> Option<ResolvedRemote> {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_remote_route_resolution();
        match self.routes.longest_prefix(path.into()) {
            Some((_, compiled)) => Some(ResolvedRemote::from_compiled(
                compiled.remote_id,
                Some(compiled.id),
            )),
            None => self
                .default_remote_id
                .map(|id| ResolvedRemote::from_compiled(id, None)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::config::{MountConfig, MountsConfig, RemotesConfig, RouteConfig, RoutesConfig};
    use gat_core::name::{MountName, RemoteName, RouteName};
    use std::collections::BTreeMap;

    fn gp(path: &str) -> gat_core::lexical_path::GatPath {
        gat_core::lexical_path::GatPath::parse_canonical(path).unwrap()
    }

    fn rn(name: &str) -> RemoteName {
        RemoteName::from_string(name.to_string())
    }

    fn mount(target: &str) -> MountConfig {
        MountConfig {
            url: "https://example.invalid/repo.git".to_string().into(),
            target: gp(target),
            path: gat_core::lexical_path::GatSubpath::Root,
            rev: None,
            rev_lock: None,
            include: Vec::new(),
            exclude: Vec::new(),
        }
    }

    /// Builds a policy and its backing [`RemoteCatalog`] together from one
    /// consistent config, so `remotes.by_name` always contains every
    /// remote a configured route or the default names.
    fn policy_with_routes(
        routes: &[(&str, &str)],
        default: Option<&str>,
    ) -> (EffectivePathPolicy, RemoteCatalog) {
        let by_name: BTreeMap<RemoteName, gat_core::endpoint::RemoteUrlTemplate> = routes
            .iter()
            .map(|(_, r)| *r)
            .chain(default)
            .map(|name| {
                (
                    RemoteName::from_string(name.to_string()),
                    gat_core::endpoint::RemoteUrlTemplate::from_string(format!(
                        "file:///tmp/{name}"
                    )),
                )
            })
            .collect();
        let cfg = Config {
            routes: RoutesConfig {
                by_name: routes
                    .iter()
                    .map(|(p, r)| {
                        (
                            RouteName::from_string(p.to_string()),
                            RouteConfig {
                                path: gp(p),
                                remote: RemoteName::from_string(r.to_string()),
                            },
                        )
                    })
                    .collect(),
            },
            remotes: RemotesConfig {
                by_name: by_name
                    .into_iter()
                    .map(|(name, url)| (name, url.into()))
                    .collect(),
                default: default.map(|d| RemoteName::from_string(d.to_string())),
            },
            ..Config::default()
        };
        let catalog = RemoteCatalog::from_config(&cfg.remotes).unwrap();
        let policy = EffectivePathPolicy::from_config(&cfg, &catalog).unwrap();
        (policy, catalog)
    }

    #[test]
    fn route_names_reject_another_policy_even_with_the_same_catalog() {
        let (first, catalog) = policy_with_routes(&[("data", "bulk")], None);
        let remote = first.resolved_remote_for_path(&gp("data/file")).unwrap();
        let mut config = Config::default();
        config.routes.by_name.insert(
            RouteName::from("another-route"),
            RouteConfig {
                path: gp("data"),
                remote: rn("bulk"),
            },
        );
        let second = EffectivePathPolicy::from_config(&config, &catalog).unwrap();
        assert_eq!(
            second.route(&remote),
            Err(super::super::remote_catalog::RemoteIdentityError::ForeignOwner)
        );
        assert_eq!(first.route(&remote).unwrap().unwrap().name.as_str(), "data");
    }

    #[test]
    fn remote_for_path_prefers_the_most_specific_route_then_the_default() {
        let (policy, catalog) = policy_with_routes(
            &[
                ("vendor", "bulk"),
                ("vendor/models", "models"),
                ("vendor/models/private", "secure"),
            ],
            Some("origin"),
        );
        let remote = |path| {
            policy
                .resolved_remote_for_path(&gp(path))
                .map(|r| catalog.name(r.id).to_string())
        };

        assert_eq!(
            remote("vendor/models/private/a.bin"),
            Some("secure".to_string())
        );
        assert_eq!(
            remote("vendor/models/public/a.bin"),
            Some("models".to_string())
        );
        assert_eq!(remote("vendor/other/a.bin"), Some("bulk".to_string()));
        assert_eq!(remote("other/a.bin"), Some("origin".to_string()));

        let (no_default, _) = policy_with_routes(&[("vendor", "bulk")], None);
        assert_eq!(
            no_default.resolved_remote_for_path(&gp("other/a.bin")),
            None
        );
    }

    /// `ResolvedRemote::id` is mandatory and derived from the same catalog
    /// lookup that produced `name`, not an independent authority -- so it
    /// always matches `catalog.id_of(name)` for a genuinely configured
    /// name. A configured route/default cannot name a remote absent
    /// from the catalog at all (`RemoteCatalog::from_config` rejects that
    /// at construction).
    #[test]
    fn resolved_remote_id_matches_the_catalog_lookup_for_the_same_name() {
        let (policy, catalog) = policy_with_routes(&[("vendor", "bulk")], Some("origin"));

        let routed = policy
            .resolved_remote_for_path(&gp("vendor/a.bin"))
            .unwrap();
        assert_eq!(routed.id, catalog.id_of(&rn("bulk")).unwrap());
        assert_eq!(&*catalog.name(routed.id), "bulk");
        let route = policy.route(&routed).unwrap().unwrap();
        assert_eq!(
            (&route.name, &route.path),
            (&"vendor".into(), &gp("vendor"))
        );

        let defaulted = policy.resolved_remote_for_path(&gp("other/a.bin")).unwrap();
        assert_eq!(defaulted.id, catalog.id_of(&rn("origin")).unwrap());
        assert_eq!(policy.route(&defaulted).unwrap(), None);

        let overridden = ResolvedRemote::for_override(&catalog, &rn("origin")).unwrap();
        assert_eq!(overridden.id, defaulted.id);
        assert_eq!(policy.route(&overridden).unwrap(), None);
    }

    /// An explicit `--remote` override naming a
    /// remote absent from the catalog must propagate as an error at the
    /// policy boundary -- not manufacture a `ResolvedRemote` whose `id` has
    /// no backing catalog entry and defer failure to operator opening.
    #[test]
    fn an_unconfigured_explicit_override_is_rejected() {
        let (_, catalog) = policy_with_routes(&[("vendor", "bulk")], Some("origin"));

        let err = ResolvedRemote::for_override(&catalog, &rn("removed")).unwrap_err();
        assert!(err.to_string().contains("removed"));
    }

    #[test]
    fn routing_compilation_rejects_duplicate_paths_instead_of_overwriting() {
        for remotes in [["first", "second"], ["second", "first"]] {
            let mut config = Config::default();
            for (name, remote) in ["aaa", "zzz"].into_iter().zip(remotes) {
                config.remotes.by_name.insert(
                    rn(remote),
                    gat_core::endpoint::RemoteUrlTemplate::from_string(format!(
                        "file:///tmp/{remote}"
                    ))
                    .into(),
                );
                config.routes.by_name.insert(
                    RouteName::from(name),
                    RouteConfig {
                        path: gp("data"),
                        remote: rn(remote),
                    },
                );
            }
            let catalog = RemoteCatalog::from_config(&config.remotes).unwrap();
            assert!(matches!(
                EffectivePathPolicy::from_config(&config, &catalog),
                Err(PathPolicyError::Config(gat_core::config::ConfigError::RouteConflict {
                    first_name,
                    second_name,
                    path,
                })) if first_name == "aaa" && second_name == "zzz" && path == "data"
            ));
        }
    }

    #[test]
    fn routing_compilation_rejects_reserved_names_before_resolving_remotes() {
        let mut config = Config::default();
        config.routes.by_name.insert(
            RouteName::from(gat_core::config::RESERVED_DEFAULT_ROUTE_NAME),
            RouteConfig {
                path: gp("data"),
                remote: rn("missing"),
            },
        );
        let catalog = RemoteCatalog::from_config(&config.remotes).unwrap();
        assert!(matches!(
            EffectivePathPolicy::from_config(&config, &catalog),
            Err(PathPolicyError::Config(
                gat_core::config::ConfigError::ReservedRouteName
            ))
        ));
    }

    #[test]
    fn ownership_compilation_rejects_overlapping_raw_configuration() {
        for targets in [
            ["data", "data/nested"],
            ["data/nested", "data"],
            ["data", "data"],
        ] {
            let mounts = MountsConfig {
                by_name: [
                    (gat_core::name::MountName::from("aaa"), mount(targets[0])),
                    (gat_core::name::MountName::from("zzz"), mount(targets[1])),
                ]
                .into_iter()
                .collect(),
            };
            assert!(matches!(
                MountOwnership::new(&mounts),
                Err(PathPolicyError::Config(_))
            ));
            let config = Config {
                mounts,
                ..Config::default()
            };
            let catalog = RemoteCatalog::from_config(&config.remotes).unwrap();
            assert!(matches!(
                EffectivePathPolicy::from_config(&config, &catalog),
                Err(PathPolicyError::Config(_))
            ));
        }
    }

    #[test]
    fn owner_for_path_reports_the_owning_mount_name_and_target() {
        let cfg = Config {
            mounts: MountsConfig {
                by_name: BTreeMap::from([
                    (
                        MountName::from_string("weights".to_string()),
                        mount("vendor/models"),
                    ),
                    (
                        MountName::from_string("data".to_string()),
                        mount("datasets"),
                    ),
                ]),
            },
            ..Config::default()
        };
        let catalog = RemoteCatalog::from_config(&cfg.remotes).unwrap();
        let policy = EffectivePathPolicy::from_config(&cfg, &catalog).unwrap();

        let owner = policy
            .owner_for_path(&gp("vendor/models/weights.bin"))
            .unwrap();
        assert_eq!(owner.name, "weights");
        assert_eq!(owner.target, "vendor/models");
        assert_eq!(policy.owner_for_path(&gp("vendor/other/a.bin")), None);
        assert!(policy.owner_for_path(&gp("vendor/models")).is_some());
        // Segment-aware: `vendor/models2` is not within `vendor/models`.
        assert_eq!(policy.owner_for_path(&gp("vendor/models2/a.bin")), None);
    }

    #[test]
    fn file_writes_reserve_mount_parents_without_claiming_siblings() {
        let mounts = MountsConfig {
            by_name: BTreeMap::from([
                ("before".into(), mount("a-")),
                ("nested".into(), mount("a/b/c")),
                ("after".into(), mount("a0")),
            ]),
        };
        let ownership = MountOwnership::new(&mounts).unwrap();
        let files = ownership.for_file_writes();
        for path in ["a", "a/b", "a/b/c", "a/b/c/file"] {
            assert_eq!(files.conflict_for_file(&gp(path)).unwrap().name, "nested");
        }
        for path in ["a.", "a/b-", "a/b/c0", "a/local"] {
            assert!(files.conflict_for_file(&gp(path)).is_none());
        }
        assert!(ownership.owner_for_path(&gp("a")).is_none());
    }

    #[test]
    fn indexed_ownership_agrees_with_a_scan_of_every_mount() {
        let mounts: BTreeMap<MountName, MountConfig> = (0..200)
            .map(|i| {
                (
                    MountName::from_string(format!("mount{i}")),
                    mount(&format!("vendor/target-{i}")),
                )
            })
            .collect();
        let cfg = Config {
            mounts: MountsConfig { by_name: mounts },
            ..Config::default()
        };
        let ownership = MountOwnership::new(&cfg.mounts).unwrap();
        for raw in [
            "vendor/target-150",
            "vendor/target-150/weights.bin",
            "vendor/target-1500",
            "vendor",
            "unowned/a/b/c.bin",
        ] {
            let path = gp(raw);
            let owner = ownership.owner_for_path(&path);
            let scanned = cfg
                .mounts
                .by_name
                .iter()
                .find(|(_, mount)| path.is_or_under(&mount.target))
                .map(|(name, mount)| MountOwner {
                    name,
                    target: &mount.target,
                });
            assert_eq!(owner, scanned);
        }
    }
}
