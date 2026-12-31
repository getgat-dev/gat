//! Closed, typed general settings. Resource definitions and default choices are
//! deliberately absent from assignments and environment identities.

use crate::cache_location::CacheLocation;
use crate::config::{
    CacheConfig, Config, GitConfig, IngestStrategy, LockConfig, MaterializationStrategy, SyncConfig,
};
use crate::config_keys::{
    ConfigDocValue, ConfigElementSpec, ConfigSection, ConfigValueSpec, EmptyListPolicy,
    ValueCardinality,
};
use crate::git_ignore::{GitIgnorePattern, GitIgnorePatternError};
use crate::lock::LockShardLevels;
use serde::{Deserialize, Serialize};

/// Safe value-validation reason. Never contains the rejected input.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SettingValueError {
    #[error("expected exactly one value (got {got})")]
    ScalarRequired { got: usize },
    #[error("invalid setting value")]
    InvalidValue,
    #[error("value is outside the supported range")]
    OutOfRange,
    #[error("expected true or false")]
    InvalidBoolean,
    #[error("path must not be empty")]
    EmptyPath,
    #[error("list must not be empty")]
    EmptyList,
    #[error("list contains the same value more than once")]
    DuplicateElement,
}

/// Why the values given for one setting were rejected.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SettingError {
    #[error("invalid setting {key}: {reason}")]
    InvalidValue {
        key: SettingKey,
        reason: SettingValueError,
    },
    /// Unlike other rejected values, a rejected pattern is safe to show.
    #[error(transparent)]
    IgnorePattern(#[from] GitIgnorePatternError),
}

macro_rules! bounded {
    ($name:ident, $max:expr) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(try_from = "u32", into = "u32")]
        pub struct $name(std::num::NonZeroUsize);

        impl $name {
            pub const MAX: u32 = $max;
            pub const fn new(value: u32) -> Result<Self, SettingValueError> {
                match std::num::NonZeroUsize::new(value as usize) {
                    Some(nonzero) if value <= Self::MAX => Ok(Self(nonzero)),
                    _ => Err(SettingValueError::OutOfRange),
                }
            }
            const fn checked_default(value: u32) -> Self {
                match Self::new(value) {
                    Ok(value) => value,
                    Err(_) => panic!("invalid built-in setting default"),
                }
            }
            #[must_use]
            #[allow(
                clippy::cast_possible_truncation,
                reason = "Construction accepts only u32 values bounded by MAX"
            )]
            pub const fn get(self) -> u32 {
                self.0.get() as u32
            }
        }
        impl TryFrom<u32> for $name {
            type Error = SettingValueError;
            fn try_from(value: u32) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }
        impl From<$name> for u32 {
            fn from(value: $name) -> Self {
                value.get()
            }
        }
        impl SettingDomain for $name {
            const SPEC: ConfigValueSpec = ConfigValueSpec::Unsigned {
                min: 1,
                max: Self::MAX as u64,
            };
            fn parse(key: SettingKey, values: &[String]) -> Result<Self, SettingError> {
                whole_number(scalar(key, values)?)
                    .and_then(|value| Self::new(value).ok())
                    .ok_or_else(|| invalid(key, SettingValueError::OutOfRange))
            }
        }
    };
}

bounded!(TimeoutSeconds, 86_400);
bounded!(ConcurrencyLimit, 65_535);

impl TimeoutSeconds {
    #[must_use]
    pub const fn duration(self) -> std::time::Duration {
        std::time::Duration::from_secs(self.get() as u64)
    }
}

impl ConcurrencyLimit {
    #[must_use]
    pub const fn capacity(self) -> std::num::NonZeroUsize {
        self.0
    }
}

/// General network settings, inherited independently of named remotes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_timeout_seconds: Option<TimeoutSeconds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_timeout_seconds: Option<TimeoutSeconds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_timeout_seconds: Option<TimeoutSeconds>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_concurrency: Option<ConcurrencyLimit>,
}

/// Narrow service options; all defaults come from the setting declarations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkOptions {
    pub readiness_timeout: TimeoutSeconds,
    pub operation_timeout: TimeoutSeconds,
    pub io_timeout: TimeoutSeconds,
    pub request_concurrency: ConcurrencyLimit,
}

macro_rules! settings {
    ($(
        $key:ident, $field:ident: $ty:ty => $section:ident.$member:ident, $resolution:ident($default:expr),
        $description:literal, [$( $example:expr ),* $(,)?];
    )*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum SettingKey { $( $key, )* }

        impl SettingKey {
            pub const CANONICAL: [Self; settings!(@count $( $key )*)] = [$(Self::$key,)*];
            #[must_use]
            pub fn parse(value: &str) -> Option<Self> {
                match value { $( settings!(@path $section.$member) => Some(Self::$key), )* _ => None }
            }
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $( Self::$key => settings!(@path $section.$member), )* }
            }
            #[must_use]
            pub fn environment_name(self) -> String {
                format!("GAT_{}", self.as_str().replace('.', "_").to_ascii_uppercase())
            }
            #[must_use]
            pub(crate) const fn section(self) -> ConfigSection {
                match self { $( Self::$key => settings!(@section $section), )* }
            }
            #[must_use]
            pub(crate) const fn value_spec(self) -> ConfigValueSpec {
                match self { $( Self::$key => <$ty as SettingDomain>::SPEC, )* }
            }
            #[must_use]
            pub const fn cardinality(self) -> ValueCardinality {
                self.value_spec().cardinality()
            }
            #[must_use]
            pub(crate) const fn description(self) -> &'static str {
                match self { $( Self::$key => $description, )* }
            }
            #[must_use]
            pub(crate) const fn examples(self) -> &'static [ConfigDocValue] {
                match self { $( Self::$key => &[$( $example ),*], )* }
            }
            pub fn parse_values(self, values: &[String]) -> Result<SettingAssignment, SettingError> {
                match self { $( Self::$key => <$ty as SettingDomain>::parse(self, values).map(SettingAssignment::$key), )* }
            }
            #[must_use]
            pub const fn is_set(self, config: &Config) -> bool {
                match self { $( Self::$key => config.$section.$member.is_some(), )* }
            }
            #[must_use]
            pub fn read(self, config: &Config) -> Option<SettingAssignment> {
                match self { $( Self::$key => config.$section.$member.clone().map(SettingAssignment::$key), )* }
            }
            #[must_use]
            pub fn default_value(self) -> Option<SettingAssignment> {
                match self { $( Self::$key => settings!(@optional $resolution, defaults::$field()).map(SettingAssignment::$key), )* }
            }
            pub fn unset(self, config: &mut Config) {
                match self { $( Self::$key => config.$section.$member = None, )* }
            }
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum SettingAssignment { $( $key($ty), )* }
        impl SettingAssignment {
            #[must_use]
            pub const fn key(&self) -> SettingKey {
                match self { $( Self::$key(_) => SettingKey::$key, )* }
            }
            pub fn apply(self, config: &mut Config) {
                match self { $( Self::$key(value) => config.$section.$member = Some(value), )* }
            }
        }

        #[allow(clippy::missing_const_for_fn, reason = "Uniform catalog accessors include allocating list defaults")]
        mod defaults {
            use super::*;
            $( pub(super) fn $field() -> settings!(@type $resolution, $ty) { $default } )*
        }

        /// Moves every setting present in `source` into `target`, transferring
        /// owned lists instead of cloning them.
        pub(crate) fn merge_settings(target: &mut Config, source: &mut Config) {
            $( if let Some(value) = source.$section.$member.take() { target.$section.$member = Some(value); } )*
        }

        /// Partial general settings only; cannot contain a named resource.
        #[derive(Clone, Default, PartialEq, Eq)]
        pub struct SettingsLayer { $( $field: Option<$ty>, )* }
        impl SettingsLayer {
            #[must_use]
            pub fn get(&self, key: SettingKey) -> Option<SettingAssignment> {
                match key { $( SettingKey::$key => self.$field.clone().map(SettingAssignment::$key), )* }
            }
            pub fn set(&mut self, assignment: SettingAssignment) {
                match assignment { $( SettingAssignment::$key(value) => self.$field = Some(value), )* }
            }
            #[must_use]
            pub const fn contains(&self, key: SettingKey) -> bool {
                match key { $( SettingKey::$key => self.$field.is_some(), )* }
            }
            pub fn apply_to(&self, config: &mut Config) {
                $( if let Some(value) = &self.$field { config.$section.$member = Some(value.clone()); } )*
            }
        }
    };
    (@path $section:ident.$member:ident) => { concat!(stringify!($section), ".", stringify!($member)) };
    (@section cache) => { ConfigSection::Cache };
    (@section sync) => { ConfigSection::Sync };
    (@section lock) => { ConfigSection::Lock };
    (@section git) => { ConfigSection::GitIntegration };
    (@section network) => { ConfigSection::Network };
    (@type required, $ty:ty) => { $ty };
    (@type derived, $ty:ty) => { Option<$ty> };
    (@optional required, $value:expr) => { Some($value) };
    (@optional derived, $value:expr) => { $value };
    (@count $( $key:ident )*) => { <[()]>::len(&[$(settings!(@one $key)),*]) };
    (@one $key:ident) => { () };
}

settings! {
    CacheLocation, cache_location: CacheLocation => cache.location, derived(None),
        "Absolute cache path or a path relative to the repository root.",
        [ConfigDocValue::String("/mnt/gat-cache")];
    CacheMaterializationStrategy, materialization: MaterializationStrategy => cache.materialization_strategy, required(MaterializationStrategy::default()),
        "Ordered fallback modes used to materialize cached objects into the working tree.",
        [ConfigDocValue::List(&["reflink", "copy"])];
    CacheIngestStrategy, ingest: IngestStrategy => cache.ingest_strategy, required(IngestStrategy::Safe),
        "Copy-and-hash strategy used when publishing local files into the content-addressed cache.",
        [ConfigDocValue::String("safe")];
    SyncTrustState, trust_state: bool => sync.trust_state, required(false),
        "Trust recorded state for files whose tracked content is unchanged.",
        [ConfigDocValue::Boolean(true)];
    SyncAutoFetch, auto_fetch: bool => sync.auto_fetch, required(false),
        "Download the objects sync needs but the local cache lacks, then write their files.",
        [ConfigDocValue::Boolean(true)];
    SyncAutoRepair, auto_repair: bool => sync.auto_repair, required(false),
        "Re-fetch and rematerialize cache objects found corrupted during sync.",
        [ConfigDocValue::Boolean(true)];
    LockShardLevels, shard_levels: LockShardLevels => lock.shard_levels, required(LockShardLevels::FLAT),
        "Number of hash fan-out directory levels used by the persisted lock.",
        [ConfigDocValue::Unsigned(2)];
    GitManageGitignore, manage_gitignore: bool => git.manage_gitignore, required(true),
        "Keep a managed block of rules in the root `.gitignore` that hides every Gat-tracked path from Git.",
        [ConfigDocValue::Boolean(false)];
    GitIgnorePatterns, ignore_patterns: Vec<GitIgnorePattern> => git.ignore_patterns, required(Vec::new()),
        "Git ignore patterns Gat always writes into its managed `.gitignore` block. Each pattern must be a single line without a leading `!`.",
        [ConfigDocValue::List(&["*.safetensors", "/artifacts/**/*.bin"])];
    NetworkReadinessTimeout, readiness: TimeoutSeconds => network.readiness_timeout_seconds, required(const { TimeoutSeconds::checked_default(5) }),
        "Total budget in seconds for establishing remote readiness.",
        [ConfigDocValue::Unsigned(5)];
    NetworkOperationTimeout, operation: TimeoutSeconds => network.operation_timeout_seconds, required(const { TimeoutSeconds::checked_default(30) }),
        "Timeout in seconds for one attempt to look up a single remote object. `network.io_timeout_seconds` limits every other request.",
        [ConfigDocValue::Unsigned(60)];
    NetworkIoTimeout, io: TimeoutSeconds => network.io_timeout_seconds, required(const { TimeoutSeconds::checked_default(60) }),
        "Timeout in seconds for a remote to answer one request, and then for each read of the response body, not for an entire transfer. A request that sends data gets one more second per 16 KiB. Object lookups use `network.operation_timeout_seconds` instead.",
        [ConfigDocValue::Unsigned(60)];
    NetworkRequestConcurrency, requests: ConcurrencyLimit => network.request_concurrency, required(const { ConcurrencyLimit::checked_default(256) }),
        "Maximum simultaneous physical network requests per operation. Memory limits can keep transfers below it: at most 63 downloads run at once per remote and 127 overall.",
        [ConfigDocValue::Unsigned(256)];
}

impl std::fmt::Display for SettingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::fmt::Debug for SettingsLayer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsLayer").finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingChange {
    Set(SettingAssignment),
    Unset(SettingKey),
}

impl NetworkConfig {
    /// Resolve only the network fields, without cloning unrelated configuration.
    #[must_use]
    pub fn resolve(&self) -> NetworkOptions {
        NetworkOptions {
            readiness_timeout: self
                .readiness_timeout_seconds
                .unwrap_or_else(defaults::readiness),
            operation_timeout: self
                .operation_timeout_seconds
                .unwrap_or_else(defaults::operation),
            io_timeout: self.io_timeout_seconds.unwrap_or_else(defaults::io),
            request_concurrency: self.request_concurrency.unwrap_or_else(defaults::requests),
        }
    }
}

impl CacheConfig {
    #[must_use]
    pub fn materialization_strategy(&self) -> MaterializationStrategy {
        self.materialization_strategy
            .clone()
            .unwrap_or_else(defaults::materialization)
    }

    #[must_use]
    pub fn ingest_strategy(&self) -> IngestStrategy {
        self.ingest_strategy.unwrap_or_else(defaults::ingest)
    }
}

impl SyncConfig {
    #[must_use]
    pub fn trust_state(&self) -> bool {
        self.trust_state.unwrap_or_else(defaults::trust_state)
    }

    #[must_use]
    pub fn auto_fetch(&self) -> bool {
        self.auto_fetch.unwrap_or_else(defaults::auto_fetch)
    }

    #[must_use]
    pub fn auto_repair(&self) -> bool {
        self.auto_repair.unwrap_or_else(defaults::auto_repair)
    }
}

impl LockConfig {
    #[must_use]
    pub fn shard_levels(&self) -> LockShardLevels {
        self.shard_levels.unwrap_or_else(defaults::shard_levels)
    }
}

impl GitConfig {
    /// Whether Gat maintains its managed `.gitignore` block.
    #[must_use]
    pub fn manage_gitignore(&self) -> bool {
        self.manage_gitignore
            .unwrap_or_else(defaults::manage_gitignore)
    }

    /// The configured patterns, or the catalog default (no patterns) when unset.
    #[must_use]
    pub fn effective_ignore_patterns(&self) -> &[GitIgnorePattern] {
        self.ignore_patterns.as_deref().unwrap_or_default()
    }
}

impl Default for NetworkOptions {
    fn default() -> Self {
        NetworkConfig::default().resolve()
    }
}

trait SettingDomain: Sized {
    const SPEC: ConfigValueSpec;
    fn parse(key: SettingKey, values: &[String]) -> Result<Self, SettingError>;
}
const fn invalid(key: SettingKey, reason: SettingValueError) -> SettingError {
    SettingError::InvalidValue { key, reason }
}
fn scalar(key: SettingKey, values: &[String]) -> Result<&str, SettingError> {
    match values {
        [value] => Ok(value),
        _ => Err(invalid(
            key,
            SettingValueError::ScalarRequired { got: values.len() },
        )),
    }
}
/// Plain ASCII digits only: `u32::from_str` also accepts a leading `+`.
fn whole_number(text: &str) -> Option<u32> {
    (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}
impl SettingDomain for bool {
    const SPEC: ConfigValueSpec = ConfigValueSpec::Boolean;
    fn parse(key: SettingKey, values: &[String]) -> Result<Self, SettingError> {
        match scalar(key, values)? {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(invalid(key, SettingValueError::InvalidBoolean)),
        }
    }
}
impl SettingDomain for CacheLocation {
    const SPEC: ConfigValueSpec = ConfigValueSpec::Path;
    fn parse(key: SettingKey, values: &[String]) -> Result<Self, SettingError> {
        Self::try_from_path(std::path::PathBuf::from(scalar(key, values)?))
            .map_err(|reason| invalid(key, reason))
    }
}
impl SettingDomain for IngestStrategy {
    const SPEC: ConfigValueSpec = ConfigValueSpec::Enum {
        values: crate::config::INGEST_STRATEGIES,
    };
    fn parse(key: SettingKey, values: &[String]) -> Result<Self, SettingError> {
        scalar(key, values)?
            .parse()
            .map_err(|reason| invalid(key, reason))
    }
}
impl SettingDomain for MaterializationStrategy {
    const SPEC: ConfigValueSpec = ConfigValueSpec::List {
        element: ConfigElementSpec::MaterializationMode,
        empty: EmptyListPolicy::Forbidden,
        ordered: true,
        unique: true,
    };
    fn parse(key: SettingKey, values: &[String]) -> Result<Self, SettingError> {
        Self::from_values(values).map_err(|reason| invalid(key, reason))
    }
}
impl SettingDomain for LockShardLevels {
    const SPEC: ConfigValueSpec = ConfigValueSpec::Unsigned {
        min: 0,
        max: crate::config::MAX_SHARD_LEVELS as u64,
    };
    fn parse(key: SettingKey, values: &[String]) -> Result<Self, SettingError> {
        whole_number(scalar(key, values)?)
            .ok_or(SettingValueError::OutOfRange)
            .and_then(crate::config::validate_shard_levels)
            .map_err(|reason| invalid(key, reason))
    }
}
impl SettingDomain for Vec<GitIgnorePattern> {
    const SPEC: ConfigValueSpec = ConfigValueSpec::List {
        element: ConfigElementSpec::GitIgnorePattern,
        empty: EmptyListPolicy::Allowed,
        ordered: true,
        unique: false,
    };
    fn parse(_key: SettingKey, values: &[String]) -> Result<Self, SettingError> {
        Ok(values
            .iter()
            .map(GitIgnorePattern::parse)
            .collect::<Result<_, _>>()?)
    }
}

impl NetworkConfig {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Effective-setting provenance is independent of writable file scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingSource {
    Default,
    Scope(crate::config::ConfigScope),
    Environment(SettingKey),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_levels_accept_only_plain_supported_numbers() {
        let parse = |text: &str| SettingKey::LockShardLevels.parse_values(&[text.to_owned()]);
        for (text, levels) in [("0", 0), ("2", 2)] {
            assert_eq!(
                parse(text).unwrap(),
                SettingAssignment::LockShardLevels(LockShardLevels::new(levels).unwrap())
            );
        }
        for text in ["", "3", "300", "-1", "+1", "1.0", "many"] {
            assert!(
                matches!(
                    parse(text),
                    Err(SettingError::InvalidValue {
                        key: SettingKey::LockShardLevels,
                        reason: SettingValueError::OutOfRange,
                    })
                ),
                "{text:?}"
            );
        }
    }

    /// `GitConfig::effective_ignore_patterns` falls back to an empty slice
    /// without consulting the catalog; this keeps the two in agreement.
    #[test]
    fn effective_ignore_patterns_fallback_matches_the_catalog_default() {
        assert_eq!(
            GitConfig::default().effective_ignore_patterns(),
            defaults::ignore_patterns().as_slice()
        );
    }
}
