//! Configuration-only management and lookup of reusable path selections.
use super::resource::{
    ResourceKind, ResourceScopeError, check_add_scope, check_scope, revealed_scope,
};
use super::{DefaultAction, UndefinedDefault};
use crate::{Repository, RepositoryError};
use gat_core::{
    config::{ConfigScope, SelectionConfig},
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

pub fn named_selection(
    repo: &Repository,
    name: &SelectionName,
) -> Result<Selection, SavedSelectionError> {
    let layers = repo.load_config_layers()?;
    let (definition, _) = super::resource::definition(&layers, |c| c.selections.by_name.get(name))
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
            let default = super::resource::definition(&layers, |c| c.selections.default.as_ref());
            let definitions = super::resource::definitions(&layers, |c| &c.selections.by_name);
            let undefined_default = super::resource::undefined_default(default, &definitions);
            let records = definitions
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
            let is_default =
                super::resource::definition(&layers, |c| c.selections.default.as_ref())
                    .is_some_and(|(default, _)| default == &name);
            Ok(SelectionOutcome::Show(selection_record(
                &layers, name, is_default,
            )?))
        }
        SelectionRequest::Default { action, scope } => {
            if !matches!(action, DefaultAction::Get) {
                let edit = repo.begin_configuration_edit()?;
                let layers = repo.load_config_layers()?;
                // A higher-priority choice must not mask an invalid requested name.
                if let Some(name) = action.name()
                    && super::resource::definition(&layers, |c| c.selections.by_name.get(name))
                        .is_none()
                {
                    return Err(SavedSelectionError::NotFound { name: name.clone() });
                }
                let mut cfg = layers.scoped(scope).clone();
                cfg.selections.default = action.name().cloned();
                let result = default_outcome(
                    action,
                    scope,
                    &layers,
                    super::resource::candidate_definition(&layers, scope, &cfg, |c| {
                        c.selections.default.as_ref()
                    }),
                )?;
                edit.commit(&layers, &cfg, scope)?;
                return Ok(result);
            }
            let layers = repo.load_config_layers()?;
            default_outcome(
                action,
                scope,
                &layers,
                super::resource::definition(&layers, |c| c.selections.default.as_ref()),
            )
        }
        SelectionRequest::Add {
            name,
            definition,
            scope,
        } => {
            let edit = repo.begin_configuration_edit()?;
            let layers = repo.load_config_layers()?;
            if name.as_str() == "default" {
                return Err(SavedSelectionError::ReservedName);
            }
            let mut cfg = layers.scoped(scope).clone();
            if cfg.selections.by_name.contains_key(&name) {
                return Err(SavedSelectionError::AlreadyExists { name });
            }
            check_add_scope(
                &layers,
                ResourceKind::Selection,
                name.as_str(),
                scope,
                |c| c.selections.by_name.contains_key(&name),
            )?;
            let unrestricted = definition.is_unrestricted();
            cfg.selections.by_name.insert(name.clone(), definition);
            edit.commit(&layers, &cfg, scope)?;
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
            let edit = repo.begin_configuration_edit()?;
            let layers = repo.load_config_layers()?;
            check_scope(
                &layers,
                ResourceKind::Selection,
                name.as_str(),
                scope,
                |c| c.selections.by_name.contains_key(&name),
            )?;
            let mut cfg = layers.scoped(scope).clone();
            let definition = cfg
                .selections
                .by_name
                .get_mut(&name)
                .ok_or_else(|| SavedSelectionError::NotFound { name: name.clone() })?;
            if let Some(path) = path {
                definition.path = path;
            }
            if let Some(include) = include {
                definition.include = include;
            }
            if let Some(exclude) = exclude {
                definition.exclude = exclude;
            }
            let unrestricted = definition.is_unrestricted();
            edit.commit(&layers, &cfg, scope)?;
            Ok(SelectionOutcome::Saved {
                scope,
                name,
                unrestricted,
            })
        }
        SelectionRequest::Remove { name, scope } => {
            let edit = repo.begin_configuration_edit()?;
            let layers = repo.load_config_layers()?;
            check_scope(
                &layers,
                ResourceKind::Selection,
                name.as_str(),
                scope,
                |c| c.selections.by_name.contains_key(&name),
            )?;
            let mut cfg = layers.scoped(scope).clone();
            if cfg.selections.by_name.remove(&name).is_none() {
                return Err(SavedSelectionError::NotFound { name });
            }
            let revealed =
                revealed_scope(&layers, scope, |c| c.selections.by_name.contains_key(&name));
            if revealed.is_none()
                && let Some(chosen_in) = super::resource::defining_scope(&layers, |c| {
                    c.selections.default.as_ref() == Some(&name)
                })
            {
                return Err(SavedSelectionError::DefaultWouldDangle { name, chosen_in });
            }
            edit.commit(&layers, &cfg, scope)?;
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
    let (definition, scope) =
        super::resource::definition(layers, |c| c.selections.by_name.get(&name))
            .ok_or_else(|| SavedSelectionError::NotFound { name: name.clone() })?;
    Ok(SelectionRecord {
        name,
        definition: definition.clone(),
        scope,
        is_default,
    })
}

fn default_outcome(
    action: DefaultAction<SelectionName>,
    scope: ConfigScope,
    layers: &crate::ConfigLayers,
    choice: Option<(&SelectionName, ConfigScope)>,
) -> Result<SelectionOutcome, SavedSelectionError> {
    let effective = match choice {
        Some((name, chosen_in)) => match selection_record(layers, name.clone(), true) {
            Ok(record) => Some(SelectionDefault { record, chosen_in }),
            Err(SavedSelectionError::NotFound { name }) if matches!(action, DefaultAction::Get) => {
                return Ok(SelectionOutcome::UndefinedDefault(UndefinedDefault {
                    name,
                    chosen_in,
                }));
            }
            Err(error) => return Err(error),
        },
        None => None,
    };
    Ok(SelectionOutcome::Default {
        action,
        scope,
        effective,
    })
}
