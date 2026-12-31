//! `gat config` orchestration over semantic configuration values.

use gat_core::config::ConfigScope;
use gat_core::config_keys::{ConfigResource, SettingKey, ValueCardinality};
use gat_core::lifecycle::Surface;
use gat_core::settings::{SettingAssignment, SettingChange, SettingError};
use gat_engine::{Repository, RepositoryError};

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

pub use gat_core::settings::SettingSource as ConfigSource;

/// Reads describe the effective value. A write reports the submitted change
/// and the higher-priority source, if any, that still supplies the value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigOutcome {
    Value {
        value: SettingAssignment,
        source: ConfigSource,
    },
    Changed {
        /// Scope the change was written to.
        scope: ConfigScope,
        /// [`ConfigAction::Clear`] sets an empty list.
        change: SettingChange,
        masked_by: Option<ConfigSource>,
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

    #[error("`--clear` isn't supported for scalar key `{key}`")]
    ClearNotSupportedForScalar { key: SettingKey },

    #[error("`{key}` cannot be cleared to an empty list")]
    ClearAlwaysInvalid {
        key: SettingKey,
        #[source]
        source: SettingError,
    },

    #[error(transparent)]
    Setting(#[from] SettingError),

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
    let ConfigRequest { key, action, scope } = request;
    observe(Surface::SettingKey(key.as_str()));
    let observe_value = |value: &SettingAssignment| {
        if let SettingAssignment::CacheIngestStrategy(strategy) = value {
            observe(Surface::ConfigValue {
                key: key.as_str(),
                value: strategy.as_str(),
            });
        }
    };
    let change = match action {
        ConfigAction::Get => {
            let (value, source) = repo.read_setting(key)?;
            observe_value(&value);
            return Ok(ConfigOutcome::Value { value, source });
        }
        ConfigAction::Set(values) => SettingChange::Set(key.parse_values(&values)?),
        ConfigAction::Clear if key.cardinality() == ValueCardinality::Scalar => {
            return Err(ConfigError::ClearNotSupportedForScalar { key });
        }
        ConfigAction::Clear => SettingChange::Set(
            key.parse_values(&[])
                .map_err(|source| ConfigError::ClearAlwaysInvalid { key, source })?,
        ),
        ConfigAction::Unset => SettingChange::Unset(key),
    };
    let source = repo.change_setting(scope, change.clone())?;
    if let SettingChange::Set(value) = &change {
        observe_value(value);
    }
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
                value: SettingAssignment::CacheLocation(_),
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
