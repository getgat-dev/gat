//! Typed documentation schema for every persisted `gat.yaml` field.
//!
//! General settings derive their rows from the [`SettingKey`] declarations;
//! only named-resource fields are described here by hand.

pub use crate::settings::SettingKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ConfigSection {
    Remotes,
    Cache,
    Sync,
    Selection,
    Lock,
    Mounts,
    Routes,
    GitIntegration,
    Network,
}

impl ConfigSection {
    pub const ALL: [Self; 9] = [
        Self::Remotes,
        Self::Cache,
        Self::Sync,
        Self::Selection,
        Self::Lock,
        Self::Mounts,
        Self::Routes,
        Self::GitIntegration,
        Self::Network,
    ];

    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Remotes => "Remotes",
            Self::Cache => "Cache",
            Self::Sync => "Sync",
            Self::Selection => "Selections",
            Self::Lock => "Lock",
            Self::Mounts => "Mounts",
            Self::Routes => "Routes",
            Self::GitIntegration => "Git integration",
            Self::Network => "Network",
        }
    }
}

/// A supported configuration path. Named fields and defaults cannot contain
/// arbitrary namespaces, missing fields, or unsupported field combinations.
///
/// ```compile_fail
/// use gat_core::config_keys::{ConfigPath, ResourceField};
/// let invalid = ConfigPath::ResourceField(ResourceField::RemotePath);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigPath {
    Setting(SettingKey),
    ResourceDefault(ResourceDefault),
    ResourceField(ResourceField),
}

impl ConfigPath {
    /// The documented field a dotted `key` addresses, if any. A named entry
    /// can contain dots, so its name is everything between the section and
    /// the final field.
    #[must_use]
    pub fn parse(key: &str) -> Option<Self> {
        let (namespace, rest) = key.split_once('.')?;
        let path = match rest.rsplit_once('.') {
            Some(("", _)) => return None,
            Some((name, field)) => {
                crate::config::ConfigKeyPath::from_keys([namespace, name, field])
            }
            None => crate::config::ConfigKeyPath::from_keys([namespace, rest]),
        };
        path.field_spec().map(|spec| spec.path)
    }

    #[must_use]
    pub const fn canonical(self) -> &'static str {
        match self {
            Self::Setting(key) => key.as_str(),
            Self::ResourceDefault(default) => default.canonical(),
            Self::ResourceField(field) => field.canonical(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueCardinality {
    Scalar,
    List,
}

/// A namespace owned by its resource command family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigResource {
    Remote,
    Route,
    Mount,
    Selection,
}

macro_rules! resource_fields {
    ($( $resource:ident, $namespace:literal => { $( $field:ident: $name:literal ),+ $(,)? } ),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ResourceField {
            $( $( $field, )+ )+
        }

        impl ResourceField {
            #[must_use]
            pub const fn canonical(self) -> &'static str {
                match self { $( $( Self::$field => concat!($namespace, ".<name>.", $name), )+ )+ }
            }

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self { $( $( Self::$field => $name, )+ )+ }
            }

            /// The named-resource section this field belongs to.
            #[must_use]
            pub const fn resource(self) -> ConfigResource {
                match self { $( $( Self::$field => ConfigResource::$resource, )+ )+ }
            }
        }

        impl ConfigResource {
            /// The `gat.yaml` section key holding this resource's entries.
            #[must_use]
            pub const fn namespace(self) -> &'static str {
                match self { $( Self::$resource => $namespace, )+ }
            }

            /// Recognize namespaces, including unknown fields, without depending
            /// on the documentation registry.
            #[must_use]
            pub fn from_key(key: &str) -> Option<Self> {
                match key.split('.').next()? {
                    $( $namespace => Some(Self::$resource), )+
                    _ => None,
                }
            }
        }
    };
}

resource_fields! {
    Remote, "remotes" => { RemoteUrl: "url" },
    Route, "routes" => { RoutePath: "path", RouteRemote: "remote" },
    Mount, "mounts" => {
        MountUrl: "url", MountTarget: "target", MountPath: "path",
        MountRevision: "rev", MountRevisionLock: "rev_lock",
        MountInclude: "include", MountExclude: "exclude",
    },
    Selection, "selections" => {
        SelectionPath: "path", SelectionInclude: "include", SelectionExclude: "exclude",
    },
}

/// Only remotes and selections have a named-resource default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceDefault {
    Remote,
    Selection,
}

impl ResourceDefault {
    #[must_use]
    pub const fn canonical(self) -> &'static str {
        match self {
            Self::Remote => "remotes.default",
            Self::Selection => "selections.default",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyListPolicy {
    Allowed,
    MeansEverything,
    Forbidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigElementSpec {
    String,
    Glob,
    GitIgnorePattern,
    MaterializationMode,
}

impl ConfigElementSpec {
    /// The closed set of accepted spellings, when the element is an
    /// enumeration.
    #[must_use]
    pub const fn values(self) -> Option<&'static [&'static str]> {
        match self {
            Self::MaterializationMode => Some(crate::config::MATERIALIZATION_MODES),
            Self::String | Self::Glob | Self::GitIgnorePattern => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigValueSpec {
    Boolean,
    String,
    Path,
    GitLocation,
    RemoteUrl,
    Unsigned {
        min: Option<u64>,
        max: Option<u64>,
    },
    Enum {
        values: &'static [&'static str],
    },
    List {
        element: ConfigElementSpec,
        empty: EmptyListPolicy,
        ordered: bool,
        unique: bool,
    },
}

impl ConfigValueSpec {
    #[must_use]
    pub const fn cardinality(self) -> ValueCardinality {
        match self {
            Self::List { .. } => ValueCardinality::List,
            _ => ValueCardinality::Scalar,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigDocValue {
    Boolean(bool),
    Unsigned(u64),
    String(&'static str),
    List(&'static [&'static str]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistedDefault {
    Unset,
    Value(ConfigDocValue),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveDefault {
    Setting(SettingKey),
    SameAsPersisted,
    Value(ConfigDocValue),
    Derived(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigDefault {
    pub persisted: PersistedDefault,
    pub effective: EffectiveDefault,
}

const UNSET: ConfigDefault = ConfigDefault {
    persisted: PersistedDefault::Unset,
    effective: EffectiveDefault::SameAsPersisted,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigSetter {
    Command { path: &'static str },
    Automatic { description: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigFieldSpec {
    pub path: ConfigPath,
    pub section: ConfigSection,
    pub value: ConfigValueSpec,
    pub default: ConfigDefault,
    pub description: &'static str,
    pub setter: ConfigSetter,
    pub examples: &'static [ConfigDocValue],
}

const EMPTY_LIST: ConfigDefault = ConfigDefault {
    persisted: PersistedDefault::Unset,
    effective: EffectiveDefault::Value(ConfigDocValue::List(&[])),
};
const ALL_PATHS: ConfigDefault = ConfigDefault {
    persisted: PersistedDefault::Unset,
    effective: EffectiveDefault::Derived("all tracked paths under the selected path"),
};
impl SettingKey {
    #[must_use]
    const fn field_spec(self) -> ConfigFieldSpec {
        ConfigFieldSpec {
            path: ConfigPath::Setting(self),
            section: self.section(),
            value: self.value_spec(),
            default: ConfigDefault {
                persisted: PersistedDefault::Unset,
                effective: EffectiveDefault::Setting(self),
            },
            description: self.description(),
            setter: ConfigSetter::Command { path: "config" },
            examples: self.examples(),
        }
    }
}

/// Every documented field: general settings, then named-resource fields.
pub fn config_fields() -> impl Iterator<Item = ConfigFieldSpec> {
    SettingKey::CANONICAL
        .into_iter()
        .map(SettingKey::field_spec)
        .chain(RESOURCE_FIELDS.iter().copied())
}

const RESOURCE_FIELDS: &[ConfigFieldSpec] = &[
    ConfigFieldSpec {
        path: ConfigPath::ResourceDefault(ResourceDefault::Remote),
        section: ConfigSection::Remotes,
        value: ConfigValueSpec::String,
        default: UNSET,
        description: "Name of the remote used when no explicit remote or more-specific route applies.",
        setter: ConfigSetter::Command {
            path: "remote default",
        },
        examples: &[ConfigDocValue::String("origin")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::RemoteUrl),
        section: ConfigSection::Remotes,
        value: ConfigValueSpec::RemoteUrl,
        default: UNSET,
        description: "Object-storage URL for one named remote.",
        setter: ConfigSetter::Command { path: "remote add" },
        examples: &[ConfigDocValue::String("s3://example-bucket/project")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceDefault(ResourceDefault::Selection),
        section: ConfigSection::Selection,
        value: ConfigValueSpec::String,
        default: UNSET,
        description: "Optional default selection name. Inherits independently of named definitions. Without a default, operations select the whole repository. Adding a selection never chooses a default.",
        setter: ConfigSetter::Command {
            path: "selection default",
        },
        examples: &[ConfigDocValue::String("runtime")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::SelectionPath),
        section: ConfigSection::Selection,
        value: ConfigValueSpec::Path,
        default: ConfigDefault {
            persisted: PersistedDefault::Unset,
            effective: EffectiveDefault::Value(ConfigDocValue::String(".")),
        },
        description: "Literal file or directory relative to the repository root. Same-name definitions replace as a whole across layers. An empty definition selects everything.",
        setter: ConfigSetter::Command {
            path: "selection add",
        },
        examples: &[ConfigDocValue::String("models")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::SelectionInclude),
        section: ConfigSection::Selection,
        value: ConfigValueSpec::List {
            element: ConfigElementSpec::Glob,
            empty: EmptyListPolicy::MeansEverything,
            ordered: true,
            unique: false,
        },
        default: ALL_PATHS,
        description: "Include patterns relative to the selected path for sync, pull, fetch, ls-files, status, diff, and push. Any explicit --path, --include, or --exclude replaces the complete configured selection.",
        setter: ConfigSetter::Command {
            path: "selection add",
        },
        examples: &[ConfigDocValue::List(&["data/**", "models/**"])],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::SelectionExclude),
        section: ConfigSection::Selection,
        value: ConfigValueSpec::List {
            element: ConfigElementSpec::Glob,
            empty: EmptyListPolicy::Allowed,
            ordered: true,
            unique: false,
        },
        default: EMPTY_LIST,
        description: "Exclude patterns relative to the selected path. Exclusions win. Explicit CLI selection replaces the complete configured selection.",
        setter: ConfigSetter::Command {
            path: "selection add",
        },
        examples: &[ConfigDocValue::List(&["tmp/**"])],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::MountUrl),
        section: ConfigSection::Mounts,
        value: ConfigValueSpec::GitLocation,
        default: UNSET,
        description: "Git repository from which this mount imports tracked rows. Relative local paths start at the destination repository root.",
        setter: ConfigSetter::Command { path: "mount add" },
        examples: &[ConfigDocValue::String("../models")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::MountTarget),
        section: ConfigSection::Mounts,
        value: ConfigValueSpec::Path,
        default: ConfigDefault {
            persisted: PersistedDefault::Unset,
            effective: EffectiveDefault::Derived("repository name from the mount URL"),
        },
        description: "Destination subtree owned by the mount.",
        setter: ConfigSetter::Command { path: "mount add" },
        examples: &[ConfigDocValue::String("releases/resnet")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::MountPath),
        section: ConfigSection::Mounts,
        value: ConfigValueSpec::Path,
        default: ConfigDefault {
            persisted: PersistedDefault::Value(ConfigDocValue::String(".")),
            effective: EffectiveDefault::SameAsPersisted,
        },
        description: "Subtree inside the source repository from which rows are selected.",
        setter: ConfigSetter::Command { path: "mount add" },
        examples: &[ConfigDocValue::String("exports")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::MountRevision),
        section: ConfigSection::Mounts,
        value: ConfigValueSpec::String,
        default: ConfigDefault {
            persisted: PersistedDefault::Unset,
            effective: EffectiveDefault::Derived("source repository HEAD"),
        },
        description: "Git revision the mount tracks.",
        setter: ConfigSetter::Command { path: "mount add" },
        examples: &[ConfigDocValue::String("main")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::MountRevisionLock),
        section: ConfigSection::Mounts,
        value: ConfigValueSpec::String,
        default: UNSET,
        description: "Exact commit resolved from the requested mount revision.",
        setter: ConfigSetter::Automatic {
            description: "resolved automatically by {{command:mount add}} and {{command:mount update}}",
        },
        examples: &[],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::MountInclude),
        section: ConfigSection::Mounts,
        value: ConfigValueSpec::List {
            element: ConfigElementSpec::Glob,
            empty: EmptyListPolicy::MeansEverything,
            ordered: true,
            unique: false,
        },
        default: ALL_PATHS,
        description: "Glob patterns selecting source rows relative to the mount path.",
        setter: ConfigSetter::Command { path: "mount add" },
        examples: &[ConfigDocValue::List(&["**/*.onnx"])],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::MountExclude),
        section: ConfigSection::Mounts,
        value: ConfigValueSpec::List {
            element: ConfigElementSpec::Glob,
            empty: EmptyListPolicy::Allowed,
            ordered: true,
            unique: false,
        },
        default: EMPTY_LIST,
        description: "Glob patterns excluded from the mount selection.",
        setter: ConfigSetter::Command { path: "mount add" },
        examples: &[ConfigDocValue::List(&["tests/**"])],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::RoutePath),
        section: ConfigSection::Routes,
        value: ConfigValueSpec::Path,
        default: UNSET,
        description: "Root-relative tracked-path prefix served by the route.",
        setter: ConfigSetter::Command { path: "route add" },
        examples: &[ConfigDocValue::String("data/datasets")],
    },
    ConfigFieldSpec {
        path: ConfigPath::ResourceField(ResourceField::RouteRemote),
        section: ConfigSection::Routes,
        value: ConfigValueSpec::String,
        default: UNSET,
        description: "Named remote that serves the route's path.",
        setter: ConfigSetter::Command { path: "route add" },
        examples: &[ConfigDocValue::String("backup")],
    },
];

impl ConfigFieldSpec {
    /// The environment variable that overrides this field, if any.
    #[must_use]
    pub fn environment_override(&self) -> Option<String> {
        match self.path {
            ConfigPath::Setting(key) => Some(key.environment_name()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn resource_namespaces_recognize_unknown_fields_but_not_similar_prefixes() {
        for (namespace, resource) in [
            ("remotes", ConfigResource::Remote),
            ("routes", ConfigResource::Route),
            ("mounts", ConfigResource::Mount),
            ("selections", ConfigResource::Selection),
        ] {
            assert_eq!(ConfigResource::from_key(namespace), Some(resource));
            assert_eq!(resource.namespace(), namespace);
            assert_eq!(
                ConfigResource::from_key(&format!("{namespace}.unknown.field")),
                Some(resource)
            );
            assert_eq!(
                ConfigResource::from_key(&format!("{namespace}_other.field")),
                None
            );
        }
        assert_eq!(
            ConfigResource::from_key("network.request_concurrency"),
            None
        );
        assert_eq!(ConfigResource::from_key(""), None);
    }

    #[test]
    fn removed_sync_filters_are_not_config_keys() {
        assert_eq!(SettingKey::parse("sync.include"), None);
        assert_eq!(SettingKey::parse("sync.exclude"), None);
    }

    #[test]
    fn every_key_is_unique() {
        let keys = config_fields()
            .map(|spec| spec.path.canonical())
            .collect::<HashSet<_>>();
        assert_eq!(keys.len(), config_fields().count());
    }

    #[test]
    fn semantic_constants_drive_documented_ranges_and_enums() {
        let shards = config_fields()
            .find(|spec| spec.path.canonical() == "lock.shard_levels")
            .unwrap();
        assert!(matches!(
            shards.value,
            ConfigValueSpec::Unsigned {
                min: Some(0),
                max: Some(max)
            } if max == u64::from(crate::config::MAX_SHARD_LEVELS)
        ));
        let ingest = config_fields()
            .find(|spec| spec.path.canonical() == "cache.ingest_strategy")
            .unwrap();
        assert!(matches!(
            ingest.value,
            ConfigValueSpec::Enum { values } if values == crate::config::INGEST_STRATEGIES
        ));
        assert_eq!(
            ["reflink", "hardlink", "symlink", "copy"],
            crate::config::MaterializationMode::ALL.map(crate::config::MaterializationMode::as_str)
        );
        assert_eq!(
            ConfigElementSpec::MaterializationMode.values(),
            Some(&["reflink", "hardlink", "symlink", "copy"][..])
        );
    }

    #[test]
    fn every_persisted_section_and_named_field_is_documented() {
        let sections = config_fields()
            .map(|spec| spec.section)
            .collect::<HashSet<_>>();
        assert_eq!(
            sections,
            ConfigSection::ALL.into_iter().collect::<HashSet<_>>()
        );
        for key in [
            "remotes.<name>.url",
            "mounts.<name>.url",
            "mounts.<name>.target",
            "mounts.<name>.path",
            "mounts.<name>.rev",
            "mounts.<name>.rev_lock",
            "mounts.<name>.include",
            "mounts.<name>.exclude",
            "routes.<name>.path",
            "routes.<name>.remote",
        ] {
            assert!(
                config_fields().any(|spec| spec.path.canonical() == key),
                "missing {key}"
            );
        }
    }

    #[test]
    fn hand_written_rows_describe_only_named_resources() {
        for spec in RESOURCE_FIELDS {
            assert!(
                !matches!(spec.path, ConfigPath::Setting(_))
                    && !matches!(spec.default.effective, EffectiveDefault::Setting(_))
                    && spec.setter != ConfigSetter::Command { path: "config" },
                "{}",
                spec.path.canonical()
            );
        }
    }
}
