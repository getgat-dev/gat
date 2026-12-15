//! Named configuration resources (selections, remotes, mounts, routes): lists,
//! detail blocks, and change confirmations sharing one report shape.

use super::count_line;
use crate::output::list::{render_full_rows, render_selected_rows};
use crate::output::rows;
use crate::output::rows::RowDetail;
use crate::output::terminal as ui;
use crate::output::{Output, Stream, WriteFailure};
use crate::presentation::UserLine;
use gat_core::config::ConfigScope;
use gat_engine::DefaultAction;
use unicode_width::UnicodeWidthStr;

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
    detail_fields(output, fields, chosen_in, defined_in)
}

fn detail_fields(
    output: &mut Output<'_>,
    fields: &[(UserLine, UserLine)],
    chosen_in: Option<ConfigScope>,
    defined_in: Option<ConfigScope>,
) -> Result<(), WriteFailure> {
    let scopes: Vec<_> = [("Chosen in: ", chosen_in), ("Defined in: ", defined_in)]
        .into_iter()
        .filter_map(|(label, scope)| {
            Some(UserLine::compose([
                UserLine::authored(label),
                scope_line(scope?),
            ]))
        })
        .collect();
    // Keep each scope with its label. A separator only belongs between
    // two facts on the same line.
    let separator = " · ";
    if let [chosen, defined] = scopes.as_slice()
        && 2 + chosen.as_str().width() + separator.width() + defined.as_str().width()
            <= output.prose_width(Stream::Stdout)
    {
        ui::paragraph(
            output,
            Stream::Stdout,
            &UserLine::join(scopes, separator).secondary(),
            2,
        )?;
    } else {
        for scope in scopes {
            ui::paragraph(output, Stream::Stdout, &scope.secondary(), 2)?;
        }
    }
    if !fields.is_empty() {
        output.section(Stream::Stdout);
        ui::fields(output, Stream::Stdout, fields)?;
    }
    Ok(())
}

enum ListAdvice {
    WhenEmpty(&'static str),
    Warning {
        summary: UserLine,
        hints: Vec<UserLine>,
    },
}

/// Names carry everything needed for priority and alignment. Keep expensive
/// details (URL redaction, pattern quoting) out of those passes.
enum ResourceLabel<'a> {
    Plain(&'a str),
    Default(&'a str),
    Warning(&'a str),
}

impl<'a> ResourceLabel<'a> {
    const fn selectable(name: &'a str, is_default: bool) -> Self {
        if is_default {
            Self::Default(name)
        } else {
            Self::Plain(name)
        }
    }

    fn full(&self) -> UserLine {
        match self {
            Self::Plain(name) | Self::Warning(name) => UserLine::quoted(name),
            Self::Default(name) => {
                UserLine::compose([UserLine::quoted(name), UserLine::authored(" [default]")])
            }
        }
    }

    fn row(&self, mut detail: UserLine, columns: Option<usize>) -> rows::ListRow {
        let mut label = self.full();
        // A long URL can stack independently of the default it describes.
        // Move the marker to the detail only if the name would lose space.
        if let Self::Default(name) = self
            && !ui::label_fits(columns, &label)
        {
            label = UserLine::quoted(name);
            detail = UserLine::compose([UserLine::authored("[default] · "), detail]);
        }
        let status = match self {
            Self::Warning(_) => rows::ListStatus::Warning,
            _ => rows::ListStatus::Neutral,
        };
        rows::ListRow::with_metadata(status, label, RowDetail::message(detail))
    }
}

fn resource_list<T>(
    output: &mut Output<'_>,
    label: &'static str,
    records: &[T],
    identify: impl Fn(&T) -> ResourceLabel<'_>,
    mut detail: impl FnMut(&T) -> UserLine,
    fallback: Option<rows::ListRow>,
    advice: ListAdvice,
) -> Result<(), WriteFailure> {
    let configured = records.len();
    let total = configured + usize::from(fallback.is_some());
    let summary = if configured == 0 {
        UserLine::authored("none configured")
    } else {
        count_line(configured, " configured").secondary()
    };
    match &advice {
        ListAdvice::WhenEmpty(_) => resource_heading(output, label, summary)?,
        ListAdvice::Warning {
            summary: problem, ..
        } => ui::caution_heading(
            output,
            Stream::Stdout,
            &UserLine::authored(label),
            &UserLine::compose([summary, UserLine::authored(", "), problem.clone()]),
        )?,
    }
    if total > 0 {
        output.section(Stream::Stdout);
        let layout = output.layout(Stream::Stdout);
        let project = |record: &T| identify(record).row(detail(record), layout.columns());
        if layout.columns().is_none() {
            let widths = fallback
                .as_ref()
                .map(|row| ui::label_width(row.path()))
                .into_iter()
                .chain(
                    records
                        .iter()
                        .map(|record| ui::label_width(&identify(record).full())),
                );
            let rows = fallback.into_iter().chain(records.iter().map(project));
            render_full_rows(output, Stream::Stdout, widths, rows)?;
        } else {
            let selection = layout.budget(total).take(total);
            // Only truncated lists need a priority pass.
            let abbreviated = selection.omitted > 0;
            let first = |record: &&T| !matches!(identify(record), ResourceLabel::Plain(_));
            let priority = if abbreviated { records } else { &[] };
            let ordered = priority
                .iter()
                .filter(first)
                .chain(records.iter().filter(|row| !abbreviated || !first(row)));
            render_selected_rows(
                output,
                fallback.into_iter().chain(ordered.map(project)),
                Stream::Stdout,
                selection,
            )?;
        }
    }
    match advice {
        ListAdvice::Warning { hints, .. } => ui::hints(output, Stream::Stdout, &hints),
        ListAdvice::WhenEmpty(command) if records.is_empty() => {
            ui::hints(output, Stream::Stdout, &[UserLine::run_hint(command, ".")])
        }
        ListAdvice::WhenEmpty(_) => Ok(()),
    }
}

fn unset_default_hint(command: &'static str, chosen_in: ConfigScope) -> UserLine {
    UserLine::compose([
        UserLine::authored("Choose an existing name as the "),
        scope_line(chosen_in),
        UserLine::authored(" default or run "),
        UserLine::scoped_command(command, chosen_in),
        UserLine::authored(" to clear the default."),
    ])
}

fn undefined_default(
    output: &mut Output<'_>,
    label: &'static str,
    name: &str,
    chosen_in: ConfigScope,
    command: &'static str,
) -> Result<(), WriteFailure> {
    ui::caution_heading(
        output,
        Stream::Stdout,
        &UserLine::authored(label),
        &UserLine::quoted(name),
    )?;
    detail_fields(output, &[], Some(chosen_in), None)?;
    ui::hints(
        output,
        Stream::Stdout,
        &[unset_default_hint(command, chosen_in)],
    )
}

fn default_advice<Name: AsRef<str>>(
    missing: Option<&gat_command::UndefinedDefault<Name>>,
    add: &'static str,
    unset: &'static str,
) -> ListAdvice {
    match missing {
        None => ListAdvice::WhenEmpty(add),
        Some(missing) => ListAdvice::Warning {
            summary: UserLine::compose([
                UserLine::authored("undefined default "),
                UserLine::quoted(missing.name.as_ref()),
                UserLine::authored(" in "),
                scope_line(missing.chosen_in),
            ]),
            hints: vec![unset_default_hint(unset, missing.chosen_in)],
        },
    }
}

/// A change is confirmed on stderr. The report on stdout describes the
/// effective choice, including inheritance after an unset.
fn confirm_default<Name: AsRef<str>>(
    output: &mut Output<'_>,
    kind: &'static str,
    action: &DefaultAction<Name>,
    scope: ConfigScope,
    chosen_in: Option<ConfigScope>,
) -> Result<(), WriteFailure> {
    let (verb, name) = match action {
        DefaultAction::Get => return Ok(()),
        DefaultAction::Set(name) => ("Saved ", Some(name.as_ref())),
        DefaultAction::Unset => ("Unset ", None),
    };
    let label = UserLine::compose([scoped(verb, scope, " default "), UserLine::authored(kind)]);
    if let Some(name) = name {
        ui::success_heading(output, Stream::Stderr, &label, &UserLine::quoted(name))?;
    } else {
        ui::success(output, &label)?;
    }
    if let Some(chosen) = chosen_in.filter(|chosen| chosen.precedence() > scope.precedence()) {
        ui::caution(
            output,
            &UserLine::compose([
                UserLine::authored("The "),
                scope_line(chosen),
                UserLine::authored(" default takes precedence."),
            ]),
        )?;
    }
    Ok(())
}

pub(super) fn scope_line(scope: ConfigScope) -> UserLine {
    UserLine::authored(scope.as_str())
}

/// Every confirmation names the scope it wrote, as in `Saved project
/// selection`: `--local` and `--global` edits otherwise look the same.
fn scoped(verb: &'static str, scope: ConfigScope, kind: &'static str) -> UserLine {
    UserLine::compose([
        UserLine::authored(verb),
        scope_line(scope),
        UserLine::authored(kind),
    ])
}

/// The opening of an update confirmation. An update that changes
/// nothing is still a success but must not claim a write.
const fn update_verb(changed: bool) -> &'static str {
    if changed { "Updated " } else { "No change to " }
}

/// Confirm a removal; `revealed` names the scope whose definition of the same
/// name now takes effect.
fn render_removal(
    output: &mut Output<'_>,
    scope: ConfigScope,
    kind: &'static str,
    name: &str,
    revealed: Option<ConfigScope>,
) -> Result<(), WriteFailure> {
    ui::success(
        output,
        &UserLine::compose([scoped("Removed ", scope, kind), UserLine::quoted(name)]),
    )?;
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

fn push_patterns(
    fields: &mut Vec<(UserLine, UserLine)>,
    include: &[gat_core::globs::GatGlobPattern],
    exclude: &[gat_core::globs::GatGlobPattern],
) {
    for (label, patterns) in [("Include", include), ("Exclude", exclude)] {
        fields.extend(patterns.iter().map(|pattern| {
            (
                UserLine::authored(label),
                UserLine::quoted(pattern.as_str()),
            )
        }));
    }
}

fn selection_fields(
    record: &gat_command::SelectionRecord,
    show_default: bool,
) -> Vec<(UserLine, UserLine)> {
    let mut fields = Vec::new();
    if show_default {
        fields.push((
            UserLine::authored("Default"),
            UserLine::authored(if record.is_default { "yes" } else { "no" }),
        ));
    }
    fields.push((
        UserLine::authored("Path"),
        UserLine::gat_subpath(&record.definition.path),
    ));
    if record.definition.is_unrestricted() {
        fields.push((
            UserLine::authored("Matches"),
            UserLine::authored("All tracked paths"),
        ));
    }
    push_patterns(
        &mut fields,
        &record.definition.include,
        &record.definition.exclude,
    );
    fields
}

fn selection_summary(record: &gat_command::SelectionRecord, full: bool) -> UserLine {
    let definition = &record.definition;
    if definition.is_unrestricted() {
        return UserLine::authored("All tracked paths");
    }
    let mut parts = vec![UserLine::gat_subpath(&definition.path)];
    for (patterns, label, singular, plural) in [
        (
            &definition.include,
            "include ",
            "include filter",
            "include filters",
        ),
        (
            &definition.exclude,
            "exclude ",
            "exclude filter",
            "exclude filters",
        ),
    ] {
        if patterns.is_empty() {
            continue;
        }
        parts.push(UserLine::authored(" · "));
        if full {
            parts.push(UserLine::authored(label));
            parts.push(UserLine::join(
                patterns
                    .iter()
                    .map(|pattern| UserLine::quoted(pattern.as_str())),
                ", ",
            ));
        } else {
            parts.push(UserLine::counted(patterns.len(), singular, plural).secondary());
        }
    }
    UserLine::compose(parts)
}

pub(super) fn render_selection(
    output: &mut Output<'_>,
    outcome: &gat_command::SelectionOutcome,
) -> Result<(), WriteFailure> {
    use gat_command::SelectionOutcome as O;
    match outcome {
        O::List {
            records,
            undefined_default,
        } => {
            let full = output.layout(Stream::Stdout).columns().is_none();
            resource_list(
                output,
                "Selections",
                records,
                |record| ResourceLabel::selectable(record.name.as_str(), record.is_default),
                |record| selection_summary(record, full),
                None,
                default_advice(
                    undefined_default.as_ref(),
                    "gat selection add <name> --path <path>",
                    "gat selection default --unset",
                ),
            )?;
        }
        O::UndefinedDefault(choice) => undefined_default(
            output,
            "Undefined default selection",
            choice.name.as_str(),
            choice.chosen_in,
            "gat selection default --unset",
        )?,
        O::Show(record) => resource_details(
            output,
            "Selection",
            UserLine::quoted(record.name.as_str()),
            &selection_fields(record, true),
            None,
            Some(record.scope),
        )?,
        O::Saved {
            scope,
            name,
            unrestricted,
        } => ui::success(
            output,
            &UserLine::compose([
                scoped("Saved ", *scope, " selection: "),
                UserLine::quoted(name.as_str()),
                UserLine::authored(if *unrestricted {
                    " (all tracked paths)"
                } else {
                    ""
                }),
            ]),
        )?,
        O::Removed {
            scope,
            name,
            revealed,
        } => {
            render_removal(output, *scope, " selection: ", name.as_str(), *revealed)?;
        }
        O::Default {
            effective: default,
            action,
            scope,
        } => {
            confirm_default(
                output,
                "selection",
                action,
                *scope,
                default.as_ref().map(|choice| choice.chosen_in),
            )?;
            let record = default.as_ref().map(|default| &default.record);
            resource_details(
                output,
                if matches!(action, DefaultAction::Get) {
                    "Default selection"
                } else {
                    "Effective default selection"
                },
                record.as_ref().map_or_else(
                    || UserLine::authored("none (whole repository)"),
                    |record| UserLine::quoted(record.name.as_str()),
                ),
                &record
                    .map(|record| selection_fields(record, false))
                    .unwrap_or_default(),
                default.as_ref().map(|default| default.chosen_in),
                record.map(|record| record.scope),
            )?;
        }
    }
    Ok(())
}

/// Confirms a saved remote; `verb` opens the sentence.
fn remote_change_line(
    verb: &'static str,
    scope: ConfigScope,
    name: &gat_core::name::RemoteName,
    url: &gat_core::endpoint::RemoteUrlTemplate,
) -> UserLine {
    UserLine::compose([
        scoped(verb, scope, " remote "),
        UserLine::quoted(name.as_str()),
        UserLine::authored(": "),
        UserLine::redacted_url(&crate::redaction::render_remote_template(url)),
    ])
}

pub(super) fn render_remote(
    output: &mut Output<'_>,
    outcome: &gat_command::RemoteOutcome,
) -> Result<(), WriteFailure> {
    match outcome {
        gat_command::RemoteOutcome::Default {
            effective: default,
            action,
            scope,
        } => {
            confirm_default(
                output,
                "remote",
                action,
                *scope,
                default.as_ref().map(|choice| choice.chosen_in),
            )?;
            if let Some(choice) = default
                .as_ref()
                .filter(|choice| choice.defined_in.is_none())
            {
                return undefined_default(
                    output,
                    "Undefined default remote",
                    choice.name.as_str(),
                    choice.chosen_in,
                    "gat remote default --unset",
                );
            }
            resource_details(
                output,
                if matches!(action, DefaultAction::Get) {
                    "Default remote"
                } else {
                    "Effective default remote"
                },
                default.as_ref().map_or_else(
                    || UserLine::authored("none"),
                    |default| UserLine::quoted(default.name.as_str()),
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
                UserLine::quoted(record.name.as_str()),
                &fields,
                None,
                Some(*scope),
            )?;
        }
        gat_command::RemoteOutcome::List {
            records,
            undefined_default,
        } => {
            resource_list(
                output,
                "Remotes",
                records,
                |record| ResourceLabel::selectable(record.name.as_str(), record.is_default),
                |record| {
                    let display_url = crate::redaction::render_remote_template(&record.url);
                    UserLine::redacted_url(&display_url)
                },
                None,
                default_advice(
                    undefined_default.as_ref(),
                    "gat remote add <name> <url>",
                    "gat remote default --unset",
                ),
            )?;
        }
        gat_command::RemoteOutcome::Added { scope, name, url } => {
            ui::success(output, &remote_change_line("Added ", *scope, name, url))?;
            ui::hints(
                output,
                Stream::Stderr,
                &[UserLine::compose([
                    UserLine::use_hint("gat push --remote <name>", " for one push or "),
                    UserLine::command("gat remote default <name>"),
                    UserLine::authored(" to set a default."),
                ])],
            )?;
        }
        gat_command::RemoteOutcome::Updated {
            scope,
            name,
            url,
            changed,
        } => ui::success(
            output,
            &remote_change_line(update_verb(*changed), *scope, name, url),
        )?,
        gat_command::RemoteOutcome::Removed {
            scope,
            name,
            revealed,
        } => {
            render_removal(output, *scope, " remote: ", name.as_str(), *revealed)?;
        }
    }
    Ok(())
}

pub(super) fn render_mount(
    output: &mut Output<'_>,
    outcome: &gat_command::MountOutcome,
) -> Result<(), WriteFailure> {
    match outcome {
        gat_command::MountOutcome::List(records) => resource_list(
            output,
            "Mounts",
            records,
            |record| ResourceLabel::Plain(record.name.as_str()),
            |record| {
                let mut parts = vec![
                    UserLine::gat_path(&record.target),
                    UserLine::authored(" ← "),
                    UserLine::redacted_url(&crate::redaction::RedactedUrl::render(
                        record.location.as_location_str(),
                    )),
                ];
                if let Some(rev) = &record.revision {
                    parts.push(UserLine::authored(" "));
                    parts.push(UserLine::with_identifier("@ ", rev.as_str(), "").secondary());
                }
                UserLine::compose(parts)
            },
            None,
            ListAdvice::WhenEmpty("gat mount add <name> <url> <target>"),
        )?,
        gat_command::MountOutcome::Added {
            scope,
            name,
            target,
            entries,
            route,
        } => {
            ui::success(
                output,
                &UserLine::compose([
                    scoped("Added ", *scope, " mount "),
                    UserLine::quoted(name.as_str()),
                    UserLine::authored(" at "),
                    UserLine::quoted(target.as_str()),
                    UserLine::authored(" "),
                    UserLine::compose([
                        UserLine::authored("with "),
                        UserLine::counted(*entries, "tracked file", "tracked files"),
                        UserLine::authored("."),
                    ])
                    .secondary(),
                ]),
            )?;
            if let Some(route) = route {
                render_mount_route_bootstrap(output, *scope, route)?;
            }
        }
        gat_command::MountOutcome::Updated {
            scope,
            name,
            target,
            removed,
            added,
            route,
        } => {
            ui::success(
                output,
                &UserLine::compose([
                    scoped("Updated ", *scope, " mount "),
                    UserLine::quoted(name.as_str()),
                    UserLine::authored(" at "),
                    UserLine::quoted(target.as_str()),
                    UserLine::authored(" ("),
                    UserLine::counted(*removed, "tracked file", "tracked files"),
                    UserLine::authored(" removed, "),
                    UserLine::counted(*added, "tracked file", "tracked files"),
                    UserLine::authored(" written)."),
                ]),
            )?;
            if let Some(route) = route {
                render_mount_route_bootstrap(output, *scope, route)?;
            }
        }
        gat_command::MountOutcome::Show(details) => render_mount_details(output, details)?,
        gat_command::MountOutcome::Removed {
            scope,
            name,
            target,
            owned_rows,
            detach_only,
            route_remaining,
        } => {
            let message = UserLine::compose([
                scoped("Removed ", *scope, " mount "),
                UserLine::quoted(name.as_str()),
                UserLine::authored(if *detach_only {
                    " and retained "
                } else {
                    " and "
                }),
                UserLine::counted(*owned_rows, "tracked path", "tracked paths"),
                UserLine::authored(" under "),
                UserLine::quoted(target.as_str()),
                UserLine::authored(if *detach_only && *owned_rows > 0 {
                    ". The repository now owns paths outside other mounts."
                } else {
                    "."
                }),
            ]);
            ui::success(output, &message)?;
            if let Some(route) = route_remaining {
                ui::action(
                    output,
                    &UserLine::compose([
                        UserLine::authored("Route "),
                        UserLine::quoted(route.name.as_str()),
                        UserLine::authored(" is still configured at "),
                        UserLine::quoted(target.as_str()),
                        UserLine::authored(". Use "),
                        UserLine::scoped_command("gat route remove <name>", route.scope),
                        UserLine::authored(" to remove it separately."),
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
    scope: ConfigScope,
    route: &gat_command::MountRouteBootstrap,
) -> Result<(), WriteFailure> {
    let verb = match route.previous {
        Some(_) => "Updated ",
        None => "Added ",
    };
    ui::paragraph(
        output,
        Stream::Stderr,
        &route_change_line(
            verb,
            scope,
            &route.name,
            &route.path,
            &route.remote,
            route.previous.as_ref(),
        ),
        2,
    )
}

/// Confirms a saved route (`verb` opens the sentence), noting the
/// remote an update replaced when it is known.
fn route_change_line(
    verb: &'static str,
    scope: ConfigScope,
    name: &gat_core::name::RouteName,
    path: &gat_core::lexical_path::GatPath,
    remote: &gat_core::name::RemoteName,
    previous: Option<&gat_core::name::RemoteName>,
) -> UserLine {
    let mut parts = vec![
        scoped(verb, scope, " route "),
        UserLine::quoted(name.as_str()),
        UserLine::authored(": "),
        UserLine::quoted(path.as_str()),
        UserLine::authored(" → "),
        UserLine::quoted(remote.as_str()),
    ];
    if let Some(previous) = previous {
        parts.extend([
            UserLine::authored(" "),
            UserLine::compose([
                UserLine::authored("(was "),
                UserLine::quoted(previous.as_str()),
                UserLine::authored(")"),
            ])
            .secondary(),
        ]);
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
    let (route, hint) = match &details.route {
        Some(matched) => (
            UserLine::compose([
                UserLine::quoted(matched.name.as_str()),
                UserLine::authored(" ("),
                UserLine::gat_path(&matched.path),
                UserLine::authored(") → "),
                route_destination(matched),
            ]),
            (!matched.remote_defined).then(|| route_recovery(matched.scope)),
        ),
        None => default_destination(details.default_remote.as_ref()),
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
            UserLine::count(details.tracked_rows).secondary(),
        ),
        ("Route".into(), route),
    ];
    push_patterns(&mut fields, &details.include, &details.exclude);
    resource_with_recovery(
        output,
        "Mount",
        details.name.as_str(),
        &fields,
        details.scope,
        hint,
    )
}

fn resource_with_recovery(
    output: &mut Output<'_>,
    label: &'static str,
    name: &str,
    fields: &[(UserLine, UserLine)],
    scope: ConfigScope,
    hint: Option<UserLine>,
) -> Result<(), WriteFailure> {
    match hint {
        Some(hint) => {
            ui::caution_heading(
                output,
                Stream::Stdout,
                &UserLine::authored(label),
                &UserLine::quoted(name),
            )?;
            detail_fields(output, fields, None, Some(scope))?;
            ui::hints(output, Stream::Stdout, &[hint])
        }
        None => resource_details(
            output,
            label,
            UserLine::quoted(name),
            fields,
            None,
            Some(scope),
        ),
    }
}

fn route_destination(route: &gat_command::RouteRecord) -> UserLine {
    let name = UserLine::quoted(route.remote.as_str());
    if route.remote_defined {
        name
    } else {
        UserLine::compose([name, UserLine::authored(" (undefined remote)")])
    }
}

/// A missing default is valid. An unresolved configured name needs attention.
fn default_destination(
    choice: Option<&gat_command::RemoteDefault>,
) -> (UserLine, Option<UserLine>) {
    match choice {
        None => (UserLine::authored("No default remote"), None),
        Some(choice) if choice.defined_in.is_none() => (
            UserLine::compose([
                UserLine::authored("Undefined default remote "),
                UserLine::quoted(choice.name.as_str()),
                UserLine::authored(" in "),
                scope_line(choice.chosen_in),
            ]),
            Some(unset_default_hint(
                "gat remote default --unset",
                choice.chosen_in,
            )),
        ),
        Some(choice) => (
            UserLine::compose([
                UserLine::quoted(choice.name.as_str()),
                UserLine::authored(" [default]"),
            ]),
            None,
        ),
    }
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
            let mut broken = routes
                .iter()
                .filter(|route| !route.remote_defined)
                .peekable();
            let broken_scope = broken.peek().map(|route| route.scope);
            let (default_label, hint) = default_destination(default_remote.as_ref());
            let fallback = rows::ListRow::with_metadata(
                if hint.is_some() {
                    rows::ListStatus::Warning
                } else {
                    rows::ListStatus::Neutral
                },
                UserLine::authored("*"),
                RowDetail::message(default_label),
            );
            let undefined = broken.count() + usize::from(hint.is_some());
            let advice = if undefined == 0 {
                ListAdvice::WhenEmpty("gat route add <name> <remote> <path>")
            } else {
                // Every write validates the whole candidate. A sequence of
                // single-route updates cannot fix multiple broken references.
                let hints = if undefined > 1 {
                    vec![UserLine::compose([
                        UserLine::authored(
                            "Each edit must resolve all destinations. Correct the references together \
                             in the configuration files for the listed scopes, then run ",
                        ),
                        UserLine::command("gat route list -o"),
                        UserLine::authored("."),
                    ])]
                } else {
                    hint.or_else(|| broken_scope.map(route_recovery))
                        .into_iter()
                        .collect()
                };
                ListAdvice::Warning {
                    summary: UserLine::counted(
                        undefined,
                        "undefined destination",
                        "undefined destinations",
                    ),
                    hints,
                }
            };
            resource_list(
                output,
                "Routes",
                routes,
                |route| {
                    if route.remote_defined {
                        ResourceLabel::Plain(route.name.as_str())
                    } else {
                        ResourceLabel::Warning(route.name.as_str())
                    }
                },
                route_detail,
                Some(fallback),
                advice,
            )?;
        }
        gat_command::RouteOutcome::Added {
            scope,
            name,
            path,
            remote,
        } => ui::success(
            output,
            &route_change_line("Added ", *scope, name, path, remote, None),
        )?,
        gat_command::RouteOutcome::Updated {
            scope,
            name,
            path,
            remote,
            changed,
        } => ui::success(
            output,
            &route_change_line(update_verb(*changed), *scope, name, path, remote, None),
        )?,
        gat_command::RouteOutcome::Removed {
            scope,
            name,
            revealed,
        } => {
            render_removal(output, *scope, " route: ", name.as_str(), *revealed)?;
        }
        gat_command::RouteOutcome::Show(details) => render_route_details(output, details)?,
    }
    Ok(())
}

fn route_detail(route: &gat_command::RouteRecord) -> UserLine {
    let mut detail = vec![
        UserLine::gat_path(&route.path),
        UserLine::authored(" → "),
        route_destination(route),
    ];
    if !route.remote_defined {
        detail.extend([
            UserLine::authored(" · Defined in: "),
            scope_line(route.scope),
        ]);
    }
    UserLine::compose(detail)
}

fn route_recovery(scope: ConfigScope) -> UserLine {
    UserLine::compose([
        UserLine::run_hint("gat remote list", " to check destinations, then use "),
        UserLine::scoped_command("gat route update <name> --remote <remote>", scope),
        UserLine::authored("."),
    ])
}

fn render_route_details(
    output: &mut Output<'_>,
    details: &gat_command::RouteRecord,
) -> Result<(), WriteFailure> {
    let fields = [
        ("Path".into(), UserLine::gat_path(&details.path)),
        ("Remote".into(), route_destination(details)),
    ];
    resource_with_recovery(
        output,
        "Route",
        details.name.as_str(),
        &fields,
        details.scope,
        (!details.remote_defined).then(|| route_recovery(details.scope)),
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
    fn resource_confirmations_quote_identities_without_confusing_them_with_commands() {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut stdout, &mut stderr);
        render_remote(
            &mut output,
            &gat_command::RemoteOutcome::Updated {
                scope: ConfigScope::Global,
                name: "a`b".into(),
                url: gat_core::endpoint::RemoteUrlTemplate::from_string("file:///cache".into()),
                changed: false,
            },
        )
        .unwrap();
        render_route(
            &mut output,
            &gat_command::RouteOutcome::Added {
                scope: ConfigScope::Project,
                name: "train\"set".into(),
                path: GatPath::parse_canonical("data` files").unwrap(),
                remote: "a`b".into(),
            },
        )
        .unwrap();
        render_mount(
            &mut output,
            &gat_command::MountOutcome::Added {
                scope: ConfigScope::Local,
                name: "models`v1".into(),
                target: GatPath::parse_canonical("data` files").unwrap(),
                entries: 1,
                route: Some(gat_command::MountRouteBootstrap {
                    name: "models".into(),
                    path: GatPath::parse_canonical("data` files").unwrap(),
                    remote: "origin".into(),
                    previous: Some("archive".into()),
                }),
            },
        )
        .unwrap();
        assert!(stdout.is_empty());
        let styled = String::from_utf8(stderr).unwrap();
        assert!(styled.contains(&ui::dim("with 1 tracked file.")));
        assert!(styled.contains(&format!("\"origin\" {}", ui::dim("(was \"archive\")"))));
        let text = crate::output::strip_ansi(&styled);
        assert!(
            text.contains("No change to global remote \"a`b\": "),
            "{text}"
        );
        assert!(
            text.contains("Added project route \"train\\\"set\": \"data` files\" → \"a`b\""),
            "{text}"
        );
        assert!(
            text.contains("Updated local route \"models\": \"data` files\" → \"origin\""),
            "{text}"
        );
        assert!(
            text.contains("Added local mount \"models`v1\" at \"data` files\""),
            "{text}"
        );
    }

    #[test]
    fn remote_list_uses_stdout_width_and_keeps_redaction_in_full_output() {
        use gat_command::{RemoteOutcome, RemoteRecord};
        use gat_core::endpoint::RemoteUrlTemplate;
        use unicode_width::UnicodeWidthStr;

        let url = format!(
            "s3://bucket/{}?secret_access_key=NEVER_DISPLAY",
            "segment/".repeat(16)
        );
        for width in [20, 21, 39, 40, 80, 120, 200] {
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
                    Outcome::Remote(RemoteOutcome::List {
                        undefined_default: None,
                        records: vec![RemoteRecord {
                            name: "origin".into(),
                            url: RemoteUrlTemplate::from_string(url.clone()),
                            is_default: true,
                        }],
                    }),
                )
                .unwrap();
                let styled = String::from_utf8(stdout).unwrap();
                let (_, rows) = styled.split_once("\n\n").unwrap();
                assert!(!rows.contains("\x1b[2m"), "{rows}");
                let text = crate::output::strip_ansi(&styled);
                assert!(!text.contains("NEVER_DISPLAY"));
                assert!(text.contains("\"origin\""), "{text}");
                assert!(text.contains("[default]"), "{text}");
                assert_eq!(
                    text.contains("\"origin\" [default]"),
                    full || width >= 21,
                    "{text}"
                );
                let compact: String = text.split_whitespace().collect();
                assert!(compact.contains(&"segment/".repeat(16)));
                if !full {
                    assert!(text.lines().all(|line| line.width() <= width), "{text}");
                }
                assert!(stderr.is_empty());
            }
        }
    }

    #[test]
    fn selection_lists_mute_filter_counts_and_keep_patterns_readable() {
        let list = gat_command::SelectionOutcome::List {
            records: vec![gat_command::SelectionRecord {
                name: "models".into(),
                definition: gat_core::config::SelectionConfig {
                    path: GatSubpath::normalize("data").unwrap(),
                    include: vec![gat_core::globs::GatGlobPattern::parse("**/*.bin").unwrap()],
                    exclude: Vec::new(),
                },
                scope: ConfigScope::Project,
                is_default: true,
            }],
            undefined_default: None,
        };
        for full in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            render_selection(&mut output, &list).unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            let suffix = if full {
                "include \"**/*.bin\"".to_owned()
            } else {
                ui::dim("1 include filter")
            };
            assert!(
                styled.ends_with(&format!("\"models\" [default]  data · {suffix}\n")),
                "{styled}"
            );
        }
    }

    #[test]
    fn mount_revision_is_secondary_to_the_target_and_source_even_when_stacked() {
        let list = gat_command::MountOutcome::List(vec![gat_command::MountRecord {
            name: "weights".into(),
            target: GatPath::parse_canonical("models").unwrap(),
            location: gat_core::git_location::GitLocationSpec::from_string("source".into()),
            revision: Some("main".into()),
        }]);
        for (width, full) in [(21, false), (21, true), (80, false)] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_layouts(
                crate::output::OutputLayout::bounded(width).with_full_output(full),
                crate::output::OutputLayout::default(),
            );
            render_mount(&mut output, &list).unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            let (_, rows) = styled.split_once("\n\n").unwrap();
            assert!(rows.contains("models ← source"), "{rows}");
            assert!(rows.trim_end().ends_with(&ui::dim("@ main")), "{rows}");
        }
    }

    #[test]
    fn late_defaults_are_visible_without_reordering_complete_lists() {
        let records = (0..21)
            .map(|index| gat_command::SelectionRecord {
                name: format!("item-{index:02}").into(),
                definition: Default::default(),
                scope: ConfigScope::Project,
                is_default: index == 20,
            })
            .collect();
        let list = gat_command::SelectionOutcome::List {
            records,
            undefined_default: None,
        };
        for full in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            render_selection(&mut output, &list).unwrap();
            let text = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
            assert!(
                text.lines()
                    .any(|line| line.contains("item-20") && line.contains("[default]")),
                "{text}"
            );
            assert_eq!(
                text.find("item-00").unwrap() < text.find("item-20").unwrap(),
                full
            );
            assert!(
                text.contains("   \"item-00\"            All tracked paths\n"),
                "{text}"
            );
            assert!(
                text.contains("   \"item-20\" [default]  All tracked paths\n"),
                "{text}"
            );
        }
    }

    #[test]
    fn selection_default_and_details_stay_visible_at_all_widths() {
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
                Outcome::Selection(gat_command::SelectionOutcome::List {
                    undefined_default: None,
                    records: vec![gat_command::SelectionRecord {
                        name: "all".into(),
                        definition: Default::default(),
                        scope: gat_core::config::ConfigScope::Project,
                        is_default: true,
                    }],
                }),
            )
            .unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            let text = crate::output::strip_ansi(&styled);
            assert!(
                text.contains("[default]") && text.contains("\"all\""),
                "{text}"
            );
            assert!(
                text.split_whitespace()
                    .collect::<String>()
                    .contains("Alltrackedpaths")
            );
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn route_fallback_marks_the_default_remote_like_the_remote_list() {
        let mut stdout = Vec::new();
        render_route(
            &mut Output::new(&mut stdout, &mut Vec::new()),
            &gat_command::RouteOutcome::List {
                routes: Vec::new(),
                default_remote: Some(gat_command::RemoteDefault {
                    name: "origin".into(),
                    chosen_in: ConfigScope::Local,
                    defined_in: Some(ConfigScope::Project),
                }),
            },
        )
        .unwrap();
        let plain = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
        assert!(plain.contains("*  \"origin\" [default]"), "{plain}");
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
        render_route(
            &mut output,
            &gat_command::RouteOutcome::List {
                routes: Vec::new(),
                default_remote: None,
            },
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
                assert_eq!(lines[1], format!("  {}", ui::dim(expected)));
            }
        }
    }

    #[test]
    fn narrow_metadata_stacks_complete_scope_facts_without_a_dangling_separator() {
        for width in [21, 33, 39, 40] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_layouts(
                crate::output::OutputLayout::bounded(width),
                crate::output::OutputLayout::default(),
            );
            detail_fields(
                &mut output,
                &[],
                Some(ConfigScope::Project),
                Some(ConfigScope::Project),
            )
            .unwrap();
            assert_eq!(
                String::from_utf8(stdout).unwrap(),
                format!(
                    "  {}\n  {}\n",
                    ui::dim("Chosen in: project"),
                    ui::dim("Defined in: project")
                )
            );
        }
    }

    #[test]
    fn empty_resource_hint_follows_fallback_rows_and_configured_lists_omit_it() {
        for configured in [0, 1] {
            let mut stdout = Vec::new();
            let routes = vec![
                gat_command::RouteRecord {
                    name: "test".into(),
                    path: GatPath::parse_canonical("data").unwrap(),
                    remote: "origin".into(),
                    remote_defined: true,
                    scope: ConfigScope::Project,
                };
                configured
            ];
            render_route(
                &mut Output::new(&mut stdout, &mut Vec::new()),
                &gat_command::RouteOutcome::List {
                    routes,
                    default_remote: None,
                },
            )
            .unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            if configured == 0 {
                assert!(!styled.contains("\x1b[2mhint: Run"));
                assert_eq!(
                    crate::output::strip_ansi(&styled),
                    "✓ Routes: none configured\n\n   *  No default remote\n\nhint: Run `gat route add <name> <remote> <path>`.\n"
                );
            } else {
                assert!(!styled.contains("hint:"));
            }
        }
    }

    #[test]
    fn resource_lists_project_only_visible_rows() {
        for (full, expected) in [(false, 18), (true, 25)] {
            let mut projected = 0;
            let records: Vec<_> = (0..25).map(|id| format!("route-{id}")).collect();
            let fallback = rows::ListRow::with_metadata(
                rows::ListStatus::Neutral,
                UserLine::authored("*"),
                RowDetail::authored("origin"),
            );
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            resource_list(
                &mut output,
                "Routes",
                &records,
                |name| ResourceLabel::Plain(name),
                |_| {
                    projected += 1;
                    UserLine::authored("origin")
                },
                Some(fallback),
                ListAdvice::WhenEmpty("gat route add"),
            )
            .unwrap();
            assert_eq!(projected, expected);
            let rendered = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
            assert!(rendered.contains("25 configured"));
            assert_eq!(rendered.contains("7 more rows"), !full);
            assert!(rendered.contains("   *           origin\n"), "{rendered}");
        }
    }

    #[test]
    fn full_resource_lists_stop_building_details_after_a_failed_row_write() {
        // The heading fits, but the first row exceeds the writer's capacity.
        let mut bytes = [0; 256];
        let mut stdout = &mut bytes[..];
        let mut stderr = Vec::new();
        let mut output = Output::new(&mut stdout, &mut stderr);
        output.set_full_output(true);
        let long = "x".repeat(512);
        let mut projected = 0;
        let error = resource_list(
            &mut output,
            "Remotes",
            &["first", "second", "third"],
            |name| ResourceLabel::Plain(name),
            |_| {
                projected += 1;
                UserLine::identifier(&long)
            },
            None,
            ListAdvice::WhenEmpty("gat remote add"),
        )
        .unwrap_err();
        assert_eq!(error.stream, Stream::Stdout);
        assert_eq!(error.source.kind(), std::io::ErrorKind::WriteZero);
        assert_eq!(projected, 1);
    }

    #[test]
    fn undefined_destinations_are_visible_in_a_long_list_without_changing_full_order() {
        let routes = (0..24)
            .map(|id| gat_command::RouteRecord {
                name: gat_core::name::RouteName::from_string(format!("route-{id:02}")),
                path: GatPath::parse_canonical(&format!("data/{id:02}")).unwrap(),
                remote: if id == 23 {
                    "missing".into()
                } else {
                    "origin".into()
                },
                remote_defined: id != 23,
                scope: ConfigScope::Project,
            })
            .collect();
        let outcome = gat_command::RouteOutcome::List {
            routes,
            default_remote: None,
        };
        for full in [false, true] {
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            render_route(&mut output, &outcome).unwrap();
            let styled = String::from_utf8(stdout).unwrap();
            assert!(styled.contains(&format!(
                "{}, 1 undefined destination",
                ui::dim("24 configured")
            )));
            let broken = styled
                .lines()
                .find(|line| line.contains("route-23"))
                .unwrap();
            assert!(!broken.contains("\x1b[2m"), "{broken}");
            let plain = crate::output::strip_ansi(&styled);
            assert!(plain.starts_with("! Routes: 24 configured, 1 undefined destination"));
            assert_eq!(
                plain.find("route-23").unwrap() > plain.find("route-00").unwrap(),
                full
            );
            assert!(plain.contains("undefined remote"));
            assert!(plain.contains("Defined in: project"));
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
        let route = gat_command::RouteRecord {
            name: "assets".into(),
            path: mount.target.clone(),
            remote: "origin".into(),
            remote_defined: true,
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
        assert_eq!(styled.matches(&ui::dim("Defined in: project")).count(), 2);
        assert!(
            styled
                .lines()
                .any(|line| line.contains("Tracked files") && line.ends_with(&ui::dim("0")))
        );
        assert!(stderr.is_empty());
        let plain = crate::output::strip_ansi(&styled);
        assert!(plain.starts_with("✓ Mount: \"assets\"\n  Defined in: project\n\n  URL:"));
        assert!(
            plain.contains("✓ Route: \"assets\"\n  Defined in: project\n\n  Path:   data files\n")
        );
        let includes: Vec<_> = plain
            .lines()
            .filter(|line| line.trim_start().starts_with("Include:"))
            .collect();
        assert_eq!(includes.len(), 2);
        assert!(includes[0].ends_with("\"**/*, final.bin\""));
        assert!(includes[1].ends_with("\"**/*.onnx\""));
    }
}
