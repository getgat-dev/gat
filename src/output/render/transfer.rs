//! Remote transfer reports: `push`, `fetch` and `status --remote`.

use super::{
    count_line, render_message, render_scope_note, render_shallow_caution, selection_scope_note,
};
use crate::output::list::{render_projected_rows, render_selected_rows};
use crate::output::rows;
use crate::output::rows::RowDetail;
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;

pub(super) fn render_pushed(
    output: &mut Output<'_>,
    outcome: &gat_command::PushOutcome,
) -> Result<(), WriteFailure> {
    let scope = outcome.scope;
    let mut mounts = std::collections::BTreeMap::new();
    let mut missing = 0usize;
    let mut corrupt = 0usize;
    for skip in &outcome.skipped {
        match &skip.reason {
            gat_command::PushSkipReason::MountOwned {
                owner_name,
                owner_target,
            } => *mounts.entry((owner_name, owner_target)).or_insert(0usize) += 1,
            gat_command::PushSkipReason::CacheMissing => missing += 1,
            gat_command::PushSkipReason::CacheCorrupt => corrupt += 1,
        }
    }
    let cache_skips = missing + corrupt;
    if cache_skips > 0 {
        let selection = output
            .layout(Stream::Stderr)
            .budget(cache_skips)
            .take(cache_skips);
        render_selected_rows(
            output,
            outcome.skipped.iter().filter_map(push_skip_row),
            Stream::Stderr,
            selection,
        )?;
        ui::section(output, Stream::Stderr)?;
    }
    let completion = UserLine::authored(if scope == gat_command::SelectionScope::Unrestricted {
        "Push complete"
    } else {
        "Push finished for the selected paths"
    });
    let message = if outcome.total == 0 && outcome.skipped.is_empty() {
        rows::Message::authored(
            rows::MessageKind::Success,
            if scope == gat_command::SelectionScope::Unrestricted {
                "0 items to push."
            } else {
                "0 items to push in the selected paths."
            },
        )
    } else if outcome.skipped.is_empty() {
        rows::Message::new(
            rows::MessageKind::Success,
            UserLine::compose([completion, UserLine::authored(".")]),
        )
    } else {
        rows::Message::new(
            rows::MessageKind::Caution,
            UserLine::compose([
                completion,
                UserLine::authored(" ("),
                UserLine::counted(outcome.skipped.len(), "item", "items"),
                UserLine::authored(" skipped)."),
            ]),
        )
    };
    render_message(output, &message)?;
    let mut hints: Vec<_> = mounts
        .into_iter()
        .map(|((name, target), count)| {
            UserLine::compose([
                UserLine::counted(count, "path", "paths"),
                UserLine::authored(" owned by mount '"),
                UserLine::identifier(name.as_str()),
                UserLine::authored("' at target '"),
                UserLine::gat_path(target),
                UserLine::authored("'"),
            ])
        })
        .collect();
    if missing > 0 {
        hints.push(UserLine::compose([
            UserLine::authored("Objects not in cache; run "),
            UserLine::authored("`gat add`").unbroken(),
            UserLine::authored(" or "),
            UserLine::authored("`gat fetch`").unbroken(),
            UserLine::authored(" (fetch the selected history first for a historical object)."),
        ]));
    }
    if corrupt > 0 {
        hints.push(UserLine::authored(
            "Cached objects are corrupt; re-add or re-fetch them before pushing.",
        ));
    }
    hints.extend(selection_scope_note(scope));
    ui::hints(output, Stream::Stderr, &hints)?;
    render_shallow_caution(output, outcome.shallow)?;
    Ok(())
}

fn push_skip_row(skip: &gat_command::PushSkip) -> Option<rows::ListRow> {
    let detail = match &skip.reason {
        gat_command::PushSkipReason::MountOwned { .. } => return None,
        gat_command::PushSkipReason::CacheMissing => RowDetail::authored(
            "not in cache; run `gat add` or `gat fetch` (fetch the selected history first for \
             a historical object)",
        )
        .with_annotation("uncached"),
        gat_command::PushSkipReason::CacheCorrupt => {
            RowDetail::authored("cached object corrupt; re-add or re-fetch it before pushing")
                .with_annotation("corrupt")
        }
    };
    Some(rows::ListRow::with_metadata(
        rows::ListStatus::Skipped,
        UserLine::gat_path(&skip.path),
        detail,
    ))
}

pub(super) fn render_fetched(
    output: &mut Output<'_>,
    scope: gat_command::SelectionScope,
    count: usize,
    shallow: bool,
) -> Result<(), WriteFailure> {
    let summary = if count == 0 {
        UserLine::authored("no changes")
    } else {
        count_line(count, " fetched")
    };
    ui::success(
        output,
        &UserLine::compose([
            UserLine::authored("Fetch complete ("),
            summary,
            UserLine::authored(")"),
        ]),
    )?;
    render_shallow_caution(output, shallow)?;
    render_scope_note(output, Stream::Stderr, scope)
}

pub(super) fn render_remote_status(
    output: &mut Output<'_>,
    outcome: &gat_command::RemoteStatusOutcome,
) -> Result<(), WriteFailure> {
    if outcome.missing.is_empty() {
        ui::success_heading(
            output,
            Stream::Stdout,
            &UserLine::authored("Remote status"),
            &UserLine::compose([
                UserLine::authored("up to date ("),
                UserLine::counted(outcome.checked, "object", "objects"),
                UserLine::authored(" checked)"),
            ]),
        )?;
        render_shallow_caution(output, outcome.shallow)?;
        return render_scope_note(output, Stream::Stdout, outcome.scope);
    }
    ui::action_heading(
        output,
        Stream::Stdout,
        &UserLine::authored("Remote status"),
        &UserLine::compose([
            UserLine::count(outcome.missing.len()),
            UserLine::authored(" of "),
            UserLine::counted(outcome.checked, "object", "objects"),
            UserLine::authored(" missing"),
        ]),
    )?;
    ui::section(output, Stream::Stdout)?;
    render_projected_rows(output, outcome.missing.iter(), Stream::Stdout, |obj| {
        let mut metadata = vec![
            UserLine::oid_value(&obj.object.oid),
            UserLine::authored(" (remote `"),
            UserLine::identifier(obj.remote_name.as_str()),
        ];
        if let Some(route) = &obj.route {
            metadata.extend([
                UserLine::authored("` via route `"),
                UserLine::identifier(route.as_str()),
            ]);
        }
        metadata.push(UserLine::authored("`)"));
        rows::ListRow::with_metadata(
            rows::ListStatus::Skipped,
            UserLine::gat_path(&obj.object.representative_path),
            RowDetail::message(UserLine::compose(metadata)),
        )
    })?;
    render_scope_note(output, Stream::Stdout, outcome.scope)?;
    ui::section(output, Stream::Stdout)?;
    ui::list_footer(
        output,
        Stream::Stdout,
        &UserLine::compose([
            UserLine::counted(outcome.missing.len(), "object", "objects"),
            UserLine::authored(" missing"),
        ]),
    )?;
    render_shallow_caution(output, outcome.shallow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Outcome;
    use crate::output::render::render;
    use gat_core::lexical_path::GatPath;

    #[test]
    fn push_summarizes_mount_owned_skips_without_hiding_cache_problems() {
        use gat_command::{PushOutcome, PushSkip, PushSkipReason};
        for (include_cache_problem, total) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
            let mut skipped: Vec<_> = ["vendor/a.bin", "vendor/b.bin"]
                .into_iter()
                .map(|path| PushSkip {
                    path: GatPath::parse_canonical(path).unwrap(),
                    reason: PushSkipReason::MountOwned {
                        owner_name: "vendor".into(),
                        owner_target: GatPath::parse_canonical("vendor").unwrap(),
                    },
                })
                .collect();
            skipped.push(PushSkip {
                path: GatPath::parse_canonical("data assets/image.bin").unwrap(),
                reason: PushSkipReason::MountOwned {
                    owner_name: "assets".into(),
                    owner_target: GatPath::parse_canonical("data assets").unwrap(),
                },
            });
            if include_cache_problem {
                skipped.push(PushSkip {
                    path: GatPath::parse_canonical("data.bin").unwrap(),
                    reason: PushSkipReason::CacheMissing,
                });
            }
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            render(
                &mut Output::new(&mut stdout, &mut stderr),
                Outcome::Pushed(PushOutcome {
                    scope: gat_command::SelectionScope::Unrestricted,
                    total,
                    skipped,
                    shallow: false,
                }),
            )
            .unwrap();
            assert!(stdout.is_empty());
            let styled = String::from_utf8(stderr).unwrap();
            let plain = crate::output::strip_ansi(&styled);
            assert!(!plain.contains("vendor/a.bin"));
            assert!(!plain.contains("vendor/b.bin"));
            assert_eq!(
                plain.matches("hint:").count(),
                2 + usize::from(include_cache_problem)
            );
            assert!(styled.contains(&ui::list_hint_text(
                &UserLine::authored("2 paths owned by mount 'vendor' at target 'vendor'"),
                100
            )));
            assert!(plain.contains(&format!(
                "! Push complete ({} items skipped).\n\nhint: 1 path owned by mount 'assets' at target 'data assets'\nhint: 2 paths owned by mount 'vendor' at target 'vendor'\n",
                if include_cache_problem { 4 } else { 3 }
            )));
            if include_cache_problem {
                assert!(plain.contains("\n\n! Push complete"));
            } else {
                assert!(plain.starts_with("! Push complete"));
            }
            assert_eq!(plain.contains("data.bin"), include_cache_problem);
            assert_eq!(
                plain.contains("not in cache; run `gat add`"),
                include_cache_problem
            );
        }
    }
}
