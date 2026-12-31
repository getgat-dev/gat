//! `gat config` orchestration over semantic configuration values.

use gat_core::cache_location::CacheLocation;
use gat_core::config::{ConfigScope, IngestStrategy};
use gat_core::config_keys::{ConfigResource, SettingKey, ValueCardinality};
use gat_core::lifecycle::Surface;
use gat_core::lock::LockShardLevels;
use gat_engine::{Repository, RepositoryError};
use std::path::PathBuf;

type Result<T> = std::result::Result<T, ConfigError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigAction {
    Get,
    Set(Vec<String>),
    Clear,
    Unset,
}

/// Intent retained for a rejected resource key. Never carry the supplied
/// setting values, which may contain endpoint credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResourceAction {
    Inspect,
    Edit(ConfigScope),
    /// Both reset flags need the owning resource's field-specific guidance.
    Reset(ConfigScope),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigRequest {
    key: SettingKey,
    action: ConfigAction,
    scope: ConfigScope,
}

impl ConfigRequest {
    #[must_use]
    pub const fn new(key: SettingKey, action: ConfigAction, scope: ConfigScope) -> Self {
        Self { key, action, scope }
    }
    pub fn from_raw(key: String, action: ConfigAction, scope: ConfigScope) -> Result<Self> {
        let Some(key_value) = SettingKey::parse(&key) else {
            if let Some(resource) = ConfigResource::from_key(&key) {
                return Err(ConfigError::ManagedResource {
                    key,
                    resource,
                    action: match action {
                        ConfigAction::Get => ResourceAction::Inspect,
                        ConfigAction::Set(_) => ResourceAction::Edit(scope),
                        ConfigAction::Clear | ConfigAction::Unset => ResourceAction::Reset(scope),
                    },
                });
            }
            return Err(ConfigError::UnknownKey { key });
        };
        Ok(Self {
            key: key_value,
            action,
            scope,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigScalarValue {
    CacheLocation(CacheLocation),
    Path(PathBuf),
    IngestStrategy(IngestStrategy),
    Boolean(bool),
    ShardLevels(LockShardLevels),
    Unsigned(u32),
}

pub use gat_core::settings::SettingSource as ConfigSource;

/// Reads describe the effective value. A write reports the submitted change
/// and the higher-priority source, if any, that still supplies the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigOutcome {
    Value {
        key: SettingKey,
        value: ConfigScalarValue,
        source: ConfigSource,
    },
    Values {
        key: SettingKey,
        values: Vec<String>,
        source: ConfigSource,
    },
    Changed {
        /// Scope the change was written to.
        scope: ConfigScope,
        change: ConfigChange,
        masked_by: Option<ConfigSource>,
    },
}

/// One confirmed edit to a single configuration scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigChange {
    Set {
        key: SettingKey,
        value: ConfigScalarValue,
    },
    SetList {
        key: SettingKey,
        values: Vec<String>,
    },
    Cleared {
        key: SettingKey,
    },
    Unset {
        key: SettingKey,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config key `{key}` belongs to a managed resource")]
    ManagedResource {
        key: String,
        resource: ConfigResource,
        action: ResourceAction,
    },

    #[error("unknown config key `{key}`")]
    UnknownKey { key: String },

    #[error("`{key}` takes exactly one value (got {got})")]
    WrongValueCount { key: SettingKey, got: usize },

    #[error("`--clear` isn't supported for scalar key `{key}`")]
    ClearNotSupportedForScalar { key: SettingKey },

    #[error("`{key}` takes one or more values")]
    EmptyListNotAllowed { key: SettingKey },

    #[error("`{key}` cannot be cleared to an empty list")]
    ClearAlwaysInvalid {
        key: SettingKey,
        #[source]
        source: gat_core::settings::SettingError,
    },

    #[error(transparent)]
    Setting(#[from] gat_core::settings::SettingError),

    #[error(transparent)]
    Repository(Box<RepositoryError>),
}

impl From<RepositoryError> for ConfigError {
    fn from(error: RepositoryError) -> Self {
        Self::Repository(Box::new(error))
    }
}

pub fn config(
    repo: &Repository,
    request: ConfigRequest,
    observe: &dyn Fn(Surface<'_>),
) -> Result<ConfigOutcome> {
    use gat_core::settings::SettingChange;
    let ConfigRequest { key, action, scope } = request;
    observe(Surface::SettingKey(key.as_str()));
    validate_action(key, &action)?;
    let observe_value = |value: &SettingPresentation| {
        if let SettingPresentation::Scalar(ConfigScalarValue::IngestStrategy(strategy)) = value {
            observe(Surface::ConfigValue {
                key: key.as_str(),
                value: strategy.as_str(),
            });
        }
    };
    let (change, source) = match action {
        ConfigAction::Get => {
            let (value, source) = repo.read_setting(key)?;
            let presentation = present_assignment(&value, true);
            observe_value(&presentation);
            return Ok(match presentation {
                SettingPresentation::Scalar(value) => ConfigOutcome::Value { key, value, source },
                SettingPresentation::List(values) => ConfigOutcome::Values {
                    key,
                    values,
                    source,
                },
            });
        }
        ConfigAction::Set(values) => {
            let value = key.parse_values(&values)?;
            let presentation = present_assignment(&value, false);
            let source = repo.change_setting(scope, SettingChange::Set(value))?;
            observe_value(&presentation);
            let change = match presentation {
                SettingPresentation::Scalar(value) => ConfigChange::Set { key, value },
                SettingPresentation::List(values) => ConfigChange::SetList { key, values },
            };
            (change, source)
        }
        ConfigAction::Clear => {
            let value = key
                .parse_values(&[])
                .map_err(|source| ConfigError::ClearAlwaysInvalid { key, source })?;
            let source = repo.change_setting(scope, SettingChange::Set(value))?;
            (ConfigChange::Cleared { key }, source)
        }
        ConfigAction::Unset => {
            let source = repo.change_setting(scope, SettingChange::Unset(key))?;
            (ConfigChange::Unset { key }, source)
        }
    };
    let masked = match source {
        ConfigSource::Environment(_) => true,
        ConfigSource::Scope(active) => active.precedence() > scope.precedence(),
        ConfigSource::Default => false,
    };
    Ok(ConfigOutcome::Changed {
        scope,
        change,
        masked_by: masked.then_some(source),
    })
}

enum SettingPresentation {
    Scalar(ConfigScalarValue),
    List(Vec<String>),
}
fn present_assignment(
    value: &gat_core::settings::SettingAssignment,
    resolved: bool,
) -> SettingPresentation {
    use SettingPresentation::{List, Scalar};
    use gat_core::settings::SettingAssignment as A;
    match value {
        A::CacheLocation(value) if resolved => {
            Scalar(ConfigScalarValue::Path(value.as_path().to_path_buf()))
        }
        A::CacheLocation(value) => Scalar(ConfigScalarValue::CacheLocation(value.clone())),
        A::CacheMaterializationStrategy(value) => {
            List(value.modes().iter().map(ToString::to_string).collect())
        }
        A::CacheIngestStrategy(value) => Scalar(ConfigScalarValue::IngestStrategy(*value)),
        A::SyncTrustState(value)
        | A::SyncAutoFetch(value)
        | A::SyncAutoRepair(value)
        | A::GitManageGitignore(value) => Scalar(ConfigScalarValue::Boolean(*value)),
        A::LockShardLevels(value) => Scalar(ConfigScalarValue::ShardLevels(*value)),
        A::GitIgnorePatterns(value) => List(value.iter().map(|v| v.as_str().to_owned()).collect()),
        A::NetworkReadinessTimeout(value)
        | A::NetworkOperationTimeout(value)
        | A::NetworkIoTimeout(value) => Scalar(ConfigScalarValue::Unsigned(value.get())),
        A::NetworkRequestConcurrency(value) => Scalar(ConfigScalarValue::Unsigned(value.get())),
    }
}

const fn validate_action(key: SettingKey, action: &ConfigAction) -> Result<()> {
    match (action, key.cardinality()) {
        (ConfigAction::Set(values), ValueCardinality::Scalar) if values.len() != 1 => {
            Err(ConfigError::WrongValueCount {
                key,
                got: values.len(),
            })
        }
        (ConfigAction::Clear, ValueCardinality::Scalar) => {
            Err(ConfigError::ClearNotSupportedForScalar { key })
        }
        (ConfigAction::Set(values), ValueCardinality::List) if values.is_empty() => {
            Err(ConfigError::EmptyListNotAllowed { key })
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository() -> (tempfile::TempDir, Repository) {
        let temp = tempfile::tempdir().unwrap();
        let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(temp.path().to_path_buf());
        (temp, repo)
    }

    fn request(key: &str, action: ConfigAction) -> ConfigRequest {
        ConfigRequest::from_raw(key.to_string(), action, ConfigScope::Project).unwrap()
    }

    #[test]
    fn reads_effective_config_once() {
        let (_temp, repo) = repository();
        let before_loads = gat_engine::test_support::config_loads();

        let outcome = config(&repo, request("cache.location", ConfigAction::Get), &|_| {}).unwrap();

        assert!(matches!(
            outcome,
            ConfigOutcome::Value {
                value: ConfigScalarValue::Path(_),
                ..
            }
        ));
        assert_eq!(gat_engine::test_support::config_loads() - before_loads, 1);
    }

    #[test]
    fn ingest_strategy_lifecycle_read_reuses_the_effective_config() {
        let (_temp, repo) = repository();
        let before = gat_engine::test_support::config_loads();

        config(
            &repo,
            request("cache.ingest_strategy", ConfigAction::Get),
            &|_| {},
        )
        .unwrap();

        assert_eq!(gat_engine::test_support::config_loads() - before, 1);
    }

    #[test]
    fn scoped_mutation_captures_each_layer_once() {
        let (_temp, repo) = repository();
        let before = gat_engine::test_support::config_loads();

        config(
            &repo,
            request(
                "sync.auto_fetch",
                ConfigAction::Set(vec!["true".to_string()]),
            ),
            &|_| {},
        )
        .unwrap();

        assert_eq!(gat_engine::test_support::config_loads() - before, 1);
    }
}
