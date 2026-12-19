//! Transient progress rendering. The concrete,
//! `indicatif`-backed implementation of [`gat_core::progress`]'s neutral
//! protocol: terminal styling, TTY detection, wording, and the actual
//! [`indicatif::ProgressBar`] lifecycle all live here. `output::progress`
//! owns wording and terminal rendering; [`crate::presentation::UserLine`]
//! owns single-line/control-character safety. `indicatif` receives only
//! the final approved text.
//! Commands never reference this module directly -- only
//! `gat_core::progress`'s `ProgressReporter`/`ProgressTask`/
//! `ProgressHandle`, constructed once at the application boundary via
//! [`for_environment`].
//!
//! ## Architectural rules
//!
//! - **`gat` owns semantics; `indicatif` owns rendering.**
//!   `gat_core::progress` decides *what* is happening and what counts as
//!   progress. `indicatif` decides how that is drawn: terminal width,
//!   message truncation, cursor movement, redraw throttling, resize
//!   handling, and clearing are all its responsibility. This module must
//!   never re-implement any of that: no terminal-width queries, no
//!   manual message truncation, no custom redraw loop, no renderer
//!   snapshot state.
//! - **One logical progress task creates exactly one `indicatif`
//!   progress entry.** There are no child progress tasks and no
//!   per-file/per-object rows. Concurrent workers contribute to the
//!   same logical task. This is a claim about entry *identity* only --
//!   how many physical terminal lines that one entry occupies at a
//!   given width, and how it wraps/reflows, is left entirely to
//!   `indicatif`.
//! - **Worker updates are cheap and decoupled from rendering.** `inc` only
//!   adds to an atomic that each frame reads, so every command and worker
//!   reports per item and none batches its own updates. `set_activity`
//!   updates the shared `indicatif::ProgressBar`'s message. Neither touches
//!   styles, tickers, or terminal state directly.
//! - **Transient output remains separate from durable command output**:
//!   progress is cleared before final outcomes/errors are
//!   rendered.
//!
//! `indicatif` stays confined to this module.

use crate::presentation::UserLine;
use gat_core::progress::{
    ActivityBackend, NoopProgress, ProgressActivity, ProgressOperation, ProgressReporter,
    ProgressSpec, ProgressTask, ProgressUnit,
};
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

/// The only place a [`ProgressOperation`] variant's fixed label is
/// decided.
/// `gat_core::progress` itself has no wording method on this type.
fn operation_line(operation: ProgressOperation) -> UserLine {
    UserLine::authored(match operation {
        ProgressOperation::WaitingForRepository => "waiting for repository",
        ProgressOperation::ComparingState => "comparing tracked state",
        ProgressOperation::LoadingState => "loading tracked state",
        ProgressOperation::Adding => "adding",
        ProgressOperation::ResolvingSelection => "resolving selection",
        ProgressOperation::Fetching => "fetching",
        ProgressOperation::Pulling => "pulling",
        ProgressOperation::Pushing => "pushing",
        ProgressOperation::RemoteStatus => "checking remote",
        ProgressOperation::Synchronizing => "syncing",
        ProgressOperation::ApplyingChanges => "applying changes",
        ProgressOperation::Deleting => "deleting",
        ProgressOperation::InspectingCache => "inspecting cache",
        ProgressOperation::Repairing => "repairing",
        ProgressOperation::GarbageCollecting => "collecting garbage",
        ProgressOperation::ComputingReachability => "computing reachability",
        ProgressOperation::SystemInspect => "inspecting",
        ProgressOperation::SystemRepair => "repairing",
        ProgressOperation::SystemClean => "cleaning",
        ProgressOperation::CloningSource => "cloning",
    })
}

/// A fraction describes the whole task ("1/2 files"). With no total,
/// agree with the completed count on the current frame ("1 file").
const fn unit_label(unit: ProgressUnit, count: u64) -> &'static str {
    let (singular, plural) = match unit {
        ProgressUnit::Files => ("file", "files"),
        ProgressUnit::Objects => ("object", "objects"),
        ProgressUnit::Entries => ("entry", "entries"),
        ProgressUnit::Domains => ("domain", "domains"),
    };
    if count == 1 { singular } else { plural }
}

/// The only place any [`ProgressActivity`] variant's wording is decided
/// -- commands never construct this text themselves. Dynamic fields
/// (paths, patterns, percentages, an already-redacted URL) are composed
/// through [`UserLine`]'s own approved constructors, so a raw technical
/// value can never reach the terminal unsanitized.
fn activity_line(activity: &ProgressActivity) -> UserLine {
    match activity {
        ProgressActivity::Working => UserLine::authored(""),
        ProgressActivity::ReshapingLock => UserLine::authored("reshaping gat.lock"),
        ProgressActivity::StagingRows => UserLine::authored("staging matched rows"),
        ProgressActivity::ReplayingRows => UserLine::authored("replaying staged rows"),
        ProgressActivity::ObservingLockState => UserLine::authored("observing on-disk lock state"),
        ProgressActivity::RefreshingDesiredState => UserLine::authored("refreshing desired state"),
        ProgressActivity::RecoveringInterruptedMount => {
            UserLine::authored("recovering interrupted mount")
        }
        ProgressActivity::PublishingConfig => UserLine::authored("publishing config"),
        ProgressActivity::DeletingOwnedRows => UserLine::authored("deleting owned rows"),
        ProgressActivity::DeletingRemoteObjects => UserLine::authored("deleting remote objects"),
        ProgressActivity::PublishingDesiredState => UserLine::authored("publishing desired state"),
        ProgressActivity::RecordingMaterializedState => {
            UserLine::authored("recording materialized state")
        }
        ProgressActivity::ReconcilingGitIgnore => UserLine::authored("updating .gitignore"),
        ProgressActivity::ListingRemoteObjects => UserLine::authored("listing remote objects"),
        ProgressActivity::ReconcilingWorkingTree => {
            UserLine::authored("validating and applying changes")
        }
        ProgressActivity::WalkingDirectory => UserLine::authored("walking directory"),
        ProgressActivity::ExpandingPattern { pattern } => UserLine::compose([
            UserLine::authored("expanding pattern "),
            UserLine::identifier(pattern),
        ]),
        ProgressActivity::ResolvingDeltas => UserLine::authored("resolving deltas"),
        ProgressActivity::CheckingOutFiles => UserLine::authored("checking out files"),
        ProgressActivity::FetchingObjects => UserLine::authored("fetching missing objects"),
        ProgressActivity::RepairingObjects => UserLine::authored("repairing corrupt objects"),
        ProgressActivity::Connecting => UserLine::authored("connecting"),
        ProgressActivity::ResolvingSelection => UserLine::authored("resolving selection"),
        ProgressActivity::LoadingState => UserLine::authored("loading state"),
        ProgressActivity::CheckingRemote => UserLine::authored("checking remote"),
        ProgressActivity::ClassifyingSelectors => UserLine::authored("classifying selectors"),
        ProgressActivity::ScanningDesiredState => UserLine::authored("scanning desired state"),
        ProgressActivity::ScanningLock => UserLine::authored("scanning gat.lock"),
        ProgressActivity::MatchingSourcePath => UserLine::authored("matching source path"),
        ProgressActivity::CheckingDestination => UserLine::authored("checking destination"),
        ProgressActivity::LoadingMaterializedState => {
            UserLine::authored("loading materialized state")
        }
        ProgressActivity::LoadingTrackedState => UserLine::authored("loading tracked state"),
        ProgressActivity::ValidatingWorkingTree => UserLine::authored("validating working tree"),
        ProgressActivity::PlanningChanges => UserLine::authored("planning changes"),
        ProgressActivity::ApplyingChanges => UserLine::authored("applying changes"),
    }
}

/// The message indicatif renders: the operation's label plus an optional
/// activity suffix (e.g. the current path or "checking remote"). Indicatif
/// receives the approved text without wrapping metadata because it controls
/// progress layout.
fn compose_message(operation: ProgressOperation, activity: Option<UserLine>) -> UserLine {
    let operation_line = operation_line(operation);
    match activity {
        Some(activity) if activity.as_str().is_empty() || activity == operation_line => {
            operation_line
        }
        Some(activity) => UserLine::compose([operation_line, UserLine::authored(" · "), activity]),
        None => operation_line,
    }
}

/// Renderer classification derived purely from a task's unit/total --
/// never from [`ProgressOperation`] identity: indeterminate, open-ended
/// counted, and determinate counted. Only counted tasks carry a unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RenderClass {
    Indeterminate,
    OpenEndedItems(ProgressUnit),
    DeterminateItems(ProgressUnit),
}

const fn classify(unit: Option<ProgressUnit>, total: Option<u64>) -> RenderClass {
    match (unit, total) {
        (Some(unit), Some(_)) => RenderClass::DeterminateItems(unit),
        (Some(unit), None) => RenderClass::OpenEndedItems(unit),
        (None, _) => RenderClass::Indeterminate,
    }
}

/// Every style uses `{wide_msg}` (never combined with `{wide_bar}`) so
/// indicatif itself computes remaining width and truncates the message
/// to fit -- this module performs no terminal-width math of its own.
/// `finished` is the count of finished items, read once per frame.
fn style_for(
    class: RenderClass,
    counter: anstyle::Style,
    finished: Arc<AtomicU64>,
) -> ProgressStyle {
    let (template, unit) = match class {
        RenderClass::Indeterminate => ("{spinner} {wide_msg}", None),
        RenderClass::OpenEndedItems(unit) => ("{spinner} {count} · {wide_msg}", Some(unit)),
        RenderClass::DeterminateItems(unit) => ("{count} · {wide_msg}", Some(unit)),
    };
    let style =
        ProgressStyle::with_template(template).expect("static progress templates are valid");
    if let Some(unit) = unit {
        style.with_key(
            "count",
            move |state: &indicatif::ProgressState, out: &mut dyn std::fmt::Write| {
                let finished = finished.load(Ordering::Relaxed);
                let noun = unit_label(unit, state.len().unwrap_or(finished));
                match state.len() {
                    Some(total) => write!(out, "{counter}{finished}/{total} {noun}{counter:#}"),
                    None => write!(out, "{counter}{finished} {noun}{counter:#}"),
                }
                .expect("writing to a String cannot fail");
            },
        )
    } else {
        style
    }
}

/// How often a task redraws, whatever its workers report in between.
const STEADY_TICK_INTERVAL: Duration = Duration::from_millis(100);

/// The [`ActivityBackend`] for one logical task: its bar, the operation
/// that `set_activity` needs to recompose the label, and the items finished
/// so far.
struct TerminalTask {
    bar: ProgressBar,
    operation: ProgressOperation,
    finished: Arc<AtomicU64>,
}

impl TerminalTask {
    fn begin(spec: ProgressSpec, target: ProgressDrawTarget, counter: anstyle::Style) -> Self {
        let class = classify(spec.unit(), spec.total());
        let finished = Arc::<AtomicU64>::default();
        // The builder methods prepare state without drawing intermediate frames.
        let bar = ProgressBar::with_draw_target(spec.total(), target)
            .with_style(style_for(class, counter, Arc::clone(&finished)))
            .with_message(compose_message(spec.operation(), None).into_text());
        bar.enable_steady_tick(STEADY_TICK_INTERVAL);
        Self {
            bar,
            operation: spec.operation(),
            finished,
        }
    }
}

impl ActivityBackend for TerminalTask {
    /// Cheap, thread-safe item counter update, shown by the next frame.
    /// `ProgressBar::inc` would also read the clock on every call to decide
    /// whether to redraw, which the ticker makes unnecessary.
    fn inc(&self, delta: u64) {
        self.finished.fetch_add(delta, Ordering::Relaxed);
    }

    /// Update only the semantic activity text; never touches styles or
    /// tickers.
    fn set_activity(&self, activity: &ProgressActivity) {
        let message = compose_message(self.operation, Some(activity_line(activity)));
        self.bar.set_message(message.into_text());
    }

    fn finish(&self) {
        // A whole batch can complete between ticks. Flush its credits
        // once on the coordinator without making workers redraw the bar.
        if self.finished.load(Ordering::Relaxed) != 0 && !self.bar.is_finished() {
            self.bar.force_draw();
        }
        self.bar.finish_and_clear();
    }
}

/// The terminal implementation. Commands run their progress tasks strictly
/// sequentially, so each task gets one stderr `ProgressBar` and no
/// `MultiProgress`. Weak references let `finish_all` reach live tasks
/// without keeping finished bars and their ticker threads alive.
#[derive(Default)]
pub struct TerminalProgress {
    counter: anstyle::Style,
    active: Mutex<Vec<Weak<TerminalTask>>>,
}

impl TerminalProgress {
    fn begin_on(&self, spec: ProgressSpec, target: ProgressDrawTarget) -> ProgressTask {
        // Even a TTY can be hidden by indicatif (for example TERM=dumb).
        // Skip the ticker and let workers skip progress-only work too.
        if target.is_hidden() {
            return NoopProgress.begin(spec);
        }
        let task = Arc::new(TerminalTask::begin(spec, target, self.counter));
        let mut active = self.active.lock().unwrap();
        active.retain(|entry| entry.upgrade().is_some_and(|task| !task.bar.is_finished()));
        active.push(Arc::downgrade(&task));
        drop(active);
        ProgressTask::from_backend(task)
    }
}

impl ProgressReporter for TerminalProgress {
    fn begin(&self, spec: ProgressSpec) -> ProgressTask {
        self.begin_on(spec, ProgressDrawTarget::stderr())
    }

    fn finish_all(&self) {
        // Clearing the terminal can block. Release the registry first.
        let active = std::mem::take(&mut *self.active.lock().unwrap());
        for task in active.iter().filter_map(Weak::upgrade) {
            if !task.bar.is_finished() {
                task.finish();
            }
        }
    }
}

/// Settings that decide whether progress should be drawn at all, checked
/// once, here, rather than every command re-deriving them.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProgressOptions {
    /// Running as an internal Git command (hook or merge driver): must stay
    /// silent so transient output does not interfere with Git.
    pub hook_mode: bool,
    /// Explicit motion opt-out independent of the color policy.
    pub disabled: bool,
}

/// Build the reporter to use for this invocation: a real terminal
/// reporter only when stderr is a tty and nothing above suppresses it,
/// a no-op otherwise. The one place TTY detection and progress
/// suppression policy live -- commands and `app::run` never re-derive
/// this themselves.
#[must_use]
pub fn for_environment(options: ProgressOptions) -> Box<dyn ProgressReporter> {
    if should_suppress(options, stderr_is_tty()) {
        Box::new(NoopProgress)
    } else {
        // Progress bypasses the durable stderr writer. Match its ANSI policy,
        // including NO_COLOR and consoles that require native color handling.
        let mut progress = TerminalProgress::default();
        if anstream::AutoStream::auto(std::io::stderr()).current_choice()
            == anstream::ColorChoice::AlwaysAnsi
        {
            progress.counter = super::terminal::DIM;
        }
        Box::new(progress)
    }
}

/// Pure suppression policy, split out from [`for_environment`] so it can
/// be tested directly against synthetic inputs without controlling a
/// real stderr tty: hook mode or a non-tty stderr each independently
/// force full suppression.
const fn should_suppress(options: ProgressOptions, stderr_is_tty: bool) -> bool {
    options.disabled || options.hook_mode || !stderr_is_tty
}

fn stderr_is_tty() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}

#[cfg(test)]
mod test_support {
    use std::sync::Arc;
    use std::sync::Mutex;

    /// A VT100 terminal emulator (backed directly by the `vt100` crate
    /// -- the same crate indicatif's own `in_memory` feature wraps for
    /// its `InMemoryTerm` test helper) used as an `indicatif::TermLike`
    /// implementation in tests. Cursor movement, line clearing, and
    /// character-level line wrapping are handled by the `vt100` parser
    /// rather than reimplemented here, so a test asking "what does the
    /// whole screen currently look like" reflects that parser's model
    /// of VT100 semantics. This is a smoke test against one real
    /// escape-sequence interpreter, not a claim that every real
    /// terminal emulator's historical reflow behavior is reproduced
    /// exactly.
    ///
    /// Unlike `indicatif::InMemoryTerm` (whose size is fixed at
    /// construction), this wrapper exposes [`FakeTerminal::resize`] so a
    /// test can shrink/expand the same live terminal mid-scenario and check
    /// that no stale rows survive a resize.
    #[derive(Clone)]
    pub struct FakeTerminal {
        parser: Arc<Mutex<vt100::Parser>>,
        last_write: Arc<Mutex<String>>,
    }

    impl std::fmt::Debug for FakeTerminal {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("FakeTerminal").finish_non_exhaustive()
        }
    }

    const ROWS: std::num::NonZeroU16 = std::num::NonZeroU16::new(1000).unwrap();

    fn columns(width: u16) -> std::num::NonZeroU16 {
        std::num::NonZeroU16::new(width).expect("a terminal has at least one column")
    }

    impl FakeTerminal {
        pub(crate) fn new(width: u16) -> Self {
            Self {
                parser: Arc::new(Mutex::new(vt100::Parser::new(ROWS, columns(width), 0))),
                last_write: Arc::default(),
            }
        }

        pub(super) fn last_write(&self) -> String {
            self.last_write.lock().unwrap().clone()
        }

        /// Resize the live terminal in place -- the fake terminal's
        /// screen contents and cursor position are preserved across
        /// this call, modeling the same live-resize scenario a real
        /// terminal emulator faces on `SIGWINCH`, which is what this
        /// module's resize smoke tests need to exercise.
        pub(crate) fn resize(&self, width: u16) {
            let mut parser = self.parser.lock().unwrap();
            let rows = parser.screen().size().0;
            parser.screen_mut().set_size(rows, columns(width));
        }

        pub(crate) fn dimmed_at(&self, column: u16) -> bool {
            self.parser
                .lock()
                .unwrap()
                .screen()
                .cell(0, column)
                .unwrap()
                .dim()
        }

        /// The full current screen, top to bottom, as trimmed strings --
        /// what this VT100 parser's screen model currently holds.
        pub(crate) fn screen_lines(&self) -> Vec<String> {
            let parser = self.parser.lock().unwrap();
            let (_rows, cols) = parser.screen().size();
            parser
                .screen()
                .rows(0, cols.get())
                .map(|line| line.trim_end().to_string())
                .collect()
        }

        /// Only the non-blank rows currently on screen, in order -- the
        /// common case for tests that don't care about the trailing
        /// blank rows below the current frame.
        pub(crate) fn lines(&self) -> Vec<String> {
            self.screen_lines()
                .into_iter()
                .filter(|line| !line.is_empty())
                .collect()
        }

        /// How many screen rows currently contain any non-blank content
        /// -- the key assertion for "no stale rows left behind" after a
        /// resize: exactly the number of rows the current logical frame
        /// occupies, never more.
        pub(crate) fn non_blank_row_count(&self) -> usize {
            self.lines().len()
        }
    }

    impl indicatif::TermLike for FakeTerminal {
        fn width(&self) -> u16 {
            self.parser.lock().unwrap().screen().size().1.get()
        }

        fn height(&self) -> u16 {
            self.parser.lock().unwrap().screen().size().0.get()
        }

        fn move_cursor_up(&self, n: usize) -> std::io::Result<()> {
            if n == 0 {
                return Ok(());
            }
            self.parser
                .lock()
                .unwrap()
                .process(format!("\x1b[{n}A").as_bytes());
            Ok(())
        }

        fn move_cursor_down(&self, n: usize) -> std::io::Result<()> {
            if n == 0 {
                return Ok(());
            }
            self.parser
                .lock()
                .unwrap()
                .process(format!("\x1b[{n}B").as_bytes());
            Ok(())
        }

        fn move_cursor_right(&self, n: usize) -> std::io::Result<()> {
            if n == 0 {
                return Ok(());
            }
            self.parser
                .lock()
                .unwrap()
                .process(format!("\x1b[{n}C").as_bytes());
            Ok(())
        }

        fn move_cursor_left(&self, n: usize) -> std::io::Result<()> {
            if n == 0 {
                return Ok(());
            }
            self.parser
                .lock()
                .unwrap()
                .process(format!("\x1b[{n}D").as_bytes());
            Ok(())
        }

        fn write_line(&self, s: &str) -> std::io::Result<()> {
            self.write_str(s)?;
            self.parser.lock().unwrap().process(b"\r\n");
            Ok(())
        }

        fn write_str(&self, s: &str) -> std::io::Result<()> {
            if !s.trim().is_empty() {
                s.clone_into(&mut self.last_write.lock().unwrap());
            }
            self.parser.lock().unwrap().process(s.as_bytes());
            Ok(())
        }

        fn clear_line(&self) -> std::io::Result<()> {
            self.parser.lock().unwrap().process(b"\r\x1b[2K");
            Ok(())
        }

        fn flush(&self) -> std::io::Result<()> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::FakeTerminal;
    use super::*;

    const RENDER_CLASSES: [RenderClass; 3] = [
        RenderClass::Indeterminate,
        RenderClass::OpenEndedItems(ProgressUnit::Objects),
        RenderClass::DeterminateItems(ProgressUnit::Objects),
    ];

    #[test]
    fn remote_gc_deletion_has_an_explicit_activity_label() {
        let message = compose_message(
            ProgressOperation::GarbageCollecting,
            Some(activity_line(&ProgressActivity::DeletingRemoteObjects)),
        );
        assert_eq!(
            message.as_str(),
            "collecting garbage · deleting remote objects"
        );
    }

    #[test]
    fn activity_line_escapes_control_characters_instead_of_collapsing_them() {
        // Selector patterns are the only free-form text in the activity
        // protocol; escaping belongs to UserLine construction.
        let line = activity_line(&ProgressActivity::ExpandingPattern {
            pattern: "line one\nline two\r\ttabbed".to_string(),
        });
        assert!(!line.as_str().contains('\n'));
        assert!(!line.as_str().contains('\r'));
        assert!(!line.as_str().contains('\t'));
    }

    #[test]
    fn compose_message_preserves_full_text_regardless_of_length() {
        // Width-dependent truncation is indicatif's job now; composing
        // must never shorten a message on its own.
        let raw = "a".repeat(500);
        assert_eq!(
            compose_message(ProgressOperation::Adding, Some(UserLine::identifier(&raw))).as_str(),
            {
                let mut expected = operation_line(ProgressOperation::Adding)
                    .as_str()
                    .to_string();
                expected.push_str(" · ");
                expected.push_str(&raw);
                expected
            }
        );
    }

    #[test]
    fn compose_message_uses_operation_label_alone_when_no_activity() {
        assert_eq!(
            compose_message(ProgressOperation::Repairing, None).as_str(),
            "repairing"
        );
    }

    #[test]
    fn compose_message_deduplicates_activity_matching_the_operation_label() {
        assert_eq!(
            compose_message(
                ProgressOperation::RemoteStatus,
                Some(activity_line(&ProgressActivity::CheckingRemote)),
            )
            .as_str(),
            "checking remote"
        );
    }

    #[test]
    fn compose_message_appends_activity_after_the_operation_label() {
        assert_eq!(
            compose_message(
                ProgressOperation::Fetching,
                Some(UserLine::identifier("models/checkpoint.bin"))
            )
            .as_str(),
            "fetching · models/checkpoint.bin"
        );
    }

    #[test]
    fn composed_progress_message_preserves_user_line_boundary() {
        let activity = UserLine::identifier("path\ninjected");
        let line = compose_message(ProgressOperation::Adding, Some(activity));

        assert!(!line.as_str().contains('\n'));
        assert!(line.as_str().contains("\\n"));
    }

    #[test]
    fn classify_needs_a_unit_for_item_counts_and_a_total_for_a_bar() {
        for (unit, total, expected) in [
            (None, None, RenderClass::Indeterminate),
            (None, Some(10), RenderClass::Indeterminate),
            (
                Some(ProgressUnit::Files),
                None,
                RenderClass::OpenEndedItems(ProgressUnit::Files),
            ),
            (
                Some(ProgressUnit::Objects),
                Some(10),
                RenderClass::DeterminateItems(ProgressUnit::Objects),
            ),
        ] {
            assert_eq!(classify(unit, total), expected);
        }
    }

    #[test]
    fn progress_is_drawn_only_on_a_tty_outside_hook_mode() {
        assert!(should_suppress(
            ProgressOptions {
                hook_mode: false,
                disabled: true
            },
            true
        ));
        for (hook_mode, tty, suppressed) in [
            (true, true, true),
            (true, false, true),
            (false, false, true),
            (false, true, false),
        ] {
            assert_eq!(
                should_suppress(
                    ProgressOptions {
                        hook_mode,
                        disabled: false
                    },
                    tty
                ),
                suppressed
            );
        }
    }

    /// Stop the background ticker before capturing a frame. Otherwise the
    /// test can read the screen between a clear and the next redraw.
    fn draw_frame(
        spec: ProgressSpec,
        counter: anstyle::Style,
        position: u64,
    ) -> (TerminalTask, FakeTerminal) {
        let term = FakeTerminal::new(60);
        let target = ProgressDrawTarget::term_like(Box::new(term.clone()));
        let task = TerminalTask::begin(spec, target, counter);
        task.bar.disable_steady_tick();
        task.inc(position);
        task.bar.force_draw();
        (task, term)
    }

    #[test]
    fn progress_dims_only_the_count_on_ansi_terminals() {
        for (counter, dimmed) in [
            (super::super::terminal::DIM, true),
            (anstyle::Style::new(), false),
        ] {
            for total in [None, Some(3)] {
                let spec =
                    ProgressSpec::items(ProgressOperation::Adding, ProgressUnit::Files, total);
                let (_task, term) = draw_frame(spec, counter, 2);
                let line = &term.lines()[0];
                let start = line.find('2').unwrap();
                let end = line.find(" · adding").unwrap();
                for (column, (byte, _)) in line.char_indices().enumerate() {
                    assert_eq!(
                        term.dimmed_at(u16::try_from(column).unwrap()),
                        dimmed && (start..end).contains(&byte),
                        "{line:?} at {column}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_transfer_finishing_between_ticks_displays_the_final_file_count_before_clearing() {
        let spec = ProgressSpec::items(ProgressOperation::Fetching, ProgressUnit::Files, None);
        let (task, term) = draw_frame(spec, anstyle::Style::new(), 0);
        task.inc(1);
        task.inc(999);
        task.finish();
        assert!(term.last_write().contains("1000 files · fetching"));
        assert!(term.lines().is_empty());
    }

    #[test]
    fn progress_units_agree_with_the_total_or_open_ended_count() {
        for (unit, total, position, expected) in [
            (ProgressUnit::Files, Some(1), 0, "0/1 file ·"),
            (ProgressUnit::Files, Some(2), 1, "1/2 files ·"),
            (ProgressUnit::Objects, Some(1), 1, "1/1 object ·"),
            (ProgressUnit::Entries, None, 1, "1 entry ·"),
            (ProgressUnit::Entries, None, 2, "2 entries ·"),
            (ProgressUnit::Domains, None, 0, "0 domains ·"),
        ] {
            let spec = ProgressSpec::items(ProgressOperation::Adding, unit, total);
            let (_task, term) = draw_frame(spec, anstyle::Style::new(), position);
            assert!(term.lines()[0].contains(expected), "{:?}", term.lines());
        }
    }

    /// The templates are static; building each must never fall back silently.
    #[test]
    fn every_render_class_has_a_valid_template() {
        for class in RENDER_CLASSES {
            let _ = style_for(class, super::super::terminal::DIM, Arc::default());
        }
    }

    #[test]
    fn working_activity_resets_to_the_operation_label() {
        assert_eq!(
            compose_message(
                ProgressOperation::Fetching,
                Some(activity_line(&ProgressActivity::Working))
            )
            .as_str(),
            "fetching"
        );
    }

    #[test]
    fn hidden_targets_disable_worker_updates_and_task_registration() {
        let progress = TerminalProgress::default();
        let task = progress.begin_on(
            ProgressSpec::indeterminate(ProgressOperation::Adding),
            ProgressDrawTarget::hidden(),
        );
        assert!(!task.handle().is_enabled());
        assert!(progress.active.lock().unwrap().is_empty());
    }

    #[test]
    fn terminal_progress_registry_stays_bounded_across_many_sequential_tasks() {
        let progress = TerminalProgress::default();
        let term = FakeTerminal::new(60);
        let begin = || {
            progress.begin_on(
                ProgressSpec::items(ProgressOperation::Adding, ProgressUnit::Files, Some(2)),
                ProgressDrawTarget::term_like(Box::new(term.clone())),
            )
        };
        for _ in 0..500 {
            let task = begin();
            assert!(task.handle().is_enabled());
            assert_eq!(progress.active.lock().unwrap().len(), 1);
            task.finish();
        }
        // A task still in scope at the end of dispatch must be cleared too.
        let _task = begin();
        for active in progress.active.lock().unwrap().iter() {
            let task = active.upgrade().unwrap();
            task.bar.disable_steady_tick();
            task.bar.force_draw();
        }
        assert!(!term.lines().is_empty());
        progress.finish_all();
        progress.finish_all();
        assert!(term.lines().is_empty());
        assert!(progress.active.lock().unwrap().is_empty());
    }

    /// Draw a real `indicatif::ProgressBar` (the actual renderer, not a
    /// stand-in) against a [`FakeTerminal`], across a resize sequence
    /// (including a wide -> narrow -> wide round trip), and confirm
    /// every emitted line stays within the terminal's width *at the time
    /// it was written*. This exercises indicatif's own resize/reflow
    /// handling directly rather than re-testing a homemade width
    /// calculation this module deliberately does not have.
    #[test]
    fn terminal_progress_bar_never_emits_a_line_wider_than_the_current_terminal() {
        let long_message =
            "vendor/models/checkpoints/very/deeply/nested/large-checkpoint-shard-0007.bin";
        let term = FakeTerminal::new(120);
        let draw_target = ProgressDrawTarget::term_like_with_hz(Box::new(term.clone()), 255);
        let bar = ProgressBar::with_draw_target(Some(52), draw_target);
        bar.set_style(style_for(
            RenderClass::DeterminateItems(ProgressUnit::Files),
            super::super::terminal::DIM,
            Arc::default(),
        ));
        bar.set_message(
            compose_message(
                ProgressOperation::Adding,
                Some(UserLine::identifier(long_message)),
            )
            .as_str()
            .to_owned(),
        );

        for width in [120u16, 48, 100, 32, 120] {
            term.resize(width);
            bar.set_position(bar.position() + 1);
            bar.tick();
            // Only the visible (non-whitespace) content of each drawn
            // line needs to fit within the current width -- indicatif
            // may also emit trailing blank padding to erase a
            // wider preceding line, which is exactly the correct
            // clearing behavior this test relies on indicatif to
            // provide, not a violation of it.
            for line in term.lines() {
                let visible = line.trim_end();
                if visible.is_empty() {
                    continue;
                }
                let display_width = console::measure_text_width(visible);
                assert!(
                    display_width <= width as usize,
                    "line {line:?} (display width {display_width}) exceeds terminal width {width}"
                );
            }
        }
        bar.finish_and_clear();
    }

    /// Same fake-terminal harness, but for a task whose message contains
    /// wide (CJK) and combining Unicode characters -- proving width is
    /// measured in terminal display columns, not `char` count, since a
    /// naive `char`-count-based truncation would under- or over-shoot
    /// the real terminal width for this text.
    #[test]
    fn terminal_progress_bar_handles_wide_and_combining_unicode_without_overflowing_width() {
        let message = "圧縮中 checkpoint-\u{0301}shard.bin"; // combining acute accent
        let term = FakeTerminal::new(24);
        let draw_target = ProgressDrawTarget::term_like_with_hz(Box::new(term.clone()), 255);
        let bar = ProgressBar::with_draw_target(None, draw_target);
        bar.set_style(style_for(
            RenderClass::Indeterminate,
            anstyle::Style::new(),
            Arc::default(),
        ));
        bar.set_message(
            compose_message(
                ProgressOperation::Fetching,
                Some(UserLine::identifier(message)),
            )
            .as_str()
            .to_owned(),
        );
        bar.tick();
        for line in term.lines() {
            assert!(console::measure_text_width(&line) <= 24);
        }
        bar.finish_and_clear();
    }

    /// Assert the whole persistent screen -- not just the strings a
    /// single write happened to contain -- has exactly one non-blank
    /// row after `bar` redraws at `width`, proving no fragment of a
    /// previous (wider or narrower) frame survives the redraw.
    fn assert_screen_shows_exactly_one_row(term: &FakeTerminal, width: u16) {
        let non_blank = term.non_blank_row_count();
        assert_eq!(
            non_blank,
            1,
            "expected exactly one visible progress row at width {width}, screen was {:?}",
            term.screen_lines()
        );
    }

    /// Every gat template keeps its row to one physical line (`wide_msg`
    /// truncates instead of wrapping) at each width of a shrink/expand
    /// sequence, so a resize never leaves a second row behind.
    #[test]
    fn every_render_class_stays_one_row_across_resizes() {
        let message =
            "vendor/models/checkpoints/very/deeply/nested/large-checkpoint-shard-0007.bin";
        for class in RENDER_CLASSES {
            let term = FakeTerminal::new(120);
            let draw_target = ProgressDrawTarget::term_like_with_hz(Box::new(term.clone()), 255);
            let total = matches!(class, RenderClass::DeterminateItems(_)).then_some(200);
            let bar = ProgressBar::with_draw_target(total, draw_target);
            bar.set_style(style_for(
                class,
                super::super::terminal::DIM,
                Arc::default(),
            ));
            bar.set_message(
                compose_message(
                    ProgressOperation::Fetching,
                    Some(UserLine::identifier(message)),
                )
                .as_str()
                .to_owned(),
            );
            for width in [120u16, 48, 100, 20, 120] {
                term.resize(width);
                bar.set_position(bar.position() + 1);
                bar.tick();
                assert_screen_shows_exactly_one_row(&term, width);
            }
            bar.finish_and_clear();
            assert_eq!(term.non_blank_row_count(), 0);
        }
    }

    /// Embedded control characters (newlines, carriage returns, tabs)
    /// must never make one logical row occupy more than one physical
    /// terminal row -- `UserLine`'s own construction-time escaping (via
    /// `activity_line`) neutralizes them before `set_message` ever
    /// reaches indicatif, so this proves that escaping actually
    /// prevents the extra-row failure mode end-to-end, not just that
    /// `activity_line` returns a control-free string in isolation.
    #[test]
    fn resize_regression_control_characters_cannot_create_extra_rows() {
        let term = FakeTerminal::new(80);
        let draw_target = ProgressDrawTarget::term_like_with_hz(Box::new(term.clone()), 255);
        let bar = ProgressBar::with_draw_target(None, draw_target);
        let task = TerminalTask {
            bar: bar.clone(),
            operation: ProgressOperation::Adding,
            finished: Arc::default(),
        };
        bar.set_style(style_for(
            RenderClass::Indeterminate,
            anstyle::Style::new(),
            Arc::default(),
        ));
        task.set_activity(&ProgressActivity::ExpandingPattern {
            pattern: "line one\nline two\r\nline three\ttabbed".to_string(),
        });
        bar.tick();
        assert_screen_shows_exactly_one_row(&term, 80);
        bar.finish_and_clear();
    }
}
