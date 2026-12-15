//! Remote transfer reports for push, fetch and remote status.

use super::{render_scope_note, render_shallow_caution};
use crate::output::layout::DetailMode;
use crate::output::list::{render_projected_rows, render_selected_rows};
use crate::output::rows::{ListRow, ListStatus, RowDetail};
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::{PushCounts, PushOutcome, PushSkipReason};

pub(super) fn render_pushed(
    output: &mut Output<'_>,
    outcome: &PushOutcome,
) -> Result<(), WriteFailure> {
    let mut mounts = std::collections::BTreeMap::new();
    let mut missing = 0usize;
    let mut corrupt = 0usize;
    for skip in &outcome.skipped {
        match &skip.reason {
            PushSkipReason::MountOwned {
                owner_name,
                owner_target,
            } => {
                *mounts.entry((owner_name, owner_target)).or_insert(0usize) += 1;
            }
            PushSkipReason::CacheMissing => missing += 1,
            PushSkipReason::CacheCorrupt => corrupt += 1,
        }
    }

    let cache_skips = missing + corrupt;
    let mut summary = Vec::new();
    if missing > 0 {
        summary.push(UserLine::counted(
            missing,
            "object missing from cache",
            "objects missing from cache",
        ));
    }
    if corrupt > 0 {
        summary.push(UserLine::counted(
            corrupt,
            "corrupt cache object",
            "corrupt cache objects",
        ));
    }
    let excluded = outcome.skipped.len() - cache_skips;
    if excluded > 0 {
        summary.push(UserLine::counted(
            excluded,
            "mount-owned lock entry excluded",
            "mount-owned lock entries excluded",
        ));
    }
    let multiple = outcome.destinations.len() > 1;
    let destination_count = if multiple {
        outcome.destinations.len()
    } else {
        0
    };
    let total = cache_skips + mounts.len() + destination_count;
    let reserve = usize::from(cache_skips > 0) + usize::from(!mounts.is_empty());
    let layout = output.layout(Stream::Stderr);
    let mut budget = layout.budget(total);
    let destinations_to_show = budget.take_reserving(destination_count, reserve).visible;
    let problems_to_show = budget
        .take_reserving(cache_skips, usize::from(!mounts.is_empty()))
        .visible;
    let summary = if multiple {
        summary.push(UserLine::compose([
            UserLine::counted(outcome.total, "distinct object", "distinct objects"),
            UserLine::authored(" across "),
            UserLine::counted(outcome.destinations.len(), "remote", "remotes"),
        ]));
        // The number just uploaded cannot be recovered by repeating the push.
        // Preserve the aggregate when even the destination list is abbreviated.
        if destinations_to_show < destination_count {
            let mut counts = PushCounts::default();
            for published in outcome.destinations.values() {
                counts.uploaded += published.uploaded;
                counts.already_present += published.already_present;
                counts.unpublished += published.unpublished;
            }
            summary.push(UserLine::join(
                [
                    UserLine::counted(counts.uploaded, "copy uploaded", "copies uploaded"),
                    UserLine::counted(
                        counts.already_present,
                        "copy already present",
                        "copies already present",
                    ),
                    UserLine::counted(counts.unpublished, "copy unpublished", "copies unpublished"),
                ],
                ", ",
            ));
        }
        UserLine::join(summary, ", ")
    } else if let Some((name, counts)) = outcome.destinations.first_key_value() {
        if counts.uploaded + counts.already_present > 0 {
            // The heading already explains every cache skip.
            summary.push(published_counts(PushCounts {
                unpublished: 0,
                ..*counts
            }));
        }
        UserLine::compose([
            UserLine::with_identifier("remote `", name.as_str(), "` · "),
            UserLine::join(summary, ", "),
        ])
    } else if summary.is_empty() {
        UserLine::authored("no objects selected")
    } else {
        UserLine::join(summary, ", ")
    };
    let (status, label) = if cache_skips == 0 {
        (ListStatus::Success, "Push complete")
    } else {
        (ListStatus::Warning, "Push incomplete")
    };
    ui::status_heading(
        output,
        Stream::Stderr,
        status,
        &UserLine::authored(label),
        &summary,
    )?;
    render_scope_note(output, Stream::Stderr, outcome.scope)?;
    render_shallow_caution(output, outcome.shallow)?;

    if total > 0 {
        output.section(Stream::Stderr);
        let problems = outcome.skipped.iter().filter_map(push_skip_row);
        let destinations =
            outcome
                .destinations
                .iter()
                .take(destinations_to_show)
                .map(|(name, counts)| {
                    ListRow::with_metadata(
                        ListStatus::Neutral,
                        UserLine::with_identifier("Remote `", name.as_str(), "`"),
                        RowDetail::message(published_counts(*counts)),
                    )
                });
        let exclusions = mounts.into_iter().map(|((name, target), count)| {
            ListRow::with_metadata(
                ListStatus::Neutral,
                UserLine::gat_path(target),
                RowDetail::message(UserLine::compose([
                    UserLine::counted(count, "entry excluded", "entries excluded"),
                    UserLine::with_identifier(" by mount `", name.as_str(), "`"),
                ])),
            )
        });
        render_selected_rows(
            output,
            destinations
                .chain(problems.take(problems_to_show))
                .chain(exclusions),
            Stream::Stderr,
            layout.budget(total).take(total),
        )?;
    }
    if cache_skips > 0 {
        ui::hints(
            output,
            Stream::Stderr,
            &[UserLine::compose([
                UserLine::authored("For current content, re-add the original working copy with "),
                UserLine::command("gat add <path>"),
                UserLine::authored(". To recover from another remote, use "),
                UserLine::command("gat fetch --remote <name>"),
                UserLine::authored(
                    " from the same directory with the same path and history options. Choose a source that has the original bytes.",
                ),
            ])],
        )?;
    }
    Ok(())
}

fn published_counts(counts: PushCounts) -> UserLine {
    UserLine::join(
        [
            (counts.uploaded, "object uploaded", "objects uploaded"),
            (
                counts.already_present,
                "object already present",
                "objects already present",
            ),
            (
                counts.unpublished,
                "object unpublished",
                "objects unpublished",
            ),
        ]
        .into_iter()
        .filter(|(count, _, _)| *count != 0)
        .map(|(count, singular, plural)| UserLine::counted(count, singular, plural)),
        ", ",
    )
}

fn push_skip_row(skip: &gat_command::PushSkip) -> Option<ListRow> {
    let detail = match &skip.reason {
        PushSkipReason::MountOwned { .. } => return None,
        PushSkipReason::CacheMissing => "uncached",
        PushSkipReason::CacheCorrupt => "corrupt cache object",
    };
    Some(ListRow::with_metadata(
        ListStatus::Warning,
        UserLine::gat_path(&skip.path),
        RowDetail::authored(detail),
    ))
}

pub(super) fn render_fetched(
    output: &mut Output<'_>,
    scope: gat_command::SelectionScope,
    count: usize,
    shallow: bool,
) -> Result<(), WriteFailure> {
    ui::success_heading(
        output,
        Stream::Stderr,
        &UserLine::authored("Fetch complete"),
        &UserLine::counted(count, "object fetched", "objects fetched"),
    )?;
    render_scope_note(output, Stream::Stderr, scope)?;
    render_shallow_caution(output, shallow)
}

pub(super) fn render_remote_status(
    output: &mut Output<'_>,
    outcome: &gat_command::RemoteStatusOutcome,
) -> Result<(), WriteFailure> {
    let (status, summary) = if outcome.checked == 0 {
        (
            ListStatus::Neutral,
            UserLine::authored("no objects selected"),
        )
    } else if outcome.missing.is_empty() {
        (
            ListStatus::Success,
            UserLine::counted(
                outcome.checked,
                "required copy present",
                "required copies present",
            ),
        )
    } else {
        (
            ListStatus::Warning,
            UserLine::compose([
                UserLine::count(outcome.missing.len()),
                UserLine::authored(" of "),
                UserLine::counted(outcome.checked, "required copy", "required copies"),
                UserLine::authored(" missing"),
            ]),
        )
    };
    ui::status_heading(
        output,
        Stream::Stdout,
        status,
        &UserLine::authored("Remote status"),
        &summary,
    )?;
    render_scope_note(output, Stream::Stdout, outcome.scope)?;
    if !outcome.missing.is_empty() {
        output.section(Stream::Stdout);
        let compact = output.layout(Stream::Stdout).detail_mode() == DetailMode::Compact;
        render_projected_rows(output, outcome.missing.iter(), Stream::Stdout, |obj| {
            let mut metadata = vec![UserLine::with_identifier(
                "missing on `",
                obj.remote_name.as_str(),
                "`",
            )];
            if let Some(route) = &obj.route {
                metadata.push(UserLine::with_identifier(
                    " via route `",
                    route.as_str(),
                    "`",
                ));
            }
            metadata.push(UserLine::authored(" · "));
            let hex = obj.object.oid.to_hex();
            metadata.push(UserLine::oid(if compact { &hex[..12] } else { &hex }));
            ListRow::with_metadata(
                ListStatus::Neutral,
                UserLine::gat_path(&obj.object.representative_path),
                RowDetail::message(UserLine::compose(metadata)),
            )
        })?;
    }
    render_shallow_caution(output, outcome.shallow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Outcome, exit_code};
    use crate::output::{OutputLayout, strip_ansi};
    use gat_command::{MissingRemoteObject, PushSkip, RemoteStatusOutcome, SelectionScope};
    use gat_core::lexical_path::GatPath;
    use gat_core::oid::Oid;

    #[test]
    fn push_separates_mount_exclusions_from_incomplete_publication() {
        for failed in [false, true] {
            let mut skipped: Vec<_> = ["vendor/a.bin", "vendor/b.bin"]
                .into_iter()
                .map(|path| PushSkip {
                    path: GatPath::parse_canonical(path).unwrap(),
                    reason: PushSkipReason::MountOwned {
                        owner_name: "assets".into(),
                        owner_target: GatPath::parse_canonical("vendor").unwrap(),
                    },
                })
                .collect();
            if failed {
                skipped.push(PushSkip {
                    path: GatPath::parse_canonical("data.bin").unwrap(),
                    reason: PushSkipReason::CacheCorrupt,
                });
            }
            let outcome = Outcome::Pushed(PushOutcome {
                scope: SelectionScope::Unrestricted,
                total: usize::from(failed),
                destinations: if failed {
                    [(
                        "origin".into(),
                        PushCounts {
                            unpublished: 1,
                            ..Default::default()
                        },
                    )]
                    .into()
                } else {
                    Default::default()
                },
                skipped,
                shallow: false,
            });
            assert_eq!(exit_code(&outcome), u8::from(failed));
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            super::super::render(&mut Output::new(&mut stdout, &mut stderr), outcome).unwrap();
            let plain = strip_ansi(&String::from_utf8(stderr).unwrap());
            assert!(stdout.is_empty());
            assert_eq!(
                plain.starts_with("! Push incomplete: remote `origin` · 1 corrupt cache object"),
                failed
            );
            assert_eq!(
                plain.starts_with("✓ Push complete: 2 mount-owned lock entries excluded"),
                !failed
            );
            assert!(!plain.contains("vendor/"));
            assert!(plain.contains("2 entries excluded by mount `assets`"));
            assert_eq!(plain.contains("data.bin"), failed);
            assert_eq!(plain.contains("`gat add <path>`"), failed);
        }
    }

    #[test]
    fn push_reports_each_remote_even_for_the_same_content() {
        let outcome = PushOutcome {
            scope: SelectionScope::Unrestricted,
            total: 1,
            destinations: [
                (
                    "main".into(),
                    PushCounts {
                        uploaded: 1,
                        ..Default::default()
                    },
                ),
                (
                    "backup".into(),
                    PushCounts {
                        already_present: 1,
                        ..Default::default()
                    },
                ),
            ]
            .into(),
            skipped: Vec::new(),
            shallow: false,
        };
        let mut stderr = Vec::new();
        render_pushed(&mut Output::new(&mut Vec::new(), &mut stderr), &outcome).unwrap();
        let plain = strip_ansi(&String::from_utf8(stderr).unwrap());
        assert!(plain.contains("1 distinct object across 2 remotes"));
        assert!(
            plain.contains("Remote `main`    1 object uploaded"),
            "{plain}"
        );
        assert!(plain.contains("Remote `backup`  1 object already present"));
    }

    #[test]
    fn large_push_keeps_publication_results_ahead_of_skipped_paths() {
        for remotes in [2, 24] {
            let outcome = PushOutcome {
                scope: SelectionScope::Unrestricted,
                total: 25 + remotes - 1,
                destinations: (0..remotes)
                    .map(|id| {
                        let counts = if id == 0 {
                            PushCounts {
                                unpublished: 25,
                                ..Default::default()
                            }
                        } else {
                            PushCounts {
                                uploaded: 1,
                                ..Default::default()
                            }
                        };
                        (
                            gat_core::name::RemoteName::from_string(format!("remote-{id:02}")),
                            counts,
                        )
                    })
                    .collect(),
                skipped: (0..25)
                    .map(|id| PushSkip {
                        path: GatPath::parse_canonical(&format!("missing-{id}.bin")).unwrap(),
                        reason: PushSkipReason::CacheMissing,
                    })
                    .collect(),
                shallow: false,
            };
            let mut stderr = Vec::new();
            render_pushed(&mut Output::new(&mut Vec::new(), &mut stderr), &outcome).unwrap();
            let plain = strip_ansi(&String::from_utf8(stderr).unwrap());
            assert!(
                plain.contains("Remote `remote-00`  25 objects unpublished"),
                "{plain}"
            );
            assert!(
                plain.contains("Remote `remote-01`  1 object uploaded"),
                "{plain}"
            );
            assert!(plain.contains("missing-0.bin") && plain.contains("use -o"));
            if remotes > 20 {
                assert!(
                    plain
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .contains("23 copies uploaded"),
                    "{plain}"
                );
            }
        }
    }

    #[test]
    fn remote_status_keeps_both_destinations_at_narrow_widths_and_expands_ids() {
        let oid = Oid::from_bytes([0x99; 32]);
        let report = RemoteStatusOutcome {
            scope: SelectionScope::Unrestricted,
            checked: 2,
            missing: ["origin", "backup"]
                .into_iter()
                .map(|name| MissingRemoteObject {
                    object: gat_engine::SelectedObject {
                        oid,
                        representative_path: GatPath::parse_canonical(name).unwrap(),
                    },
                    remote_name: name.into(),
                    route: Some("assets".into()),
                })
                .collect(),
            shallow: false,
        };
        for width in [39, 40, 79, 80] {
            for full in [false, true] {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut output = Output::new(&mut stdout, &mut stderr);
                output.set_layouts(
                    OutputLayout::bounded(width).with_full_output(full),
                    OutputLayout::default(),
                );
                render_remote_status(&mut output, &report).unwrap();
                assert!(stderr.is_empty());
                let plain = strip_ansi(&String::from_utf8(stdout).unwrap());
                let joined = plain.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(joined.contains("2 of 2 required copies missing"));
                for remote in ["origin", "backup"] {
                    assert!(
                        joined.contains(&format!(
                            "missing on `{remote}` via route `assets` · 999999999999"
                        )),
                        "{plain}"
                    );
                }
                assert_eq!(plain.contains(&oid.to_hex()), full);
            }
        }
    }

    #[test]
    fn remote_status_makes_no_presence_claim_when_no_objects_are_selected() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_remote_status(
            &mut Output::new(&mut stdout, &mut stderr),
            &RemoteStatusOutcome {
                scope: SelectionScope::Unrestricted,
                checked: 0,
                missing: Vec::new(),
                shallow: false,
            },
        )
        .unwrap();
        assert_eq!(
            strip_ansi(&String::from_utf8(stdout).unwrap()).trim(),
            "Remote status: no objects selected"
        );
        assert!(stderr.is_empty());
    }
}
