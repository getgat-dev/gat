//! Shared scope, lookup and edit rules for named configuration resources.
use std::collections::BTreeMap;

use crate::repository::ConfigurationEdit;
use crate::{ConfigLayers, Repository, RepositoryError};
use gat_core::config::{Config, ConfigScope};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceKind {
    Remote,
    Route,
    Selection,
}

#[derive(Debug, thiserror::Error)]
#[error("resource `{name}` cannot be edited in {requested}; it is defined in {actual}")]
pub struct ResourceScopeError {
    pub kind: ResourceKind,
    pub name: String,
    pub requested: ConfigScope,
    pub actual: ConfigScope,
}

/// A definition stored by name in each scope's `gat.yaml`. The highest scope
/// holding a name wins it whole.
pub(crate) trait NamedResource: Sized {
    type Name: Ord + Clone + AsRef<str>;

    fn entries(config: &Config) -> &BTreeMap<Self::Name, Self>;
}

/// A resource family edited through [`ResourceEdit`]. Each keeps its own error
/// type; the constructors supply its spelling of the shared failures.
pub(super) trait EditableResource: NamedResource {
    const KIND: ResourceKind;
    const RESERVED_NAME: &'static str;
    type Error: From<ResourceScopeError> + From<RepositoryError>;

    fn entries_mut(config: &mut Config) -> &mut BTreeMap<Self::Name, Self>;
    fn reserved(name: Self::Name) -> Self::Error;
    fn already_exists(name: Self::Name) -> Self::Error;
    fn not_found(name: Self::Name) -> Self::Error;
}

/// A family one of whose names each scope can choose as the default.
pub(super) trait DefaultedResource: EditableResource {
    fn chosen(config: &Config) -> Option<&Self::Name>;
    fn choose(config: &mut Config, name: Option<Self::Name>);
    fn default_would_dangle(name: Self::Name, chosen_in: ConfigScope) -> Self::Error;
}

/// The edited layers, with the default they put into effect and its scope.
pub(super) type EffectiveDefault<N> = (ConfigLayers, Option<(N, ConfigScope)>);

fn highest<T>(find: impl Fn(ConfigScope) -> Option<T>) -> Option<(T, ConfigScope)> {
    ConfigScope::ALL
        .into_iter()
        .rev()
        .find_map(|scope| find(scope).map(|value| (value, scope)))
}

fn highest_scope(matches: impl Fn(ConfigScope) -> bool) -> Option<ConfigScope> {
    ConfigScope::ALL.into_iter().rfind(|scope| matches(*scope))
}

/// Resolve a whole definition and its provenance in one borrowed lookup.
pub(crate) fn definition<'a, R: NamedResource>(
    layers: &'a ConfigLayers,
    name: &R::Name,
) -> Option<(&'a R, ConfigScope)> {
    highest(|scope| R::entries(layers.scoped(scope)).get(name))
}

pub(crate) fn defining_scope<R: NamedResource>(
    layers: &ConfigLayers,
    name: &R::Name,
) -> Option<ConfigScope> {
    definition::<R>(layers, name).map(|(_, scope)| scope)
}

/// Index only the requested resource family; definitions remain borrowed.
pub(super) fn definitions<R: NamedResource>(
    layers: &ConfigLayers,
) -> BTreeMap<&R::Name, (&R, ConfigScope)> {
    let mut result = BTreeMap::new();
    for scope in ConfigScope::ALL {
        result.extend(
            R::entries(layers.scoped(scope))
                .iter()
                .map(|(name, value)| (name, (value, scope))),
        );
    }
    result
}

/// The effective default and the scope that chose it. Its definition can be
/// missing after a hand edit.
pub(super) fn chosen_default<R: DefaultedResource>(
    layers: &ConfigLayers,
) -> Option<(&R::Name, ConfigScope)> {
    highest(|scope| R::chosen(layers.scoped(scope)))
}

/// The chosen default, if no scope defines it.
pub(super) fn undefined_default<R: DefaultedResource>(
    layers: &ConfigLayers,
) -> Option<super::UndefinedDefault<R::Name>> {
    chosen_default::<R>(layers)
        .filter(|(name, _)| defining_scope::<R>(layers, name).is_none())
        .map(|(name, chosen_in)| super::UndefinedDefault {
            name: name.clone(),
            chosen_in,
        })
}

/// One edit of a resource family under configuration authority.
///
/// Every edit reports its first problem in the same order: a reserved name, a
/// definition in another scope, invalid contents, then a name that is already
/// taken or missing.
pub(super) struct ResourceEdit<'repo> {
    edit: ConfigurationEdit<'repo>,
    layers: ConfigLayers,
}

impl<'repo> ResourceEdit<'repo> {
    pub(super) fn begin(
        repo: &'repo Repository,
        scope: ConfigScope,
    ) -> Result<Self, RepositoryError> {
        let edit = repo.begin_configuration_edit(scope)?;
        let layers = repo.load_config_layers()?;
        Ok(Self { edit, layers })
    }

    /// Defines a new `name` in the edited scope, where it can replace the definition of
    /// a lower scope but not hide behind that of a higher one.
    pub(super) fn add<R: EditableResource>(
        &self,
        name: &R::Name,
        definition: R,
        check: impl FnOnce(&ConfigLayers) -> Result<(), R::Error>,
    ) -> Result<(), R::Error> {
        if name.as_ref() == R::RESERVED_NAME {
            return Err(R::reserved(name.clone()));
        }
        let scope = self.edit.scope;
        self.check_scope::<R>(name, |actual| actual.precedence() > scope.precedence())?;
        check(&self.layers)?;
        let mut config = self.layers.scoped(scope).clone();
        if R::entries_mut(&mut config)
            .insert(name.clone(), definition)
            .is_some()
        {
            return Err(R::already_exists(name.clone()));
        }
        self.edit.commit(&self.layers, &config)?;
        Ok(())
    }

    /// Applies `change` to the definition in the edited scope. Returns the new
    /// definition and whether it differs from the old one.
    pub(super) fn update<R: EditableResource + Clone>(
        &self,
        name: &R::Name,
        check: impl FnOnce(&ConfigLayers) -> Result<(), R::Error>,
        change: impl FnOnce(&mut R),
    ) -> Result<(R, bool), R::Error> {
        let scope = self.edit.scope;
        self.check_scope::<R>(name, |actual| actual != scope)?;
        check(&self.layers)?;
        let mut config = self.layers.scoped(scope).clone();
        let definition = R::entries_mut(&mut config)
            .get_mut(name)
            .ok_or_else(|| R::not_found(name.clone()))?;
        change(definition);
        let definition = definition.clone();
        let changed = self.edit.commit(&self.layers, &config)?;
        Ok((definition, changed))
    }

    /// Removes the definition in the edited scope and returns the scope whose
    /// definition takes its place, if any.
    pub(super) fn remove<R: EditableResource>(
        &self,
        name: &R::Name,
    ) -> Result<Option<ConfigScope>, R::Error> {
        self.remove_checked::<R>(name, |_| Ok(()))
    }

    /// Like [`Self::remove`], but keeps the last definition of a name that a
    /// scope still chooses as its default.
    pub(super) fn remove_unless_default<R: DefaultedResource>(
        &self,
        name: &R::Name,
    ) -> Result<Option<ConfigScope>, R::Error> {
        self.remove_checked::<R>(name, |revealed| {
            let chosen_in =
                highest_scope(|scope| R::chosen(self.layers.scoped(scope)) == Some(name));
            match chosen_in {
                Some(chosen_in) if revealed.is_none() => {
                    Err(R::default_would_dangle(name.clone(), chosen_in))
                }
                _ => Ok(()),
            }
        })
    }

    fn remove_checked<R: EditableResource>(
        &self,
        name: &R::Name,
        check: impl FnOnce(Option<ConfigScope>) -> Result<(), R::Error>,
    ) -> Result<Option<ConfigScope>, R::Error> {
        let scope = self.edit.scope;
        self.check_scope::<R>(name, |actual| actual != scope)?;
        let mut config = self.layers.scoped(scope).clone();
        if R::entries_mut(&mut config).remove(name).is_none() {
            return Err(R::not_found(name.clone()));
        }
        let revealed = highest_scope(|other| {
            other != scope && R::entries(self.layers.scoped(other)).contains_key(name)
        });
        check(revealed)?;
        self.edit.commit(&self.layers, &config)?;
        Ok(revealed)
    }

    /// Chooses `choice` as the default in the edited scope, or unsets it there. Returns
    /// the default now in effect, which a higher scope may have chosen.
    pub(super) fn set_default<R: DefaultedResource>(
        self,
        choice: Option<&R::Name>,
    ) -> Result<EffectiveDefault<R::Name>, R::Error> {
        // A higher choice must not mask an undefined name.
        if let Some(name) = choice
            && defining_scope::<R>(&self.layers, name).is_none()
        {
            return Err(R::not_found(name.clone()));
        }
        let scope = self.edit.scope;
        let mut config = self.layers.scoped(scope).clone();
        R::choose(&mut config, choice.cloned());
        let effective = highest(|candidate| {
            R::chosen(if candidate == scope {
                &config
            } else {
                self.layers.scoped(candidate)
            })
            .cloned()
        });
        self.edit.commit(&self.layers, &config)?;
        Ok((self.layers, effective))
    }

    fn check_scope<R: EditableResource>(
        &self,
        name: &R::Name,
        conflicts: impl FnOnce(ConfigScope) -> bool,
    ) -> Result<(), ResourceScopeError> {
        match defining_scope::<R>(&self.layers, name) {
            Some(actual) if conflicts(actual) => Err(ResourceScopeError {
                kind: R::KIND,
                name: name.as_ref().into(),
                requested: self.edit.scope,
                actual,
            }),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::config::{RemoteConfig, RouteConfig, SelectionConfig};

    #[test]
    fn resource_lookup_borrows_whole_winning_definitions_with_their_scope() {
        let config = |names: &[&str]| {
            let mut config = Config::default();
            for name in names {
                config
                    .selections
                    .by_name
                    .insert((*name).into(), Default::default());
            }
            config
        };
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(dir.path());
        repo.write_scoped_config_fixture(&config(&["shared", "project"]), ConfigScope::Project)
            .unwrap();
        repo.write_scoped_config_fixture(&config(&["shared", "local"]), ConfigScope::Local)
            .unwrap();
        let layers = repo.load_config_layers().unwrap();
        let all = definitions::<SelectionConfig>(&layers);
        assert_eq!(
            all.keys().map(|name| name.as_str()).collect::<Vec<_>>(),
            ["local", "project", "shared"],
        );
        for (name, expected_scope) in [
            ("project", ConfigScope::Project),
            ("local", ConfigScope::Local),
            ("shared", ConfigScope::Local),
        ] {
            let (value, scope) = definition::<SelectionConfig>(&layers, &name.into()).unwrap();
            assert_eq!(scope, expected_scope);
            assert!(std::ptr::eq(
                value,
                &raw const layers.scoped(scope).selections.by_name[name]
            ));
            let (listed, listed_scope) =
                all.iter().find(|(key, _)| key.as_str() == name).unwrap().1;
            assert_eq!(*listed_scope, scope);
            assert!(std::ptr::eq(*listed, value));
        }
        assert!(definition::<SelectionConfig>(&layers, &"missing".into()).is_none());
    }

    /// The first problem of each edit, in the order [`ResourceEdit`] documents.
    fn assert_validation_order<R>(definition: &R)
    where
        R: EditableResource<Name: From<&'static str>, Error: std::fmt::Debug> + Clone,
    {
        let dir = tempfile::tempdir().unwrap();
        let repo = crate::test_harness::repository(dir.path());
        for (scope, names) in [
            (ConfigScope::Project, &["shared", "project"][..]),
            (ConfigScope::Local, &["shared"]),
        ] {
            let mut config = Config::default();
            for name in names {
                R::entries_mut(&mut config).insert((*name).into(), definition.clone());
            }
            repo.write_scoped_config_fixture(&config, scope).unwrap();
        }
        let edit = ResourceEdit::begin(&repo, ConfigScope::Project).unwrap();
        let invalid = || R::not_found("invalid contents".into());
        let same = |actual: R::Error, expected: R::Error| {
            assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
        };
        let scope_error = |name: &str, requested, actual| {
            R::Error::from(ResourceScopeError {
                kind: R::KIND,
                name: name.into(),
                requested,
                actual,
            })
        };
        let add = |name: &'static str, valid: bool| {
            edit.add(&name.into(), definition.clone(), |_| {
                valid.then_some(()).ok_or_else(invalid)
            })
            .unwrap_err()
        };
        let update = |name: &'static str, valid: bool| {
            edit.update::<R>(
                &name.into(),
                |_| valid.then_some(()).ok_or_else(invalid),
                |_| panic!("a rejected definition must not change"),
            )
            .map(drop)
            .unwrap_err()
        };
        let (project, local) = (ConfigScope::Project, ConfigScope::Local);

        same(
            add(R::RESERVED_NAME, false),
            R::reserved(R::RESERVED_NAME.into()),
        );
        same(add("shared", false), scope_error("shared", project, local));
        same(add("project", false), invalid());
        same(add("project", true), R::already_exists("project".into()));
        same(
            update("shared", false),
            scope_error("shared", project, local),
        );
        same(update("missing", false), invalid());
        same(update("missing", true), R::not_found("missing".into()));
        same(
            edit.remove::<R>(&"shared".into()).unwrap_err(),
            scope_error("shared", project, local),
        );
        same(
            edit.remove::<R>(&"missing".into()).unwrap_err(),
            R::not_found("missing".into()),
        );
    }

    #[test]
    fn every_family_validates_edits_in_the_same_order() {
        assert_validation_order(&SelectionConfig::default());
        assert_validation_order(&RemoteConfig::from(
            gat_core::endpoint::RemoteUrlTemplate::from_string("s3://bucket".into()),
        ));
        assert_validation_order(&RouteConfig {
            path: gat_core::lexical_path::GatPath::parse_canonical("data").unwrap(),
            remote: "origin".into(),
        });
    }
}
