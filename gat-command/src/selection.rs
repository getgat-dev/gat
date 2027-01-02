//! Command-only policy. Engine reads always receive a resolved predicate.
use gat_core::config::{Config, MountOwner, UnknownDefaultSelection};
use gat_core::lexical_path::GatPathRef;
use gat_core::name::SelectionName;
use gat_core::selection::Selection;
use gat_engine::{EffectivePathPolicy, RepositoryError};
use std::borrow::Cow;

/// The paths a command is asked to act on. A named or inline selection replaces
/// the configured default completely, even if it is unrestricted.
#[derive(Clone, Debug, Default)]
pub enum RequestedSelection {
    /// The default selection, or every path without one.
    #[default]
    Configured,
    /// A saved selection.
    Named(SelectionName),
    Inline(Selection),
}

impl From<Selection> for RequestedSelection {
    fn from(selection: Selection) -> Self {
        Self::Inline(selection)
    }
}

/// Keep the effective predicate and its coverage metadata consistent.
pub(crate) struct ResolvedSelection<'a> {
    pub selection: Cow<'a, Selection>,
    pub scope: SelectionScope,
}

/// Push and remote status must agree on which selected paths can publish
/// an object. A selection rooted inside a mount opts into publishing it.
pub(crate) enum PushScope<'a> {
    WithinMount,
    Broad {
        policy: &'a EffectivePathPolicy,
        last: Option<MountOwner<'a>>,
    },
}

impl<'a> PushScope<'a> {
    pub(crate) fn new(selection: &Selection, policy: &'a EffectivePathPolicy) -> Self {
        if selection
            .scope_path()
            .is_some_and(|scope| policy.owner_for_path(scope).is_some())
        {
            Self::WithinMount
        } else {
            Self::Broad { policy, last: None }
        }
    }

    pub(crate) fn excluded_by(&mut self, path: GatPathRef<'_>) -> Option<MountOwner<'a>> {
        let Self::Broad { policy, last } = self else {
            return None;
        };
        // Mount targets cannot overlap. Reuse an owner throughout its subtree,
        // even across history snapshots, without probing every ancestor again.
        if let Some(owner) = *last
            && path.is_or_under(owner.target)
        {
            return Some(owner);
        }
        *last = policy.owner_for_path(path);
        *last
    }
}

/// Resolves against the configuration the command acts on, so the selection
/// and the routes and mounts it is combined with belong together.
pub(crate) fn resolve<'a>(
    requested: &'a RequestedSelection,
    config: &Config,
) -> Result<ResolvedSelection<'a>, RepositoryError> {
    let definition = |name| {
        let definition = config.selections.by_name.get(name)?;
        Some(Cow::Owned(definition.clone().into()))
    };
    let (selection, scope) = match requested {
        RequestedSelection::Inline(selection) => {
            (Cow::Borrowed(selection), SelectionScope::Explicit)
        }
        RequestedSelection::Named(name) => (
            definition(name)
                .ok_or_else(|| RepositoryError::UnknownSelection { name: name.clone() })?,
            SelectionScope::Explicit,
        ),
        RequestedSelection::Configured => (
            match &config.selections.default {
                Some(name) => definition(name).ok_or_else(|| {
                    RepositoryError::InvalidEffectiveSelections(UnknownDefaultSelection {
                        name: name.clone(),
                    })
                })?,
                None => Cow::Owned(Selection::root()),
            },
            SelectionScope::Configured,
        ),
    };
    let scope = if selection.is_unrestricted() {
        SelectionScope::Unrestricted
    } else {
        scope
    };
    Ok(ResolvedSelection { selection, scope })
}

/// Coverage of a command result. A scoped result makes no claim about paths
/// outside its predicate, including whether their objects are published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionScope {
    Unrestricted,
    Explicit,
    Configured,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::{config::SelectionConfig, globs::GatGlobPattern};

    #[test]
    fn configured_path_and_patterns_match_cli_and_explicit_selectors_replace_all() {
        let config = Config {
            selections: gat_core::config::SelectionsConfig {
                default: Some("runtime".into()),
                by_name: std::collections::BTreeMap::from([(
                    "runtime".into(),
                    SelectionConfig {
                        path: gat_core::lexical_path::GatSubpath::normalize("models").unwrap(),
                        include: vec![GatGlobPattern::parse("**").unwrap()],
                        exclude: vec![GatGlobPattern::parse("experimental/**").unwrap()],
                    },
                )]),
            },
            ..Default::default()
        };
        let paths = [
            "models/a.onnx",
            "models/experimental/b.onnx",
            "archive/c.onnx",
            "models/d.bin",
        ];
        let configured = resolve(&RequestedSelection::Configured, &config).unwrap();
        assert_eq!(
            paths.map(|path| configured.selection.matches_str(path)),
            [true, false, false, true]
        );
        assert_eq!(configured.scope, SelectionScope::Configured);
        assert_eq!(
            resolve(&RequestedSelection::Configured, &Config::default())
                .unwrap()
                .scope,
            SelectionScope::Unrestricted
        );
        let requested = RequestedSelection::Named("runtime".into());
        let named = resolve(&requested, &config).unwrap();
        assert_eq!(
            paths.map(|path| named.selection.matches_str(path)),
            [true, false, false, true]
        );
        assert_eq!(named.scope, SelectionScope::Explicit);
        for (path, include, exclude, expected) in [
            (".", vec![], vec![], [true, true, true, true]),
            ("models", vec![], vec![], [true, true, false, true]),
            ("archive", vec![], vec![], [false, false, true, false]),
            (".", vec!["**/*.onnx"], vec![], [true, true, true, false]),
            (
                "models",
                vec![],
                vec!["experimental/**"],
                [true, false, false, true],
            ),
        ] {
            let cli = Selection::from_scope_patterns(
                gat_core::lexical_path::GatSubpath::normalize(std::path::Path::new(path)).unwrap(),
                include
                    .into_iter()
                    .map(|p| GatGlobPattern::parse(p).unwrap())
                    .collect(),
                exclude
                    .into_iter()
                    .map(|p| GatGlobPattern::parse(p).unwrap())
                    .collect(),
            );
            let requested = cli.clone().into();
            let resolved = resolve(&requested, &config).unwrap();
            assert_eq!(paths.map(|p| resolved.selection.matches_str(p)), expected);
            assert_eq!(
                resolved.scope,
                if cli.is_unrestricted() {
                    SelectionScope::Unrestricted
                } else {
                    SelectionScope::Explicit
                }
            );
        }
    }

    #[test]
    fn an_unknown_name_is_told_from_an_unknown_default() {
        let error = |requested, config| resolve(&requested, &config).err().unwrap();
        assert!(matches!(
            error(
                RequestedSelection::Named("missing".into()),
                Config::default()
            ),
            RepositoryError::UnknownSelection { name } if name.as_str() == "missing"
        ));
        let mut config = Config::default();
        config.selections.default = Some("missing".into());
        assert!(matches!(
            error(RequestedSelection::Configured, config),
            RepositoryError::InvalidEffectiveSelections(UnknownDefaultSelection { name })
                if name.as_str() == "missing"
        ));
    }
}
