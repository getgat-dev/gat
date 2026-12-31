//! Configuration-only management and lookup of reusable path selections.
use std::collections::BTreeMap;

use super::resource::{
    DefaultedResource, EditableResource, NamedResource, ResourceEdit, ResourceKind,
    ResourceScopeError, chosen_default, definition, definitions, undefined_default,
};
use super::{DefaultAction, UndefinedDefault};
use crate::{Repository, RepositoryError};
use gat_core::{
    config::{Config, ConfigScope, SelectionConfig},
    globs::GatGlobPattern,
    lexical_path::GatSubpath,
    name::SelectionName,
    selection::Selection,
};

#[derive(Clone, Debug)]
pub enum SelectionRequest {
    List,
    Show {
        name: SelectionName,
    },
    Add {
        name: SelectionName,
        definition: SelectionConfig,
        scope: ConfigScope,
    },
    /// Omitted fields preserve the saved value; an explicitly empty pattern
    /// list clears that filter. This distinction applies only to the edit,
    /// not to the complete persisted definition.
    Update {
        name: SelectionName,
        path: Option<GatSubpath>,
        include: Option<Vec<GatGlobPattern>>,
        exclude: Option<Vec<GatGlobPattern>>,
        scope: ConfigScope,
    },
    Remove {
        name: SelectionName,
        scope: ConfigScope,
    },
    Default {
        action: DefaultAction<SelectionName>,
        scope: ConfigScope,
    },
}

#[derive(Clone, Debug)]
pub struct SelectionRecord {
    pub name: SelectionName,
    pub definition: SelectionConfig,
    pub scope: ConfigScope,
    pub is_default: bool,
}

#[derive(Clone, Debug)]
pub struct SelectionDefault {
    pub record: SelectionRecord,
    pub chosen_in: ConfigScope,
}

#[derive(Clone, Debug)]
pub enum SelectionOutcome {
    List {
        records: Vec<SelectionRecord>,
        undefined_default: Option<UndefinedDefault<SelectionName>>,
    },
    Show(SelectionRecord),
    Saved {
        /// Scope the change was written to.
        scope: ConfigScope,
        name: SelectionName,
        /// Extent of the saved definition, not the number of current matches.
        unrestricted: bool,
    },
    Removed {
        /// Scope the change was written to.
        scope: ConfigScope,
        name: SelectionName,
        revealed: Option<ConfigScope>,
    },
    Default {
        effective: Option<SelectionDefault>,
        action: DefaultAction<SelectionName>,
        scope: ConfigScope,
    },
    /// Read-only inspection of a default whose definition is missing.
    UndefinedDefault(UndefinedDefault<SelectionName>),
}

#[derive(Debug, thiserror::Error)]
pub enum SavedSelectionError {
    #[error("removing selection `{name}` would leave the default dangling")]
    DefaultWouldDangle {
        name: SelectionName,
        chosen_in: ConfigScope,
    },
    #[error("selection name is reserved")]
    ReservedName,
    #[error("selection `{name}` already exists")]
    AlreadyExists { name: SelectionName },
    #[error("no selection named `{name}`")]
    NotFound { name: SelectionName },
    #[error(transparent)]
    Scope(#[from] ResourceScopeError),
    #[error(transparent)]
    Repository(#[from] RepositoryError),
}

impl NamedResource for SelectionConfig {
    type Name = SelectionName;

    fn entries(config: &Config) -> &BTreeMap<Self::Name, Self> {
        &config.selections.by_name
    }
}

impl EditableResource for SelectionConfig {
    const KIND: ResourceKind = ResourceKind::Selection;
    const RESERVED_NAME: &'static str = "default";
    type Error = SavedSelectionError;

    fn entries_mut(config: &mut Config) -> &mut BTreeMap<Self::Name, Self> {
        &mut config.selections.by_name
    }

    fn reserved(_name: Self::Name) -> Self::Error {
        SavedSelectionError::ReservedName
    }

    fn already_exists(name: Self::Name) -> Self::Error {
        SavedSelectionError::AlreadyExists { name }
    }

    fn not_found(name: Self::Name) -> Self::Error {
        SavedSelectionError::NotFound { name }
    }
}

impl DefaultedResource for SelectionConfig {
    fn chosen(config: &Config) -> Option<&Self::Name> {
        config.selections.default.as_ref()
    }

    fn choose(config: &mut Config, name: Option<Self::Name>) {
        config.selections.default = name;
    }

    fn default_would_dangle(name: Self::Name, chosen_in: ConfigScope) -> Self::Error {
        SavedSelectionError::DefaultWouldDangle { name, chosen_in }
    }
}

pub fn named_selection(
    repo: &Repository,
    name: &SelectionName,
) -> Result<Selection, SavedSelectionError> {
    let layers = repo.load_config_layers()?;
    let (definition, _) = definition::<SelectionConfig>(&layers, name)
        .ok_or_else(|| SavedSelectionError::NotFound { name: name.clone() })?;
    Ok(definition.clone().into())
}

pub fn saved_selection(
    repo: &Repository,
    request: SelectionRequest,
) -> Result<SelectionOutcome, SavedSelectionError> {
    match request {
        SelectionRequest::List => {
            let layers = repo.load_config_layers()?;
            let default = chosen_default::<SelectionConfig>(&layers);
            let undefined_default = undefined_default::<SelectionConfig>(&layers);
            let records = definitions::<SelectionConfig>(&layers)
                .into_iter()
                .map(|(name, (definition, scope))| SelectionRecord {
                    name: name.clone(),
                    definition: definition.clone(),
                    scope,
                    is_default: default.is_some_and(|(default, _)| default == name),
                })
                .collect();
            Ok(SelectionOutcome::List {
                records,
                undefined_default,
            })
        }

        SelectionRequest::Show { name } => {
            let layers = repo.load_config_layers()?;
            let is_default = chosen_default::<SelectionConfig>(&layers)
                .is_some_and(|(default, _)| default == &name);
            Ok(SelectionOutcome::Show(selection_record(
                &layers, name, is_default,
            )?))
        }
        SelectionRequest::Default { action, scope } => {
            let (layers, choice) = if matches!(action, DefaultAction::Get) {
                let layers = repo.load_config_layers()?;
                if let Some(undefined) = undefined_default::<SelectionConfig>(&layers) {
                    return Ok(SelectionOutcome::UndefinedDefault(undefined));
                }
                let choice = chosen_default::<SelectionConfig>(&layers)
                    .map(|(name, chosen_in)| (name.clone(), chosen_in));
                (layers, choice)
            } else {
                ResourceEdit::begin(repo, scope)?.set_default::<SelectionConfig>(action.name())?
            };
            let effective = choice
                .map(|(name, chosen_in)| {
                    selection_record(&layers, name, true)
                        .map(|record| SelectionDefault { record, chosen_in })
                })
                .transpose()?;
            Ok(SelectionOutcome::Default {
                action,
                scope,
                effective,
            })
        }
        SelectionRequest::Add {
            name,
            definition,
            scope,
        } => {
            let unrestricted = definition.is_unrestricted();
            ResourceEdit::begin(repo, scope)?.add(&name, definition, |_| Ok(()))?;
            Ok(SelectionOutcome::Saved {
                scope,
                name,
                unrestricted,
            })
        }
        SelectionRequest::Update {
            name,
            path,
            include,
            exclude,
            scope,
        } => {
            let (definition, _) = ResourceEdit::begin(repo, scope)?.update(
                &name,
                |_| Ok(()),
                |definition: &mut SelectionConfig| {
                    if let Some(path) = path {
                        definition.path = path;
                    }
                    if let Some(include) = include {
                        definition.include = include;
                    }
                    if let Some(exclude) = exclude {
                        definition.exclude = exclude;
                    }
                },
            )?;
            let unrestricted = definition.is_unrestricted();
            Ok(SelectionOutcome::Saved {
                scope,
                name,
                unrestricted,
            })
        }
        SelectionRequest::Remove { name, scope } => {
            let revealed = ResourceEdit::begin(repo, scope)?
                .remove_unless_default::<SelectionConfig>(&name)?;
            Ok(SelectionOutcome::Removed {
                scope,
                name,
                revealed,
            })
        }
    }
}

fn selection_record(
    layers: &crate::ConfigLayers,
    name: SelectionName,
    is_default: bool,
) -> Result<SelectionRecord, SavedSelectionError> {
    let (definition, scope) = definition::<SelectionConfig>(layers, &name)
        .ok_or_else(|| SavedSelectionError::NotFound { name: name.clone() })?;
    Ok(SelectionRecord {
        name,
        definition: definition.clone(),
        scope,
        is_default,
    })
}
