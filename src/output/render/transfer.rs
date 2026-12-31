//! Remote transfer reports for push, fetch and remote status.

use super::{render_scope_note, render_shallow_caution};
use crate::output::layout::DetailMode;
use crate::output::list::{render_full_rows, render_projected_rows, render_selected_rows};
use crate::output::rows::{ListRow, ListStatus, RowDetail};
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_command::{PushCounts, PushOutcome, PushSkip, PushSkipReason};
use gat_core::oid::Oid;

pub(super) fn render_pushed(
    output: &mut Output<'_>,
    outcome: &PushOutcome,
) -> Result<(), WriteFailure> {
    let report = PushReport::new(outcome);
    let layout = output.layout(Stream::Stderr);
    let total = report.destination_rows() + outcome.skipped.len() + outcome.excluded_mounts.len();
    let selection = layout.budget(total).take(total);
    // Keep an example of each problem group, even after a long list of remotes.
    let reserve_mount = usize::from(!outcome.excluded_mounts.is_empty());
    let reserve = reserve_mount + usize::from(!outcome.skipped.is_empty());
    let destinations = report
        .destination_rows()
        .min(selection.visible.saturating_sub(reserve));
    let problems = (selection.visible - destinations).saturating_sub(reserve_mount);

    let (status, label) = if outcome.is_complete() {
        (ListStatus::Success, "Push complete")
    } else {
        (ListStatus::Warning, "Push incomplete")
    };
    ui::status_heading(
        output,
        Stream::Stderr,
        status,
        &UserLine::authored(label),
        &report.summary(destinations < report.destination_rows()),
    )?;
    render_scope_note(output, Stream::Stderr, outcome.scope)?;
    render_shallow_caution(output, outcome.shallow)?;
    if total > 0 {
        output.section(Stream::Stderr);
        let rows = report.rows(destinations, problems, layout.detail_mode());
        if layout.detail_mode() == DetailMode::Full {
            let paths = outcome
                .skipped
                .iter()
                .map(|skip| &skip.path)
                .chain(outcome.excluded_mounts.values().map(|mount| &mount.target));
            let labels = outcome
                .destinations
                .keys()
                .take(destinations)
                .map(destination_label);
            let widths = paths
                .map(ui::path_width)
                .chain(labels.map(|label| ui::label_width(&label)));
            render_full_rows(output, Stream::Stderr, widths, rows)?;
        } else {
            render_selected_rows(output, rows, Stream::Stderr, selection)?;
        }
    }
    if !outcome.skipped.is_empty() {
        let mut hints = Vec::new();
        if report.missing > 0 {
            hints.push(UserLine::run_hint(
                "gat system repair cache",
                " to look for matching working files across the current lock.",
            ));
        }
        hints.push(UserLine::compose([
            UserLine::authored("If another remote has the original content, run "),
            UserLine::command("gat fetch --remote <name>"),
            UserLine::authored(
                " from the original directory with the same selection and history options.",
            ),
        ]));
        ui::hints(output, Stream::Stderr, &hints)?;
    }
    Ok(())
}

/// Mount exclusions are reported by owner. Cache issues are already
/// deduplicated by object, independently of the number of required copies.
struct PushReport<'a> {
    outcome: &'a PushOutcome,
    missing: usize,
    corrupt: usize,
}

impl<'a> PushReport<'a> {
    fn new(outcome: &'a PushOutcome) -> Self {
        let mut missing = 0;
        let mut corrupt = 0;
        for skip in &outcome.skipped {
            match &skip.reason {
                PushSkipReason::CacheMissing { .. } => missing += 1,
                PushSkipReason::CacheCorrupt { .. } => corrupt += 1,
            }
        }
        Self {
            outcome,
            missing,
            corrupt,
        }
    }

    fn destination_rows(&self) -> usize {
        match self.outcome.destinations.len() {
            0 | 1 => 0, // A single destination goes in the heading.
            count => count,
        }
    }

    fn summary(&self, abbreviated: bool) -> UserLine {
        let mut parts = Vec::new();
        for (count, singular, plural) in [
            (
                self.missing,
                "object missing from cache",
                "objects missing from cache",
            ),
            (
                self.corrupt,
                "corrupt cache object",
                "corrupt cache objects",
            ),
            (
                self.outcome
                    .excluded_mounts
                    .values()
                    .map(|mount| mount.entries)
                    .sum(),
                "mount-owned lock entry excluded",
                "mount-owned lock entries excluded",
            ),
        ] {
            if count > 0 {
                parts.push(UserLine::counted(count, singular, plural));
            }
        }

        let destinations = &self.outcome.destinations;
        if destinations.len() > 1 {
            parts.push(
                UserLine::compose([
                    UserLine::counted(self.outcome.total, "distinct object", "distinct objects"),
                    UserLine::authored(" across "),
                    UserLine::counted(destinations.len(), "remote", "remotes"),
                ])
                .secondary(),
            );
            if abbreviated {
                // A repeat push cannot recover how many copies this run uploaded.
                parts.push(publication_totals(destinations.values()));
            }
        } else if let Some((name, counts)) = destinations.first_key_value() {
            // Cache reasons above account for each unpublished object here.
            if counts.uploaded + counts.already_present > 0 {
                parts.push(published_counts(*counts, false));
            }
            return UserLine::compose([
                UserLine::authored("remote "),
                UserLine::identifier(name.as_str()).inline(),
                UserLine::authored(" · "),
                UserLine::join(parts, ", "),
            ]);
        } else if parts.is_empty() {
            return UserLine::authored("no objects selected");
        }
        UserLine::join(parts, ", ")
    }

    fn rows(
        &self,
        destinations: usize,
        problems: usize,
        mode: DetailMode,
    ) -> impl Iterator<Item = ListRow> + '_ {
        // If a remote must be omitted, prefer those with unpublished copies.
        let abbreviated = destinations < self.destination_rows();
        let remotes = &self.outcome.destinations;
        let publications = remotes
            .iter()
            .filter(move |(_, counts)| !abbreviated || counts.unpublished > 0)
            .chain(
                remotes
                    .iter()
                    .filter(move |(_, counts)| abbreviated && counts.unpublished == 0),
            )
            .take(destinations)
            .map(|(name, counts)| {
                ListRow::with_metadata(
                    if counts.unpublished > 0 {
                        ListStatus::Warning
                    } else {
                        ListStatus::Neutral
                    },
                    destination_label(name),
                    RowDetail::message(published_counts(*counts, true)),
                )
            });
        let issues = self
            .outcome
            .skipped
            .iter()
            .take(problems)
            .map(move |skip| push_skip_row(skip, mode));
        let exclusions = self.outcome.excluded_mounts.iter().map(|(name, mount)| {
            ListRow::with_metadata(
                ListStatus::Neutral,
                UserLine::gat_path(&mount.target),
                RowDetail::message(UserLine::compose([
                    UserLine::counted(mount.entries, "entry excluded", "entries excluded"),
                    UserLine::authored(" by mount "),
                    UserLine::identifier(name.as_str()).inline(),
                ])),
            )
        });
        publications.chain(issues).chain(exclusions)
    }
}

fn destination_label(name: &gat_core::name::RemoteName) -> UserLine {
    UserLine::compose([
        UserLine::authored("Remote "),
        UserLine::identifier(name.as_str()).inline(),
    ])
}

fn publication_totals<'a>(destinations: impl Iterator<Item = &'a PushCounts>) -> UserLine {
    let mut total = PushCounts::default();
    for counts in destinations {
        total.uploaded += counts.uploaded;
        total.already_present += counts.already_present;
        total.unpublished += counts.unpublished;
    }
    let uploaded = UserLine::counted(total.uploaded, "copy uploaded", "copies uploaded");
    let present = UserLine::counted(
        total.already_present,
        "copy already present",
        "copies already present",
    );
    let unpublished =
        UserLine::counted(total.unpublished, "copy unpublished", "copies unpublished");
    if total.unpublished == 0 {
        UserLine::join([uploaded, present, unpublished], ", ").secondary()
    } else {
        UserLine::join([uploaded, present.secondary(), unpublished], ", ")
    }
}

fn published_counts(counts: PushCounts, include_unpublished: bool) -> UserLine {
    let mut parts = Vec::new();
    if counts.uploaded > 0 {
        let uploaded = UserLine::counted(counts.uploaded, "object uploaded", "objects uploaded");
        // On a partial push keep the confirmed uploads as visible as the failures.
        parts.push(if counts.unpublished > 0 {
            uploaded
        } else {
            uploaded.secondary()
        });
    }
    if counts.already_present > 0 {
        parts.push(
            UserLine::counted(
                counts.already_present,
                "object already present",
                "objects already present",
            )
            .secondary(),
        );
    }
    if include_unpublished && counts.unpublished > 0 {
        parts.push(UserLine::counted(
            counts.unpublished,
            "object unpublished",
            "objects unpublished",
        ));
    }
    UserLine::join(parts, ", ")
}

/// Historical transfers can report several revisions under the same path.
/// The object ID identifies which copy needs attention in either layout.
fn object_id(oid: &Oid, mode: DetailMode) -> UserLine {
    if mode == DetailMode::Full {
        return UserLine::oid_value(oid);
    }
    let mut prefix = oid.to_hex();
    prefix.truncate(12);
    UserLine::oid(prefix)
}

fn push_skip_row(skip: &PushSkip, mode: DetailMode) -> ListRow {
    let (detail, oid) = match &skip.reason {
        PushSkipReason::CacheMissing { oid } => ("uncached · ", oid),
        PushSkipReason::CacheCorrupt { oid } => ("corrupt cache object · ", oid),
    };
    ListRow::with_metadata(
        ListStatus::Warning,
        UserLine::gat_path(&skip.path),
        RowDetail::message(UserLine::compose([
            UserLine::authored(detail),
            object_id(oid, mode),
        ])),
    )
}

pub(super) fn render_fetched(
    output: &mut Output<'_>,
    outcome: &gat_command::FetchOutcome,
) -> Result<(), WriteFailure> {
    ui::success_heading(
        output,
        Stream::Stderr,
        &UserLine::authored("Fetch complete"),
        &UserLine::counted(outcome.fetched, "object fetched", "objects fetched").secondary(),
    )?;
    render_scope_note(output, Stream::Stderr, outcome.scope)?;
    render_shallow_caution(output, outcome.shallow)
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
    } else if outcome.checked == 1 {
        (
            ListStatus::Warning,
            UserLine::authored("1 required copy missing"),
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
    render_shallow_caution(output, outcome.shallow)?;
    if !outcome.missing.is_empty() {
        output.section(Stream::Stdout);
        let mode = output.layout(Stream::Stdout).detail_mode();
        let project = |obj: &gat_command::MissingRemoteObject| {
            let destination = [
                UserLine::authored(if obj.requires_mount_scope {
                    "mounted · missing on "
                } else {
                    "missing on "
                }),
                UserLine::identifier(obj.remote_name.as_str()).inline(),
            ];
            let route = obj.route.as_ref().map(|route| {
                [
                    UserLine::authored(" via route "),
                    UserLine::identifier(route.as_str()).inline(),
                ]
            });
            let metadata = destination
                .into_iter()
                .chain(route.into_iter().flatten())
                .chain([UserLine::authored(" · "), object_id(&obj.oid, mode)]);
            ListRow::with_metadata(
                ListStatus::Warning,
                UserLine::gat_path(&obj.representative_path),
                RowDetail::message(UserLine::compose(metadata)),
            )
        };
        render_projected_rows(
            output,
            outcome.missing.iter(),
            Stream::Stdout,
            |obj| Some(ui::path_width(&obj.representative_path)),
            project,
        )?;
        let mut hints = vec![UserLine::compose([
            UserLine::authored(
                "Confirm the destinations before pushing. Keep any history options and any explicit ",
            ),
            UserLine::command("--remote <name>"),
            UserLine::authored("."),
        ])];
        if outcome.missing.iter().any(|obj| !obj.requires_mount_scope) {
            hints.push(UserLine::run_hint(
                "gat push",
                " from the same directory with the same selection.",
            ));
        }
        if outcome.missing.iter().any(|obj| obj.requires_mount_scope) {
            hints.push(UserLine::compose([
                UserLine::authored("For each file marked mounted, run "),
                UserLine::command("gat push --path <file>"),
                UserLine::authored(" from the repository root in place of the original selection."),
            ]));
        }
        ui::hints(output, Stream::Stdout, &hints)?;
    }
    Ok(())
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
            let mut skipped = Vec::new();
            if failed {
                skipped.push(PushSkip {
                    path: GatPath::parse_canonical("data.bin").unwrap(),
                    reason: PushSkipReason::CacheCorrupt {
                        oid: Oid::from_bytes([6; 32]),
                    },
                });
            }
            let outcome = Outcome::Pushed(PushOutcome {
                excluded_mounts: [(
                    "assets".into(),
                    gat_command::MountExclusion {
                        target: GatPath::parse_canonical("vendor").unwrap(),
                        entries: 2,
                    },
                )]
                .into(),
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
            assert_eq!(plain.contains("`gat fetch --remote <name>`"), failed);
            assert!(!plain.contains("`gat system repair cache`"));
            assert_eq!(plain.matches("hint: ").count(), usize::from(failed));
        }
    }

    #[test]
    fn push_reports_each_remote_even_for_the_same_content() {
        let outcome = PushOutcome {
            excluded_mounts: Default::default(),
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
        let styled = String::from_utf8(stderr).unwrap();
        let plain = strip_ansi(&styled);
        assert!(plain.contains("1 distinct object across 2 remotes"));
        assert!(styled.contains(&ui::dim("1 distinct object across 2 remotes")));
        assert!(styled.contains(&format!(
            "Remote `main`    {}",
            ui::dim("1 object uploaded")
        )));
        assert!(styled.contains(&format!(
            "Remote `backup`  {}",
            ui::dim("1 object already present")
        )));
        assert!(
            plain.contains("Remote `main`    1 object uploaded"),
            "{plain}"
        );
        assert!(plain.contains("Remote `backup`  1 object already present"));
    }

    #[test]
    fn incomplete_publication_keeps_confirmed_uploads_and_unpublished_objects_visible() {
        let counts = PushCounts {
            uploaded: 1,
            already_present: 2,
            unpublished: 3,
        };
        for (detail, unit, plural) in [
            (published_counts(counts, true), "object", "objects"),
            (publication_totals([&counts].into_iter()), "copy", "copies"),
        ] {
            let mut stderr = Vec::new();
            ui::paragraph(
                &mut Output::new(&mut Vec::new(), &mut stderr),
                Stream::Stderr,
                &detail,
                0,
            )
            .unwrap();
            assert_eq!(
                String::from_utf8(stderr).unwrap(),
                format!(
                    "1 {unit} uploaded, {}, 3 {plural} unpublished\n",
                    ui::dim(&format!("2 {plural} already present"))
                )
            );
        }
    }

    #[test]
    fn fetch_statistics_are_secondary_and_coverage_limits_keep_full_contrast() {
        let mut stderr = Vec::new();
        render_fetched(
            &mut Output::new(&mut Vec::new(), &mut stderr),
            &gat_command::FetchOutcome {
                scope: SelectionScope::Explicit,
                fetched: 3,
                shallow: true,
            },
        )
        .unwrap();
        let styled = String::from_utf8(stderr).unwrap();
        let (heading, notices) = styled.split_once('\n').unwrap();
        assert!(
            heading.ends_with(&ui::dim("3 objects fetched")),
            "{heading:?}"
        );
        assert!(notices.contains("Results cover selected paths only."));
        assert!(notices.contains("shallow clone"));
        assert!(!notices.contains("\x1b[2m"));
    }

    #[test]
    fn large_push_keeps_publication_results_ahead_of_skipped_paths() {
        for remotes in [2, 24] {
            let outcome = PushOutcome {
                excluded_mounts: Default::default(),
                scope: SelectionScope::Unrestricted,
                total: 25 + remotes - 1,
                destinations: (0..remotes)
                    .map(|id| {
                        let counts = if id == remotes - 1 {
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
                        reason: PushSkipReason::CacheMissing {
                            oid: Oid::from_bytes([id; 32]),
                        },
                    })
                    .collect(),
                shallow: false,
            };
            let mut stderr = Vec::new();
            let _ = gat_core::oid::test_support::take_to_hex_calls();
            render_pushed(&mut Output::new(&mut Vec::new(), &mut stderr), &outcome).unwrap();
            let plain = strip_ansi(&String::from_utf8(stderr).unwrap());
            assert!(
                plain.contains(&format!(
                    "!  Remote `remote-{:02}`  25 objects unpublished",
                    remotes - 1
                )),
                "{plain}"
            );
            assert!(
                plain.contains("Remote `remote-00`  1 object uploaded"),
                "{plain}"
            );
            assert!(plain.contains("missing-0.bin") && plain.contains("use -o"));
            let visible = plain.matches("uncached").count();
            assert_eq!(gat_core::oid::test_support::take_to_hex_calls(), visible);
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
    fn missing_revisions_of_the_same_path_have_distinct_ids() {
        let ids = [Oid::from_bytes([1; 32]), Oid::from_bytes([2; 32])];
        let outcome = PushOutcome {
            excluded_mounts: Default::default(),
            scope: SelectionScope::Unrestricted,
            total: 2,
            destinations: [(
                "origin".into(),
                PushCounts {
                    unpublished: 2,
                    ..Default::default()
                },
            )]
            .into(),
            skipped: ids
                .map(|oid| PushSkip {
                    path: GatPath::parse_canonical("model.bin").unwrap(),
                    reason: PushSkipReason::CacheMissing { oid },
                })
                .into(),
            shallow: false,
        };
        for full in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_layouts(
                OutputLayout::default(),
                OutputLayout::bounded(39).with_full_output(full),
            );
            render_pushed(&mut output, &outcome).unwrap();
            let styled = String::from_utf8(stderr).unwrap();
            let plain = strip_ansi(&styled);
            assert_eq!(plain.matches("model.bin").count(), 2);
            for id in ids {
                let hex = id.to_hex();
                let shown = if full { hex.as_str() } else { &hex[..12] };
                assert!(styled.contains(&format!("uncached · {shown}")));
                assert!(plain.contains(&hex[..12]));
                assert_eq!(plain.contains(&hex), full);
            }
        }
    }

    #[test]
    fn remote_status_flags_missing_copies_and_limits_publication_advice_to_them() {
        let mut report = RemoteStatusOutcome {
            scope: SelectionScope::Unrestricted,
            checked: 1,
            missing: vec![MissingRemoteObject {
                requires_mount_scope: true,
                oid: Oid::from_bytes([7; 32]),
                representative_path: GatPath::parse_canonical("data.bin").unwrap(),
                remote_name: "origin`one".into(),
                route: Some("route`one".into()),
            }],
            shallow: false,
        };
        for missing in [true, false] {
            if !missing {
                report.missing.clear();
            }
            let mut stdout = Vec::new();
            render_remote_status(&mut Output::new(&mut stdout, &mut Vec::new()), &report).unwrap();
            let text = strip_ansi(&String::from_utf8(stdout).unwrap());
            if missing {
                assert!(
                    text.starts_with("! Remote status: 1 required copy missing\n\n!  data.bin")
                );
                let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(words.contains("missing on \"origin`one\" via route \"route`one\""));
                assert!(words.contains("mounted · missing on"));
                assert!(words.contains("explicit `--remote <name>`"));
                assert!(words.contains("`gat push --path <file>` from the repository root"));
                assert!(words.contains("in place of the original selection"));
                assert!(!words.contains("`gat push`"));
            } else {
                assert_eq!(text, "✓ Remote status: 1 required copy present\n");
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
                    requires_mount_scope: false,
                    oid,
                    representative_path: GatPath::parse_canonical(name).unwrap(),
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
                let styled = String::from_utf8(stdout).unwrap();
                let plain = strip_ansi(&styled);
                let hex = oid.to_hex();
                let shown = if full { hex.as_str() } else { &hex[..12] };
                assert_eq!(styled.matches(shown).count(), 2, "{styled:?}");
                assert!(!styled.contains("\x1b[2m"), "{styled:?}");
                let joined = plain.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(joined.contains("2 of 2 required copies missing"));
                assert_eq!(joined.matches("`gat push`").count(), 1);
                assert!(!joined.contains("mounted"));
                for remote in ["origin", "backup"] {
                    assert!(
                        joined.contains(&format!(
                            "missing on `{remote}` via route `assets` · 999999999999"
                        )),
                        "{plain}"
                    );
                }
                assert_eq!(plain.contains(&hex), full);
            }
        }
    }

    #[test]
    fn full_reports_stop_projecting_objects_at_the_first_failed_path_write() {
        struct RejectRow;
        impl std::io::Write for RejectRow {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes
                    .windows(b"first.bin".len())
                    .any(|part| part == b"first.bin")
                {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let paths = ["first.bin", "a-much-longer-file.bin", "last.bin"];
        let missing: Vec<_> = paths
            .into_iter()
            .zip([1, 2, 3])
            .map(|(path, byte)| {
                (
                    GatPath::parse_canonical(path).unwrap(),
                    Oid::from_bytes([byte; 32]),
                )
            })
            .collect();
        let scope = SelectionScope::Unrestricted;
        let remote = Outcome::RemoteStatus(RemoteStatusOutcome {
            scope,
            checked: missing.len(),
            missing: missing
                .iter()
                .map(|(path, oid)| MissingRemoteObject {
                    requires_mount_scope: false,
                    representative_path: path.clone(),
                    oid: *oid,
                    remote_name: "origin".into(),
                    route: None,
                })
                .collect(),
            shallow: false,
        });
        let push = Outcome::Pushed(PushOutcome {
            excluded_mounts: Default::default(),
            scope,
            total: missing.len(),
            destinations: [(
                "origin".into(),
                PushCounts {
                    unpublished: missing.len(),
                    ..Default::default()
                },
            )]
            .into(),
            skipped: missing
                .iter()
                .map(|(path, oid)| PushSkip {
                    path: path.clone(),
                    reason: PushSkipReason::CacheMissing { oid: *oid },
                })
                .collect(),
            shallow: false,
        });
        let sync = Outcome::Synced(gat_command::SyncOutcome {
            scope,
            outcome: gat_engine::SyncOutcome {
                missing,
                ..Default::default()
            },
            fetched: 0,
            repaired: 0,
            repair_failures: Vec::new(),
            reshaped: None,
            shallow: false,
        });
        for (outcome, stream) in [
            (remote, Stream::Stdout),
            (sync, Stream::Stderr),
            (push, Stream::Stderr),
        ] {
            let _ = gat_core::oid::test_support::take_to_hex_calls();
            let (mut stdout, mut stderr) = (RejectRow, RejectRow);
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(true);
            let error = super::super::render(&mut output, outcome).unwrap_err();
            assert_eq!(error.stream, stream);
            assert_eq!(gat_core::oid::test_support::take_to_hex_calls(), 1);
        }
    }

    /// Both streams of an interactive run share one terminal.
    #[derive(Clone, Default)]
    struct SharedScreen(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl std::io::Write for SharedScreen {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.borrow_mut().write(bytes)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn remote_status_states_an_incomplete_selection_before_its_rows() {
        let screen = SharedScreen::default();
        render_remote_status(
            &mut Output::new(&mut screen.clone(), &mut screen.clone()),
            &RemoteStatusOutcome {
                scope: SelectionScope::Explicit,
                checked: 1,
                missing: vec![MissingRemoteObject {
                    requires_mount_scope: false,
                    oid: Oid::from_bytes([7; 32]),
                    representative_path: GatPath::parse_canonical("data.bin").unwrap(),
                    remote_name: "origin".into(),
                    route: None,
                }],
                shallow: true,
            },
        )
        .unwrap();
        let text = strip_ansi(&String::from_utf8(screen.0.take()).unwrap());
        let position = |needle| text.find(needle).unwrap();
        assert!(
            position("selected paths only") < position("shallow clone")
                && position("shallow clone") < position("data.bin"),
            "{text}"
        );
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
