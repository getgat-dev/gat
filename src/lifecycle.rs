//! Lifecycle policy: the registry ([`REGISTRY`]) of real CLI commands and
//! config keys/values that are not [`Status::Stable`], the invocation-scoped
//! sink ([`Lifecycle`]) that turns each observed [`Surface`] into at most one
//! [`Notice`], and the warning projection (`DocTarget`/`DocWarning`/`DocPage`/
//! `command_page`/`config_key`) used by lifecycle consumers.
//!
//! This module does not construct [`crate::presentation::UserLine`]
//! values or perform terminal rendering. It owns the lifecycle-policy
//! sentence ([`Notice::reason`]) shared by runtime notices and documentation
//! warnings ([`DocWarning`]); `output::notices` turns a [`Notice`] into
//! approved text.
//! It also never parses, persists, or gates anything, and
//! [`REGISTRY`]/[`FeatureSpec`] never decide *when* a surface was
//! actually used -- only [`Lifecycle::observe`]'s call sites (CLI
//! dispatch, config decode/read/write, or actual consumption of a
//! persisted value) decide that.

pub use gat_core::lifecycle::Surface;
use std::cell::RefCell;

/// One of the three lifecycle states a product surface can be in. Keep
/// the vocabulary to exactly these three words everywhere (no Alpha/Beta/
/// Preview aliases). Actual feature removal is
/// represented by deleting the surface's implementation and its
/// registry entry entirely, never by a lifecycle status -- this
/// contract has no "removed" state to keep in sync with anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Normal supported behavior; the default for anything not
    /// explicitly marked otherwise.
    Stable,
    /// Available for use, but its interface or behavior may change or be
    /// removed between releases. Never a waiver for memory safety, data
    /// integrity, path safety, or repository readability/migratability --
    /// those guarantees hold regardless of lifecycle status.
    Experimental,
    /// Still supported, ahead of an earliest possible removal rather than a
    /// promised exact release; [`FeatureSpec::note`] may name the
    /// alternative.
    Deprecated,
}

impl Status {
    /// The exact user-facing word for this status, used identically in
    /// CLI notices, `--help` text, and command/configuration descriptions.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Experimental => "Experimental",
            Self::Deprecated => "Deprecated",
        }
    }
}

/// Descriptive lifecycle metadata for one product surface. See
/// [`Surface`] for which kinds of surface this can describe. [`REGISTRY`] is
/// a static table of these, keyed by [`Self::surface`].
#[derive(Debug, Clone, Copy)]
pub struct FeatureSpec {
    /// Which product surface this describes, and its identity (e.g.
    /// `Surface::Command("gc")`) -- also the key a registry is looked up
    /// by and notices are deduplicated by, so there is no separate
    /// string id to keep in sync with it.
    pub surface: Surface<'static>,
    /// User-facing name shown in notices/docs, e.g. `` "`gat gc`" ``.
    pub subject: &'static str,
    /// Current lifecycle status.
    pub status: Status,
    /// The factual sentence a deprecation notice states, e.g. "`safe` is
    /// the stable default." for `cache.ingest_strategy=mmap`. Ignored for
    /// other statuses.
    pub note: Option<&'static str>,
}

/// The kind of one-shot message a [`FeatureSpec`] produces at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Experimental,
    Deprecated,
}

/// One lifecycle notice. `output::notices` renders this to
/// stderr; this module only ever produces the typed value, never a
/// rendered string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    /// The originating [`FeatureSpec::surface`], reused as-is to
    /// deduplicate notices within one invocation -- see [`Lifecycle`].
    pub surface: Surface<'static>,
    pub subject: &'static str,
    pub note: Option<&'static str>,
}

impl Notice {
    /// The factual sentence stating what this status means. The registry
    /// `note` applies only to deprecations.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match (self.kind, self.note) {
            (NoticeKind::Experimental, _) => "its interface or behavior may change.",
            (NoticeKind::Deprecated, Some(note)) => note,
            (NoticeKind::Deprecated, None) => "retained for compatibility.",
        }
    }
}

/// Builds the [`Notice`] a [`FeatureSpec`] produces at runtime, or `None`
/// for [`Status::Stable`] (nothing to notice about). Callers report a
/// `spec` here only once they've actually observed the surface it
/// describes (see [`Lifecycle::observe`]) -- this
/// function itself has no opinion on when that is.
#[must_use]
pub const fn notice_for(spec: &FeatureSpec) -> Option<Notice> {
    let kind = match spec.status {
        Status::Stable => return None,
        Status::Experimental => NoticeKind::Experimental,
        Status::Deprecated => NoticeKind::Deprecated,
    };
    Some(Notice {
        kind,
        surface: spec.surface,
        subject: spec.subject,
        note: spec.note,
    })
}

/// Builds a `const` [`FeatureSpec`], reducing the repeated `None`
/// boilerplate for the (usually absent) `note` field to a named, optional
/// argument. Deliberately just a data-literal
/// shorthand -- it doesn't generate any CLI/config *implementation*,
/// only the static description table below.
macro_rules! feature_spec {
    (
        surface: $surface:expr,
        subject: $subject:expr,
        status: $status:expr
        $(, note: $note:expr)?
        $(,)?
    ) => {
        FeatureSpec {
            surface: $surface,
            subject: $subject,
            status: $status,
            note: feature_spec!(@opt $($note)?),
        }
    };
    (@opt) => { None };
    (@opt $val:expr) => { Some($val) };
}

/// The single lifecycle source of truth: every non-Stable product
/// surface, across every [`Surface`] kind in use, plus any Stable value whose
/// status is worth stating beside non-Stable siblings (the generated
/// configuration reference badges each listed `cache.ingest_strategy` value).
/// A Stable entry never produces a notice or a documentation warning. Both the CLI notice path
/// ([`Lifecycle::observe`] call sites below) and
/// all lifecycle consumers read this one table instead of each re-encoding
/// which things are experimental or deprecated; adding a new
/// lifecycle-tagged surface means adding one entry here, not touching
/// notice plumbing and reference metadata independently.
///
/// Command descriptions deliberately omit lifecycle wording.
/// Runtime notices and lifecycle metadata must agree with this table while
/// command help remains lifecycle-neutral.
pub const REGISTRY: &[FeatureSpec] = &[
    feature_spec!(
        surface: Surface::Command("selection"),
        subject: "`gat selection`",
        status: Status::Experimental,
    ),
    feature_spec!(
        surface: Surface::Command("gc"),
        subject: "`gat gc`",
        status: Status::Experimental,
    ),
    feature_spec!(
        surface: Surface::Command("mount"),
        subject: "`gat mount`",
        status: Status::Experimental,
    ),
    feature_spec!(
        surface: Surface::Command("route"),
        subject: "`gat route`",
        status: Status::Experimental,
    ),
    feature_spec!(
        surface: Surface::Command("system"),
        subject: "`gat system`",
        status: Status::Experimental,
    ),
    feature_spec!(
        surface: Surface::SettingKey("lock.shard_levels"),
        subject: "`lock.shard_levels`",
        status: Status::Experimental,
    ),
    feature_spec!(
        surface: Surface::ConfigValue {
            key: "cache.ingest_strategy",
            value: "safe",
        },
        subject: "`cache.ingest_strategy=safe`",
        status: Status::Stable,
    ),
    feature_spec!(
        surface: Surface::ConfigValue {
            key: "cache.ingest_strategy",
            value: "hybrid",
        },
        subject: "`cache.ingest_strategy=hybrid`",
        status: Status::Experimental,
    ),
    // `safe` is the stable default, not a semantic successor to `mmap`;
    // keep this factual rather than implying a drop-in migration.
    feature_spec!(
        surface: Surface::ConfigValue {
            key: "cache.ingest_strategy",
            value: "mmap",
        },
        subject: "`cache.ingest_strategy=mmap`",
        status: Status::Deprecated,
        note: "`safe` is the stable default.",
    ),
];

/// Looks up the [`FeatureSpec`] whose [`FeatureSpec::surface`] equals
/// `surface` in [`REGISTRY`] -- the one lookup primitive every typed
/// helper below, and [`Lifecycle::observe`], delegate to, so
/// adding a new [`Surface`] kind never means adding a new lookup
/// mechanism, only a new thin wrapper (if one is convenient) around
/// this.
pub(crate) fn find(surface: Surface<'_>) -> Option<&'static FeatureSpec> {
    REGISTRY.iter().find(|spec| spec.surface == surface)
}

/// Where a [`Surface`]'s warning is assigned -- a small, feature-agnostic
/// enum consumers match on instead of
/// interpreting [`Surface`]/[`Status`] itself. See `doc_target_for` for
/// the (exhaustive, per-[`Surface`]-variant) mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocTarget<'a> {
    /// The command page identified by `<slug>`.
    CommandPage(&'a str),
    /// The configuration section for a canonical `gat.yaml` key.
    SettingKey(&'a str),
}

/// Maps a [`Surface`] to the [`DocTarget`] that owns its warning.
///
/// Exhaustive over every [`Surface`] variant on purpose: ownership is a decision
/// made once here, at the type boundary, rather than a `doc_target`
/// override on [`FeatureSpec`] or a second mapping table, so adding a new
/// `Surface` variant forces a compile-time decision about where its
/// warnings belong instead of silently falling back to bespoke generator
/// logic.
const fn doc_target_for(surface: Surface<'static>) -> DocTarget<'static> {
    match surface {
        Surface::Command(command) => DocTarget::CommandPage(command),
        Surface::SettingKey(key) | Surface::ConfigValue { key, .. } => DocTarget::SettingKey(key),
    }
}

/// One warning derived from a non-Stable [`REGISTRY`] entry: plain warning
/// text plus the generic status
/// label a renderer may use as page metadata (e.g. a Mintlify `tag`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocWarning {
    pub target: DocTarget<'static>,
    /// The originating [`FeatureSpec::surface`] this warning was
    /// projected from -- carried through unchanged so a caller (or a
    /// test) can prove a specific [`REGISTRY`] entry appears in its doc
    /// page, rather than only being able to count warnings by status
    /// label.
    pub surface: Surface<'static>,
    pub text: String,
    pub tag: &'static str,
}

/// Renders the plain warning text for a non-Stable [`FeatureSpec`], or
/// `None` for [`Status::Stable`] (nothing to warn about). Shares the same
/// [`Notice::reason`] wording as the runtime notice path
/// -- only the Markdown bold status word and the doc link wrapped around
/// it are specific to this renderer.
fn doc_warning_text(spec: &FeatureSpec) -> Option<String> {
    let notice = notice_for(spec)?;
    Some(format!(
        "{} is **{}**: {} See [Feature lifecycle](/references/feature-lifecycle).",
        spec.subject,
        spec.status.label(),
        notice.reason()
    ))
}

/// Every [`REGISTRY`] entry projected into a [`DocWarning`], skipping
/// [`Status::Stable`] entries (nothing to warn about).
fn doc_warnings() -> impl Iterator<Item = DocWarning> {
    REGISTRY.iter().filter_map(|spec| {
        let text = doc_warning_text(spec)?;
        Some(DocWarning {
            target: doc_target_for(spec.surface),
            surface: spec.surface,
            text,
            tag: spec.status.label(),
        })
    })
}

/// All warnings and metadata for one [`DocTarget`],
/// e.g. every warning that belongs on the `gat gc` command page or in
/// `cache.ingest_strategy`'s configuration section. `tag` is the page-level
/// status label, if this exact target is itself a non-Stable surface
/// (e.g. `Surface::Command("gc")` for `DocTarget::CommandPage("gc")`) --
/// distinct from `warnings`, which also includes non-Stable *child*
/// surfaces (config values) that merely render a warning on the
/// page without making the whole page's own status non-Stable.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DocPage {
    pub tag: Option<&'static str>,
    pub warnings: Vec<DocWarning>,
}

/// Collects every [`DocWarning`] whose [`DocTarget`] equals `target`,
/// used by both [`command_page`] and [`config_key`] below. A page's own
/// `tag` is only set by the entry whose `Surface` *is* that page's
/// top-level surface (`Surface::Command` for a command page,
/// `Surface::SettingKey` for a config section) -- a non-Stable child
/// surface (a config value) still renders a warning on the page
/// without making the whole page's own status non-Stable.
fn doc_page(target: DocTarget<'_>) -> DocPage {
    let mut page = DocPage::default();
    for warning in doc_warnings().filter(|warning| warning.target == target) {
        if matches!(
            warning.surface,
            Surface::Command(_) | Surface::SettingKey(_)
        ) {
            page.tag = Some(warning.tag);
        }
        page.warnings.push(warning);
    }
    page
}

/// The [`DocPage`] for the command identified by `<slug>`,
/// covering the command itself.
#[must_use]
pub fn command_page(slug: &str) -> DocPage {
    doc_page(DocTarget::CommandPage(slug))
}

/// The [`DocPage`] for the configuration key `key`,
/// covering the config key itself and every value documented beneath it
/// (e.g. every `cache.ingest_strategy` value beneath
/// `cache.ingest_strategy`).
#[must_use]
pub fn config_key(key: &str) -> DocPage {
    doc_page(DocTarget::SettingKey(key))
}

/// Invocation-scoped sink of observed surfaces, holding at most one [`Notice`]
/// per [`Surface`].
///
/// One lives on `app::Context` for the whole process invocation (see
/// `Context::lifecycle`); the process boundary (`main.rs`) drains and renders
/// it via `output::notices::emit` after progress is cleared, but *before* the
/// dispatched command's own success/error result is handled -- so a failing
/// experimental command still surfaces its notice.
#[derive(Default)]
pub struct Lifecycle {
    notices: RefCell<Vec<Notice>>,
}

impl Lifecycle {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `surface` was actually observed at some semantic
    /// boundary -- a command was dispatched, a config key was read or
    /// written, or an already-persisted config value was consumed by
    /// behavior. Callers state only *which* surface they observed. A no-op
    /// if `surface` has no [`REGISTRY`] entry, if its status is
    /// [`Status::Stable`], or if its notice is already recorded.
    pub fn observe(&self, surface: Surface<'_>) {
        let mut notices = self.notices.borrow_mut();
        if let Some(notice) = find(surface).and_then(notice_for)
            && !notices.contains(&notice)
        {
            notices.push(notice);
        }
    }

    /// Drains every notice recorded so far, in observation order.
    pub fn take_notices(&self) -> Vec<Notice> {
        std::mem::take(&mut *self.notices.borrow_mut())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `safe` is the stable default, not a semantic successor for `mmap`,
    /// so the notice stays factual rather than implying a drop-in migration.
    #[test]
    fn mmap_deprecated_notice_names_the_stable_default() {
        let mmap = find(Surface::ConfigValue {
            key: "cache.ingest_strategy",
            value: "mmap",
        })
        .unwrap();
        let notice = notice_for(mmap).unwrap();
        assert_eq!(notice.kind, NoticeKind::Deprecated);
        assert_eq!(notice.reason(), "`safe` is the stable default.");
    }

    #[test]
    fn notice_reasons_state_each_policy_factually() {
        let reason = |kind, note| {
            Notice {
                kind,
                surface: Surface::Command("test"),
                subject: "test",
                note,
            }
            .reason()
        };
        assert_eq!(
            reason(NoticeKind::Experimental, Some("Ignored.")),
            "its interface or behavior may change."
        );
        assert_eq!(
            reason(NoticeKind::Deprecated, None),
            "retained for compatibility."
        );
    }

    #[test]
    fn every_ingest_strategy_value_is_registered_with_its_status() {
        let status = |value| {
            find(Surface::ConfigValue {
                key: "cache.ingest_strategy",
                value,
            })
            .map(|spec| spec.status)
        };
        assert_eq!(status("safe"), Some(Status::Stable));
        assert_eq!(status("hybrid"), Some(Status::Experimental));
        assert_eq!(status("mmap"), Some(Status::Deprecated));
        assert_eq!(status("teleport"), None);
        let registered = REGISTRY
            .iter()
            .filter(|spec| {
                matches!(
                    spec.surface,
                    Surface::ConfigValue {
                        key: "cache.ingest_strategy",
                        ..
                    }
                )
            })
            .count();
        assert_eq!(registered, 3);
    }

    /// A [`Surface::ConfigValue`] must never collide with a
    /// [`Surface::Command`] sharing a similarly
    /// spelled field, since [`Surface`] variants (and therefore `find`'s
    /// equality check) are distinguished by variant, not just field
    /// content.
    #[test]
    fn find_is_scoped_by_surface_variant_not_just_field_content() {
        assert!(
            find(Surface::ConfigValue {
                key: "cmd",
                value: "gc",
            })
            .is_none()
        );
        assert!(find(Surface::Command("gc")).is_some());
    }

    #[test]
    fn doc_target_for_is_exhaustive_and_derives_command_and_config_ownership() {
        assert_eq!(
            doc_target_for(Surface::Command("gc")),
            DocTarget::CommandPage("gc")
        );
        assert_eq!(
            doc_target_for(Surface::SettingKey("git.ignore_patterns")),
            DocTarget::SettingKey("git.ignore_patterns")
        );
        assert_eq!(
            doc_target_for(Surface::ConfigValue {
                key: "cache.ingest_strategy",
                value: "mmap"
            }),
            DocTarget::SettingKey("cache.ingest_strategy")
        );
    }

    #[test]
    fn doc_warnings_skip_stable_entries() {
        assert!(
            doc_warnings().all(|w| w.tag != Status::Stable.label()),
            "a Stable REGISTRY entry must never surface a doc warning"
        );
    }

    /// Every non-Stable [`REGISTRY`] entry with a doc target must round
    /// trip into exactly one [`command_page`]/[`config_key`] warning,
    /// identified by its own [`Surface`] -- not merely "at least one
    /// warning with a matching status label", which two Experimental
    /// child surfaces on the same page could satisfy even if the specific
    /// entry under test were missing or duplicated. Proves the projection
    /// is generic over the whole registry, not hard-coded to today's
    /// specific features.
    #[test]
    fn every_non_stable_registry_entry_appears_exactly_once_in_its_doc_page() {
        for spec in REGISTRY {
            if spec.status == Status::Stable {
                continue;
            }
            let page = match doc_target_for(spec.surface) {
                DocTarget::CommandPage(slug) => command_page(slug),
                DocTarget::SettingKey(key) => config_key(key),
            };
            let matches = page
                .warnings
                .iter()
                .filter(|w| w.surface == spec.surface)
                .count();
            assert_eq!(
                matches, 1,
                "expected {:?} to surface exactly one warning identified by its own surface \
                 in its doc page, found {matches}",
                spec.surface
            );
        }
    }

    #[test]
    fn command_page_tag_is_set_only_by_the_command_surface_itself_not_by_child_surfaces() {
        let gc = command_page("gc");
        assert_eq!(gc.tag, Some("Experimental"));

        // `cache.ingest_strategy`'s non-Stable *values* must not force a
        // page-level tag on their own -- only a `Surface::SettingKey`
        // entry for that key would.
        let ingest_strategy = config_key("cache.ingest_strategy");
        assert_eq!(ingest_strategy.tag, None);
        assert!(ingest_strategy.warnings.len() >= 2);
    }

    /// `observe` looks each surface up in the product registry: a
    /// registered non-Stable surface records one notice however often it is
    /// observed, while an unregistered or Stable surface records nothing.
    #[test]
    fn observe_records_registered_non_stable_surfaces_once() {
        let lifecycle = Lifecycle::new();
        lifecycle.observe(Surface::Command("gc"));
        lifecycle.observe(Surface::Command("gc"));
        lifecycle.observe(Surface::Command("mount"));
        lifecycle.observe(Surface::Command("not-in-registry"));
        lifecycle.observe(Surface::ConfigValue {
            key: "cache.ingest_strategy",
            value: "safe",
        });
        let subjects: Vec<_> = lifecycle
            .take_notices()
            .into_iter()
            .map(|notice| notice.subject)
            .collect();
        assert_eq!(subjects, ["`gat gc`", "`gat mount`"]);
        assert!(lifecycle.take_notices().is_empty());
    }
}
