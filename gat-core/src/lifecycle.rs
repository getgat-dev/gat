//! [`Surface`]: which externally observable part of the product a command
//! used. Lower layers report surfaces; the root `gat` crate owns the registry
//! that says which of them are experimental or deprecated, and the notices.

/// A product surface.
///
/// Carries its own identity (e.g. `Command("gc")`) rather than a category tag
/// beside a formatted string id, so lookup and deduplication compare it as is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Surface<'a> {
    /// A whole CLI command, e.g. `Command("gc")` for `gat gc`.
    Command(&'a str),
    /// A config key.
    SettingKey(&'a str),
    /// One enumerated value a config key accepts, e.g.
    /// `ConfigValue { key: "cache.ingest_strategy", value: "mmap" }`.
    ConfigValue { key: &'a str, value: &'a str },
}
