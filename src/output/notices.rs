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

/// Render all lifecycle notices as one stderr block. The following report
/// may use either stream, so the separator belongs to the notices.
pub fn emit(output: &mut Output<'_>, lifecycle: &Lifecycle) -> Result<(), WriteFailure> {
    let notices = lifecycle.take_notices();
    if notices.is_empty() {
        return Ok(());
    }
    for notice in &notices {
        ui::caution(output, &notice_line(notice))?;
    }
    output.end_stderr_block()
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
        UserLine::command("gat init"),
        UserLine::authored(" to sync automatically after checkout and merge."),
    ])
}

/// The factual lifecycle sentence shared by terminal notices and the
/// generated documentation warnings (`crate::lifecycle`), so the two cannot
/// drift apart. `note` is authored registry prose stated only for
/// deprecations.
pub(crate) const fn lifecycle_reason(kind: NoticeKind, note: Option<&'static str>) -> &'static str {
    match (kind, note) {
        (NoticeKind::Experimental, _) => "its interface or behavior may change.",
        (NoticeKind::Deprecated, Some(note)) => note,
        (NoticeKind::Deprecated, None) => "retained for compatibility.",
    }
}

/// Builds the approved logical notice text as a [`UserLine`], the only
/// place this wording decision is made for stderr rendering.
fn notice_line(notice: &Notice) -> UserLine {
    let verb = match notice.kind {
        NoticeKind::Experimental => "Experimental: ",
        NoticeKind::Deprecated => "Deprecated: ",
    };
    UserLine::compose([
        UserLine::authored(verb),
        UserLine::identifier(notice.subject),
        UserLine::authored(" - "),
        UserLine::authored(lifecycle_reason(notice.kind, notice.note)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::{LifecycleObserve, Surface};
    use crate::output::{rendered, strip_ansi};

    #[test]
    fn registered_notices_fit_one_line_at_the_default_width() {
        for spec in crate::lifecycle::REGISTRY {
            let Some(notice) = gat_core::lifecycle::notice_for(spec) else {
                continue;
            };
            let text = rendered(Stream::Stderr, Default::default(), |output| {
                ui::caution(output, &notice_line(&notice))
            });
            let plain = strip_ansi(&text);
            assert_eq!(plain.lines().count(), 1, "{plain}");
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
    fn notice_prose_matches_documentation() {
        for kind in [NoticeKind::Experimental, NoticeKind::Deprecated] {
            for note in [None, Some("`safe` is the default.")] {
                let notice = Notice {
                    kind,
                    surface: Surface::Command("test"),
                    subject: "test",
                    note,
                };
                assert!(
                    notice_line(&notice)
                        .as_str()
                        .ends_with(lifecycle_reason(kind, note))
                );
            }
        }
    }

    #[test]
    fn lifecycle_reason_states_each_policy_factually() {
        assert_eq!(
            lifecycle_reason(NoticeKind::Experimental, Some("Ignored.")),
            "its interface or behavior may change."
        );
        assert_eq!(
            lifecycle_reason(NoticeKind::Deprecated, Some("`safe` is the default.")),
            "`safe` is the default."
        );
        assert_eq!(
            lifecycle_reason(NoticeKind::Deprecated, None),
            "retained for compatibility."
        );
    }

    #[test]
    fn integration_hint_is_one_stderr_hint_naming_init() {
        let plain = strip_ansi(&rendered(
            Stream::Stderr,
            Default::default(),
            integration_hint,
        ));
        assert!(plain.starts_with("hint: "), "{plain}");
        assert_eq!(plain.matches("hint:").count(), 1, "{plain}");
        assert_eq!(
            plain.split_whitespace().collect::<Vec<_>>().join(" "),
            "hint: Git integration is not set up in this clone. Run `gat init` to sync \
             automatically after checkout and merge."
        );
    }

    #[test]
    fn notices_form_one_stderr_block_with_a_single_blank_line_after_it() {
        let lifecycle = Lifecycle::new();
        lifecycle.observe(Surface::Command("route"));
        lifecycle.observe(Surface::SettingKey("lock.shard_levels"));
        let text = rendered(Stream::Stderr, Default::default(), |output| {
            emit(output, &lifecycle)?;
            assert!(lifecycle.take_notices().is_empty());
            emit(output, &lifecycle)
        });
        assert_eq!(
            strip_ansi(&text),
            "! Experimental: `gat route` - its interface or behavior may change.\n\
             ! Experimental: `lock.shard_levels` - its interface or behavior may change.\n\n"
        );
    }

    #[test]
    fn a_following_hint_does_not_repeat_the_notice_separator() {
        let lifecycle = Lifecycle::new();
        lifecycle.observe(Surface::Command("gc"));
        let text = rendered(Stream::Stderr, Default::default(), |output| {
            emit(output, &lifecycle)?;
            integration_hint(output)
        });
        let plain = strip_ansi(&text);
        assert!(plain.contains("may change.\n\nhint: "), "{plain:?}");
    }
}
