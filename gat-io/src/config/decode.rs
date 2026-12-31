//! The one `gat.yaml` decode: the YAML library's own deserializer, observed
//! by a transparent adapter that records where and why a decode fails.
//!
//! The YAML library reports schema failures only as message text. The
//! adapter wraps every deserializer, visitor, and access the decode passes
//! through and hands the schema types an error type of its own, so serde's
//! typed callbacks (`unknown_field`, `missing_field`, ...) are observed
//! directly. Each such error is lowered back to the YAML library's error at
//! the boundary where it was raised, so the library still attaches the
//! position of the offending node; the key path is collected while the
//! failure unwinds. Parser messages are never inspected.
//!
//! The adapter also rejects a repeated mapping key, which the YAML library
//! accepts in typed maps by keeping the last value.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt;

use gat_core::config::{
    ConfigDocumentLocation, ConfigDocumentProblem, ConfigKeyPath, ConfigKeySegment,
};
use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Visitor};

/// A rejected document: the typed account plus the parser error behind it.
#[derive(Debug)]
pub(super) struct Rejection {
    pub problem: ConfigDocumentProblem,
    pub location: Option<ConfigDocumentLocation>,
    pub source: yaml_serde::Error,
}

/// Decodes `text` as `T` in a single pass. Only a failed decode parses the
/// text again, to check its YAML syntax.
pub(super) fn decode<'de, T: Deserialize<'de>>(text: &'de str) -> Result<T, Rejection> {
    let trail = Trail::default();
    let error = match TrackedSeed::new(std::marker::PhantomData::<T>, &trail)
        .deserialize(yaml_serde::Deserializer::from_str(text))
    {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    // A schema failure the parser met before a syntax error further on may
    // be an artifact of that error, so syntax is reported first.
    if let Err(syntax) = yaml_serde::from_str::<de::IgnoredAny>(text) {
        return Err(Rejection {
            problem: ConfigDocumentProblem::InvalidYaml,
            location: location(&syntax),
            source: syntax,
        });
    }
    Err(Rejection {
        problem: trail.into_problem(),
        location: location(&error),
        source: error,
    })
}

fn location(error: &yaml_serde::Error) -> Option<ConfigDocumentLocation> {
    error.location().map(|location| ConfigDocumentLocation {
        line: location.line(),
        column: location.column(),
    })
}

/// How a schema type rejected the document.
#[derive(Debug, Clone, Copy)]
enum Rejected {
    UnknownKey,
    DuplicateKey,
    MissingKey(&'static str),
    InvalidValue,
}

/// Where and why the decode failed. Nothing is written on success.
#[derive(Default)]
struct Trail {
    rejected: Cell<Option<Rejected>>,
    /// Innermost first, appended while the failure unwinds.
    segments: RefCell<Vec<ConfigKeySegment>>,
}

impl Trail {
    fn record(&self, rejected: Rejected) {
        // The innermost (first) rejection is the cause; serde does not
        // recover from errors inside the schema, so there is no other.
        if self.rejected.get().is_none() {
            self.rejected.set(Some(rejected));
        }
    }

    fn push(&self, segment: ConfigKeySegment) {
        self.segments.borrow_mut().push(segment);
    }

    fn into_problem(self) -> ConfigDocumentProblem {
        let mut segments = self.segments.into_inner();
        segments.reverse();
        match self.rejected.get() {
            Some(Rejected::UnknownKey) => {
                ConfigDocumentProblem::UnknownKey(ConfigKeyPath::from_segments(segments))
            }
            Some(Rejected::DuplicateKey) => {
                ConfigDocumentProblem::DuplicateKey(ConfigKeyPath::from_segments(segments))
            }
            Some(Rejected::MissingKey(field)) => {
                segments.push(ConfigKeySegment::Key(field.to_owned()));
                ConfigDocumentProblem::MissingKey(ConfigKeyPath::from_segments(segments))
            }
            // The parser itself rejects values of the wrong YAML type.
            Some(Rejected::InvalidValue) | None => {
                ConfigDocumentProblem::InvalidValue(ConfigKeyPath::from_segments(segments))
            }
        }
    }
}

/// The error type the schema types see. A rejection by the schema stays
/// typed until it is lowered to the parser's error `E`; an error from the
/// parser is carried through unchanged.
#[derive(Debug)]
enum Probe<E> {
    Inner(E),
    Custom(String),
    UnknownField(String, &'static [&'static str]),
    MissingField(&'static str),
}

impl<E: de::Error> Probe<E> {
    /// Converts to the parser's error at the boundary where the failure was
    /// raised, recording a schema rejection. The lowered error carries the
    /// message the parser would have produced without the adapter.
    fn lower(self, trail: &Trail) -> E {
        match self {
            Self::Inner(error) => error,
            Self::Custom(message) => {
                trail.record(Rejected::InvalidValue);
                E::custom(message)
            }
            Self::UnknownField(field, expected) => {
                trail.record(Rejected::UnknownKey);
                E::unknown_field(&field, expected)
            }
            Self::MissingField(field) => {
                trail.record(Rejected::MissingKey(field));
                E::missing_field(field)
            }
        }
    }
}

impl<E: fmt::Display> fmt::Display for Probe<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inner(error) => error.fmt(formatter),
            Self::Custom(message) => formatter.write_str(message),
            Self::UnknownField(field, _) => write!(formatter, "unknown field `{field}`"),
            Self::MissingField(field) => write!(formatter, "missing field `{field}`"),
        }
    }
}

impl<E: de::Error> std::error::Error for Probe<E> {}

impl<E: de::Error> de::Error for Probe<E> {
    fn custom<T: fmt::Display>(message: T) -> Self {
        Self::Custom(message.to_string())
    }

    fn unknown_field(field: &str, expected: &'static [&'static str]) -> Self {
        Self::UnknownField(field.to_owned(), expected)
    }

    fn missing_field(field: &'static str) -> Self {
        Self::MissingField(field)
    }
}

/// The keys of one mapping, recorded as they are decoded and borrowed from
/// the document whenever the parser allows.
#[derive(Default)]
struct Keys<'de> {
    /// The key of the entry being decoded.
    current: Option<Cow<'de, str>>,
    seen: BTreeSet<Cow<'de, str>>,
}

/// Where a mapping key is recorded while it is decoded.
type KeySlot<'a, 'de> = Option<&'a mut Keys<'de>>;

/// Decodes one value through the adapter. For a mapping key, `key`
/// records the key's text.
struct TrackedSeed<'a, 'de, S> {
    seed: S,
    trail: &'a Trail,
    key: KeySlot<'a, 'de>,
}

impl<'a, S> TrackedSeed<'a, '_, S> {
    const fn new(seed: S, trail: &'a Trail) -> Self {
        Self {
            seed,
            trail,
            key: None,
        }
    }
}

impl<'de, S: DeserializeSeed<'de>> DeserializeSeed<'de> for TrackedSeed<'_, 'de, S> {
    type Value = S::Value;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<S::Value, D::Error> {
        self.seed
            .deserialize(Tracked {
                inner: deserializer,
                trail: self.trail,
                key: self.key,
            })
            .map_err(|error| error.lower(self.trail))
    }
}

struct Tracked<'a, 'de, D> {
    inner: D,
    trail: &'a Trail,
    key: KeySlot<'a, 'de>,
}

impl<'a, 'de, D> Tracked<'a, 'de, D> {
    const fn new(inner: D, trail: &'a Trail) -> Self {
        Self {
            inner,
            trail,
            key: None,
        }
    }

    fn visitor<V>(self, visitor: V) -> (D, TrackedVisitor<'a, 'de, V>) {
        (
            self.inner,
            TrackedVisitor {
                inner: visitor,
                trail: self.trail,
                key: self.key,
            },
        )
    }
}

macro_rules! forward_deserialize {
    ($($method:ident($($arg:ident: $ty:ty),*);)*) => {$(
        fn $method<V: Visitor<'de>>(self, $($arg: $ty,)* visitor: V) -> Result<V::Value, Self::Error> {
            let (inner, visitor) = self.visitor(visitor);
            inner.$method($($arg,)* visitor).map_err(Probe::Inner)
        }
    )*};
}

impl<'de, D: de::Deserializer<'de>> de::Deserializer<'de> for Tracked<'_, 'de, D> {
    type Error = Probe<D::Error>;

    forward_deserialize! {
        deserialize_any(); deserialize_bool(); deserialize_i8(); deserialize_i16();
        deserialize_i32(); deserialize_i64(); deserialize_i128(); deserialize_u8();
        deserialize_u16(); deserialize_u32(); deserialize_u64(); deserialize_u128();
        deserialize_f32(); deserialize_f64(); deserialize_char(); deserialize_str();
        deserialize_string(); deserialize_bytes(); deserialize_byte_buf(); deserialize_option();
        deserialize_unit(); deserialize_seq(); deserialize_map(); deserialize_identifier();
        deserialize_ignored_any();
        deserialize_unit_struct(name: &'static str);
        deserialize_newtype_struct(name: &'static str);
        deserialize_tuple(len: usize);
        deserialize_tuple_struct(name: &'static str, len: usize);
        deserialize_struct(name: &'static str, fields: &'static [&'static str]);
        deserialize_enum(name: &'static str, variants: &'static [&'static str]);
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

struct TrackedVisitor<'a, 'de, V> {
    inner: V,
    trail: &'a Trail,
    key: KeySlot<'a, 'de>,
}

impl<'de, V> TrackedVisitor<'_, 'de, V> {
    /// Records the text of a mapping key. Rejecting a repeated key here
    /// gives the failure the position and key path of the repetition.
    fn record_key<E: de::Error>(&mut self, key: impl FnOnce() -> Cow<'de, str>) -> Result<(), E> {
        if let Some(keys) = self.key.as_deref_mut() {
            let key = key();
            keys.current = Some(key.clone());
            if !keys.seen.insert(key) {
                self.trail.record(Rejected::DuplicateKey);
                return Err(E::custom("duplicate key"));
            }
        }
        Ok(())
    }
}

macro_rules! forward_visit {
    ($($method:ident($ty:ty);)*) => {$(
        fn $method<E: de::Error>(self, value: $ty) -> Result<V::Value, E> {
            self.inner.$method::<Probe<E>>(value).map_err(|error| error.lower(self.trail))
        }
    )*};
}

impl<'de, V: Visitor<'de>> Visitor<'de> for TrackedVisitor<'_, 'de, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    forward_visit! {
        visit_bool(bool); visit_i8(i8); visit_i16(i16); visit_i32(i32); visit_i64(i64);
        visit_i128(i128); visit_u8(u8); visit_u16(u16); visit_u32(u32); visit_u64(u64);
        visit_u128(u128); visit_f32(f32); visit_f64(f64); visit_char(char);
        visit_bytes(&[u8]); visit_borrowed_bytes(&'de [u8]); visit_byte_buf(Vec<u8>);
    }

    fn visit_str<E: de::Error>(mut self, value: &str) -> Result<V::Value, E> {
        self.record_key(|| Cow::Owned(value.to_owned()))?;
        self.inner
            .visit_str::<Probe<E>>(value)
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_borrowed_str<E: de::Error>(mut self, value: &'de str) -> Result<V::Value, E> {
        self.record_key(|| Cow::Borrowed(value))?;
        self.inner
            .visit_borrowed_str::<Probe<E>>(value)
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_string<E: de::Error>(mut self, value: String) -> Result<V::Value, E> {
        self.record_key(|| Cow::Owned(value.clone()))?;
        self.inner
            .visit_string::<Probe<E>>(value)
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_none<E: de::Error>(self) -> Result<V::Value, E> {
        self.inner
            .visit_none::<Probe<E>>()
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_unit<E: de::Error>(self) -> Result<V::Value, E> {
        self.inner
            .visit_unit::<Probe<E>>()
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_some<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<V::Value, D::Error> {
        self.inner
            .visit_some(Tracked::new(deserializer, self.trail))
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_newtype_struct<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<V::Value, D::Error> {
        self.inner
            .visit_newtype_struct(Tracked::new(deserializer, self.trail))
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, seq: A) -> Result<V::Value, A::Error> {
        self.inner
            .visit_seq(TrackedSeq {
                inner: seq,
                trail: self.trail,
                index: 0,
            })
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<V::Value, A::Error> {
        self.inner
            .visit_map(TrackedMap {
                inner: map,
                trail: self.trail,
                keys: Keys::default(),
            })
            .map_err(|error| error.lower(self.trail))
    }

    fn visit_enum<A: de::EnumAccess<'de>>(self, data: A) -> Result<V::Value, A::Error> {
        self.inner
            .visit_enum(TrackedEnum {
                inner: data,
                trail: self.trail,
            })
            .map_err(|error| error.lower(self.trail))
    }
}

struct TrackedSeq<'a, A> {
    inner: A,
    trail: &'a Trail,
    index: usize,
}

impl<'de, A: de::SeqAccess<'de>> de::SeqAccess<'de> for TrackedSeq<'_, A> {
    type Error = Probe<A::Error>;

    fn next_element_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<Option<S::Value>, Self::Error> {
        let element = self
            .inner
            .next_element_seed(TrackedSeed::new(seed, self.trail))
            .map_err(|error| {
                self.trail.push(ConfigKeySegment::Index(self.index));
                Probe::Inner(error)
            })?;
        self.index += 1;
        Ok(element)
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct TrackedMap<'a, 'de, A> {
    inner: A,
    trail: &'a Trail,
    keys: Keys<'de>,
}

impl<'de, A> TrackedMap<'_, 'de, A> {
    fn unwind(&mut self, error: A::Error) -> Probe<A::Error>
    where
        A: de::MapAccess<'de>,
    {
        if let Some(key) = self.keys.current.take() {
            self.trail.push(ConfigKeySegment::Key(key.into_owned()));
        }
        Probe::Inner(error)
    }
}

impl<'de, A: de::MapAccess<'de>> de::MapAccess<'de> for TrackedMap<'_, 'de, A> {
    type Error = Probe<A::Error>;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        self.keys.current = None;
        let result = self.inner.next_key_seed(TrackedSeed {
            seed,
            trail: self.trail,
            key: Some(&mut self.keys),
        });
        result.map_err(|error| self.unwind(error))
    }

    fn next_value_seed<S: DeserializeSeed<'de>>(
        &mut self,
        seed: S,
    ) -> Result<S::Value, Self::Error> {
        let result = self
            .inner
            .next_value_seed(TrackedSeed::new(seed, self.trail));
        result.map_err(|error| self.unwind(error))
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct TrackedEnum<'a, A> {
    inner: A,
    trail: &'a Trail,
}

impl<'de, 'a, A: de::EnumAccess<'de>> de::EnumAccess<'de> for TrackedEnum<'a, A> {
    type Error = Probe<A::Error>;
    type Variant = TrackedEnum<'a, A::Variant>;

    fn variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<(S::Value, Self::Variant), Self::Error> {
        let (value, variant) = self
            .inner
            .variant_seed(TrackedSeed::new(seed, self.trail))
            .map_err(Probe::Inner)?;
        Ok((
            value,
            TrackedEnum {
                inner: variant,
                trail: self.trail,
            },
        ))
    }
}

impl<'de, A: de::VariantAccess<'de>> de::VariantAccess<'de> for TrackedEnum<'_, A> {
    type Error = Probe<A::Error>;

    fn unit_variant(self) -> Result<(), Self::Error> {
        self.inner.unit_variant().map_err(Probe::Inner)
    }

    fn newtype_variant_seed<S: DeserializeSeed<'de>>(
        self,
        seed: S,
    ) -> Result<S::Value, Self::Error> {
        self.inner
            .newtype_variant_seed(TrackedSeed::new(seed, self.trail))
            .map_err(Probe::Inner)
    }

    fn tuple_variant<V: Visitor<'de>>(
        self,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner
            .tuple_variant(
                len,
                TrackedVisitor {
                    inner: visitor,
                    trail: self.trail,
                    key: None,
                },
            )
            .map_err(Probe::Inner)
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner
            .struct_variant(
                fields,
                TrackedVisitor {
                    inner: visitor,
                    trail: self.trail,
                    key: None,
                },
            )
            .map_err(Probe::Inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reject(text: &str) -> (ConfigDocumentProblem, Option<(usize, usize)>) {
        let rejection = decode::<super::super::ConfigInput>(text).unwrap_err();
        (
            rejection.problem,
            rejection
                .location
                .map(|location| (location.line, location.column)),
        )
    }

    /// The category and key path come from the decode itself, and the
    /// position names the offending key or value, inside named entries too.
    #[test]
    fn rejections_name_their_category_key_path_and_position() {
        for (text, problem, location) in [
            ("remotes: [\n", ConfigDocumentProblem::InvalidYaml, (2, 1)),
            // Syntax is reported before an earlier schema failure.
            (
                "foo: 1\nbar: [\n",
                ConfigDocumentProblem::InvalidYaml,
                (3, 1),
            ),
            (
                "foo: 1\n",
                ConfigDocumentProblem::UnknownKey(ConfigKeyPath::from_keys(["foo"])),
                (1, 1),
            ),
            (
                "remotes:\n  origin:\n    urll: s3://x\n",
                ConfigDocumentProblem::UnknownKey(ConfigKeyPath::from_keys([
                    "remotes", "origin", "urll",
                ])),
                (3, 5),
            ),
            (
                "remotes:\n  default: origin\n  origin: {}\n",
                ConfigDocumentProblem::MissingKey(ConfigKeyPath::from_keys([
                    "remotes", "origin", "url",
                ])),
                (3, 11),
            ),
            (
                "selections:\n  models:\n    paths: models\n",
                ConfigDocumentProblem::UnknownKey(ConfigKeyPath::from_keys([
                    "selections",
                    "models",
                    "paths",
                ])),
                (3, 5),
            ),
            (
                "routes:\n  models:\n    path: models\n    remoet: bulk\n",
                ConfigDocumentProblem::UnknownKey(ConfigKeyPath::from_keys([
                    "routes", "models", "remoet",
                ])),
                (4, 5),
            ),
            (
                "mounts:\n  m:\n    url: ../x\n    traget: m\n",
                ConfigDocumentProblem::UnknownKey(ConfigKeyPath::from_keys([
                    "mounts", "m", "traget",
                ])),
                (4, 5),
            ),
            (
                "cache:\n  locaton: /tmp\n",
                ConfigDocumentProblem::UnknownKey(ConfigKeyPath::from_keys(["cache", "locaton"])),
                (2, 3),
            ),
            (
                "mounts:\n  m:\n    url: ../x\n    target: m\n    include: x\n",
                ConfigDocumentProblem::InvalidValue(ConfigKeyPath::from_keys([
                    "mounts", "m", "include",
                ])),
                (5, 14),
            ),
            (
                "sync:\n  auto_fetch: maybe\n",
                ConfigDocumentProblem::InvalidValue(ConfigKeyPath::from_keys([
                    "sync",
                    "auto_fetch",
                ])),
                (2, 15),
            ),
            (
                "lock:\n  shard_levels: many\n",
                ConfigDocumentProblem::InvalidValue(ConfigKeyPath::from_keys([
                    "lock",
                    "shard_levels",
                ])),
                (2, 17),
            ),
            (
                "lock:\n  shard_levels: 3\n",
                ConfigDocumentProblem::InvalidValue(ConfigKeyPath::from_keys([
                    "lock",
                    "shard_levels",
                ])),
                (2, 3),
            ),
            (
                "cache:\n  materialization_strategy: [copy, teleport]\n",
                ConfigDocumentProblem::InvalidValue(ConfigKeyPath::from_segments(vec![
                    ConfigKeySegment::Key("cache".to_owned()),
                    ConfigKeySegment::Key("materialization_strategy".to_owned()),
                    ConfigKeySegment::Index(1),
                ])),
                (2, 36),
            ),
            (
                "- not\n- a mapping\n",
                ConfigDocumentProblem::InvalidValue(ConfigKeyPath::default()),
                (1, 1),
            ),
        ] {
            assert_eq!(reject(text), (problem, Some(location)), "{text:?}");
        }
    }

    /// The YAML library keeps the last of several equal keys, which would
    /// drop the others from the file on the next write.
    #[test]
    fn repeated_keys_are_rejected_in_every_mapping() {
        for (text, keys, location) in [
            (
                "remotes:\n  a: {url: s3://x}\n  a: {url: s3://y}\n",
                &["remotes", "a"][..],
                (3, 3),
            ),
            (
                "remotes:\n  default: a\n  default: b\n",
                &["remotes", "default"],
                (3, 3),
            ),
            (
                "selections:\n  a: {}\n  \"\\x61\": {}\n",
                &["selections", "a"],
                (3, 3),
            ),
            (
                "mounts:\n  a: {url: x, target: x}\n  a: {url: y, target: y}\n",
                &["mounts", "a"],
                (3, 3),
            ),
            (
                "routes:\n  a: {path: x, remote: r}\n  a: {path: y, remote: r}\n",
                &["routes", "a"],
                (3, 3),
            ),
            (
                "routes:\n  a:\n    path: x\n    path: y\n    remote: r\n",
                &["routes", "a", "path"],
                (4, 5),
            ),
            ("sync: {}\nsync: {}\n", &["sync"], (2, 1)),
        ] {
            assert_eq!(
                reject(text),
                (
                    ConfigDocumentProblem::DuplicateKey(ConfigKeyPath::from_keys(
                        keys.iter().copied()
                    )),
                    Some(location)
                ),
                "{text:?}"
            );
        }
    }

    /// Escaped keys are not borrowed from the document; they are still named.
    #[test]
    fn escaped_keys_are_named_in_the_key_path() {
        assert_eq!(
            reject("remotes:\n  \"or\\x69gin\":\n    urll: s3://x\n").0,
            ConfigDocumentProblem::UnknownKey(ConfigKeyPath::from_keys([
                "remotes", "origin", "urll"
            ]))
        );
    }

    /// The parser's message, which echoes the rejected value, never feeds
    /// the classification; it survives only as the technical source.
    #[test]
    fn rejected_values_stay_in_the_technical_source_only() {
        const SENTINEL: &str = "SENTINEL-config-decode-secret";
        let rejection =
            decode::<super::super::ConfigInput>(&format!("sync:\n  auto_fetch: {SENTINEL}\n"))
                .unwrap_err();
        assert_eq!(
            rejection.problem,
            ConfigDocumentProblem::InvalidValue(ConfigKeyPath::from_keys(["sync", "auto_fetch"]))
        );
        assert!(!format!("{:?}", rejection.problem).contains(SENTINEL));
        assert!(rejection.source.to_string().contains(SENTINEL));
    }

    /// Lowered schema errors read exactly as without the adapter.
    #[test]
    fn technical_messages_match_the_undecorated_decode() {
        for text in [
            "foo: 1\n",
            "remotes:\n  origin: {}\n",
            "sync:\n  auto_fetch: maybe\n",
            "cache:\n  ingest_strategy: fast\n",
        ] {
            assert_eq!(
                decode::<super::super::ConfigInput>(text)
                    .unwrap_err()
                    .source
                    .to_string(),
                yaml_serde::from_str::<super::super::ConfigInput>(text)
                    .unwrap_err()
                    .to_string(),
                "{text:?}"
            );
        }
    }
}
