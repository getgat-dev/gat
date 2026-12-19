//! Presentation for `gat system inspect`/`repair`/`clean`: turns the
//! typed, presentation-free facts returned by `gat-command` (a
//! [`gat_command::DomainFact`] per resolved domain) into one status report
//! of domain groups, rows, explanations and footer guidance. This module
//! authors the labels, composes identifiers and numbers into prose, and
//! invokes `crate::error::map::problem::*` to turn a raw reason enum into a
//! `UserProblem`.

use super::layout::DetailMode;
use super::list::ListSummary;
use super::rows::RowDetail;
use super::terminal as ui;
use super::{Output, Stream, WriteFailure};
use crate::error::map::problem;
use crate::presentation::UserLine;
use gat_command::{
    CacheClean, CacheDbState, CacheFact, CacheInspect, CacheRepair, CandidateOutcome, DomainFact,
    GitClean, GitFact, GitIgnoreClean, GitIgnoreInspect, GitInspect, GitRepair, LiveLockState,
    LockClean, LockFact, LockRepair, LockState, PreparedTxnStatus, RecoveryChoice, StateClean,
    StateDbState, StateFact, StateInspect, StateRepair, TransactionKind, TransactionState,
};

/// Render a system report to stdout: a status heading, one group per domain
/// (rows, distinct explanations, optional hints) and deduplicated footer
/// guidance. Rows share one report budget; explanations survive hidden rows.
pub(super) fn render(
    output: &mut Output<'_>,
    outcome: gat_command::SystemOutcome,
) -> Result<(), WriteFailure> {
    let report = report(outcome);
    ui::status_heading(
        output,
        Stream::Stdout,
        report.status.list_status(),
        &report.title,
        &report.summary,
    )?;
    let layout = output.layout(Stream::Stdout);
    let mut budget = layout.budget(report.groups.iter().map(|group| group.rows.len()).sum());
    let mut list = ListSummary::default();
    for (index, group) in report.groups.iter().enumerate() {
        output.section(Stream::Stdout);
        ui::group_title(output, Stream::Stdout, &group.title)?;
        // Preserve at least one decision in each subsequent domain.
        let selection = budget.take_reserving(group.rows.len(), report.groups.len() - index - 1);
        let project = |row| SystemRow::item(row, layout.detail_mode());
        if selection.visible < group.rows.len() {
            // A report headed by an error should still name the affected
            // transaction when a long run of disposable entries precedes it.
            let prioritized = [
                SystemStatus::Error,
                SystemStatus::Warning,
                SystemStatus::Success,
            ]
            .into_iter()
            .flat_map(|status| group.rows.iter().filter(move |row| row.status == status))
            .map(project);
            list.render_group(output, prioritized, Stream::Stdout, selection)?;
        } else {
            list.render_group(
                output,
                group.rows.iter().map(project),
                Stream::Stdout,
                selection,
            )?;
        }
        let mut explanations = group.explanations().peekable();
        if explanations.peek().is_some() {
            output.section(Stream::Stdout);
        }
        for explanation in explanations {
            ui::paragraph(output, Stream::Stdout, &explanation, 2)?;
        }
        ui::hints(output, Stream::Stdout, &group.hints)?;
    }
    list.finish(output, Stream::Stdout)?;
    if report.skipped_after_lock {
        output.section(Stream::Stdout);
        ui::paragraph(
            output,
            Stream::Stdout,
            &UserLine::authored(
                "Skipped State, Cache and Git because lock recovery is unresolved.",
            ),
            0,
        )?;
    }
    ui::hints(output, Stream::Stdout, &report.footer)
}

/// Severity orders groups and the report: the strongest row status wins.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SystemStatus {
    Success,
    Warning,
    Error,
}

impl SystemStatus {
    const fn list_status(self) -> ui::Status {
        match self {
            Self::Success => ui::Status::Success,
            Self::Warning => ui::Status::Warning,
            Self::Error => ui::Status::Error,
        }
    }
}

struct SystemRow {
    status: SystemStatus,
    label: UserLine,
    detail: RowDetail,
}

impl SystemRow {
    fn item(&self, mode: DetailMode) -> ui::ListItem<'_> {
        let status = match self.status {
            SystemStatus::Success => ui::Status::Neutral,
            other => other.list_status(),
        };
        ui::ListItem::with_metadata(status, &self.label, self.metadata(mode))
    }

    fn explanation(&self) -> Option<&UserLine> {
        (self.status >= SystemStatus::Warning).then(|| self.detail.line())
    }

    fn metadata(&self, mode: DetailMode) -> &UserLine {
        // Findings have complete paragraphs; repeating them in full-mode rows
        // would duplicate the explanation and allow it to overflow unwrapped.
        self.detail.display_line(if self.explanation().is_some() {
            DetailMode::Compact
        } else {
            mode
        })
    }

    /// Routine checks and unchanged state are secondary in either layout.
    /// Successful repairs and removals still describe material changes.
    fn routine(label: &'static str, annotation: &'static str, detail: impl Into<UserLine>) -> Self {
        Self::new(
            SystemStatus::Success,
            UserLine::authored(label),
            UserLine::authored(annotation).secondary(),
            RowDetail::message(detail.into().secondary()),
        )
    }

    /// Every system state has compact wording and a complete explanation.
    fn new(
        status: SystemStatus,
        label: UserLine,
        annotation: impl Into<UserLine>,
        detail: RowDetail,
    ) -> Self {
        Self {
            status,
            label,
            detail: detail.with_annotation(annotation),
        }
    }
}

fn count_annotation(count: usize, state: &'static str) -> UserLine {
    UserLine::compose([
        UserLine::count(count),
        UserLine::authored(" "),
        UserLine::authored(state),
    ])
}

struct SystemGroup {
    /// Shown directly below this group.
    hints: Vec<UserLine>,
    title: UserLine,
    rows: Vec<SystemRow>,
    /// Shown once below the whole report, whichever groups ask for it.
    footer: Vec<UserLine>,
}

impl SystemGroup {
    fn new(title: &'static str, rows: Vec<SystemRow>) -> Self {
        Self {
            hints: Vec::new(),
            title: UserLine::authored(title),
            rows,
            footer: Vec::new(),
        }
    }

    fn with_footer(mut self, footer: Vec<UserLine>) -> Self {
        self.footer = footer;
        self
    }

    fn status(&self) -> SystemStatus {
        self.rows
            .iter()
            .map(|row| row.status)
            .max()
            .unwrap_or(SystemStatus::Success)
    }

    /// Retain every distinct explanation, including hidden rows, without
    /// repeating identical prose for each affected identity. Row order supplies
    /// stable first-occurrence order; the table retains the individual labels.
    fn explanations(&self) -> impl Iterator<Item = UserLine> + '_ {
        let mut indices = std::collections::HashMap::new();
        let mut groups: Vec<(&SystemRow, usize)> = Vec::new();
        for (row, explanation) in self
            .rows
            .iter()
            .filter_map(|row| row.explanation().map(|explanation| (row, explanation)))
        {
            let next = groups.len();
            let index = *indices.entry(explanation).or_insert(next);
            if index == next {
                groups.push((row, 1));
            } else {
                groups[index].1 += 1;
            }
        }
        groups.into_iter().map(|(row, count)| {
            let subject = if count == 1 {
                row.label.clone()
            } else {
                UserLine::counted(count, "finding", "findings")
            };
            UserLine::compose([subject, UserLine::authored(": "), row.detail.line().clone()])
        })
    }
}

struct Report {
    status: SystemStatus,
    title: UserLine,
    summary: UserLine,
    groups: Vec<SystemGroup>,
    skipped_after_lock: bool,
    footer: Vec<UserLine>,
}

fn report(outcome: gat_command::SystemOutcome) -> Report {
    let (title, success_summary, warning_summary) = match outcome.verb {
        gat_command::SystemVerb::Inspect => ("System state", "healthy", "attention required"),
        gat_command::SystemVerb::Repair => (
            "System repair",
            "complete",
            if outcome.is_complete() {
                "complete, validation required"
            } else {
                "incomplete"
            },
        ),
        gat_command::SystemVerb::Clean => ("System cleanup", "complete", "attention required"),
    };

    let mut groups = Vec::with_capacity(outcome.facts.len());
    let mut footer: Vec<UserLine> = Vec::new();
    let skipped_after_lock = outcome.skipped_after_lock();
    let mut status = SystemStatus::Success;
    for fact in outcome.facts {
        let mut group = render_domain(fact);
        status = status.max(group.status());
        for line in std::mem::take(&mut group.footer) {
            if !footer.contains(&line) {
                footer.push(line);
            }
        }
        groups.push(group);
    }

    let summary = UserLine::authored(if status >= SystemStatus::Warning {
        warning_summary
    } else {
        success_summary
    });
    // A successful single-domain check says nothing about the other domains.
    let scope = match outcome.scope {
        gat_command::SystemScope::All => None,
        gat_command::SystemScope::Lock => Some(" (lock only)"),
        gat_command::SystemScope::State => Some(" (state metadata only)"),
        gat_command::SystemScope::Cache => Some(" (cache only)"),
        gat_command::SystemScope::Git => Some(" (Git only)"),
    };
    Report {
        status,
        title: UserLine::authored(title),
        summary: match scope {
            Some(scope) => UserLine::compose([summary, UserLine::authored(scope)]),
            None => summary,
        },
        groups,
        skipped_after_lock,
        footer,
    }
}

fn render_domain(fact: DomainFact) -> SystemGroup {
    match fact {
        DomainFact::Lock(fact) => render_lock(fact),
        DomainFact::State(fact) => render_state(fact),
        DomainFact::Cache(fact) => render_cache(fact),
        DomainFact::Git(fact) => render_git(fact),
    }
}

fn recovery_result_text(choice: RecoveryChoice) -> UserLine {
    match choice {
        RecoveryChoice::RestoreBackup => UserLine::authored("backup restored"),
        RecoveryChoice::PromoteStaged => UserLine::authored("staged shape promoted"),
    }
}

fn explicit_recovery_command(transaction: UserLine, choice: RecoveryChoice) -> UserLine {
    let (purpose, flag) = match choice {
        RecoveryChoice::RestoreBackup => ("To restore the previous lock, run ", "--restore-backup"),
        RecoveryChoice::PromoteStaged => ("To adopt the staged lock, run ", "--promote-staged"),
    };
    UserLine::compose([
        UserLine::authored(purpose),
        UserLine::compose([
            UserLine::authored("`gat system repair lock "),
            UserLine::authored(flag),
            UserLine::authored(" --transaction"),
            transaction,
            UserLine::authored("`"),
        ])
        .unbroken(),
        UserLine::authored("."),
    ])
}

/// Directory names are untrusted, even when they match a validated record.
/// Offer a concrete command only for a single shell-safe transaction ID.
#[derive(Default)]
enum RecoveryTarget {
    #[default]
    None,
    Single(String),
    Prompt,
}

impl RecoveryTarget {
    fn record(&mut self, id: &str) {
        *self = if matches!(self, Self::None)
            && !id.is_empty()
            && !id.starts_with('-')
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            Self::Single(id.to_owned())
        } else {
            Self::Prompt
        };
    }

    fn command(self, choice: RecoveryChoice) -> Option<UserLine> {
        let transaction = match self {
            Self::None => return None,
            Self::Single(id) => UserLine::with_identifier(" ", &id, ""),
            Self::Prompt => UserLine::authored("=TXN_ID"),
        };
        Some(explicit_recovery_command(transaction, choice))
    }
}

#[derive(Clone, Copy)]
enum LockView {
    Inspect,
    Repair,
}

/// Keep one command per supported action, even for long lists of transactions.
/// A validated choice takes priority over restoring a committed lock.
#[derive(Default)]
struct LockGuidance {
    backup: RecoveryTarget,
    staged: RecoveryTarget,
    corrupt: bool,
    malformed: bool,
}

impl LockGuidance {
    fn lines(self, view: LockView, invalid: bool) -> Vec<UserLine> {
        let mut lines = Vec::new();
        let backup = !matches!(self.backup, RecoveryTarget::None);
        let staged = !matches!(self.staged, RecoveryTarget::None);
        if backup || staged {
            match view {
                LockView::Inspect => lines.push(lock_recovery_guidance()),
                LockView::Repair => {
                    if backup && staged {
                        lines.push(UserLine::authored("Choose only one recovery option."));
                    }
                    if matches!(self.backup, RecoveryTarget::Prompt)
                        || matches!(self.staged, RecoveryTarget::Prompt)
                    {
                        lines.push(UserLine::authored(
                            "Replace TXN_ID with a matching transaction ID, quoted for your shell.",
                        ));
                    }
                    lines.extend(self.backup.command(RecoveryChoice::RestoreBackup));
                    lines.extend(self.staged.command(RecoveryChoice::PromoteStaged));
                }
            }
        } else if self.corrupt {
            lines.push(unrecoverable_lock_guidance());
        } else if invalid {
            lines.push(UserLine::authored(crate::presentation::RESTORE_LOCK_HINT));
        }
        if self.malformed {
            lines.push(UserLine::authored(
                "Keep malformed transaction directories intact for manual review.",
            ));
        }
        lines
    }
}

fn lock_recovery_guidance() -> UserLine {
    UserLine::run_hint("gat system repair lock", " to inspect recovery options.")
}

/// Neither recovery candidate of an interrupted reshape can be adopted, so
/// the trusted committed lock is the only way back; restoring it turns the
/// transaction into disposable scratch.
fn unrecoverable_lock_guidance() -> UserLine {
    UserLine::compose([
        UserLine::authored("Restore gat.lock from a trusted version-control revision, then run "),
        UserLine::command("gat system clean lock"),
        UserLine::authored("."),
    ])
}

fn candidate_problem_line(outcome: CandidateOutcome) -> UserLine {
    match outcome {
        CandidateOutcome::Valid { .. } => UserLine::authored("valid"),
        CandidateOutcome::Invalid(reason) => {
            problem::candidate_invalid_problem(reason).into_summary_line()
        }
    }
}

fn unrecoverable_candidates_line(backup: CandidateOutcome, staged: CandidateOutcome) -> UserLine {
    UserLine::compose([
        UserLine::authored("interrupted reshape has no usable recovery candidate (backup "),
        candidate_problem_line(backup),
        UserLine::authored(", staged "),
        candidate_problem_line(staged),
        UserLine::authored(")"),
    ])
}

fn render_lock(fact: LockFact) -> SystemGroup {
    match fact {
        LockFact::Inspect(state) => render_lock_state(state, LockView::Inspect),
        LockFact::Repair(repair) => render_lock_repair(repair),
        LockFact::Clean(clean) => render_lock_clean(&clean),
    }
}

/// Authors the summary text for a *validated* reshape-recovery candidate
/// -- a successful fact, not a nonfatal problem, so it is built directly
/// as a [`UserLine`] here in `output` rather than routed through
/// `UserProblem`, which is reserved for actual nonfatal problems.
fn valid_candidate_line(shard_levels: gat_core::lock::LockShardLevels, entries: usize) -> UserLine {
    let shape_line = if shard_levels.is_flat() {
        UserLine::authored("flat")
    } else {
        UserLine::compose([
            UserLine::authored("sharded ("),
            UserLine::counted(usize::from(shard_levels.get()), "level", "levels"),
            UserLine::authored(")"),
        ])
    };
    UserLine::compose([
        UserLine::authored("validated "),
        shape_line,
        UserLine::authored(" lock ("),
        UserLine::counted(entries, "entry", "entries"),
        UserLine::authored(")"),
    ])
}

fn live_lock_row(live: LiveLockState) -> Option<SystemRow> {
    match live {
        LiveLockState::Missing => None,
        LiveLockState::Valid {
            shard_levels,
            entries,
        } => Some(SystemRow::routine(
            "gat.lock",
            "valid",
            valid_candidate_line(shard_levels, entries),
        )),
        LiveLockState::Invalid { reason } => {
            let problem = problem::live_lock_invalid_problem(reason);
            Some(SystemRow::new(
                SystemStatus::Error,
                UserLine::authored("gat.lock"),
                "unreadable",
                RowDetail::from(problem),
            ))
        }
    }
}

fn transaction_row(txn: TransactionState, guidance: &mut LockGuidance) -> SystemRow {
    let TransactionState { id, kind } = txn;
    let label = UserLine::with_identifier("txn ", &id, "");
    let (status, annotation, detail) = match kind {
        TransactionKind::ScratchOnly => (
            SystemStatus::Warning,
            "scratch",
            RowDetail::authored("incomplete transaction scratch remains"),
        ),
        TransactionKind::Malformed { reason } => {
            guidance.malformed = true;
            (
                SystemStatus::Error,
                "malformed",
                RowDetail::from(problem::transaction_malformed_problem(reason)),
            )
        }
        TransactionKind::Prepared(prepared) => match prepared.status {
            PreparedTxnStatus::CleanablePrepared => (
                SystemStatus::Warning,
                "scratch",
                RowDetail::authored("disposable transaction scratch remains"),
            ),
            PreparedTxnStatus::CompletedNotCleaned => (
                SystemStatus::Warning,
                "completed",
                RowDetail::authored("completed, scratch not yet cleaned"),
            ),
            PreparedTxnStatus::RecoveryRequired
            | PreparedTxnStatus::AmbiguousRecovery
            | PreparedTxnStatus::CorruptRecoveryState => {
                let backup = prepared.backup.is_valid();
                let staged = prepared.staged.is_valid();
                if backup {
                    guidance.backup.record(&id);
                }
                if staged {
                    guidance.staged.record(&id);
                }
                match (backup, staged) {
                    (true, true) => (
                        SystemStatus::Warning,
                        "both valid",
                        RowDetail::authored(
                            "interrupted reshape has a valid backup and staged lock",
                        ),
                    ),
                    (true, false) => (
                        SystemStatus::Warning,
                        "backup valid",
                        RowDetail::authored("only the backup can recover this interrupted reshape"),
                    ),
                    (false, true) => (
                        SystemStatus::Warning,
                        "staged valid",
                        RowDetail::authored(
                            "only the staged lock can recover this interrupted reshape",
                        ),
                    ),
                    (false, false) => {
                        guidance.corrupt = true;
                        (
                            SystemStatus::Error,
                            "unrecoverable",
                            RowDetail::message(unrecoverable_candidates_line(
                                prepared.backup.outcome,
                                prepared.staged.outcome,
                            )),
                        )
                    }
                }
            }
        },
    };
    SystemRow::new(status, label, annotation, detail)
}

fn render_lock_state(state: LockState, view: LockView) -> SystemGroup {
    let LockState { live, transactions } = state;
    let has_transactions = !transactions.is_empty();
    let invalid = matches!(live, LiveLockState::Invalid { .. });
    let mut guidance = LockGuidance::default();
    let mut rows: Vec<_> = live_lock_row(live)
        .into_iter()
        .chain(
            transactions
                .into_iter()
                .map(|txn| transaction_row(txn, &mut guidance)),
        )
        .collect();
    if rows.is_empty() {
        rows.push(SystemRow::routine("gat.lock", "absent", "no lock present"));
    }
    let mut group = SystemGroup::new("Lock", rows);
    let footer = guidance.lines(view, invalid);
    // Offer optional cleanup only when no recovery decision is pending.
    if matches!(view, LockView::Inspect) && has_transactions && footer.is_empty() {
        group.hints.push(scratch_cleanup_hint());
    }
    group.with_footer(footer)
}

fn scratch_cleanup_hint() -> UserLine {
    UserLine::run_hint(
        "gat system clean lock",
        " to remove disposable transaction directories.",
    )
}

fn render_lock_repair(repair: LockRepair) -> SystemGroup {
    let complete = repair.is_complete();
    match repair {
        LockRepair::NothingToDo => SystemGroup::new(
            "Lock",
            vec![SystemRow::routine(
                "gat.lock",
                "no repair needed",
                "no repair needed",
            )],
        ),
        LockRepair::CleanScratch { count } => SystemGroup {
            hints: vec![scratch_cleanup_hint()],
            ..SystemGroup::new(
                "Lock",
                vec![SystemRow::new(
                    SystemStatus::Success,
                    UserLine::authored("transactions"),
                    count_annotation(count, "disposable"),
                    RowDetail::message(UserLine::compose([
                        UserLine::counted(
                            count,
                            "disposable transaction directory",
                            "disposable transaction directories",
                        ),
                        UserLine::authored(" ready to clean"),
                    ])),
                )],
            )
        },
        LockRepair::Recovered {
            txn_id,
            choice,
            state,
        } => {
            let mut group = SystemGroup::new(
                "Lock",
                vec![SystemRow::new(
                    SystemStatus::Success,
                    UserLine::with_identifier("txn ", &txn_id, ""),
                    recovery_result_text(choice),
                    RowDetail::message(recovery_result_text(choice)),
                )],
            );
            let footer = if complete {
                group.hints.push(UserLine::run_hint(
                    "gat system clean lock",
                    " to remove the now-completed transaction scratch.",
                ));
                Vec::new()
            } else {
                let remaining = render_lock_state(state, LockView::Repair);
                group.rows.extend(remaining.rows);
                remaining.footer
            };
            group.with_footer(footer)
        }
        LockRepair::Unresolved { state } => render_lock_state(state, LockView::Repair),
        LockRepair::RecoveryNotSelected { state, reason } => {
            let mut group = render_lock_state(state, LockView::Repair);
            let (annotation, detail) = match reason {
                gat_command::RecoverySelectionFailure::NoMatch => (
                    "unavailable",
                    RowDetail::authored("no transaction matches the requested recovery choice"),
                ),
                gat_command::RecoverySelectionFailure::Ambiguous => (
                    "ambiguous",
                    RowDetail::message(UserLine::compose([
                        UserLine::authored(
                            "multiple transactions support this recovery. Select one with ",
                        ),
                        UserLine::command("--transaction"),
                    ])),
                ),
            };
            group.rows.push(SystemRow::new(
                SystemStatus::Warning,
                UserLine::authored("recovery"),
                annotation,
                detail,
            ));
            group
        }
    }
}

fn render_lock_clean(clean: &LockClean) -> SystemGroup {
    let mut rows = Vec::new();
    let mut footer = Vec::new();
    if clean.removed > 0 {
        rows.push(SystemRow::new(
            SystemStatus::Success,
            UserLine::authored("transactions"),
            count_annotation(clean.removed, "removed"),
            RowDetail::message(UserLine::compose([
                UserLine::authored("removed "),
                UserLine::counted(
                    clean.removed,
                    "disposable transaction directory",
                    "disposable transaction directories",
                ),
            ])),
        ));
    } else {
        rows.push(SystemRow::routine(
            "transactions",
            "none",
            "no disposable reshape scratch",
        ));
    }
    if clean.unresolved {
        rows.push(SystemRow::new(
            SystemStatus::Warning,
            UserLine::authored("recovery"),
            "preserved",
            RowDetail::authored("preserved interrupted or ambiguous transaction state"),
        ));
        footer.push(lock_recovery_guidance());
    }
    SystemGroup::new("Lock", rows).with_footer(footer)
}

fn render_state(fact: StateFact) -> SystemGroup {
    match fact {
        StateFact::Inspect(inspect) => render_state_inspect(inspect),
        StateFact::Repair(repair) => render_state_repair(&repair),
        StateFact::Clean(clean) => render_state_clean(&clean),
    }
}

const STATE_DATABASES: [&str; 2] = ["desired", "materialized"];

fn routine_state_rows(annotation: &'static str, detail: &'static str) -> Vec<SystemRow> {
    STATE_DATABASES
        .map(|label| SystemRow::routine(label, annotation, detail))
        .into()
}

/// One row per state database; both share a schema, so schema-level findings
/// apply to each.
fn state_db_rows(
    status: SystemStatus,
    annotation: &'static str,
    detail: &RowDetail,
) -> Vec<SystemRow> {
    STATE_DATABASES
        .map(|label| {
            SystemRow::new(
                status,
                UserLine::authored(label),
                annotation,
                detail.clone(),
            )
        })
        .into()
}

fn unvalidated_materialized_row() -> SystemRow {
    SystemRow::new(
        SystemStatus::Warning,
        UserLine::authored("materialized"),
        "unvalidated",
        RowDetail::authored("working files need validation"),
    )
}

fn repair_state_guidance() -> UserLine {
    UserLine::run_hint("gat system repair state", " to rebuild state metadata.")
}

fn state_db_row(db: StateDbState, validation_required: bool) -> (Vec<SystemRow>, Vec<UserLine>) {
    match db {
        StateDbState::Healthy if validation_required => (
            vec![
                SystemRow::routine("desired", "current", "current"),
                unvalidated_materialized_row(),
            ],
            vec![validation_required_footer()],
        ),
        StateDbState::Healthy => (routine_state_rows("current", "current"), Vec::new()),
        StateDbState::Absent => (routine_state_rows("absent", "absent"), Vec::new()),
        StateDbState::Outdated(version) => (
            state_db_rows(
                SystemStatus::Warning,
                "outdated",
                &RowDetail::message(metadata_version_line(version, MetadataVersion::Outdated)),
            ),
            vec![repair_state_guidance()],
        ),
        StateDbState::NewerVersion(version) => (
            state_db_rows(
                SystemStatus::Warning,
                "newer schema",
                &RowDetail::message(metadata_version_line(version, MetadataVersion::Newer)),
            ),
            vec![newer_state_schema_guidance()],
        ),
        StateDbState::Unreadable(reason) => (
            state_db_rows(
                SystemStatus::Error,
                "unreadable",
                &RowDetail::composed("unreadable (", problem::db_unreadable_problem(reason), ")"),
            ),
            vec![repair_state_guidance()],
        ),
    }
}

fn validation_required_footer() -> UserLine {
    UserLine::compose([
        UserLine::authored("From the repository root, preview changes with "),
        UserLine::command("gat sync --path . --dry-run"),
        UserLine::authored(
            ". This covers all tracked files, overriding any default selection. Review the changes before running ",
        ),
        UserLine::command("gat sync --path ."),
        UserLine::authored(" to apply them and validate the working tree."),
    ])
}

fn render_state_inspect(inspect: StateInspect) -> SystemGroup {
    let StateInspect {
        db,
        stale_sidecars,
        validation_required,
    } = inspect;
    let (mut rows, mut footer) = state_db_row(db, validation_required);
    if stale_sidecars > 0 {
        rows.push(SystemRow::new(
            SystemStatus::Warning,
            UserLine::authored("sidecars"),
            count_annotation(stale_sidecars, "stale"),
            RowDetail::message(UserLine::counted(
                stale_sidecars,
                "stale sidecar file",
                "stale sidecar files",
            )),
        ));
        footer.push(UserLine::run_hint(
            "gat system clean state",
            " to remove obsolete state sidecars.",
        ));
    }
    SystemGroup::new("State", rows).with_footer(footer)
}

fn render_state_repair(repair: &StateRepair) -> SystemGroup {
    let (rows, footer) = match repair {
        StateRepair::NewerVersion { version } => {
            state_db_row(StateDbState::NewerVersion(*version), false)
        }
        StateRepair::AlreadyValid {
            validation_required: true,
        } => (
            vec![
                SystemRow::routine("desired", "valid", "already valid"),
                unvalidated_materialized_row(),
            ],
            vec![validation_required_footer()],
        ),
        StateRepair::AlreadyValid {
            validation_required: false,
        } => (routine_state_rows("valid", "already valid"), Vec::new()),
        StateRepair::Rebuilt => (
            vec![
                SystemRow::new(
                    SystemStatus::Success,
                    UserLine::authored("desired"),
                    "rebuilt",
                    RowDetail::authored("rebuilt"),
                ),
                unvalidated_materialized_row(),
            ],
            vec![validation_required_footer()],
        ),
    };
    SystemGroup::new("State", rows).with_footer(footer)
}

fn render_state_clean(clean: &StateClean) -> SystemGroup {
    let rows = if clean.removed == 0 {
        vec![SystemRow::routine(
            "artifacts",
            "none",
            "no obsolete state artifacts",
        )]
    } else {
        vec![SystemRow::new(
            SystemStatus::Success,
            UserLine::authored("artifacts"),
            count_annotation(clean.removed, "removed"),
            RowDetail::message(UserLine::compose([
                UserLine::authored("removed "),
                UserLine::counted(
                    clean.removed,
                    "obsolete state sidecar file",
                    "obsolete state sidecar files",
                ),
            ])),
        )]
    };
    SystemGroup::new("State", rows)
}

/// How a persisted metadata format version relates to this build.
#[derive(Clone, Copy)]
enum MetadataVersion {
    Outdated,
    Newer,
    Unsupported,
}

fn metadata_version_line(version: i64, relation: MetadataVersion) -> UserLine {
    UserLine::compose([
        UserLine::authored("metadata format version "),
        UserLine::number(version),
        UserLine::authored(match relation {
            MetadataVersion::Outdated => " is older than this build uses",
            MetadataVersion::Newer => " is newer than this build supports",
            MetadataVersion::Unsupported => " is not supported by this build",
        }),
    ])
}

fn newer_state_schema_guidance() -> UserLine {
    UserLine::authored("Gat left the newer state database unchanged. Upgrade Gat to repair it.")
}

fn compatible_cache_version_guidance() -> UserLine {
    UserLine::authored(
        "Gat left the cache database unchanged. Use a compatible version of Gat to repair it.",
    )
}

fn purge_temporary_guidance() -> UserLine {
    UserLine::compose([
        UserLine::authored("Wait for all operations using this cache to finish. Then run "),
        UserLine::command("gat system clean cache --purge-temporary"),
        UserLine::authored(" to remove remaining temporary objects."),
    ])
}

fn cache_db_row(db: CacheDbState) -> (SystemRow, Vec<UserLine>) {
    match db {
        CacheDbState::Absent => (
            SystemRow::routine("cache metadata", "absent", "absent"),
            Vec::new(),
        ),
        CacheDbState::Healthy => (
            SystemRow::routine("cache metadata", "healthy", "healthy"),
            Vec::new(),
        ),
        CacheDbState::UnsupportedVersion(version) => (
            SystemRow::new(
                SystemStatus::Warning,
                UserLine::authored("cache metadata"),
                "unsupported",
                RowDetail::message(metadata_version_line(version, MetadataVersion::Unsupported)),
            ),
            vec![compatible_cache_version_guidance()],
        ),
        CacheDbState::Unreadable(reason) => {
            let problem = problem::db_unreadable_problem(reason);
            (
                SystemRow::new(
                    SystemStatus::Warning,
                    UserLine::authored("cache metadata"),
                    "disabled",
                    RowDetail::composed("disabled (", problem, ")"),
                ),
                vec![UserLine::run_hint(
                    "gat system repair cache",
                    " to rebuild cache metadata.",
                )],
            )
        }
    }
}

fn render_cache(fact: CacheFact) -> SystemGroup {
    match fact {
        CacheFact::Inspect(inspect) => render_cache_inspect(inspect),
        CacheFact::Repair(repair) => render_cache_repair(&repair),
        CacheFact::Clean(clean) => render_cache_clean(&clean),
    }
}

fn render_cache_inspect(inspect: CacheInspect) -> SystemGroup {
    let CacheInspect { db, temporary } = inspect;
    let (db_row, mut footer) = cache_db_row(db);
    let mut rows = vec![db_row];
    if temporary == 0 {
        rows.push(SystemRow::routine("temporary objects", "none", "none"));
    } else {
        rows.push(SystemRow::new(
            SystemStatus::Warning,
            UserLine::authored("temporary objects"),
            count_annotation(temporary, "unverified"),
            RowDetail::message(UserLine::counted(
                temporary,
                "unverified temp file",
                "unverified temp files",
            )),
        ));
        footer.push(purge_temporary_guidance());
    }
    SystemGroup::new("Cache", rows).with_footer(footer)
}

fn render_cache_repair(repair: &CacheRepair) -> SystemGroup {
    let (rebuilt, recovered, missing) = match repair {
        CacheRepair::UnsupportedVersion { version } => {
            let (row, footer) = cache_db_row(CacheDbState::UnsupportedVersion(*version));
            return SystemGroup::new("Cache", vec![row]).with_footer(footer);
        }
        CacheRepair::Ready {
            metadata_rebuilt,
            recovered,
            missing,
        } => (*metadata_rebuilt, *recovered, *missing),
    };
    let metadata = if rebuilt {
        SystemRow::new(
            SystemStatus::Success,
            UserLine::authored("cache metadata"),
            "rebuilt",
            RowDetail::authored("rebuilt and verified"),
        )
    } else {
        SystemRow::routine("cache metadata", "valid", "already valid")
    };
    let mut rows = vec![metadata];
    if recovered > 0 {
        rows.push(SystemRow::new(
            SystemStatus::Success,
            UserLine::authored("cached objects"),
            count_annotation(recovered, "recovered"),
            RowDetail::message(UserLine::compose([
                UserLine::authored("recovered "),
                UserLine::counted(recovered, "object", "objects"),
                UserLine::authored(" from working files"),
            ])),
        ));
    }
    let mut footer = Vec::new();
    if missing > 0 {
        rows.push(SystemRow::new(
            SystemStatus::Warning,
            UserLine::authored("uncached objects"),
            count_annotation(missing, "missing"),
            RowDetail::authored("No matching working file was available for this content."),
        ));
        footer.push(UserLine::use_hint(
            "gat fetch",
            " to download any missing content you need.",
        ));
    }
    SystemGroup::new("Cache", rows).with_footer(footer)
}

fn render_cache_clean(clean: &CacheClean) -> SystemGroup {
    use gat_command::TemporaryCleanOutcome;
    let CacheClean {
        temporary,
        objects_purged,
    } = clean;
    let mut rows = Vec::new();
    let mut footer = Vec::new();

    match temporary {
        TemporaryCleanOutcome::NonePresent => rows.push(SystemRow::routine(
            "temporary objects",
            "none",
            "no temporary objects",
        )),
        TemporaryCleanOutcome::Preserved { count } => {
            footer.push(purge_temporary_guidance());

            rows.push(SystemRow::new(
                SystemStatus::Warning,
                UserLine::authored("temporary objects"),
                count_annotation(*count, "preserved"),
                RowDetail::message(UserLine::compose([
                    UserLine::counted(*count, "temporary object", "temporary objects"),
                    UserLine::authored(" preserved"),
                ])),
            ));
        }
        TemporaryCleanOutcome::NoneToPurge => rows.push(SystemRow::routine(
            "temporary objects",
            "none",
            "no temporary objects to purge",
        )),
        TemporaryCleanOutcome::Purged { count } => rows.push(SystemRow::new(
            SystemStatus::Success,
            UserLine::authored("temporary objects"),
            count_annotation(*count, "purged"),
            RowDetail::message(UserLine::compose([
                UserLine::authored("purged "),
                UserLine::counted(*count, "temporary object", "temporary objects"),
            ])),
        )),
    }
    if let Some(purged) = objects_purged {
        rows.push(SystemRow::new(
            SystemStatus::Success,
            UserLine::authored("cached objects"),
            count_annotation(*purged, "purged"),
            RowDetail::message(UserLine::compose([
                UserLine::authored("purged "),
                UserLine::counted(*purged, "cached object", "cached objects"),
            ])),
        ));
    }
    SystemGroup::new("Cache", rows).with_footer(footer)
}

fn render_git(fact: GitFact) -> SystemGroup {
    match fact {
        GitFact::Inspect(inspect) => render_git_inspect(&inspect),
        GitFact::Repair(repair) => render_git_repair(&repair),
        GitFact::Clean(clean) => render_git_clean(&clean),
    }
}

fn git_row(status: SystemStatus, annotation: &'static str, detail: &'static str) -> SystemRow {
    SystemRow::new(
        status,
        UserLine::authored(".gitignore"),
        annotation,
        RowDetail::authored(detail),
    )
}

/// Leaving `.gitignore` unmanaged limits what Gat can check or change.
fn unmanaged_git_row() -> SystemRow {
    git_row(
        SystemStatus::Success,
        "unmanaged",
        "not managed (git.manage_gitignore is off)",
    )
}

fn git_validation_guidance() -> UserLine {
    UserLine::authored("Check gat.lock and the git.ignore_patterns setting before retrying.")
}

fn render_git_inspect(inspect: &GitInspect) -> SystemGroup {
    let (row, mut footer) = match inspect.gitignore {
        GitIgnoreInspect::Unmanaged => (unmanaged_git_row(), Vec::new()),
        GitIgnoreInspect::Current => (
            SystemRow::routine(".gitignore", "current", "current"),
            Vec::new(),
        ),
        GitIgnoreInspect::Stale => (
            git_row(
                SystemStatus::Warning,
                "stale",
                "managed block is out of date",
            ),
            vec![UserLine::run_hint(
                "gat system repair git",
                " to update the managed .gitignore block.",
            )],
        ),
        GitIgnoreInspect::PresentButUnvalidated => (
            git_row(
                SystemStatus::Warning,
                "unvalidated",
                "present but could not be validated",
            ),
            vec![git_validation_guidance()],
        ),
        GitIgnoreInspect::UnableToDeriveExpected => (
            git_row(
                SystemStatus::Error,
                "rules unknown",
                "could not determine the expected managed block",
            ),
            vec![git_validation_guidance()],
        ),
    };
    let mut rows = vec![row];
    if inspect.legacy_excludes {
        rows.push(SystemRow::new(
            SystemStatus::Warning,
            UserLine::authored("info/exclude"),
            "legacy block",
            RowDetail::authored("rules from an older Gat version can still hide files from Git"),
        ));
        footer.push(UserLine::run_hint(
            "gat system clean git",
            " to remove the legacy block.",
        ));
    }
    SystemGroup::new("Git", rows).with_footer(footer)
}

fn render_git_repair(repair: &GitRepair) -> SystemGroup {
    let row = match repair {
        GitRepair::Unmanaged => unmanaged_git_row(),
        GitRepair::Rebuilt => git_row(
            SystemStatus::Success,
            "block rebuilt",
            "managed block rebuilt",
        ),
        GitRepair::AlreadyCurrent => SystemRow::routine(".gitignore", "current", "already current"),
    };
    SystemGroup::new("Git", vec![row])
}

fn render_git_clean(clean: &GitClean) -> SystemGroup {
    let row = match clean.gitignore {
        GitIgnoreClean::Unmanaged => unmanaged_git_row(),
        GitIgnoreClean::Absent => {
            SystemRow::routine(".gitignore", "no managed block", "no managed block present")
        }
        GitIgnoreClean::RemovedStale => git_row(
            SystemStatus::Success,
            "stale block removed",
            "removed stale managed block",
        ),
        GitIgnoreClean::Current => {
            SystemRow::routine(".gitignore", "current", "managed block already current")
        }
        GitIgnoreClean::PreservedUnvalidated => git_row(
            SystemStatus::Warning,
            "block preserved",
            "managed block could not be validated, preserved",
        ),
    };
    let mut group = SystemGroup::new("Git", vec![row]);
    let mut footer = Vec::new();
    match clean.gitignore {
        GitIgnoreClean::PreservedUnvalidated => footer.push(git_validation_guidance()),
        GitIgnoreClean::RemovedStale => group.hints.push(UserLine::run_hint(
            "gat system inspect git",
            " to check whether Gat still needs a managed block.",
        )),
        _ => {}
    }
    if clean.removed_legacy_excludes {
        group.rows.push(SystemRow::new(
            SystemStatus::Success,
            UserLine::authored("info/exclude"),
            "legacy block removed",
            RowDetail::authored("removed legacy managed block"),
        ));
    }
    group.with_footer(footer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styled_report(outcome: gat_command::SystemOutcome, full: bool) -> String {
        let layout = crate::output::OutputLayout::default().with_full_output(full);
        crate::output::rendered(Stream::Stdout, layout, |output| render(output, outcome))
    }

    const fn git_inspect(gitignore: GitIgnoreInspect) -> GitInspect {
        GitInspect {
            gitignore,
            legacy_excludes: false,
        }
    }

    #[test]
    fn a_legacy_exclude_block_needs_attention_after_any_gitignore_repair() {
        for (gitignore, hints) in [
            (GitIgnoreInspect::Current, 1),
            (GitIgnoreInspect::Unmanaged, 1),
            (GitIgnoreInspect::Stale, 2),
        ] {
            let group = render_git_inspect(&GitInspect {
                gitignore,
                legacy_excludes: true,
            });
            assert_eq!(group.status(), SystemStatus::Warning);
            assert_eq!(group.footer.len(), hints);
            let last = group.footer.last().unwrap().as_str();
            assert!(last.contains("`gat system clean git`"), "{last}");
        }
    }

    #[test]
    fn inspection_statistics_are_secondary_beside_findings() {
        for (full, expected) in [(false, "valid"), (true, "validated flat lock (2 entries)")] {
            let styled = styled_report(
                gat_command::SystemOutcome {
                    scope: gat_command::SystemScope::Lock,
                    verb: gat_command::SystemVerb::Inspect,
                    facts: vec![DomainFact::Lock(LockFact::Inspect(LockState {
                        live: LiveLockState::Valid {
                            shard_levels: gat_core::lock::LockShardLevels::FLAT,
                            entries: 2,
                        },
                        transactions: vec![TransactionState {
                            id: "scratch".into(),
                            kind: TransactionKind::ScratchOnly,
                        }],
                    }))],
                },
                full,
            );
            assert!(styled.contains(&ui::dim(expected)), "{styled:?}");
            assert_eq!(styled.matches("\x1b[2m").count(), 1, "{styled:?}");
            let plain = crate::output::strip_ansi(&styled);
            assert!(plain.contains("attention required (lock only)"));
            assert!(plain.contains("incomplete transaction scratch remains"));
            assert!(plain.contains("Run `gat system clean lock`"));
        }
    }

    #[test]
    fn an_unreadable_state_database_is_not_described_as_cache_metadata() {
        let styled = styled_report(
            gat_command::SystemOutcome {
                scope: gat_command::SystemScope::State,
                verb: gat_command::SystemVerb::Inspect,
                facts: vec![DomainFact::State(StateFact::Inspect(StateInspect {
                    db: StateDbState::Unreadable(gat_command::DbUnreadableReason::NotARegularFile),
                    stale_sidecars: 0,
                    validation_required: false,
                }))],
            },
            false,
        );
        let plain = crate::output::strip_ansi(&styled);
        assert!(
            plain.contains("unreadable (the metadata path is not a regular file)"),
            "{plain}"
        );
        assert!(!plain.contains("cache"), "{plain}");
    }

    #[test]
    fn cleanup_preserves_the_purge_count_beside_unchanged_state() {
        for (full, expected) in [(false, "none"), (true, "no temporary objects")] {
            let styled = styled_report(
                gat_command::SystemOutcome {
                    scope: gat_command::SystemScope::Cache,
                    verb: gat_command::SystemVerb::Clean,
                    facts: vec![DomainFact::Cache(CacheFact::Clean(CacheClean {
                        temporary: gat_command::TemporaryCleanOutcome::NonePresent,
                        objects_purged: Some(2),
                    }))],
                },
                full,
            );
            assert!(styled.contains(&ui::dim(expected)), "{styled:?}");
            assert_eq!(styled.matches("\x1b[2m").count(), 1, "{styled:?}");
            let count = if full {
                "purged 2 cached objects"
            } else {
                "2 purged"
            };
            assert!(styled.contains(count), "{styled:?}");
        }
    }

    #[test]
    fn scoped_health_does_not_claim_to_cover_the_whole_repository() {
        let report = report(gat_command::SystemOutcome {
            scope: gat_command::SystemScope::Cache,
            verb: gat_command::SystemVerb::Inspect,
            facts: vec![DomainFact::Cache(CacheFact::Inspect(CacheInspect {
                db: CacheDbState::Healthy,
                temporary: 0,
            }))],
        });
        assert_eq!(report.summary.as_str(), "healthy (cache only)");
    }

    #[test]
    fn compact_maintenance_distinguishes_files_from_their_managed_blocks() {
        let group = render_lock_repair(LockRepair::NothingToDo);
        assert_eq!(
            group.rows[0].metadata(DetailMode::Compact).as_str(),
            "no repair needed"
        );
        for (gitignore, expected) in [
            (GitIgnoreClean::Absent, "no managed block"),
            (GitIgnoreClean::RemovedStale, "stale block removed"),
            (GitIgnoreClean::PreservedUnvalidated, "block preserved"),
        ] {
            let group = render_git_clean(&GitClean {
                gitignore,
                removed_legacy_excludes: true,
            });
            assert_eq!(
                group.rows[0].metadata(DetailMode::Compact).as_str(),
                expected
            );
            assert_eq!(
                group.rows[1].metadata(DetailMode::Compact).as_str(),
                "legacy block removed"
            );
            assert_eq!(
                !group.footer.is_empty(),
                gitignore == GitIgnoreClean::PreservedUnvalidated
            );
            assert_eq!(
                !group.hints.is_empty(),
                gitignore == GitIgnoreClean::RemovedStale
            );
        }
    }

    #[test]
    fn report_preserves_the_strongest_group_severity_in_either_order() {
        for reverse in [false, true] {
            for (fact, expected, summary) in [
                (GitIgnoreInspect::Current, SystemStatus::Success, "healthy"),
                (
                    GitIgnoreInspect::Stale,
                    SystemStatus::Warning,
                    "attention required",
                ),
                (
                    GitIgnoreInspect::UnableToDeriveExpected,
                    SystemStatus::Error,
                    "attention required",
                ),
            ] {
                let mut facts = vec![
                    DomainFact::Git(GitFact::Inspect(git_inspect(fact))),
                    DomainFact::Git(GitFact::Inspect(git_inspect(GitIgnoreInspect::Current))),
                ];
                if reverse {
                    facts.reverse();
                }
                let report = report(gat_command::SystemOutcome {
                    scope: gat_command::SystemScope::All,
                    verb: gat_command::SystemVerb::Inspect,
                    facts,
                });
                assert_eq!(report.status, expected);
                assert_eq!(report.summary.as_str(), summary);
            }
        }
    }

    #[test]
    fn repair_heading_preserves_an_invalid_live_lock_error() {
        let report = report(gat_command::SystemOutcome {
            scope: gat_command::SystemScope::All,
            verb: gat_command::SystemVerb::Repair,
            facts: vec![DomainFact::Lock(LockFact::Repair(
                LockRepair::RecoveryNotSelected {
                    reason: gat_command::RecoverySelectionFailure::NoMatch,
                    state: LockState {
                        live: LiveLockState::Invalid {
                            reason: gat_command::LiveLockInvalidReason::NeitherFileNorShardTree,
                        },
                        transactions: Vec::new(),
                    },
                },
            ))],
        });
        assert_eq!(report.status, SystemStatus::Error);
        assert_eq!(report.groups[0].status(), SystemStatus::Error);
        assert_eq!(report.summary.as_str(), "incomplete");
        let explanations: Vec<_> = report.groups[0]
            .explanations()
            .map(|line| line.as_str().to_owned())
            .collect();
        assert_eq!(
            explanations,
            [
                "gat.lock: live gat.lock path is neither a file nor a shard tree",
                "recovery: no transaction matches the requested recovery choice",
            ]
        );
    }

    #[test]
    fn recovery_selection_failure_retains_its_reason_without_a_live_lock() {
        for (reason, expected) in [
            (
                gat_command::RecoverySelectionFailure::NoMatch,
                "recovery: no transaction matches the requested recovery choice",
            ),
            (
                gat_command::RecoverySelectionFailure::Ambiguous,
                "recovery: multiple transactions support this recovery. Select one with `--transaction`",
            ),
        ] {
            let group = render_lock_repair(LockRepair::RecoveryNotSelected {
                reason,
                state: LockState {
                    live: LiveLockState::Missing,
                    transactions: Vec::new(),
                },
            });
            assert_eq!(group.status(), SystemStatus::Warning);
            assert_eq!(group.explanations().next().unwrap().as_str(), expected);
        }
    }

    #[test]
    fn explicit_recovery_commands_are_atomic_across_dynamic_fragments() {
        let mut target = RecoveryTarget::None;
        target.record("txn-123");
        let line = target.command(RecoveryChoice::RestoreBackup).unwrap();
        let command = "`gat system repair lock --restore-backup --transaction txn-123`.";
        assert!(line.wrapping_words().any(|word| word == command));
        let rendered = super::super::flow::wrap("", "", &line, 40);
        assert!(rendered.lines().any(|line| line == command));
    }

    #[test]
    fn completed_recovery_reports_one_success_row() {
        for choice in [RecoveryChoice::RestoreBackup, RecoveryChoice::PromoteStaged] {
            let group = render_lock_repair(LockRepair::Recovered {
                txn_id: "recovery".into(),
                choice,
                state: LockState {
                    live: LiveLockState::Valid {
                        shard_levels: gat_core::lock::LockShardLevels::FLAT,
                        entries: 0,
                    },
                    transactions: Vec::new(),
                },
            });
            assert_eq!(group.rows.len(), 1);
            assert_eq!(group.rows[0].status, SystemStatus::Success);
            assert_eq!(group.rows[0].detail.line(), &recovery_result_text(choice));
        }
    }

    #[test]
    fn completed_lock_cleanup_reports_its_count_as_a_success() {
        for (removed, expected) in [
            (1, "removed 1 disposable transaction directory"),
            (2, "removed 2 disposable transaction directories"),
        ] {
            let group = render_lock_clean(&LockClean {
                removed,
                unresolved: false,
            });
            assert_eq!(group.rows.len(), 1);
            assert_eq!(group.rows[0].status, SystemStatus::Success);
            assert_eq!(group.rows[0].detail.line().as_str(), expected);
            assert!(group.footer.is_empty());
        }
    }

    #[test]
    fn completed_git_repair_is_a_success() {
        let group = render_git_repair(&GitRepair::Rebuilt);
        assert_eq!(group.status(), SystemStatus::Success);
        assert!(group.footer.is_empty());
    }

    #[test]
    fn completed_cache_purge_reports_its_count_as_a_success() {
        let group = render_cache_clean(&CacheClean {
            temporary: gat_command::TemporaryCleanOutcome::NonePresent,
            objects_purged: Some(2),
        });
        assert!(
            group
                .rows
                .iter()
                .all(|row| row.status == SystemStatus::Success)
        );
        assert_eq!(
            group.rows[1].detail.line().as_str(),
            "purged 2 cached objects"
        );
        assert!(group.footer.is_empty());
    }

    fn corrupt_transaction() -> TransactionState {
        use gat_command::CandidateInvalidReason;
        TransactionState {
            id: "txn-corrupt".into(),
            kind: TransactionKind::Prepared(Box::new(gat_io::PreparedReshapeState {
                backup: gat_io::RecoveryCandidateState {
                    choice: RecoveryChoice::RestoreBackup,
                    outcome: CandidateOutcome::Invalid(CandidateInvalidReason::Missing),
                },
                staged: gat_io::RecoveryCandidateState {
                    choice: RecoveryChoice::PromoteStaged,
                    outcome: CandidateOutcome::Invalid(CandidateInvalidReason::ShapeMismatch),
                },
                status: PreparedTxnStatus::CorruptRecoveryState,
            })),
        }
    }

    fn corrupt_lock_state() -> LockState {
        LockState {
            live: LiveLockState::Invalid {
                reason: gat_command::LiveLockInvalidReason::NeitherFileNorShardTree,
            },
            transactions: vec![corrupt_transaction()],
        }
    }

    fn prepared_transaction(id: &str, status: PreparedTxnStatus) -> TransactionState {
        let valid = || CandidateOutcome::Valid {
            shard_levels: gat_core::lock::LockShardLevels::FLAT,
            entries: 1,
        };
        let mut txn = corrupt_transaction();
        txn.id = id.to_owned();
        let TransactionKind::Prepared(prepared) = &mut txn.kind else {
            unreachable!()
        };
        prepared.status = status;
        if status != PreparedTxnStatus::CleanablePrepared {
            prepared.backup.outcome = valid();
        }
        prepared.staged.outcome = valid();
        txn
    }

    #[test]
    fn disposable_prepared_scratch_is_not_reported_as_a_completed_reshape() {
        let mut guidance = LockGuidance::default();
        let row = transaction_row(
            prepared_transaction("txn", PreparedTxnStatus::CleanablePrepared),
            &mut guidance,
        );
        assert_eq!(row.metadata(DetailMode::Compact).as_str(), "scratch");
        assert!(!row.detail.line().as_str().contains("completed"));
        assert!(guidance.lines(LockView::Inspect, false).is_empty());
        let group = render_lock_state(
            LockState {
                live: LiveLockState::Missing,
                transactions: vec![prepared_transaction(
                    "txn",
                    PreparedTxnStatus::CleanablePrepared,
                )],
            },
            LockView::Inspect,
        );
        assert_eq!(group.hints, [scratch_cleanup_hint()]);
    }

    #[test]
    fn a_late_recovery_error_is_visible_before_disposable_scratch_in_compact_mode() {
        let mut state = corrupt_lock_state();
        let mut scratch: Vec<_> = (0..21)
            .map(|index| TransactionState {
                id: format!("scratch-{index}"),
                kind: TransactionKind::ScratchOnly,
            })
            .collect();
        scratch.append(&mut state.transactions);
        state.transactions = scratch;
        let mut stdout = Vec::new();
        render(
            &mut Output::new(&mut stdout, &mut Vec::new()),
            gat_command::SystemOutcome {
                scope: gat_command::SystemScope::Lock,
                verb: gat_command::SystemVerb::Inspect,
                facts: vec![DomainFact::Lock(LockFact::Inspect(state))],
            },
        )
        .unwrap();
        let text = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
        assert!(text.contains("✗  txn txn-corrupt"), "{text}");
        assert!(text.contains("use -o"));
        assert!(!text.contains(scratch_cleanup_hint().as_str()));
    }

    #[test]
    fn validated_choices_take_precedence_over_generic_restoration_in_either_order() {
        for reverse in [false, true] {
            for view in [LockView::Inspect, LockView::Repair] {
                let mut state = corrupt_lock_state();
                state.transactions.push(prepared_transaction(
                    "123-456",
                    PreparedTxnStatus::AmbiguousRecovery,
                ));
                if reverse {
                    state.transactions.reverse();
                }
                let group = render_lock_state(state, view);
                assert_eq!(group.status(), SystemStatus::Error);
                assert!(
                    group
                        .explanations()
                        .any(|line| line.as_str().contains("no usable recovery candidate"))
                );
                let text = group
                    .footer
                    .iter()
                    .map(UserLine::as_str)
                    .collect::<Vec<_>>()
                    .join("\n");
                assert!(!text.contains("trusted version-control revision"), "{text}");
                match view {
                    LockView::Inspect => assert_eq!(group.footer, [lock_recovery_guidance()]),
                    LockView::Repair => {
                        assert!(text.contains("Choose only one recovery option."), "{text}");
                        assert!(
                            text.contains("--restore-backup --transaction 123-456"),
                            "{text}"
                        );
                        assert!(
                            text.contains("--promote-staged --transaction 123-456"),
                            "{text}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn recovery_guidance_is_bounded_and_never_uses_untrusted_ids_as_shell_syntax() {
        for ids in [
            vec!["x$(command)".to_owned()],
            vec!["--help".to_owned()],
            vec!["with spaces".to_owned()],
            (0..100).map(|id| format!("txn-{id}")).collect(),
        ] {
            let transactions = ids
                .iter()
                .map(|id| prepared_transaction(id, PreparedTxnStatus::AmbiguousRecovery))
                .collect();
            let group = render_lock_state(
                LockState {
                    live: LiveLockState::Missing,
                    transactions,
                },
                LockView::Repair,
            );
            assert_eq!(group.rows.len(), ids.len());
            assert_eq!(group.rows[0].label.as_str(), format!("txn {}", ids[0]));
            let text = group
                .footer
                .iter()
                .map(UserLine::as_str)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("quoted for your shell"), "{text}");
            assert_eq!(text.matches("--transaction=TXN_ID").count(), 2);
            assert_eq!(text.matches("gat system repair lock").count(), 2);
            assert!(!text.contains(&ids[0]), "{text}");
        }
    }

    /// An interrupted reshape whose backup and staged candidates are both
    /// unusable cannot be recovered by `gat system repair lock`; inspect and
    /// repair both name why and give the step that does work.
    #[test]
    fn unrecoverable_reshape_names_its_candidates_and_an_actionable_next_step() {
        let guidance = unrecoverable_lock_guidance();
        let group = render_lock_state(corrupt_lock_state(), LockView::Inspect);
        assert_eq!(group.status(), SystemStatus::Error);
        assert!(group.explanations().any(|line| line.as_str()
            == "txn txn-corrupt: interrupted reshape has no usable recovery candidate \
                (backup missing, staged shape mismatch)"));
        assert_eq!(group.footer, std::slice::from_ref(&guidance));
        assert!(guidance.as_str().contains("`gat system clean lock`"));

        for repair in [
            LockRepair::Unresolved {
                state: corrupt_lock_state(),
            },
            LockRepair::RecoveryNotSelected {
                state: corrupt_lock_state(),
                reason: gat_command::RecoverySelectionFailure::NoMatch,
            },
        ] {
            let group = render_lock_repair(repair);
            assert_eq!(group.status(), SystemStatus::Error);
            assert_eq!(group.footer, std::slice::from_ref(&guidance));
        }
    }

    /// A schema-level state finding applies to both databases, the same in
    /// repair as in inspect.
    #[test]
    fn newer_state_schema_reports_both_databases_in_inspect_and_repair() {
        let inspect = render_state_inspect(StateInspect {
            db: StateDbState::NewerVersion(99),
            stale_sidecars: 0,
            validation_required: false,
        });
        let repair = render_state_repair(&StateRepair::NewerVersion { version: 99 });
        for group in [&inspect, &repair] {
            let labels: Vec<_> = group.rows.iter().map(|row| row.label.as_str()).collect();
            assert_eq!(labels, ["desired", "materialized"]);
            assert_eq!(
                group.rows[0].detail.line().as_str(),
                "metadata format version 99 is newer than this build supports"
            );
        }
        assert_eq!(inspect.footer, repair.footer);
        assert_eq!(inspect.footer, [newer_state_schema_guidance()]);
    }

    #[test]
    fn recovered_action_does_not_hide_remaining_transaction_errors() {
        let report = report(gat_command::SystemOutcome {
            scope: gat_command::SystemScope::All,
            verb: gat_command::SystemVerb::Repair,
            facts: vec![DomainFact::Lock(LockFact::Repair(LockRepair::Recovered {
                txn_id: "recovered".into(),
                choice: RecoveryChoice::RestoreBackup,
                state: LockState {
                    live: LiveLockState::Valid {
                        shard_levels: gat_core::lock::LockShardLevels::FLAT,
                        entries: 1,
                    },
                    transactions: vec![TransactionState {
                        id: "unrelated".into(),
                        kind: TransactionKind::Malformed {
                            reason: gat_command::TransactionMalformedReason::UnrecognizedPhase,
                        },
                    }],
                },
            }))],
        });
        assert_eq!(report.status, SystemStatus::Error);
        assert_eq!(report.summary.as_str(), "incomplete");
        let group = &report.groups[0];
        assert_eq!(
            group.rows[0].detail.line(),
            &recovery_result_text(RecoveryChoice::RestoreBackup)
        );
        assert!(
            group
                .explanations()
                .any(|line| line.as_str().starts_with("txn unrelated:"))
        );
        assert!(
            group
                .rows
                .iter()
                .any(|row| row.label.as_str() == "gat.lock" && row.status == SystemStatus::Success)
        );
    }

    #[test]
    fn successful_cleanup_does_not_hide_preserved_recovery_state() {
        let group = render_lock_clean(&LockClean {
            removed: 2,
            unresolved: true,
        });
        assert_eq!(group.status(), SystemStatus::Warning);
        assert_eq!(group.rows.len(), 2);
        assert_eq!(group.rows[0].status, SystemStatus::Success);
        assert_eq!(group.rows[1].status, SystemStatus::Warning);
        assert!(!group.footer.is_empty());
    }

    #[test]
    fn temporary_cleanup_guidance_survives_narrow_and_omitted_rows() {
        use gat_command::{SystemOutcome, SystemVerb, TemporaryCleanOutcome};
        let command = "`gat system clean cache --purge-temporary`";
        for width in [20, 40, 100] {
            for full in [false, true] {
                for inspect in [false, true] {
                    let mut facts = Vec::new();
                    let (verb, cache) = if inspect {
                        // Exhaust the shared row budget before the cache group.
                        facts.push(DomainFact::Lock(LockFact::Inspect(LockState {
                            live: LiveLockState::Missing,
                            transactions: (0..21)
                                .map(|id| TransactionState {
                                    id: format!("txn-{id}"),
                                    kind: TransactionKind::ScratchOnly,
                                })
                                .collect(),
                        })));
                        (
                            SystemVerb::Inspect,
                            CacheFact::Inspect(CacheInspect {
                                db: CacheDbState::Healthy,
                                temporary: 2,
                            }),
                        )
                    } else {
                        (
                            SystemVerb::Clean,
                            CacheFact::Clean(CacheClean {
                                temporary: TemporaryCleanOutcome::Preserved { count: 2 },
                                objects_purged: None,
                            }),
                        )
                    };
                    facts.push(DomainFact::Cache(cache));
                    let mut stdout = Vec::new();
                    let mut stderr = Vec::new();
                    let mut output = Output::new(&mut stdout, &mut stderr);
                    output.set_layouts(
                        crate::output::OutputLayout::bounded(width).with_full_output(full),
                        crate::output::OutputLayout::default(),
                    );
                    render(
                        &mut output,
                        SystemOutcome {
                            scope: gat_command::SystemScope::All,
                            verb,
                            facts,
                        },
                    )
                    .unwrap();
                    assert!(stderr.is_empty());
                    let styled = String::from_utf8(stdout).unwrap();
                    let plain = crate::output::strip_ansi(&styled);
                    assert_eq!(plain.matches(command).count(), 1);
                    let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");
                    assert!(
                        words.contains("Wait for all operations using this cache to finish."),
                        "{words}"
                    );
                    assert_eq!(plain.contains("more rows"), inspect && !full);
                    assert!(
                        !styled
                            .lines()
                            .find(|line| line.contains(command))
                            .unwrap()
                            .contains("\x1b[2m")
                    );
                }
            }
        }
    }

    #[test]
    fn schema_recovery_prose_wraps_and_is_present_after_repair() {
        use gat_command::{SystemOutcome, SystemVerb};
        for (fact, guidance) in [
            (
                DomainFact::Cache(CacheFact::Repair(CacheRepair::UnsupportedVersion {
                    version: 99,
                })),
                compatible_cache_version_guidance(),
            ),
            (
                DomainFact::State(StateFact::Repair(StateRepair::NewerVersion { version: 99 })),
                newer_state_schema_guidance(),
            ),
        ] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_layouts(
                crate::output::OutputLayout::bounded(30),
                crate::output::OutputLayout::default(),
            );
            let outcome = SystemOutcome {
                scope: gat_command::SystemScope::All,
                verb: SystemVerb::Repair,
                facts: vec![fact],
            };
            assert!(!outcome.is_complete());
            render(&mut output, outcome).unwrap();
            assert!(stderr.is_empty());
            let plain = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
            assert!(
                plain
                    .lines()
                    .all(|line| unicode_width::UnicodeWidthStr::width(line) <= 30)
            );
            let words = plain.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(words.contains(guidance.as_str()), "{plain}");
        }
    }

    #[test]
    fn system_advice_and_recovery_keep_normal_contrast() {
        use gat_command::{SystemOutcome, SystemVerb};
        for (fact, verb) in [
            (
                LockFact::Repair(LockRepair::CleanScratch { count: 2 }),
                SystemVerb::Repair,
            ),
            (
                LockFact::Repair(LockRepair::Recovered {
                    txn_id: "txn".into(),
                    choice: gat_command::RecoveryChoice::RestoreBackup,
                    state: gat_command::LockState {
                        live: gat_command::LiveLockState::Valid {
                            shard_levels: gat_core::lock::LockShardLevels::FLAT,
                            entries: 0,
                        },
                        transactions: Vec::new(),
                    },
                }),
                SystemVerb::Repair,
            ),
            (
                LockFact::Clean(LockClean {
                    removed: 0,
                    unresolved: true,
                }),
                SystemVerb::Clean,
            ),
        ] {
            let styled = styled_report(
                SystemOutcome {
                    scope: gat_command::SystemScope::All,
                    verb,
                    facts: vec![DomainFact::Lock(fact)],
                },
                false,
            );
            let advice = styled
                .lines()
                .find(|line| line.contains("Run `gat system"))
                .unwrap();
            assert!(advice.starts_with("hint: "), "{advice}");
            assert!(!advice.contains("\x1b[2m"));
        }
    }

    #[test]
    fn system_explanations_survive_hidden_rows_and_full_mode_without_duplication() {
        use gat_command::{LiveLockInvalidReason, SystemOutcome, SystemVerb};
        use unicode_width::UnicodeWidthStr;
        for width in [20, 39, 40, 60, 100, 120] {
            for full in [false, true] {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut output = Output::new(&mut stdout, &mut stderr);
                output.set_layouts(
                    crate::output::OutputLayout::bounded(width).with_full_output(full),
                    crate::output::OutputLayout::bounded(1),
                );
                render(
                    &mut output,
                    SystemOutcome {
                        scope: gat_command::SystemScope::All,
                        verb: SystemVerb::Inspect,
                        facts: vec![
                            DomainFact::Lock(LockFact::Inspect(LockState {
                                live: LiveLockState::Invalid {
                                    reason: LiveLockInvalidReason::NeitherFileNorShardTree,
                                },
                                transactions: (0..25)
                                    .map(|index| TransactionState {
                                        id: format!("txn-{index}"),
                                        kind: TransactionKind::ScratchOnly,
                                    })
                                    .collect(),
                            })),
                            DomainFact::Git(GitFact::Inspect(git_inspect(
                                GitIgnoreInspect::PresentButUnvalidated,
                            ))),
                        ],
                    },
                )
                .unwrap();
                assert!(stderr.is_empty());
                let styled = String::from_utf8(stdout).unwrap();
                let text = crate::output::strip_ansi(&styled);
                let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(
                    words.contains(
                        "gat.lock: live gat.lock path is neither a file nor a shard tree"
                    )
                );
                assert_eq!(
                    words
                        .matches(".gitignore: present but could not be validated")
                        .count(),
                    1
                );
                assert!(words.contains("25 findings: incomplete transaction scratch remains"));
                assert_eq!(
                    words
                        .matches("incomplete transaction scratch remains")
                        .count(),
                    1
                );
                assert_eq!(text.contains("more rows"), !full);
                assert!(text.lines().any(|line| line == "Lock"), "{text}");
                assert!(!text.contains("\n\n\n"));
                assert!(
                    text.lines().all(|line| {
                        // Full list rows are deliberately unbounded; prose is not.
                        (full && (line.starts_with("✗  ") || line.starts_with("!  ")))
                            || line.width() <= width.min(100)
                    }),
                    "{text}"
                );
                for line in styled
                    .lines()
                    .filter(|line| line.contains(".gitignore:") || line.contains("gat.lock:"))
                {
                    assert!(!line.contains("\x1b[2m"));
                }
            }
        }
    }
}
