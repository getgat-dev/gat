//! Sync summaries shared by command reports and failure diagnostics.

use crate::presentation::UserLine;
use gat_command::{SyncChanges, SyncOutcome};

/// A failed fetch can still leave a clean worktree. Only an explicit success
/// report can treat the supporting counts as routine statistics.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChangeMode {
    Preview,
    Complete,
    Partial,
}

impl ChangeMode {
    fn statistic(self, count: UserLine) -> UserLine {
        if self == Self::Complete {
            count.secondary()
        } else {
            count
        }
    }
}

pub(super) fn completed_summary(changes: &SyncChanges) -> UserLine {
    summary(Vec::new(), changes, ChangeMode::Complete)
}

/// Previews, incomplete reports and fetch failures retain every finding.
pub(crate) fn change_summary(outcome: &SyncOutcome) -> UserLine {
    let sync = &outcome.outcome;
    let mut parts = Vec::new();
    for (count, singular, plural) in [
        (sync.conflicts.len(), "conflict", "conflicts"),
        (sync.obstructed.len(), "obstructed path", "obstructed paths"),
        (
            sync.missing.len(),
            "path missing cached content",
            "paths missing cached content",
        ),
        (
            sync.corrupted.len(),
            "path with corrupted cache data",
            "paths with corrupted cache data",
        ),
        (
            outcome.repair_failures.len(),
            "failed path repair",
            "failed path repairs",
        ),
    ] {
        if count > 0 {
            parts.push(UserLine::counted(count, singular, plural));
        }
    }
    let mode = if sync.dry_run {
        ChangeMode::Preview
    } else {
        ChangeMode::Partial
    };
    summary(parts, &outcome.changes(), mode)
}

fn summary(mut parts: Vec<UserLine>, changes: &SyncChanges, mode: ChangeMode) -> UserLine {
    append_changes(&mut parts, changes, mode);
    if parts.is_empty() {
        UserLine::authored("no changes")
    } else {
        UserLine::join(parts, ", ")
    }
}

/// A failed follow-up leaves no reliable inventory of unresolved paths.
pub(crate) fn confirmed_changes(effects: &SyncChanges) -> Option<UserLine> {
    let mut parts = Vec::new();
    append_changes(&mut parts, effects, ChangeMode::Partial);
    (!parts.is_empty()).then(|| UserLine::join(parts, ", "))
}

fn append_changes(parts: &mut Vec<UserLine>, effects: &SyncChanges, mode: ChangeMode) {
    let dry_run = mode == ChangeMode::Preview;
    for (count, preview, applied) in [
        (effects.materialized, "would restore ", "restored "),
        (effects.replaced, "would replace ", "replaced "),
        (effects.rematerialized, "would recreate ", "recreated "),
    ] {
        if count > 0 {
            parts.push(UserLine::compose([
                UserLine::authored(if dry_run { preview } else { applied }),
                UserLine::counted(count, "file", "files"),
            ]));
        }
    }
    // Sync also relinquishes ownership when a file is already absent.
    if effects.removed > 0 {
        parts.push(UserLine::compose([
            UserLine::authored(if dry_run { "would remove " } else { "removed " }),
            UserLine::counted(effects.removed, "managed path", "managed paths"),
        ]));
    }
    if let Some(count) = effects.gitignore_rules {
        parts.push(UserLine::compose([
            UserLine::authored(if dry_run {
                "would update .gitignore "
            } else {
                "updated .gitignore "
            }),
            mode.statistic(UserLine::compose([
                UserLine::authored("("),
                UserLine::counted(count, "rule", "rules"),
                UserLine::authored(")"),
            ])),
        ]));
    }
    if effects.recovered > 0 {
        parts.push(UserLine::compose([
            UserLine::authored(if dry_run {
                "would recover "
            } else {
                "recovered "
            }),
            UserLine::counted(effects.recovered, "cache object", "cache objects"),
            UserLine::authored(" from working files"),
        ]));
    }
    if effects.fetched > 0 {
        parts.push(mode.statistic(UserLine::compose([
            UserLine::authored("fetched "),
            UserLine::counted(effects.fetched, "object", "objects"),
        ])));
    }
    if effects.repaired > 0 {
        parts.push(UserLine::compose([
            UserLine::authored("repaired cache content for "),
            UserLine::counted(effects.repaired, "path", "paths"),
        ]));
    }
    if let Some(levels) = effects.reshaped {
        let levels = usize::from(levels.get());
        let shape = if levels == 0 {
            UserLine::authored("a flat file")
        } else {
            UserLine::counted(levels, "shard level", "shard levels")
        };
        parts.push(UserLine::compose([
            UserLine::authored(if dry_run {
                "would reshape gat.lock into "
            } else {
                "reshaped gat.lock into "
            }),
            shape,
        ]));
    }
}
