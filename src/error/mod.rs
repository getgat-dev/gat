//! Application-level failure/diagnostic contract: every error
//! that reaches the CLI boundary is represented as a [`Failure`] carrying a
//! user-safe [`Diagnostic`], independent of whatever technical error caused
//! it. Rendering (`output::error`) only ever sees a `&Diagnostic` -- there
//! is no API that hands a renderer the technical error or its `Display`,
//! so third-party/OS/parser error text cannot leak into normal CLI output
//! by construction (the primary invariant of this boundary).
//!
//! Diagnostic text is constructed *directly*, at the point a typed
//! subsystem error (`RepositoryError`, `ConfigError`, `RemoteError`, ...)
//! is converted into a `Failure` -- not centrally derived from
//! [`ErrorCode`] alone. `ErrorCode` stays attached for coarse,
//! product-oriented classification (useful for tests and integrations), but
//! two failures with the same code
//! can and do carry different summaries/details/hints: the code classifies
//! *what kind* of failure this is, the [`Diagnostic`] text says what to
//! tell the user about *this* occurrence of it.
//!
//! ## Typed-error conventions
//!
//! Subsystems define their own `thiserror`-derived error enums beside the
//! code they describe in their owning crate -- this module is the shared `Failure`/
//! `Diagnostic` contract every subsystem error eventually converts into,
//! not a dumping ground for every subsystem's error variants. Within those
//! subsystem errors:
//!
//! - Use `#[source]` to retain technical causality (e.g. the underlying
//!   `rusqlite::Error`/`opendal::Error`) for callers and tests of the
//!   owning crate. A `Failure` keeps none of it.
//! - A typed error's `Display` impl is a developer/abstraction
//!   description (what you'd want in a debug log or test failure
//!   message), not necessarily the final CLI wording -- final wording is
//!   authored where the error is converted to a `Diagnostic`.
//! - Never blindly interpolate a third-party error into `Display` via
//!   `{source}`/`{0}` if that `Display` text might later be reused as
//!   user-facing text; the whole point of this architecture is that a
//!   third-party `Display` is never shown.
//! - Store sensitive raw inputs (remote URLs, interpolated env values)
//!   only when necessary, and render them only through
//!   `redaction`'s existing safe-display helpers.

use crate::presentation::UserLine;

/// Per-subsystem `From<SubsystemError> for Failure` mapping impls. This is
/// the *only* place outside `crate::error` itself that constructs a
/// `Diagnostic`/`Failure`. Kept as a submodule so the `pub(in crate::error)`
/// constructors below are reachable from it while staying unreachable from
/// the rest of the crate.
pub mod map;

/// Stable, coarse-grained, product-oriented classification of an
/// application failure. Intentionally does not mirror every
/// implementation-level failure mode (no `SqlitePrepareFailed`,
/// `OpendalExistsFailed`, `IoError13`, ...). Adding a new
/// subsystem-specific implementation detail is not on its own a reason to
/// add a new variant; add one only when a genuinely new *product-level*
/// failure category emerges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// Cooperative cancellation stopped the operation at a safe checkpoint.
    Interrupted,
    /// The current directory is not inside a Gat-managed Git repository.
    NotRepository,
    /// A repository was found but could not be opened/used (e.g. its
    /// `.git` metadata is unreadable).
    RepositoryUnavailable,
    /// `gat.yaml` (or another config source) failed to parse or contains
    /// semantically invalid values.
    InvalidConfig,
    /// A config file declares a schema version Gat does not support.
    UnsupportedConfigVersion,
    /// A CLI argument's *value* is semantically invalid in a way Clap
    /// itself cannot express (e.g. a malformed glob) -- not a syntax
    /// error, which Clap owns directly.
    InvalidArgumentValue,
    /// A path is invalid Gat-lexical syntax, independent of whether it
    /// exists.
    InvalidPath,
    /// A path resolves outside the repository it was given relative to.
    PathOutsideRepository,
    /// A path refers to a file type Gat does not support tracking
    /// (symlink, device file, socket, ...).
    UnsupportedFileType,
    /// An operation was denied by filesystem/OS permissions.
    PermissionDenied,
    /// A referenced content-addressed object does not exist where
    /// expected (local cache or remote).
    ObjectMissing,
    /// A referenced object exists but fails an integrity/content check.
    ObjectCorrupt,
    /// Gat's local object cache (`objects_dir`, its `blake3/` namespace,
    /// or its `cache.sqlite3` proof database) could not be
    /// prepared/accessed for a reason not covered by a more specific code
    /// above (e.g. `ObjectMissing`/`PermissionDenied`).
    CacheUnavailable,
    /// An operation needs a remote, but none is configured.
    RemoteNotConfigured,
    /// A named remote was requested but is not defined.
    RemoteNotFound,
    /// A remote's configuration (URL, scheme, ...) is invalid.
    RemoteInvalid,
    /// A remote could not be reached (network/DNS/timeout).
    RemoteUnavailable,
    /// A remote rejected the request due to insufficient authorization.
    RemotePermissionDenied,
    /// A remote operation failed for a reason not covered by a more
    /// specific remote code above.
    RemoteOperationFailed,
    /// One of Gat's local SQLite-backed state stores (the materialized/
    /// desired-state store, or the shared cache proof index) is
    /// locked/busy (e.g. another `gat` process holds it).
    StateBusy,
    /// One of Gat's local SQLite-backed state stores (the materialized/
    /// desired-state store, or the shared cache proof index) is corrupt.
    StateCorrupt,
    /// One of Gat's local SQLite-backed state stores (the materialized/
    /// desired-state store, or the shared cache proof index) uses a
    /// schema this build does not support.
    StateIncompatible,
    /// One of Gat's local SQLite-backed state stores (the materialized/
    /// desired-state store, or the shared cache proof index) could not
    /// be opened/used for a reason not covered by a more specific state
    /// code above.
    StateUnavailable,
    /// An underlying Git operation (via `gix`) failed.
    GitOperationFailed,
    /// The requested operation conflicts with existing tracked/worktree
    /// state and needs user resolution.
    Conflict,
    /// A path falls beneath a configured mount's target: only `gat
    /// mount` commands may create, change, or remove it.
    MountOwnedPath,
    /// Gat detected a recoverable inconsistency that requires running a
    /// repair command before the requested operation can proceed.
    RepairRequired,
    /// A local filesystem write Gat depends on (creating a temp file,
    /// writing/syncing it, or renaming it into place) failed for a reason
    /// not covered by a more specific code above (e.g.
    /// `PermissionDenied`/`StorageExhausted`).
    FilesystemUnavailable,
    /// A local filesystem write failed because the underlying storage
    /// device/volume is full (or an equivalent quota/capacity limit was
    /// hit).
    StorageExhausted,
    /// Another `gat` process holds the repository's advisory lock
    /// (`.gat/state/sync.lock`) and it could not be acquired before
    /// timing out.
    RepositoryLocked,
    /// An unexpected internal failure the user cannot correct.
    Internal,
}

/// User-safe presentation data for a single failure. Contains only text
/// that has already been through any necessary redaction/authoring at
/// the point it was constructed -- `output::error` renders exactly this,
/// and nothing else, for a `Failure`. Every field is
/// [`UserLine`] (approved, terminal-safe presentation text), so raw
/// control characters/newlines from a corrupted or adversarial
/// path/remote-name/config-value can never reach the renderer, and
/// arbitrary `String`/`Display` text can never enter these fields at
/// all -- both invariants are enforced once, at construction, by
/// `UserLine`'s own closed conversion graph, rather than by every call
/// site remembering to sanitize/approve its own text.
#[derive(Debug, Clone)]
pub struct Diagnostic {
    code: ErrorCode,
    summary: UserLine,
    details: Vec<UserLine>,
    hints: Vec<UserLine>,
    /// An identifying string rendered in backticks (never prose-wrapped) --
    /// a repo-relative path, remote name, or config key that names *what*
    /// the failure is about. Doubles as both the "path/location" and
    /// "subject/context" representation the error architecture calls for:
    /// both are, in practice, the same kind of value (an identifier that
    /// must survive rendering unmodified).
    subject: Option<UserLine>,
}

impl Diagnostic {
    /// Starts a new diagnostic with its required summary line -- the
    /// first thing a user reads on failure. Keep this concise; put
    /// explanation in `Diagnostic::with_detail` and next steps in
    /// `Diagnostic::with_hint`.
    pub(in crate::error) fn new(code: ErrorCode, summary: impl Into<UserLine>) -> Self {
        Self {
            code,
            summary: summary.into(),
            details: Vec::new(),
            hints: Vec::new(),
            subject: None,
        }
    }

    /// Attaches (or appends to) a detail line shown after the summary.
    /// Callable more than once to accumulate multiple notes without
    /// overwriting prior context.
    #[must_use]
    pub(in crate::error) fn with_detail(mut self, detail: impl Into<UserLine>) -> Self {
        self.details.push(detail.into());
        self
    }

    /// Appends a `hint:` line (actionable next step the user can take).
    /// Callable more than once; hints render in the order added.
    #[must_use]
    pub(in crate::error) fn with_hint(mut self, hint: impl Into<UserLine>) -> Self {
        self.hints.push(hint.into());
        self
    }

    /// Drops every hint attached so far, for wrappers whose context makes an
    /// inner diagnostic's next steps (e.g. "retry") misleading.
    #[must_use]
    pub(in crate::error) fn without_hints(mut self) -> Self {
        self.hints.clear();
        self
    }

    /// Puts this diagnostic under a broader `summary`. The old summary becomes
    /// the first detail, because the existing details refer to it.
    #[must_use]
    pub(in crate::error) fn reframe(mut self, summary: impl Into<UserLine>) -> Self {
        let cause = std::mem::replace(&mut self.summary, summary.into());
        self.details
            .insert(0, UserLine::compose([cause, UserLine::authored(".")]));
        self
    }

    /// Attaches the path/remote-name/config-key this diagnostic is about.
    /// Renderers introduce it with a colon, so the summary must stand alone.
    /// Renderers must not word-wrap this value.
    #[must_use]
    pub(in crate::error) fn with_subject(mut self, subject: impl Into<UserLine>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        self.code
    }

    #[must_use]
    pub const fn summary(&self) -> &str {
        self.summary.as_str()
    }

    /// Approved summary and subject, retaining identity boundaries for layout.
    pub(crate) const fn summary_line(&self) -> &UserLine {
        &self.summary
    }

    pub(crate) const fn subject_line(&self) -> Option<&UserLine> {
        self.subject.as_ref()
    }

    /// Approved logical detail lines, retaining identity boundaries for wrapping.
    #[must_use]
    pub fn detail_lines(&self) -> &[UserLine] {
        &self.details
    }

    /// Approved hints, retaining identity boundaries for wrapping.
    #[must_use]
    pub fn hint_lines(&self) -> &[UserLine] {
        &self.hints
    }

    /// Test assertion shorthand: the detail lines joined with `\n`, or
    /// `None` if no detail was ever attached.
    #[cfg(test)]
    pub(crate) fn detail(&self) -> Option<String> {
        if self.details.is_empty() {
            None
        } else {
            Some(
                self.details
                    .iter()
                    .map(UserLine::as_str)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
    }

    /// Test assertion shorthand: the hint lines, in the order they were
    /// attached.
    #[cfg(test)]
    pub(crate) fn hints(&self) -> Vec<String> {
        self.hints
            .iter()
            .map(|hint| hint.as_str().to_owned())
            .collect()
    }

    pub fn subject(&self) -> Option<&str> {
        self.subject.as_ref().map(UserLine::as_str)
    }

    /// Test-only constructor for modules outside `crate::error` (the
    /// renderer's own smoke tests, `app`'s policy tests) that need a
    /// throwaway `Diagnostic` to exercise rendering/dispatch, not to
    /// author a real user-facing mapping -- production code must go
    /// through `crate::error::map` instead. Deliberately permissive
    /// (`impl Into<String>`, unlike production `Diagnostic::new`): test
    /// fixtures are not subject to the same provenance requirement.
    #[cfg(test)]
    pub(crate) fn new_for_test(code: ErrorCode, summary: impl Into<String>) -> Self {
        Self {
            code,
            summary: UserLine::identifier(&summary.into()),
            details: Vec::new(),
            hints: Vec::new(),
            subject: None,
        }
    }

    /// Test-only equivalent of `Diagnostic::with_detail` for modules
    /// outside `crate::error`; see [`Diagnostic::new_for_test`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_detail_for_test(mut self, detail: impl Into<String>) -> Self {
        self.details.push(UserLine::identifier(&detail.into()));
        self
    }

    /// Test-only equivalent of `Diagnostic::with_hint` for modules
    /// outside `crate::error`; see [`Diagnostic::new_for_test`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_hint_for_test(mut self, hint: impl Into<String>) -> Self {
        self.hints.push(UserLine::identifier(&hint.into()));
        self
    }

    /// Test-only equivalent of [`Diagnostic::with_subject`] for modules
    /// outside `crate::error`; see [`Diagnostic::new_for_test`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_subject_for_test(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(UserLine::identifier(&subject.into()));
        self
    }
}

/// An application-level failure: a user-safe [`Diagnostic`] and nothing else.
/// The technical error it was mapped from is dropped at the mapping, so its
/// text cannot reach a user.
#[derive(Debug)]
pub struct Failure {
    // Keep Result errors small without boxing every presentation fragment.
    diagnostic: Box<Diagnostic>,
}

impl Failure {
    pub(in crate::error) fn new(diagnostic: Diagnostic) -> Self {
        Self {
            diagnostic: Box::new(diagnostic),
        }
    }

    /// Amends the diagnostic of an already-classified failure, keeping its
    /// code -- for wrappers that add context (e.g. a partially completed
    /// workflow) to an inner failure's wording.
    #[must_use]
    pub(in crate::error) fn map_diagnostic(
        mut self,
        amend: impl FnOnce(Diagnostic) -> Diagnostic,
    ) -> Self {
        *self.diagnostic = amend(*self.diagnostic);
        self
    }

    /// The user-safe diagnostic to render. This is the *only* way normal
    /// CLI rendering should ever inspect a `Failure`.
    #[must_use]
    pub const fn diagnostic(&self) -> &Diagnostic {
        &self.diagnostic
    }

    /// The exit code of every failure. Clap usage errors exit `2` before a
    /// `Failure` exists.
    pub const EXIT_CODE: u8 = 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_and_detail_and_hint_escape_embedded_control_characters() {
        let diagnostic = Diagnostic::new(
            ErrorCode::Internal,
            "summary with \x1b[31mfake color\x1b[0m and a \r carriage return",
        )
        .with_detail("detail with a \x07 bell and a \x1b escape")
        .with_hint("hint with a \x08 backspace")
        .with_subject(UserLine::identifier("weird\x1b]0;pwned\x07path"));

        assert!(!diagnostic.summary().contains('\x1b'));
        assert!(!diagnostic.summary().contains('\r'));
        assert!(diagnostic.summary().contains("\\u{1b}"));
        assert!(diagnostic.summary().contains("\\r"));

        let detail = diagnostic.detail().expect("detail was set");
        assert!(!detail.contains('\x07'));
        assert!(!detail.contains('\x1b'));
        assert!(detail.contains("\\u{7}"));

        assert!(diagnostic.hints()[0].contains("\\u{8}"));
        assert!(!diagnostic.hints()[0].contains('\x08'));

        let subject = diagnostic.subject().expect("subject was set");
        assert!(!subject.contains('\x1b'));
        assert!(!subject.contains('\x07'));
    }

    #[test]
    fn summary_hint_and_subject_never_contain_a_raw_newline() {
        // A malicious/corrupted path, remote name, or revision embedding a
        // literal `\n` must never be able to forge an extra rendered line
        // (e.g. a fake `hint:`/`error:` row) -- summary/hint/subject are
        // all single-line `UserLine` fields.
        let diagnostic = Diagnostic::new(ErrorCode::Internal, "bad revision\nhint: rm -rf /")
            .with_hint("do the thing\nerror: pwned")
            .with_subject(UserLine::identifier("weird/path\nerror: forged"));

        assert!(!diagnostic.summary().contains('\n'));
        assert!(diagnostic.summary().contains("\\n"));
        assert!(!diagnostic.hints()[0].contains('\n'));
        assert!(diagnostic.hints()[0].contains("\\n"));
        assert!(!diagnostic.subject().unwrap().contains('\n'));
        assert!(diagnostic.subject().unwrap().contains("\\n"));
    }

    #[test]
    fn diagnostic_detail_escapes_embedded_newlines_since_it_is_a_single_line() {
        // Each detail is a single `UserLine`: an embedded `\n` is escaped
        // like any other control character rather than becoming a real
        // line break.
        let diagnostic =
            Diagnostic::new(ErrorCode::Conflict, "conflict").with_detail("line one\nline two");
        let detail = diagnostic.detail().expect("detail was set");
        assert!(!detail.contains('\n'));
        assert!(detail.contains("\\n"));
    }

    #[test]
    fn diagnostic_with_detail_accumulates_rather_than_overwrites() {
        let diagnostic = Diagnostic::new(ErrorCode::Conflict, "conflict")
            .with_detail("first note")
            .with_detail("second note");
        assert_eq!(diagnostic.detail().unwrap(), "first note\nsecond note");
    }

    #[test]
    fn diagnostic_builder_round_trips_all_fields() {
        let diagnostic = Diagnostic::new(
            ErrorCode::RemoteNotFound,
            "Remote `origin` is not configured",
        )
        .with_detail("No remote named `origin` was found in gat.yaml.")
        .with_hint("Run `gat remote add origin <url>` to configure it.")
        .with_subject(UserLine::identifier("origin"));
        assert_eq!(diagnostic.summary(), "Remote `origin` is not configured");
        assert_eq!(
            diagnostic.detail(),
            Some("No remote named `origin` was found in gat.yaml.".to_string())
        );
        assert_eq!(
            diagnostic.hints(),
            ["Run `gat remote add origin <url>` to configure it."]
        );
        assert_eq!(diagnostic.subject(), Some("origin"));
    }
}
