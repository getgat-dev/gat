//! Sync summaries shared by command reports and failure diagnostics.

use crate::presentation::UserLine;
use gat_command::{SyncChanges, SyncOutcome};

/// Used by both normal reports and fetch failures after local work has run.
/// Every count names its unit: a single cache object can serve many paths.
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
    append_changes(&mut parts, &outcome.changes(), sync.dry_run);
    if parts.is_empty() {
        UserLine::authored("no changes")
    } else {
        UserLine::join(parts, ", ")
    }
}

/// A failed follow-up leaves no reliable inventory of unresolved paths.
pub(crate) fn confirmed_changes(effects: &SyncChanges) -> Option<UserLine> {
    let mut parts = Vec::new();
    append_changes(&mut parts, effects, false);
    (!parts.is_empty()).then(|| UserLine::join(parts, ", "))
}

fn append_changes(parts: &mut Vec<UserLine>, effects: &SyncChanges, dry_run: bool) {
    for (count, preview, applied) in [
        (effects.materialized, "would restore ", "restored "),
        (effects.replaced, "would replace ", "replaced "),
        (effects.rematerialized, "would recreate ", "recreated "),
        (effects.removed, "would remove ", "removed "),
    ] {
        if count > 0 {
            parts.push(UserLine::compose([
                UserLine::authored(if dry_run { preview } else { applied }),
                UserLine::counted(count, "file", "files"),
            ]));
        }
    }
    if let Some(count) = effects.gitignore_rules {
        parts.push(UserLine::compose([
            UserLine::authored(if dry_run {
                "would update .gitignore ("
            } else {
                "updated .gitignore ("
            }),
            UserLine::counted(count, "rule", "rules"),
            UserLine::authored(")"),
        ]));
    }
    if effects.fetched > 0 {
        parts.push(UserLine::compose([
            UserLine::authored("fetched "),
            UserLine::counted(effects.fetched, "object", "objects"),
        ]));
    }
    if effects.repaired > 0 {
        parts.push(UserLine::compose([
            UserLine::authored("repaired cache content for "),
            UserLine::counted(effects.repaired, "path", "paths"),
        ]));
    }
    if let Some(levels) = effects.reshaped {
        let levels = usize::from(levels.get());
        parts.push(if levels == 0 {
            UserLine::authored("reshaped gat.lock into a flat file")
        } else {
            UserLine::compose([
                UserLine::authored("reshaped gat.lock into "),
                UserLine::counted(levels, "shard level", "shard levels"),
            ])
        });
    }
}
