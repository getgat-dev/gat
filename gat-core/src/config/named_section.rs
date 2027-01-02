//! A `gat.yaml` section of named entries with an optional default.

use serde::de::{self, DeserializeSeed, IntoDeserializer, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;

/// The key of the default pointer, which no entry may be named.
pub const DEFAULT_KEY: &str = "default";

/// Named entries (`remotes:`, `selections:`) and the name of the default one.
///
/// Persisted as one mapping: an optional `default` key naming an entry, and
/// one key per entry. The serde implementations are written out instead of
/// derived with `#[serde(flatten)]`, which buffers the entries and so loses
/// the key path and position of any error inside one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedSection<N, E> {
    pub default: Option<N>,
    pub by_name: BTreeMap<N, E>,
}

impl<N, E> Default for NamedSection<N, E> {
    fn default() -> Self {
        Self {
            default: None,
            by_name: BTreeMap::new(),
        }
    }
}

impl<N: Ord, E> NamedSection<N, E> {
    pub(super) fn is_empty(&self) -> bool {
        self.default.is_none() && self.by_name.is_empty()
    }

    /// Layers `override_` over `self`: its entries replace same-name entries
    /// as a whole, and its default, if any, replaces the inherited one.
    pub(super) fn merged_with(mut self, override_: Self) -> Self {
        self.by_name.extend(override_.by_name);
        self.default = override_.default.or(self.default);
        self
    }
}

impl<N: Serialize, E: Serialize> Serialize for NamedSection<N, E> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let len = usize::from(self.default.is_some()) + self.by_name.len();
        let mut map = serializer.serialize_map(Some(len))?;
        if let Some(default) = &self.default {
            map.serialize_entry(DEFAULT_KEY, default)?;
        }
        for (name, entry) in &self.by_name {
            map.serialize_entry(name, entry)?;
        }
        map.end()
    }
}

impl<'de, N, E> Deserialize<'de> for NamedSection<N, E>
where
    N: Deserialize<'de> + Ord,
    E: Deserialize<'de>,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(SectionVisitor(PhantomData))
    }
}

struct SectionVisitor<N, E>(PhantomData<(N, E)>);

impl<'de, N, E> Visitor<'de> for SectionVisitor<N, E>
where
    N: Deserialize<'de> + Ord,
    E: Deserialize<'de>,
{
    type Value = NamedSection<N, E>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a map of named entries and an optional default")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut section = NamedSection::default();
        while let Some(key) = map.next_key_seed(KeySeed::<N>(PhantomData))? {
            match key {
                Key::Default => section.default = map.next_value()?,
                Key::Name(name) => {
                    section.by_name.insert(name, map.next_value()?);
                }
            }
        }
        Ok(section)
    }
}

enum Key<N> {
    Default,
    Name(N),
}

struct KeySeed<N>(PhantomData<N>);

impl<'de, N: Deserialize<'de>> DeserializeSeed<'de> for KeySeed<N> {
    type Value = Key<N>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Key<N>, D::Error> {
        deserializer.deserialize_str(self)
    }
}

impl<'de, N: Deserialize<'de>> Visitor<'de> for KeySeed<N> {
    type Value = Key<N>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an entry name")
    }

    fn visit_str<Er: de::Error>(self, key: &str) -> Result<Key<N>, Er> {
        if key == DEFAULT_KEY {
            return Ok(Key::Default);
        }
        N::deserialize(key.into_deserializer()).map(Key::Name)
    }
}
