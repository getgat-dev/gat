//! Named configuration resources (selections, remotes, mounts, routes): lists,
//! detail blocks, and change confirmations sharing one report shape.

use super::count_line;
use crate::output::list::render_selected_rows;
use crate::output::rows;
use crate::output::rows::RowDetail;
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;

pub(super) fn resource_heading(
    output: &mut Output<'_>,
    label: &'static str,
    value: UserLine,
) -> Result<(), WriteFailure> {
    ui::success_heading(output, Stream::Stdout, &UserLine::authored(label), &value)
}

fn resource_details(
    output: &mut Output<'_>,
    label: &'static str,
    value: UserLine,
    fields: &[(UserLine, UserLine)],
    chosen_in: Option<gat_core::config::ConfigScope>,
    defined_in: Option<gat_core::config::ConfigScope>,
) -> Result<(), WriteFailure> {
    resource_heading(output, label, value)?;
    let mut scopes = Vec::new();
    for (label, scope) in [("Chosen in: ", chosen_in), ("Defined in: ", defined_in)] {
        if let Some(scope) = scope {
            if !scopes.is_empty() {
                scopes.push(UserLine::authored(" · "));
            }
            scopes.extend([UserLine::authored(label), scope_line(scope)]);
        }
    }
    if !scopes.is_empty() {
        ui::paragraph(
            output,
            Stream::Stdout,
            &UserLine::compose(scopes),
            2,
            ui::Emphasis::Muted,
        )?;
    }
    if !fields.is_empty() {
        ui::section(output, Stream::Stdout)?;
        ui::fields(output, Stream::Stdout, fields)?;
    }
    Ok(())
}

fn resource_list(
    output: &mut Output<'_>,
    label: &'static str,
    empty_command: &'static str,
    rows: impl ExactSizeIterator<Item = rows::ListRow>,
    fallback: Option<rows::ListRow>,
) -> Result<(), WriteFailure> {
    let configured = rows.len();
    let total = configured + usize::from(fallback.is_some());
    resource_heading(
        output,
        label,
        if configured == 0 {
            UserLine::authored("none configured")
        } else {
            count_line(configured, " configured")
        },
    )?;
    if total > 0 {
        ui::section(output, Stream::Stdout)?;
        let selection = output.layout(Stream::Stdout).budget(total).take(total);
        render_selected_rows(output, rows.chain(fallback), Stream::Stdout, selection)?;
    }
    if configured == 0 {
        ui::section(output, Stream::Stdout)?;
        ui::list_hint(
            output,
            Stream::Stdout,
            &UserLine::compose([
                UserLine::authored("Run `"),
                UserLine::authored(empty_command).unbroken(),
                UserLine::authored("`"),
            ]),
        )?;
    }
    Ok(())
}

fn resource_label(name: &str, is_default: bool) -> UserLine {
    UserLine::compose([
        UserLine::identifier(name),
        UserLine::authored(if is_default { " (default)" } else { "" }),
    ])
}

pub(super) fn scope_line(scope: gat_core::config::ConfigScope) -> UserLine {
    UserLine::authored(match scope {
        gat_core::config::ConfigScope::Global => "global",
        gat_core::config::ConfigScope::Project => "project",
        gat_core::config::ConfigScope::Local => "local",
    })
}

fn resource_confirmation(
    output: &mut Output<'_>,
    label: &'static str,
    value: UserLine,
) -> Result<(), WriteFailure> {
    ui::success(
        output,
        &UserLine::compose([UserLine::authored(label), value]),
    )
}

/// Confirm a removal; `revealed` names the scope whose definition of the same
/// name now takes effect.
fn render_removal(
    output: &mut Output<'_>,
    label: &'static str,
    name: &str,
    revealed: Option<gat_core::config::ConfigScope>,
) -> Result<(), WriteFailure> {
    resource_confirmation(output, label, UserLine::identifier(name))?;
    if let Some(scope) = revealed {
        ui::action(
            output,
            &UserLine::compose([
                UserLine::authored("Revealed definition in: "),
                scope_line(scope),
            ]),
        )?;
    }
    Ok(())
}

fn selection_fields(record: &gat_command::SelectionRecord) -> Vec<(UserLine, UserLine)> {
    let mut fields = vec![
        (
            UserLine::authored("Default"),
            UserLine::authored(if record.is_default { "yes" } else { "no" }),
        ),
        (
            UserLine::authored("Path"),
            UserLine::gat_subpath(&record.definition.path),
        ),
    ];
    if record.definition.is_unrestricted() {
        fields.push((
            UserLine::authored("Matches"),
            UserLine::authored("All tracked paths"),
        ));
    }
    for (label, patterns) in [
        ("Include", &record.definition.include),
        ("Exclude", &record.definition.exclude),
    ] {
        for pattern in patterns {
            fields.push((
                UserLine::authored(label),
                UserLine::identifier(pattern.as_str()),
            ));
        }
    }
    fields
}

pub(super) fn render_selection(
    output: &mut Output<'_>,
    outcome: &gat_command::SelectionOutcome,
) -> Result<(), WriteFailure> {
    use gat_command::SelectionOutcome as O;
    match outcome {
        O::List(records) => {
            let rows = records.iter().map(|record| {
                rows::ListRow::with_metadata(
                    rows::ListStatus::Success,
                    resource_label(record.name.as_str(), record.is_default),
                    RowDetail::message(if record.definition.is_unrestricted() {
                        UserLine::authored("All tracked paths")
                    } else {
                        UserLine::gat_subpath(&record.definition.path)
                    }),
                )
            });
            resource_list(
                output,
                "Selections",
                "gat selection add <name> --path <path>",
                rows,
                None,
            )?;
        }
        O::Show(record) => resource_details(
            output,
            "Selection",
            UserLine::identifier(record.name.as_str()),
            &selection_fields(record),
            None,
            Some(record.scope),
        )?,
        O::Saved { name, unrestricted } => resource_confirmation(
            output,
            "Saved selection: ",
            UserLine::compose([
                UserLine::identifier(name.as_str()),
                UserLine::authored(if *unrestricted {
                    " (all tracked paths)"
                } else {
                    ""
                }),
            ]),
        )?,
        O::Removed { name, revealed } => {
            render_removal(output, "Removed selection: ", name.as_str(), *revealed)?;
        }
        O::Default(default) => {
            let record = default.as_ref().map(|default| &default.record);
            resource_details(
                output,
                "Default selection",
                record.as_ref().map_or_else(
                    || UserLine::authored("none (whole repository)"),
                    |record| UserLine::identifier(record.name.as_str()),
                ),
                &record.map(selection_fields).unwrap_or_default(),
                default.as_ref().map(|default| default.chosen_in),
                record.map(|record| record.scope),
            )?;
        }
    }
    Ok(())
}

pub(super) fn render_remote(
    output: &mut Output<'_>,
    outcome: &gat_command::RemoteOutcome,
) -> Result<(), WriteFailure> {
    match outcome {
        gat_command::RemoteOutcome::Default(default) => {
            resource_details(
                output,
                "Default remote",
                default.as_ref().map_or_else(
                    || UserLine::authored("none"),
                    |default| UserLine::identifier(default.name.as_str()),
                ),
                &[],
                default.as_ref().map(|default| default.chosen_in),
                default.as_ref().and_then(|default| default.defined_in),
            )?;
        }
        gat_command::RemoteOutcome::Show { record, scope } => {
            let url = crate::redaction::render_remote_template(&record.url);
            let fields = vec![
                ("URL".into(), UserLine::redacted_url(&url)),
                (
                    "Default".into(),
                    UserLine::authored(if record.is_default { "yes" } else { "no" }),
                ),
            ];
            resource_details(
                output,
                "Remote",
                UserLine::identifier(record.name.as_str()),
                &fields,
                None,
                Some(*scope),
            )?;
        }
        gat_command::RemoteOutcome::List(records) => {
            let rows = records.iter().map(|record| {
                let display_url = crate::redaction::render_remote_template(&record.url);
                rows::ListRow::with_metadata(
                    rows::ListStatus::Success,
                    resource_label(record.name.as_str(), record.is_default),
                    RowDetail::message(UserLine::redacted_url(&display_url)),
                )
            });
            resource_list(output, "Remotes", "gat remote add <name> <url>", rows, None)?;
        }
        gat_command::RemoteOutcome::Added { name, url }
        | gat_command::RemoteOutcome::Updated { name, url } => {
            let display_url = crate::redaction::render_remote_template(url);
            ui::success(
                output,
                &UserLine::compose([
                    UserLine::authored("Remote `"),
                    UserLine::identifier(name.as_str()),
                    UserLine::authored(
                        if matches!(outcome, gat_command::RemoteOutcome::Added { .. }) {
                            "` added: "
                        } else {
                            "` updated: "
                        },
                    ),
                    UserLine::redacted_url(&display_url),
                ]),
            )?;
        }
        gat_command::RemoteOutcome::Removed { name, revealed } => {
            render_removal(output, "Removed remote: ", name.as_str(), *revealed)?;
        }
    }
    Ok(())
}

pub(super) fn render_mount(
    output: &mut Output<'_>,
    outcome: &gat_command::MountOutcome,
) -> Result<(), WriteFailure> {
    match outcome {
        gat_command::MountOutcome::List(records) => {
            let rows = records.iter().map(|record| {
                let mut parts = vec![
                    UserLine::gat_path(&record.target),
                    UserLine::authored(" ← "),
                    UserLine::redacted_url(&crate::redaction::RedactedUrl::render(
                        record.location.as_location_str(),
                    )),
                ];
                if let Some(rev) = &record.revision {
                    parts.push(UserLine::authored(" @ "));
                    parts.push(UserLine::identifier(rev.as_str()));
                }
                rows::ListRow::with_metadata(
                    rows::ListStatus::Success,
                    UserLine::identifier(record.name.as_str()),
                    RowDetail::message(UserLine::compose(parts)),
                )
            });
            resource_list(
                output,
                "Mounts",
                "gat mount add <name> <url> <target>",
                rows,
                None,
            )?;
        }
        gat_command::MountOutcome::Added {
            name,
            target,
            entries,
            route,
        } => {
            ui::success(
                output,
                &UserLine::compose([
                    UserLine::authored("Mount `"),
                    UserLine::identifier(name.as_str()),
                    UserLine::authored("` added, owning `"),
                    UserLine::gat_path(target),
                    UserLine::authored("` with "),
                    UserLine::counted(*entries, "tracked file", "tracked files"),
                    UserLine::authored("."),
                ]),
            )?;
            if let Some(route) = route {
                render_mount_route_bootstrap(output, route)?;
            }
        }
        gat_command::MountOutcome::Updated {
            name,
            target,
            removed,
            added,
            route,
        } => {
            ui::success(
                output,
                &UserLine::compose([
                    UserLine::authored("Mount `"),
                    UserLine::identifier(name.as_str()),
                    UserLine::authored("` updated, owning `"),
                    UserLine::gat_path(target),
                    UserLine::authored("` ("),
                    UserLine::counted(*removed, "tracked file", "tracked files"),
                    UserLine::authored(" removed, "),
                    UserLine::counted(*added, "tracked file", "tracked files"),
                    UserLine::authored(" written)."),
                ]),
            )?;
            if let Some(route) = route {
                render_mount_route_bootstrap(output, route)?;
            }
        }
        gat_command::MountOutcome::Show(details) => render_mount_details(output, details)?,
        gat_command::MountOutcome::Removed {
            name,
            target,
            owned_rows,
            detach_only,
            route_remaining,
        } => {
            let message = if *detach_only {
                UserLine::compose([
                    UserLine::authored("Removed mount `"),
                    UserLine::identifier(name.as_str()),
                    UserLine::authored("`; retained "),
                    UserLine::counted(*owned_rows, "owned tracked path", "owned tracked paths"),
                    UserLine::authored(" under `"),
                    UserLine::gat_path(target),
                    UserLine::authored("` as root-owned where not claimed by another mount."),
                ])
            } else {
                UserLine::compose([
                    UserLine::authored("Removed mount `"),
                    UserLine::identifier(name.as_str()),
                    UserLine::authored("` and "),
                    UserLine::counted(*owned_rows, "owned tracked path", "owned tracked paths"),
                    UserLine::authored(" under `"),
                    UserLine::gat_path(target),
                    UserLine::authored("`."),
                ])
            };
            ui::success(output, &message)?;
            if let Some(name) = route_remaining {
                ui::action(
                    output,
                    &UserLine::compose([
                        UserLine::authored("Route `"),
                        UserLine::identifier(name.as_str()),
                        UserLine::authored("` still configured at `"),
                        UserLine::gat_path(target),
                        UserLine::authored("`; run `"),
                        UserLine::compose([
                            UserLine::authored("gat route remove "),
                            UserLine::identifier(name.as_str()),
                        ])
                        .unbroken(),
                        UserLine::authored("` to remove it separately."),
                    ]),
                )?;
            }
        }
    }
    Ok(())
}

/// Reports a `routes:` entry `gat mount add`/`update` bootstrapped at a
/// mount's target, below the primary success message: the remote it now
/// routes to and, if it replaced a different existing route, what changed.
fn render_mount_route_bootstrap(
    output: &mut Output<'_>,
    route: &gat_command::MountRouteBootstrap,
) -> Result<(), WriteFailure> {
    let verb = match route.previous {
        Some(_) => "` updated: `",
        None => "` added: `",
    };
    ui::success(
        output,
        &route_change_line(
            verb,
            &route.name,
            &route.path,
            &route.remote,
            route.previous.as_ref(),
        ),
    )
}

/// Confirms a saved route (`verb` is the added/updated phrase), noting the
/// remote an update replaced when it is known.
fn route_change_line(
    verb: &'static str,
    name: &gat_core::name::RouteName,
    path: &gat_core::lexical_path::GatPath,
    remote: &gat_core::name::RemoteName,
    previous: Option<&gat_core::name::RemoteName>,
) -> UserLine {
    let mut parts = vec![
        UserLine::authored("Route `"),
        UserLine::identifier(name.as_str()),
        UserLine::authored(verb),
        UserLine::gat_path(path),
        UserLine::authored("` → `"),
        UserLine::identifier(remote.as_str()),
    ];
    if let Some(previous) = previous {
        parts.extend([
            UserLine::authored("` (was `"),
            UserLine::identifier(previous.as_str()),
            UserLine::authored("`)."),
        ]);
    } else {
        parts.push(UserLine::authored("`."));
    }
    UserLine::compose(parts)
}

/// Renders `gat mount show <NAME>`: the mount's upstream/target/selection
/// facts plus derived storage-route and scope information, as a labeled
/// key/value block under a success heading.
fn render_mount_details(
    output: &mut Output<'_>,
    details: &gat_command::MountDetails,
) -> Result<(), WriteFailure> {
    // Display the effective named route explicitly
    // (name, matched path, remote), clearly distinguishing repository-
    // default fallback from a configured route.
    let route = match &details.route {
        Some(matched) => UserLine::compose([
            UserLine::authored("`"),
            UserLine::identifier(matched.name.as_str()),
            UserLine::authored("` ("),
            UserLine::gat_path(&matched.path),
            UserLine::authored(") → "),
            UserLine::identifier(matched.remote.as_str()),
        ]),
        None => match &details.default_remote {
            Some(remote) => UserLine::compose([
                UserLine::authored("(default remote → "),
                UserLine::identifier(remote.as_str()),
                UserLine::authored(")"),
            ]),
            None => UserLine::authored("(no remote configured)"),
        },
    };
    let mut fields: Vec<(UserLine, UserLine)> = vec![
        (
            "URL".into(),
            UserLine::redacted_url(&crate::redaction::RedactedUrl::render(
                details.location.as_location_str(),
            )),
        ),
        ("Path".into(), UserLine::gat_subpath(&details.path)),
        ("Target".into(), UserLine::gat_path(&details.target)),
        (
            "Revision".into(),
            match &details.revision {
                Some(rev) => UserLine::identifier(rev.as_str()),
                None => UserLine::authored("(default branch)"),
            },
        ),
        (
            "Locked revision".into(),
            match &details.revision_lock {
                Some(rev_lock) => UserLine::oid(&rev_lock.to_string()),
                None => UserLine::authored("(unset)"),
            },
        ),
        (
            "Tracked files".into(),
            UserLine::count(details.tracked_rows),
        ),
        ("Route".into(), route),
    ];
    for (label, patterns) in [("Include", &details.include), ("Exclude", &details.exclude)] {
        for pattern in patterns {
            fields.push((
                UserLine::authored(label),
                UserLine::identifier(pattern.as_str()),
            ));
        }
    }
    resource_details(
        output,
        "Mount",
        UserLine::identifier(details.name.as_str()),
        &fields,
        None,
        Some(details.scope),
    )
}

pub(super) fn render_route(
    output: &mut Output<'_>,
    outcome: &gat_command::RouteOutcome,
) -> Result<(), WriteFailure> {
    match outcome {
        gat_command::RouteOutcome::List {
            routes,
            default_remote,
        } => {
            let rows = routes.iter().map(|route| {
                rows::ListRow::with_metadata(
                    rows::ListStatus::Success,
                    UserLine::identifier(route.name.as_str()),
                    RowDetail::message(UserLine::compose([
                        UserLine::gat_path(&route.path),
                        UserLine::authored(" → "),
                        UserLine::identifier(route.remote.as_str()),
                    ])),
                )
            });
            let default_label = match default_remote {
                gat_command::DefaultRemoteRoute::Configured { remote } => UserLine::compose([
                    UserLine::identifier(remote.as_str()),
                    UserLine::authored(" (default)"),
                ]),
                gat_command::DefaultRemoteRoute::Missing => {
                    UserLine::authored("(no default remote configured)")
                }
            };
            let fallback = rows::ListRow::with_metadata(
                if matches!(default_remote, gat_command::DefaultRemoteRoute::Missing) {
                    rows::ListStatus::Skipped
                } else {
                    rows::ListStatus::Success
                },
                UserLine::authored("*"),
                RowDetail::message(default_label),
            );
            resource_list(
                output,
                "Routes",
                "gat route add <name> <remote> <path>",
                rows,
                Some(fallback),
            )?;
        }
        gat_command::RouteOutcome::Added { name, path, remote } => ui::success(
            output,
            &route_change_line("` added: `", name, path, remote, None),
        )?,
        gat_command::RouteOutcome::Updated { name, path, remote } => ui::success(
            output,
            &route_change_line("` updated: `", name, path, remote, None),
        )?,
        gat_command::RouteOutcome::Removed { name, revealed } => {
            render_removal(output, "Removed route: ", name.as_str(), *revealed)?;
        }
        gat_command::RouteOutcome::Show(details) => render_route_details(output, details)?,
    }
    Ok(())
}

/// Renders `gat route show <NAME>`: the route's path/remote/scope facts
/// as a labeled key/value block under a success heading (same shape as
/// `render_mount_details`).
fn render_route_details(
    output: &mut Output<'_>,
    details: &gat_command::RouteDetails,
) -> Result<(), WriteFailure> {
    let fields = vec![
        ("Path".into(), UserLine::gat_path(&details.path)),
        (
            "Remote".into(),
            UserLine::identifier(details.remote.as_str()),
        ),
    ];
    resource_details(
        output,
        "Route",
        UserLine::identifier(details.name.as_str()),
        &fields,
        None,
        Some(details.scope),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Outcome;
    use crate::output::render::render;
    use gat_core::config::ConfigScope;
    use gat_core::lexical_path::{GatPath, GatSubpath};

    #[test]
    fn remote_list_uses_stdout_width_and_keeps_redaction_in_full_output() {
        use gat_command::{RemoteOutcome, RemoteRecord};
        use gat_core::endpoint::RemoteUrlTemplate;
        use unicode_width::UnicodeWidthStr;

        let url = format!(
            "s3://bucket/{}?secret_access_key=NEVER_DISPLAY",
            "segment/".repeat(16)
        );
        for width in [20, 39, 40, 80, 120, 200] {
            for full in [false, true] {
                let mut stdout = Vec::new();
                let mut stderr = Vec::new();
                let mut output = Output::new(&mut stdout, &mut stderr);
                output.set_layouts(
                    crate::output::OutputLayout::bounded(width).with_full_output(full),
                    crate::output::OutputLayout::bounded(20),
                );
                render(
                    &mut output,
                    Outcome::Remote(RemoteOutcome::List(vec![RemoteRecord {
                        name: "origin".into(),
                        url: RemoteUrlTemplate::from_string(url.clone()),
                        is_default: true,
                    }])),
                )
                .unwrap();
                let styled = String::from_utf8(stdout).unwrap();
                let text = crate::output::strip_ansi(&styled);
                assert!(!text.contains("NEVER_DISPLAY"));
                let row = text
                    .lines()
                    .find(|line| line.starts_with("✓  origin"))
                    .unwrap();
                assert!(row.starts_with("✓  origin (default)"));
                if full || width == 200 {
                    assert!(row.contains(&"segment/".repeat(16)));
                } else if width < 40 {
                    assert_eq!(row, "✓  origin (default)");
                } else {
                    assert_eq!(row.width(), width);
                    assert!(row.ends_with("..."));
                }
                assert!(stderr.is_empty());
            }
        }
    }

    #[test]
    fn selection_default_marker_is_visible_when_details_are_hidden() {
        for width in [20, 39, 40, 100] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_layouts(
                crate::output::OutputLayout::bounded(width),
                crate::output::OutputLayout::default(),
            );
            render(
                &mut output,
                Outcome::Selection(gat_command::SelectionOutcome::List(vec![
                    gat_command::SelectionRecord {
                        name: "all".into(),
                        definition: Default::default(),
                        scope: gat_core::config::ConfigScope::Project,
                        is_default: true,
                    },
                ])),
            )
            .unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            let text = crate::output::strip_ansi(&styled);
            let row = text
                .lines()
                .find(|line| line.starts_with("✓  all"))
                .unwrap();
            assert!(row.starts_with("✓  all (default)"));
            assert_eq!(row.contains("All tracked paths"), width >= 40);
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn empty_resource_guidance_keeps_the_command_together_at_narrow_widths() {
        let mut bytes = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut bytes, &mut stderr);
        output.set_layouts(
            crate::output::OutputLayout::bounded(40),
            crate::output::OutputLayout::default(),
        );
        resource_list(
            &mut output,
            "Routes",
            "gat route add <name> <remote> <path>",
            std::iter::empty(),
            None,
        )
        .unwrap();
        let rendered = crate::output::strip_ansi(&String::from_utf8(bytes).unwrap());
        assert!(rendered.contains("`gat route add <name> <remote> <path>`"));
    }

    #[test]
    fn scope_metadata_is_one_dim_line_and_omits_absent_scopes() {
        use gat_core::config::ConfigScope::{Local, Project};
        for (chosen, defined, expected) in [
            (
                Some(Local),
                Some(Project),
                "Chosen in: local · Defined in: project",
            ),
            (None, Some(Project), "Defined in: project"),
            (Some(Local), None, "Chosen in: local"),
            (None, None, ""),
        ] {
            let mut stdout = Vec::new();
            resource_details(
                &mut Output::new(&mut stdout, &mut Vec::new()),
                "Default selection",
                UserLine::authored("runtime"),
                &[],
                chosen,
                defined,
            )
            .unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            let lines: Vec<_> = styled.lines().collect();
            if expected.is_empty() {
                assert_eq!(lines.len(), 1);
            } else {
                assert_eq!(lines.len(), 2);
                assert_eq!(lines[1], ui::dim(&format!("  {expected}")));
            }
        }
    }

    #[test]
    fn empty_resource_hint_follows_fallback_rows_and_configured_lists_omit_it() {
        let rows = [rows::ListRow::with_metadata(
            rows::ListStatus::Skipped,
            UserLine::authored("*"),
            RowDetail::authored("no default remote"),
        )];
        for configured in [0, 1] {
            let mut stdout = Vec::new();
            resource_list(
                &mut Output::new(&mut stdout, &mut Vec::new()),
                "Routes",
                "gat route add <name> <remote> <path>",
                rows.iter().take(configured).cloned(),
                Some(rows[0].clone()),
            )
            .unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            if configured == 0 {
                assert!(styled.contains("\x1b[2mhint: Run"));
                assert_eq!(
                    crate::output::strip_ansi(&styled),
                    "✓ Routes: none configured\n\n.  *  no default remote\n\nhint: Run `gat route add <name> <remote> <path>`\n"
                );
            } else {
                assert!(!styled.contains("hint:"));
            }
        }
    }

    #[test]
    fn resource_lists_project_only_visible_rows() {
        for (full, expected) in [(false, 19), (true, 25)] {
            let mut projected = 0;
            let rows = (0..25).map(|index| {
                projected += 1;
                rows::ListRow::new(
                    rows::ListStatus::Success,
                    UserLine::number(i64::from(index)),
                )
            });
            let fallback = rows::ListRow::new(rows::ListStatus::Skipped, UserLine::authored("*"));
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            resource_list(&mut output, "Routes", "gat route add", rows, Some(fallback)).unwrap();
            assert_eq!(projected, expected);
            let rendered = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
            assert!(rendered.contains("25 configured"));
            assert_eq!(rendered.contains("(... 7 more rows)"), !full);
            assert_eq!(rendered.contains(".  *"), full);
        }
    }

    #[test]
    fn mount_and_route_details_share_fields_and_preserve_individual_patterns() {
        let mount = gat_command::MountDetails {
            name: "assets".into(),
            location: gat_core::git_location::GitLocationSpec::from_string("source repo".into()),
            path: GatSubpath::Root,
            target: GatPath::parse_canonical("data files").unwrap(),
            revision: None,
            revision_lock: None,
            include: vec![
                gat_core::globs::GatGlobPattern::parse("**/*, final.bin").unwrap(),
                gat_core::globs::GatGlobPattern::parse("**/*.onnx").unwrap(),
            ],
            exclude: Vec::new(),
            tracked_rows: 0,
            route: None,
            default_remote: None,
            scope: ConfigScope::Project,
        };
        let route = gat_command::RouteDetails {
            name: "assets".into(),
            path: mount.target.clone(),
            remote: "origin".into(),
            scope: ConfigScope::Project,
        };
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        {
            let mut output = Output::new(&mut stdout, &mut stderr);
            render_mount_details(&mut output, &mount).unwrap();
            render_route_details(&mut output, &route).unwrap();
        }
        let styled = String::from_utf8(stdout).unwrap();
        assert_eq!(
            styled
                .lines()
                .filter(|line| line.contains("\x1b[2m"))
                .count(),
            2
        );
        assert!(stderr.is_empty());
        let plain = crate::output::strip_ansi(&styled);
        assert!(plain.starts_with("✓ Mount: assets\n  Defined in: project\n\n  URL:"));
        assert!(plain.contains("✓ Route: assets\n  Defined in: project\n\n  Path:   data files\n"));
        let includes: Vec<_> = plain
            .lines()
            .filter(|line| line.trim_start().starts_with("Include:"))
            .collect();
        assert_eq!(includes.len(), 2);
        assert!(includes[0].ends_with("**/*, final.bin"));
        assert!(includes[1].ends_with("**/*.onnx"));
    }
}
