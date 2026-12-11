//! Renders lifecycle notices to stderr: the runtime-facing
//! sibling of `output::render` (durable `Outcome` rendering) and
//! `output::progress` (transient progress) -- kept out of command
//! implementations entirely, same reasoning as those two. Call sites at
//! the semantic boundary (`app::run` dispatch, `gat config` read/write,
//! actual consumption of a persisted config value) report observations
//! into a `crate::lifecycle::Lifecycle` sink as they happen; the
//! process adapter drains it here, once, before the durable outcome, so
//! a notice never interleaves with -- or is mistaken for -- stdout
//! output a script might be parsing. Deduplication by
//! [`crate::lifecycle::Notice::surface`] happens once, at the
//! `Lifecycle::observe` call site, not here -- by the time `emit` sees
//! a notice list it's already the deduplicated set to print.

use crate::lifecycle::{Lifecycle, Notice, NoticeKind};
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;

/// Drains `lifecycle` and renders each recorded notice to stderr.
/// Never touches stdout. Notice content is informational, but a failed write
/// propagates to the process boundary like any other durable output failure.
pub fn emit(output: &mut Output<'_>, lifecycle: &Lifecycle) -> Result<(), WriteFailure> {
    for notice in lifecycle.take_notices() {
        ui::caution(output, &notice_line(&notice))?;
        ui::section(output, Stream::Stderr)?;
    }
    Ok(())
}

/// Renders the one-line suggestion to run `gat init` in a clone whose Git
/// integration was never set up. Stderr only, after the durable outcome, so
/// it never mixes with stdout a script might parse.
pub fn integration_hint(output: &mut Output<'_>) -> Result<(), WriteFailure> {
    ui::hints(output, Stream::Stderr, &[integration_hint_line()])
}

fn integration_hint_line() -> UserLine {
    UserLine::compose([
        UserLine::authored("Git integration is not set up in this clone. Run "),
        UserLine::authored("`gat init`").unbroken(),
        UserLine::authored(" to sync automatically after checkout and merge."),
    ])
}

/// Lifecycle wording split around its optional replacement identity. Renderers
/// can wrap prose while keeping the replacement intact, without owning a second
/// copy of the wording decision. A note is authored registry prose in `suffix`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LifecycleReason<'a> {
    prefix: &'static str,
    replacement: Option<&'a str>,
    suffix: &'a str,
}

/// Splits the [`lifecycle_reason`] sentence for `kind` around its replacement.
const fn lifecycle_reason_parts<'a>(
    kind: NoticeKind,
    replacement: Option<&'a str>,
    note: Option<&'a str>,
) -> LifecycleReason<'a> {
    let (prefix, replacement, suffix) = match kind {
        NoticeKind::Experimental => ("its interface or behavior may change.", None, ""),
        NoticeKind::Deprecated => match (replacement, note) {
            (Some(replacement), _) => ("use `", Some(replacement), "` instead."),
            (None, Some(note)) => ("", None, note),
            (None, None) => ("retained for compatibility.", None, ""),
        },
    };
    LifecycleReason {
        prefix,
        replacement,
        suffix,
    }
}

/// The factual lifecycle sentence shared by terminal notices and the
/// generated documentation warnings (`crate::lifecycle`), so the two cannot
/// drift apart.
pub(crate) fn lifecycle_reason(
    kind: NoticeKind,
    replacement: Option<&str>,
    note: Option<&str>,
) -> String {
    let reason = lifecycle_reason_parts(kind, replacement, note);
    format!(
        "{}{}{}",
        reason.prefix,
        reason.replacement.unwrap_or_default(),
        reason.suffix
    )
}

/// Builds the approved logical notice text as a [`UserLine`], the only
/// place this wording decision is made for stderr rendering.
/// Preserve authored prose and replacement identities separately for wrapping.
fn notice_line(notice: &Notice) -> UserLine {
    let verb = match notice.kind {
        NoticeKind::Experimental => "Experimental: ",
        NoticeKind::Deprecated => "Deprecated: ",
    };
    let reason = lifecycle_reason_parts(notice.kind, notice.replacement, notice.note);
    let mut parts = vec![
        UserLine::authored(verb),
        UserLine::identifier(notice.subject),
        UserLine::authored(" - "),
        UserLine::authored(reason.prefix),
    ];
    parts.extend(reason.replacement.map(UserLine::identifier));
    parts.push(UserLine::authored(reason.suffix));
    UserLine::compose(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::{LifecycleObserve, Surface};

    #[test]
    fn registered_notices_fit_one_line_at_the_default_width() {
        for spec in crate::lifecycle::REGISTRY {
            let Some(notice) = gat_core::lifecycle::notice_for(spec) else {
                continue;
            };
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            ui::caution(
                &mut Output::new(&mut stdout, &mut stderr),
                &notice_line(&notice),
            )
            .unwrap();
            let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
            assert_eq!(plain.lines().count(), 1, "{plain}");
            assert!(stdout.is_empty());
        }
        let notice = gat_core::lifecycle::notice_for(
            crate::lifecycle::find(Surface::Command("route")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            notice_line(&notice).as_str(),
            "Experimental: `gat route` - its interface or behavior may change."
        );
    }

    #[test]
    fn notice_prose_matches_documentation_and_preserves_replacement_identity() {
        for kind in [NoticeKind::Experimental, NoticeKind::Deprecated] {
            for (replacement, note) in [
                (None, None),
                (Some("gat system clean"), None),
                (None, Some("Use the new command.")),
                (Some("new.key"), Some("Ignored note.")),
            ] {
                let notice = Notice {
                    kind,
                    surface: Surface::Command("test"),
                    subject: "test",
                    replacement,
                    note,
                };
                let line = notice_line(&notice);
                assert!(
                    line.as_str()
                        .ends_with(&lifecycle_reason(kind, replacement, note))
                );
                let words: Vec<_> = line.wrapping_words().collect();
                assert!(words.len() > 1);
                if kind == NoticeKind::Deprecated && replacement == Some("gat system clean") {
                    assert!(words.contains(&"`gat system clean`"));
                }
            }
        }
    }

    #[test]
    fn lifecycle_reason_states_each_policy_factually() {
        assert_eq!(
            lifecycle_reason(NoticeKind::Experimental, Some("ignored"), Some("Ignored.")),
            "its interface or behavior may change."
        );
        assert_eq!(
            lifecycle_reason(NoticeKind::Deprecated, Some("new.key"), Some("Ignored.")),
            "use `new.key` instead."
        );
        assert_eq!(
            lifecycle_reason(NoticeKind::Deprecated, None, Some("`safe` is the default.")),
            "`safe` is the default."
        );
        assert_eq!(
            lifecycle_reason(NoticeKind::Deprecated, None, None),
            "retained for compatibility."
        );
    }

    #[test]
    fn integration_hint_is_one_stderr_hint_naming_init() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        integration_hint(&mut Output::new(&mut stdout, &mut stderr)).unwrap();
        assert!(stdout.is_empty());
        let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
        assert!(plain.starts_with("\nhint: "), "{plain}");
        assert_eq!(plain.matches("hint:").count(), 1, "{plain}");
        assert_eq!(
            plain.split_whitespace().collect::<Vec<_>>().join(" "),
            "hint: Git integration is not set up in this clone. Run `gat init` to sync \
             automatically after checkout and merge."
        );
    }

    /// `emit` renders every recorded notice to stderr only, leaving stdout
    /// for the durable outcome, and drains the sink it was given.
    #[test]
    fn emit_writes_notices_to_stderr_only_and_drains_the_sink() {
        let lifecycle = Lifecycle::new();
        lifecycle.observe(Surface::Command("route"));
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        emit(&mut Output::new(&mut stdout, &mut stderr), &lifecycle).unwrap();
        assert!(stdout.is_empty());
        let plain = crate::output::strip_ansi(&String::from_utf8(stderr).unwrap());
        assert!(plain.contains("Experimental: `gat route`"), "{plain}");
        assert!(
            lifecycle.take_notices().is_empty(),
            "emit must drain, not peek"
        );
    }
}
