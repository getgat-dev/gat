//! The application boundary between process bootstrap and command
//! orchestration (`gat-command`): takes an already-parsed [`Cli`] and an
//! explicit [`Context`], dispatches to the right command, and returns a
//! structured [`Outcome`] instead of printing anything itself. Keeping
//! this separate from process bootstrap means every command can be
//! exercised end-to-end (dispatch included) without going through real
//! bootstrap (opendal registry init, a Tokio runtime, actual argv), and
//! it's the one place command-selection policy -- which commands stay
//! silent, recover a pending mount first or offer the integration hint --
//! lives, instead of being spread across process adapters and individual
//! commands.
//! Process adapters render an `Outcome` through `output::render` and obtain
//! its completion status through `exit_code`. Dispatch never prints.

use crate::cli::{
    Cli, Command, HistoryArgs, MountAction, MountRecovery, RemoteAction, RepositorySelectionArgs,
    RouteAction, SelectionAction, SelectionArgs,
};
use crate::error::Failure;
use crate::lifecycle::Lifecycle;
use gat_command::{
    AddRequest, DiffRequest, DiffTarget, GcRequest, MountAddRequest, MountRequest,
    MountUpdateRequest, MoveRequest, RemoteRequest, RemoveRequest, RemovedFiles,
    RequestedSelection, RouteRequest, SyncRequest, TransferRequest,
};
use gat_core::config_keys::ResourceField;
use gat_core::endpoint::RemoteUrlTemplate;
use gat_core::git::GitRevisionSpec;
use gat_core::globs::GatGlobPattern;
use gat_core::history::{
    HistoryRequest, HistoryRoot, HistorySelection, HistoryTraversal, ParentMode, TimeWindow,
};
use gat_core::lexical_path::GatSubpath;
use gat_core::name::{MountName, RemoteName};
use gat_core::pathspec::{Pathspec, PathspecBase};
use gat_core::progress::{NoopProgress, ProgressReporter};
use gat_core::selection::Selection;
use gat_engine::{DefaultAction, Repository, parse_cli_date};

/// Every dispatch/policy function in this module returns this alias
/// rather than spelling out `Failure` everywhere: every typed subsystem
/// command error propagates through it via `?` (each has its own
/// `From<SubsystemError> for Failure` in `crate::error::map`).
type Result<T> = std::result::Result<T, Failure>;

/// Resolve an explicit repository selection: `--path` against the current
/// directory (the root when omitted), with patterns relative to it.
fn resolve_selection(args: &SelectionArgs, base: &PathspecBase) -> Result<Selection> {
    let scope = resolve_scope(args, base)?;
    let include = selection_globs(args.include_globs())?;
    let exclude = selection_globs(args.exclude_globs())?;
    Ok(Selection::from_scope_patterns(scope, include, exclude))
}

fn selection_globs(values: &[String]) -> Result<Vec<GatGlobPattern>> {
    Ok(values
        .iter()
        .map(|value| GatGlobPattern::parse(value))
        .collect::<std::result::Result<_, _>>()?)
}

/// A repository `--path` resolved against the current directory; omission
/// selects the repository root, not the current directory.
fn resolve_scope(args: &SelectionArgs, base: &PathspecBase) -> Result<GatSubpath> {
    Ok(args
        .path()
        .map(|path| base.subpath(path))
        .transpose()?
        .unwrap_or_default())
}

fn resolve_requested_selection(
    args: RepositorySelectionArgs,
    base: &PathspecBase,
) -> Result<RequestedSelection> {
    if let Some(name) = args.name {
        return Ok(RequestedSelection::Named(name.into()));
    }
    if args.inline.is_explicit() {
        return Ok(resolve_selection(&args.inline, base)?.into());
    }
    Ok(RequestedSelection::Configured)
}

/// The objects and remote a `push`/`fetch`/`pull` invocation selects.
fn resolve_transfer_request(
    selection: RepositorySelectionArgs,
    base: &PathspecBase,
    remote: Option<String>,
    history: HistoryArgs,
) -> Result<TransferRequest> {
    Ok(TransferRequest {
        selection: resolve_requested_selection(selection, base)?,
        remote: remote.map(RemoteName::from_string),
        history: resolve_history_selection(history)?,
    })
}

/// A filter list's replacement: `--clear-*` or any values replace it with
/// exactly those values; neither keeps the configured list.
fn replacement_list<T>(
    clear: bool,
    values: &[String],
    parse: impl FnOnce(&[String]) -> Result<T>,
) -> Result<Option<T>> {
    (clear || !values.is_empty())
        .then(|| parse(values))
        .transpose()
}

fn resolve_pathspecs(paths: &[std::path::PathBuf], base: &PathspecBase) -> Result<Vec<Pathspec>> {
    Ok(paths
        .iter()
        .map(|path| base.pathspec(path))
        .collect::<std::result::Result<_, _>>()?)
}

/// `--unset` wins; otherwise a name sets the default and its absence reads it.
fn default_action<N>(name: Option<String>, unset: bool) -> DefaultAction<N>
where
    N: From<String>,
{
    if unset {
        DefaultAction::Unset
    } else {
        name.map_or(DefaultAction::Get, |name| DefaultAction::Set(name.into()))
    }
}

fn resolve_selection_request(
    action: SelectionAction,
    base: &PathspecBase,
) -> Result<gat_command::SelectionRequest> {
    use SelectionAction as A;
    use gat_command::SelectionRequest as R;
    Ok(match action {
        A::List => R::List,
        A::Show { name } => R::Show { name: name.into() },
        A::Remove { name, scope } => R::Remove {
            name: name.into(),
            scope: scope.resolve(),
        },
        A::Default { name, unset, scope } => R::Default {
            action: default_action(name, unset),
            scope: scope.resolve(),
        },
        A::Add {
            name,
            selection,
            scope,
        } => R::Add {
            name: name.into(),
            definition: gat_core::config::SelectionConfig {
                path: resolve_scope(&selection, base)?,
                include: selection_globs(selection.include_globs())?,
                exclude: selection_globs(selection.exclude_globs())?,
            },
            scope: scope.resolve(),
        },
        A::Update {
            name,
            path,
            include,
            exclude,
            clear_include,
            clear_exclude,
            scope,
        } => R::Update {
            name: name.into(),
            path: path.map(|path| base.subpath(&path)).transpose()?,
            include: replacement_list(clear_include, &include, selection_globs)?,
            exclude: replacement_list(clear_exclude, &exclude, selection_globs)?,
            scope: scope.resolve(),
        },
    })
}

fn resolve_remote_request(action: RemoteAction) -> RemoteRequest {
    match action {
        RemoteAction::Default { name, unset, scope } => RemoteRequest::Default {
            action: default_action(name, unset),
            scope: scope.resolve(),
        },
        RemoteAction::List => RemoteRequest::List,
        RemoteAction::Add { name, url, scope } => RemoteRequest::Add {
            name: RemoteName::from_string(name),
            url: RemoteUrlTemplate::from_string(url),
            scope: scope.resolve(),
        },
        RemoteAction::Remove { name, scope } => RemoteRequest::Remove {
            name: RemoteName::from_string(name),
            scope: scope.resolve(),
        },
        RemoteAction::Show { name } => RemoteRequest::Show {
            name: RemoteName::from_string(name),
        },
        RemoteAction::Update { name, url, scope } => RemoteRequest::Update {
            name: RemoteName::from_string(name),
            url: url.map(RemoteUrlTemplate::from_string),
            scope: scope.resolve(),
        },
    }
}

fn resolve_route_request(action: RouteAction, base: &PathspecBase) -> Result<RouteRequest> {
    use gat_core::name::RouteName;

    Ok(match action {
        RouteAction::List => RouteRequest::List,
        RouteAction::Add {
            name,
            remote,
            path,
            scope,
        } => RouteRequest::Add {
            name: RouteName::from_string(name),
            remote: RemoteName::from_string(remote),
            path: base.path(&path)?,
            scope: scope.resolve(),
        },
        RouteAction::Update {
            name,
            remote,
            path,
            scope,
        } => RouteRequest::Update {
            name: RouteName::from_string(name),
            remote: remote.map(RemoteName::from_string),
            path: path.map(|path| base.path(&path)).transpose()?,
            scope: scope.resolve(),
        },
        RouteAction::Remove { name, scope } => RouteRequest::Remove {
            name: RouteName::from_string(name),
            scope: scope.resolve(),
        },
        RouteAction::Show { name } => RouteRequest::Show {
            name: RouteName::from_string(name),
        },
    })
}

/// An `--include`/`--exclude` pattern given for a mount is not a glob.
#[derive(Debug)]
pub(crate) struct InvalidMountGlob {
    pub(crate) name: MountName,
    pub(crate) field: ResourceField,
    pub(crate) pattern: String,
}

fn mount_globs(
    name: &MountName,
    field: ResourceField,
    patterns: &[String],
) -> Result<Vec<GatGlobPattern>> {
    patterns
        .iter()
        .map(|pattern| {
            GatGlobPattern::parse(pattern).map_err(|_| {
                InvalidMountGlob {
                    name: name.clone(),
                    field,
                    pattern: pattern.clone(),
                }
                .into()
            })
        })
        .collect()
}

/// Mount targets are repository paths resolved against the current
/// directory; `--path` names a location inside the source repository.
fn resolve_mount_request(action: MountAction, base: &PathspecBase) -> Result<MountRequest> {
    use gat_core::git_location::GitLocationSpec;

    Ok(match action {
        MountAction::List => MountRequest::List,
        MountAction::Show { name } => MountRequest::Show {
            name: MountName::from_string(name),
        },
        MountAction::Add {
            name,
            url,
            target,
            selection,
            rev,
            remote,
            no_setup,
            scope,
        } => {
            let name = MountName::from_string(name);
            MountRequest::Add(MountAddRequest {
                name: name.clone(),
                location: GitLocationSpec::from_string(url),
                target: target.map(|target| base.path(&target)).transpose()?,
                // A location in the source repository; omission selects its root.
                path: selection
                    .path()
                    .map(GatSubpath::normalize)
                    .transpose()?
                    .unwrap_or_default(),
                revision: rev.map(GitRevisionSpec::from_string),
                remote: remote.map(RemoteName::from_string),
                no_setup,
                include: mount_globs(
                    &name,
                    ResourceField::MountInclude,
                    selection.include_globs(),
                )?,
                exclude: mount_globs(
                    &name,
                    ResourceField::MountExclude,
                    selection.exclude_globs(),
                )?,
                scope: scope.resolve(),
            })
        }
        MountAction::Update {
            name,
            url,
            target,
            path,
            rev,
            remote,
            no_setup,
            include,
            exclude,
            clear_include,
            clear_exclude,
            scope,
        } => {
            let name = MountName::from_string(name);
            MountRequest::Update(MountUpdateRequest {
                name: name.clone(),
                location: url.map(GitLocationSpec::from_string),
                target: target.map(|target| base.path(&target)).transpose()?,
                path: path.map(GatSubpath::normalize).transpose()?,
                revision: rev.map(GitRevisionSpec::from_string),
                remote: remote.map(RemoteName::from_string),
                no_setup,
                include: replacement_list(clear_include, &include, |values| {
                    mount_globs(&name, ResourceField::MountInclude, values)
                })?,
                exclude: replacement_list(clear_exclude, &exclude, |values| {
                    mount_globs(&name, ResourceField::MountExclude, values)
                })?,
                scope: scope.resolve(),
            })
        }
        MountAction::Remove {
            name,
            detach_only,
            scope,
        } => MountRequest::Remove {
            name: MountName::from_string(name),
            detach_only,
            scope: scope.resolve(),
        },
    })
}

/// Whether `args` requires walking ancestry rather than just inspecting
/// the selected roots themselves.
///
/// A scope selector (`--rev`, `--branches`, `--tags`) on its own selects
/// exactly those commits -- selecting a revision does not inherently mean
/// selecting all of its ancestors too. Ancestry is only walked when the
/// user explicitly asks for it (`--ancestors`, `--depth`) or when a flag
/// is logically meaningless without walking history: `--since`/`--until`
/// must search backwards through commits to find ones in the time
/// window, `--first-parent` only affects which parent edges an ancestry
/// walk follows, `--exclude-rev` only hides commits *during* a walk (a
/// lone root has no ancestors to hide in the first place), and
/// `--all-history` is a broad scope that always implies walking each
/// ref's full history rather than just listing every ref tip.
const fn history_requires_ancestry(args: &HistoryArgs) -> bool {
    args.ancestors
        || args.depth.is_some()
        || args.since.is_some()
        || args.until.is_some()
        || args.all_history
        || args.first_parent
        || !args.exclude_rev.is_empty()
}

/// Converts the raw CLI [`HistoryArgs`] into a [`HistorySelection`], or
/// `None` if the user gave no history-selection flag at all -- callers
/// should fall back to their own default in that case (e.g. `gc`'s
/// `HistorySelection::conservative_default`). This is the CLI-to-domain
/// conversion boundary: `HistoryArgs` is a CLI-owned type and
/// `HistorySelection` is a Gix-independent domain/engine-facing type
/// (`gat_core::history`), so the conversion lives here rather than
/// as an inherent method on either type.
///
/// Scope mutual exclusivity (`--all-history` vs. `--rev`/`--branches`/
/// `--tags`) and traversal mutual exclusivity (`--ancestors` vs.
/// `--depth`) are enforced by `clap` itself (`conflicts_with` on the
/// `HistoryArgs` fields), so this function can assume both are already
/// validated by the time it runs.
pub(crate) fn resolve_history_selection(args: HistoryArgs) -> Result<Option<HistorySelection>> {
    let traversal = if history_requires_ancestry(&args) {
        HistoryTraversal::Ancestors {
            per_root: args.depth,
        }
    } else if args.rev.is_empty() && !args.branches && !args.tags {
        return Ok(None);
    } else {
        HistoryTraversal::Tips
    };

    let mut roots = Vec::new();
    if args.all_history {
        roots.push(HistoryRoot::AllRefs);
    } else {
        if args.branches {
            roots.push(HistoryRoot::Branches);
        }
        if args.tags {
            roots.push(HistoryRoot::Tags);
        }
        for rev in args.rev {
            roots.push(HistoryRoot::Revision(rev.into()));
        }
    }
    // No scope selector at all (e.g. just `--ancestors`/`--since`):
    // default to the current commit, matching plain `git log`'s
    // behavior.
    if roots.is_empty() {
        roots.push(HistoryRoot::Head);
    }

    let time = TimeWindow::new(
        args.since.as_deref().map(parse_cli_date).transpose()?,
        args.until.as_deref().map(parse_cli_date).transpose()?,
    )?;

    Ok(Some(HistorySelection {
        roots,
        traversal,
        time,
        parents: if args.first_parent {
            ParentMode::First
        } else {
            ParentMode::All
        },
        excluded: args.exclude_rev.into_iter().map(Into::into).collect(),
    }))
}

/// Everything a command needs beyond its own CLI arguments: the
/// discovered repository, and the invocation-scoped [`Lifecycle`] sink
/// that CLI dispatch and individual commands report observed
/// product surfaces into. Constructed once after process bootstrap
/// (opendal, Tokio runtime) and passed down explicitly, rather than
/// commands reaching for process-global state.
pub struct Context {
    pub repo: Repository,
    pub lifecycle: Lifecycle,
}

impl Context {
    #[must_use]
    pub fn new(repo: Repository) -> Self {
        Self {
            repo,
            lifecycle: Lifecycle::new(),
        }
    }
}

/// Whether a successful `command` may end by suggesting `gat init` when the
/// clone never set up Gat's Git integration: the everyday commands a user
/// runs in a fresh clone before discovering that hooks and the merge driver
/// are missing. Git entrypoints, `init`, and machine-oriented listings never
/// carry the hint.
#[must_use]
pub const fn offers_integration_hint(command: &Command) -> bool {
    matches!(
        command,
        Command::Status { remote: None, .. }
            | Command::Sync { .. }
            | Command::Pull { .. }
            | Command::Fetch { .. }
            | Command::Add { .. }
    )
}

/// The result of running a command, structured so a process adapter can
/// render it without `app::run` (or the commands it calls) printing
/// directly.
pub enum Outcome {
    Initialized(gat_command::InitOutcome),
    Added(gat_command::AddOutcome),
    Removed(gat_command::RemoveOutcome),
    Remote(gat_command::RemoteOutcome),
    Selection(gat_command::SelectionOutcome),
    Configured(gat_command::ConfigOutcome),
    Status(gat_command::StatusOutcome),
    RemoteStatus(gat_command::RemoteStatusOutcome),
    Diff(gat_command::DiffOutcome),
    ListedFiles {
        scope: gat_command::SelectionScope,
        entries: gat_engine::TrackedEntries,
        format: Option<crate::output::RecordFormat>,
    },
    Pushed(gat_command::PushOutcome),
    Fetched(gat_command::FetchOutcome),
    Pulled(gat_command::SyncOutcome),
    Synced(gat_command::SyncOutcome),
    Hooked(gat_command::SyncOutcome),
    /// A clean `gat merge-driver` run; deliberately silent (see
    /// `render::render`) so a successfully auto-resolved semantic merge
    /// produces no extra output during a Git merge, matching Git's own
    /// merge-driver conventions.
    MergeDriverApplied,
    GarbageCollected(gat_command::GcOutcome),
    Moved(gat_command::MoveOutcome),
    Mount(gat_command::MountOutcome),
    Route(gat_command::RouteOutcome),
    System(gat_command::SystemOutcome),
}

/// Run one parsed command against `context`, dispatching to the right
/// command and returning a `Result<Outcome>` -- structured data, never
/// anything printed. Lifecycle notices are *not* threaded
/// through this return value: dispatch observes the command's own surface
/// (after any upfront mount recovery, before argument resolution), and
/// commands that consume configuration surfaces (for example,
/// `gat_command::config`) report those, directly into `context.lifecycle`;
/// the process adapter renders/drains that sink
/// itself (see `output::notices::emit`) after clearing progress but
/// before handling this function's `Result` -- so a *failing* command
/// still carries its lifecycle notices out to the caller (a destructive
/// `gat gc` that errors partway through must still tell the user it's
/// experimental) without `Outcome`'s `Result` growing a side channel.
/// `progress` is the transient progress reporter for this invocation (a
/// real terminal one, or a no-op) -- built once by the process adapter
/// via `output::progress::for_environment` and threaded down to whichever
/// commands can report something meaningful. Acquisition and command
/// orchestration own their sequential progress tasks.
pub fn run(cli: Cli, context: &Context, progress: &dyn ProgressReporter) -> Result<Outcome> {
    let repo = &context.repo;
    let lifecycle_sink = &context.lifecycle;

    // No blanket `.gitignore` refresh here: reconciling the block on
    // every invocation (even read-only ones like `status`/`ls-files`, or
    // ones that don't touch `gat.lock` like `push`/`fetch`/`gc`) would
    // write to `.gitignore` when nothing warrants it, and could
    // fail outright if that file happens to be unwritable. Instead, every
    // command that can actually change `gat.lock` (`add`/`rm`/`mv`) or
    // that reconciles the working tree against it (`sync`/`pull`, and Git
    // hooks via `hook`) reconciles the block itself, right after saving the
    // lock. That per-command choice is the explicit `.gitignore` policy;
    // this dispatcher deliberately does not add a second, blanket one.
    let progress = if cli.command.is_git_entrypoint() {
        &NoopProgress as &dyn ProgressReporter
    } else {
        progress
    };
    // Recovery here takes the repository lock only when a mount transaction
    // record exists; otherwise this step neither waits for the lock nor
    // creates the global configuration directory.
    if cli.command.mount_recovery() == MountRecovery::Upfront {
        repo.mounts().recover_pending(progress)?;
    }
    lifecycle_sink.observe(cli.command.lifecycle_surface());
    match cli.command {
        Command::Init {
            no_hooks,
            no_merge_driver,
            example_config,
        } => Ok(Outcome::Initialized(gat_command::init(
            repo,
            gat_command::InitRequest {
                no_hooks,
                no_merge_driver,
                example_config,
            },
        )?)),
        Command::Add { paths, force } => Ok(Outcome::Added(gat_command::add(
            repo,
            AddRequest {
                paths: resolve_pathspecs(&paths, repo.pathspec_base())?,
                force,
            },
            progress,
            &|surface| lifecycle_sink.observe(surface),
        )?)),
        Command::Rm {
            paths,
            cached,
            force,
        } => Ok(Outcome::Removed(gat_command::remove(
            repo,
            RemoveRequest {
                paths: resolve_pathspecs(&paths, repo.pathspec_base())?,
                files: match (cached, force) {
                    (true, _) => RemovedFiles::Keep,
                    (false, false) => RemovedFiles::Delete,
                    (false, true) => RemovedFiles::ForceDelete,
                },
            },
            progress,
        )?)),
        Command::Selection { action } => Ok(Outcome::Selection(gat_command::saved_selection(
            repo,
            resolve_selection_request(action, repo.pathspec_base())?,
        )?)),
        Command::Remote { action } => Ok(Outcome::Remote(gat_command::remote(
            repo,
            resolve_remote_request(action),
        )?)),
        Command::Config {
            key,
            values,
            clear,
            unset,
            scope,
        } => {
            // Mutually exclusive by construction (`clap`'s
            // `conflicts_with_all` on `--clear`/`--unset`), and a bare
            // `gat config <key>` (no values, no flags) means "get".
            let action = match (clear, unset, values.is_empty()) {
                (true, _, _) => gat_command::ConfigAction::Clear,
                (_, true, _) => gat_command::ConfigAction::Unset,
                (false, false, true) => gat_command::ConfigAction::Get,
                (false, false, false) => gat_command::ConfigAction::Set(values),
            };
            let request = gat_command::ConfigRequest::from_raw(key, action, scope.resolve())?;
            Ok(Outcome::Configured(gat_command::config(
                repo,
                request,
                &|surface| {
                    lifecycle_sink.observe(surface);
                },
            )?))
        }
        Command::Status {
            selection,
            remote,
            history,
        } => {
            let selection = resolve_requested_selection(selection, repo.pathspec_base())?;
            match remote {
                None => Ok(Outcome::Status(gat_command::status(
                    repo, &selection, progress,
                )?)),
                Some(remote) => Ok(Outcome::RemoteStatus(gat_command::remote_status(
                    repo,
                    TransferRequest {
                        selection,
                        remote: remote.map(RemoteName::from_string),
                        history: resolve_history_selection(history.selection)?,
                    },
                    progress,
                )?)),
            }
        }
        Command::Diff {
            rev1,
            rev2,
            selection,
        } => {
            let from = rev1.map_or_else(
                || GitRevisionSpec::from("HEAD"),
                GitRevisionSpec::from_string,
            );
            let to = rev2
                .map(GitRevisionSpec::from_string)
                .map_or(DiffTarget::WorkingLock, DiffTarget::Revision);
            let request = DiffRequest {
                from,
                to,
                selection: resolve_requested_selection(selection, repo.pathspec_base())?,
            };
            Ok(Outcome::Diff(gat_command::diff(repo, request, progress)?))
        }
        Command::LsFiles { format, selection } => {
            let selection = resolve_requested_selection(selection, repo.pathspec_base())?;
            let format = format.record_format();
            let limit = crate::output::report_limit(cli.full_output || format.is_some());
            let (scope, entries) = gat_command::ls_files(repo, &selection, progress, limit)?;
            Ok(Outcome::ListedFiles {
                scope,
                entries,
                format,
            })
        }
        Command::Push {
            selection,
            remote,
            history,
        } => Ok(Outcome::Pushed(gat_command::push(
            repo,
            resolve_transfer_request(selection, repo.pathspec_base(), remote, history)?,
            progress,
        )?)),
        Command::Fetch {
            selection,
            remote,
            history,
        } => Ok(Outcome::Fetched(gat_command::fetch(
            repo,
            resolve_transfer_request(selection, repo.pathspec_base(), remote, history)?,
            progress,
        )?)),
        Command::Pull {
            selection,
            remote,
            history,
        } => Ok(Outcome::Pulled(gat_command::pull(
            repo,
            resolve_transfer_request(selection, repo.pathspec_base(), remote, history)?,
            progress,
        )?)),
        Command::Sync {
            selection,
            force,
            dry_run,
            trust_state,
            fetch,
            repair,
            remote,
            rematerialize,
        } => Ok(Outcome::Synced(gat_command::sync(
            repo,
            SyncRequest {
                selection: resolve_requested_selection(selection, repo.pathspec_base())?,
                force,
                dry_run,
                trust_state,
                fetch,
                repair,
                remote: remote.map(RemoteName::from_string),
                rematerialize,
            },
            progress,
        )?)),
        Command::System { action } => Ok(Outcome::System(gat_command::system(
            repo,
            action.into(),
            progress,
        )?)),
        // Git pipes the rewritten commits to `post-rewrite`. They are left for
        // the user's code in the same hook; Git tolerates an unread pipe.
        Command::Hook { name: _, args: _ } => {
            Ok(Outcome::Hooked(gat_command::hook(repo, progress)?))
        }
        Command::MergeDriver {
            ancestor,
            ours,
            theirs,
        } => {
            gat_command::merge_driver(&ancestor, &ours, &theirs)?;
            Ok(Outcome::MergeDriverApplied)
        }
        Command::Gc {
            repositories,
            dry_run,
            r#unsafe,
            remote,
            history,
            no_history,
        } => Ok(Outcome::GarbageCollected(gat_command::gc(
            repo,
            GcRequest {
                repositories: repositories
                    .into_iter()
                    .map(gat_core::git_location::GitLocationSpec::from_string)
                    .collect(),
                dry_run,
                unsafe_override: r#unsafe,
                remote: remote.map(RemoteName::from_string),
                history: if no_history {
                    HistoryRequest::Disabled
                } else {
                    resolve_history_selection(history)?
                        .map_or(HistoryRequest::CommandDefault, HistoryRequest::Selected)
                },
            },
            progress,
        )?)),
        Command::Mv { src, dst, force } => Ok(Outcome::Moved(gat_command::move_path(
            repo,
            MoveRequest {
                src: repo.pathspec_base().path(&src)?,
                dst: repo.pathspec_base().path(&dst)?,
                force,
            },
            progress,
        )?)),
        Command::Mount { action } => Ok(Outcome::Mount(gat_command::mount(
            repo,
            resolve_mount_request(action, repo.pathspec_base())?,
            progress,
        )?)),
        Command::Route { action } => Ok(Outcome::Route(gat_command::route(
            repo,
            resolve_route_request(action, repo.pathspec_base())?,
        )?)),
    }
}

/// Exit status for a completed report, independent of diagnostic rendering.
/// An incomplete outcome has already supplied its own explanation; it must not
/// be turned into a second fatal diagnostic after rendering. Hooks tolerate
/// unresolved paths while preserving them in the report.
#[must_use]
pub fn exit_code(outcome: &Outcome) -> u8 {
    match outcome {
        Outcome::Pushed(outcome) => u8::from(!outcome.is_complete()),
        Outcome::System(outcome) => u8::from(!outcome.is_complete()),
        Outcome::Pulled(outcome) | Outcome::Synced(outcome) => u8::from(!outcome.is_clean()),
        // Listed so that a new outcome has to state how it can be incomplete.
        Outcome::Hooked(_)
        | Outcome::Initialized(_)
        | Outcome::Added(_)
        | Outcome::Removed(_)
        | Outcome::Remote(_)
        | Outcome::Selection(_)
        | Outcome::Configured(_)
        | Outcome::Status(_)
        | Outcome::RemoteStatus(_)
        | Outcome::Diff(_)
        | Outcome::ListedFiles { .. }
        | Outcome::Fetched(_)
        | Outcome::MergeDriverApplied
        | Outcome::GarbageCollected(_)
        | Outcome::Moved(_)
        | Outcome::Mount(_)
        | Outcome::Route(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;
    use gat_core::progress::NoopProgress;
    use test_support::{git_repo_with_initial_commit as test_repo, remote_add_with_default};
    use test_support_git::commit_all;

    #[test]
    fn mount_filter_clearing_preserves_omitted_lists_and_rejects_replacement_conflicts() {
        for (flags, includes_cleared, excludes_cleared) in [
            (vec![], false, false),
            (vec!["--clear-include"], true, false),
            (vec!["--clear-exclude"], false, true),
            (vec!["--clear-include", "--clear-exclude"], true, true),
        ] {
            let cli = crate::cli::Cli::try_parse_from(
                ["gat", "mount", "update", "models"]
                    .into_iter()
                    .chain(flags),
            )
            .unwrap();
            let Command::Mount { action } = cli.command else {
                panic!("expected mount command");
            };
            let MountRequest::Update(MountUpdateRequest {
                include, exclude, ..
            }) = resolve_mount_request(action, &PathspecBase::at_root("repo".into())).unwrap()
            else {
                panic!("expected mount update");
            };
            assert_eq!(include, includes_cleared.then(Vec::new));
            assert_eq!(exclude, excludes_cleared.then(Vec::new));
        }
        for (clear, replace) in [
            ("--clear-include", "--include"),
            ("--clear-exclude", "--exclude"),
        ] {
            let error = crate::cli::Cli::try_parse_from([
                "gat", "mount", "update", "models", clear, replace, "**/*.bin",
            ])
            .err()
            .expect("clearing and replacing the same mount filter must conflict");
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }
    mod selection_conversion {
        use super::*;
        use std::path::PathBuf;

        fn args(path: &str, include: &[&str], exclude: &[&str]) -> SelectionArgs {
            SelectionArgs::new(
                PathBuf::from(path),
                include.iter().map(|value| (*value).to_string()).collect(),
                exclude.iter().map(|value| (*value).to_string()).collect(),
            )
        }

        #[test]
        fn all_seven_commands_preserve_omission_and_any_explicit_selector() {
            for command in [
                "sync", "pull", "fetch", "ls-files", "status", "diff", "push",
            ] {
                for selectors in [
                    vec![],
                    vec!["--path", "."],
                    vec!["--path", "models"],
                    vec!["--include", "**/*.onnx"],
                    vec!["--exclude", "tmp/**"],
                ] {
                    let mut argv = vec!["gat", command];
                    argv.extend(selectors.iter().copied());
                    let parsed = Cli::parse_from(argv);
                    let (Command::Sync { selection, .. }
                    | Command::Pull { selection, .. }
                    | Command::Fetch { selection, .. }
                    | Command::LsFiles { selection, .. }
                    | Command::Status { selection, .. }
                    | Command::Diff { selection, .. }
                    | Command::Push { selection, .. }) = parsed.command
                    else {
                        unreachable!()
                    };
                    assert_eq!(
                        matches!(
                            resolve_requested_selection(selection, &root()).unwrap(),
                            RequestedSelection::Configured
                        ),
                        selectors.is_empty(),
                        "{command} {selectors:?}"
                    );
                }
            }
            let parsed = Cli::parse_from(["gat", "fetch", "--remote", "backup", "--all-history"]);
            let Command::Fetch { selection, .. } = parsed.command else {
                unreachable!()
            };
            assert!(matches!(
                resolve_requested_selection(selection, &root()).unwrap(),
                RequestedSelection::Configured
            ));
        }

        #[test]
        fn normalizes_scope_and_patterns_once_at_the_application_boundary() {
            let selection = resolve_selection(
                &args(r".\data", &[r"nested\**\*.onnx"], &[r"nested\skip\**"]),
                &root(),
            )
            .unwrap();

            assert_eq!(
                selection
                    .scope_path()
                    .map(gat_core::lexical_path::GatPath::as_str),
                Some("data")
            );
            assert_eq!(selection.include_globs()[0].as_str(), "nested/**/*.onnx");
            assert!(selection.matches_str("data/nested/model.onnx"));
            assert!(!selection.matches_str("data/nested/skip/model.onnx"));
        }

        fn root() -> PathspecBase {
            PathspecBase::at_root(PathBuf::from("repo"))
        }

        #[test]
        fn explicit_paths_resolve_against_the_current_directory_but_omission_is_the_root() {
            let repo = PathBuf::from(if cfg!(windows) { r"C:\repo" } else { "/repo" });
            let base = PathspecBase::in_directory(repo, GatSubpath::normalize("data").unwrap());
            let selection = resolve_selection(&args("sub", &["*.bin"], &[]), &base).unwrap();
            assert_eq!(
                selection
                    .scope_path()
                    .map(gat_core::lexical_path::GatPath::as_str),
                Some("data/sub")
            );
            assert!(selection.matches_str("data/sub/a.bin"));

            let cli = parse(&["status", "--include", "*.bin"]);
            let Command::Status { selection, .. } = cli.command else {
                panic!("expected status");
            };
            let selection = resolve_selection(&selection.inline, &base).unwrap();
            assert_eq!(selection.scope_path(), None);
            assert!(selection.matches_str("a.bin"));

            let failure = resolve_selection(&args("../..", &[], &[]), &base).unwrap_err();
            assert_eq!(
                failure.diagnostic().summary(),
                "This path is outside the repository"
            );
            assert_eq!(failure.diagnostic().subject(), Some("../.."));
        }

        #[test]
        fn rejects_the_path_before_attempting_to_parse_globs() {
            let failure = resolve_selection(&args("../escape", &["["], &[]), &root()).unwrap_err();
            assert_eq!(failure.diagnostic().subject(), Some("../escape"));
            assert_eq!(
                failure.diagnostic().summary(),
                "This path is outside the repository"
            );
        }

        #[test]
        fn preserves_invalid_glob_context() {
            let failure = resolve_selection(&args(".", &["data/["], &[]), &root()).unwrap_err();
            assert_eq!(failure.diagnostic().subject(), Some("data/["));
        }

        #[cfg(unix)]
        #[test]
        fn rejects_non_utf8_scope_without_lossy_conversion() {
            use std::os::unix::ffi::OsStringExt;

            let failure = resolve_selection(
                &SelectionArgs::new(
                    PathBuf::from(std::ffi::OsString::from_vec(vec![0xff])),
                    Vec::new(),
                    Vec::new(),
                ),
                &root(),
            )
            .unwrap_err();
            assert_eq!(
                failure.diagnostic().summary(),
                "This path contains non-UTF-8 characters"
            );
        }
    }

    mod history_selection {
        use super::*;
        use gat_core::history::HistoryRoot::{AllRefs, Branches, Head, Revision, Tags};
        use gat_core::history::HistoryTraversal::Tips;

        fn resolve(command: &str, flags: &str) -> Result<Option<HistorySelection>> {
            let args: Vec<_> = std::iter::once(command)
                .chain(flags.split_whitespace())
                .collect();
            let (Command::Push { history, .. }
            | Command::Fetch { history, .. }
            | Command::Pull { history, .. }
            | Command::Gc { history, .. }) = parse(&args).command
            else {
                unreachable!()
            };
            resolve_history_selection(history)
        }

        /// A tip alone selects just that commit. Every other flag walks, from
        /// HEAD unless a tip is named.
        #[test]
        fn flags_choose_the_roots_and_how_far_to_walk() {
            let walk = |per_root| HistoryTraversal::Ancestors {
                per_root: std::num::NonZeroUsize::new(per_root),
            };
            for (flags, roots, traversal) in [
                ("--rev v1", vec![Revision("v1".into())], Tips),
                (
                    "--rev v1 --rev v2",
                    vec![Revision("v1".into()), Revision("v2".into())],
                    Tips,
                ),
                ("--branches", vec![Branches], Tips),
                ("--tags", vec![Tags], Tips),
                (
                    "--rev v1 --branches --tags",
                    vec![Branches, Tags, Revision("v1".into())],
                    Tips,
                ),
                ("--rev v1 --ancestors", vec![Revision("v1".into())], walk(0)),
                ("--rev v1 --depth 3", vec![Revision("v1".into())], walk(3)),
                ("--branches --depth 5", vec![Branches], walk(5)),
                ("--tags --depth 2", vec![Tags], walk(2)),
                ("--all-history", vec![AllRefs], walk(0)),
                // A depth limits every ref here rather than conflicting.
                ("--all-history --depth 5", vec![AllRefs], walk(5)),
                ("--ancestors", vec![Head], walk(0)),
                ("--depth 5", vec![Head], walk(5)),
                ("--since 2020-01-01", vec![Head], walk(0)),
                ("--until 2030-01-01", vec![Head], walk(0)),
                ("--first-parent", vec![Head], walk(0)),
                ("--exclude-rev v1", vec![Head], walk(0)),
                (
                    "--rev v1 --since 2020-01-01",
                    vec![Revision("v1".into())],
                    walk(0),
                ),
            ] {
                let selection = resolve("fetch", flags).unwrap().unwrap();
                assert_eq!(selection.roots, roots, "{flags}");
                assert_eq!(selection.traversal, traversal, "{flags}");
                assert_eq!(selection.time.since().is_some(), flags.contains("--since"));
                assert_eq!(selection.time.until().is_some(), flags.contains("--until"));
                assert_eq!(
                    selection.parents == ParentMode::First,
                    flags.contains("--first-parent")
                );
                let excluded: &[GitRevisionSpec] = if flags.contains("--exclude-rev") {
                    &["v1".into()]
                } else {
                    &[]
                };
                assert_eq!(selection.excluded, excluded);
            }
        }

        #[test]
        fn every_history_command_accepts_the_flags_and_may_omit_them() {
            for command in ["push", "fetch", "pull", "gc"] {
                assert!(resolve(command, "").unwrap().is_none(), "{command}");
                let selection = resolve(command, "--rev v1").unwrap().unwrap();
                assert_eq!(selection.roots, [Revision("v1".into())], "{command}");
            }
        }

        #[test]
        fn history_dates_reject_reversed_bounds_and_accept_equal_instants() {
            let error = resolve(
                "fetch",
                "--since 2025-01-01T00:00:00Z --until 2024-01-01T00:00:00Z",
            )
            .unwrap_err();
            assert_eq!(
                error.diagnostic().summary(),
                "The history start date must not be later than the end date"
            );
            let selection = resolve(
                "fetch",
                "--since 2025-01-01T00:00:00Z --until 2025-01-01T01:00:00+01:00",
            )
            .unwrap()
            .unwrap();
            assert_eq!(selection.time.since(), selection.time.until());
            assert!(selection.time.contains(selection.time.since().unwrap()));
        }
    }

    fn parse(args: &[&str]) -> Cli {
        let mut full = vec!["gat"];
        full.extend_from_slice(args);
        Cli::parse_from(full)
    }

    #[test]
    fn ls_files_dispatch_retains_only_the_compact_prefix_and_counts_every_path() {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        for index in 0..25 {
            std::fs::write(tmp.path().join(format!("data-{index:02}.bin")), b"data").unwrap();
        }
        ::test_support::add(&repo, &[".".into()], &NoopProgress).unwrap();
        let context = Context::new(repo);

        for (args, retained, omitted) in [
            (&["ls-files"][..], 20, true),
            (&["--full-output", "ls-files"][..], 25, false),
        ] {
            let cli = parse(args);
            let full = cli.full_output;
            let outcome = run(cli, &context, &NoopProgress).unwrap();
            let Outcome::ListedFiles {
                entries,
                format: None,
                ..
            } = &outcome
            else {
                panic!("expected a listed-files report");
            };
            let paths: Vec<_> = entries.entries().map(|row| row.path).collect();
            assert_eq!((entries.total(), paths.len()), (25, retained));
            assert_eq!(paths[0].as_str(), "data-00.bin");
            assert_eq!(
                paths[retained - 1].as_str(),
                format!("data-{:02}.bin", retained - 1)
            );

            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = crate::output::Output::new(&mut stdout, &mut stderr);
            output.set_full_output(full);
            crate::output::render::render(&mut output, outcome).unwrap();
            let text = crate::output::strip_ansi(&String::from_utf8(stdout).unwrap());
            assert_eq!(
                text.contains("(... 6 more rows, use -o to show all)"),
                omitted
            );
            assert_eq!(text.contains("data-24.bin"), full);
            assert!(text.starts_with("✓ Tracked files: 25\n"));
            assert!(stderr.is_empty());
        }
    }

    #[test]
    fn ls_files_record_formats_emit_every_entry_beyond_the_report_row_limit() {
        let tmp = test_repo();
        let repo = ::test_support::repository(tmp.path());
        for index in 0..25 {
            std::fs::write(tmp.path().join(format!("data-{index:02}.bin")), b"data").unwrap();
        }
        ::test_support::add(&repo, &[".".into()], &NoopProgress).unwrap();
        let context = Context::new(repo);
        let oid = blake3::hash(b"data").to_hex();

        for format in ["raw", "jsonl"] {
            let expected: Vec<_> = (0..25)
                .map(|index| match format {
                    "raw" => format!("{oid}\tdata-{index:02}.bin"),
                    _ => format!("{{\"path\":\"data-{index:02}.bin\",\"oid\":\"{oid}\"}}"),
                })
                .collect();
            let outcome = run(parse(&["ls", "--format", format]), &context, &NoopProgress).unwrap();
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut output = crate::output::Output::new(&mut stdout, &mut stderr);
            crate::output::render::render(&mut output, outcome).unwrap();
            let text = String::from_utf8(stdout).unwrap();
            assert_eq!(text, expected.join("\n") + "\n");
            assert!(stderr.is_empty());
        }
    }

    /// The real top-level `gat pull` dispatch (`app::run`) must build and
    /// reuse exactly one coherent operation acquisition for the whole
    /// invocation: resolving the CLI/config selection filter from it, then
    /// threading that same snapshot through fetch, sync, and any implicit
    /// repair.
    #[test]
    fn pull_dispatch_loads_effective_config_exactly_once() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        gat_engine::initialize_backends();
        let tmp = test_repo();
        std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
        let repo = ::test_support::repository(tmp.path());
        ::test_support::add(&repo, &[std::path::PathBuf::from("a.bin")], &NoopProgress).unwrap();
        commit_all(tmp.path(), "add a.bin");

        let remote_dir = tempfile::tempdir().unwrap();
        let url = test_support_git::file_remote_url(remote_dir.path());
        remote_add_with_default(&repo, "origin", url).unwrap();
        gat_command::push(
            &repo,
            TransferRequest {
                selection: Selection::root().into(),
                ..TransferRequest::default()
            },
            &NoopProgress,
        )
        .unwrap();

        let context = Context::new(repo);
        let cli = parse(&["pull"]);

        let config_loads_before = gat_engine::test_support::config_loads();
        run(cli, &context, &NoopProgress).unwrap();

        assert_eq!(
            gat_engine::test_support::config_loads() - config_loads_before,
            1,
            "one `gat pull` dispatch (selection-filter resolution, fetch, \
             sync, and any implicit repair) must load effective config \
             exactly once"
        );
    }

    #[test]
    fn unresolved_paths_fail_sync_and_pull_but_are_tolerated_by_hooks() {
        use gat_core::{lexical_path::GatPath, oid::Oid};
        let path = GatPath::parse_canonical("local.bin").unwrap();
        let oid = Oid::from_bytes([0xaa; 32]);
        for problems in [
            gat_engine::SyncOutcome {
                conflicts: vec![path.clone()],
                ..Default::default()
            },
            gat_engine::SyncOutcome {
                obstructed: vec![(path.clone(), gat_engine::SyncObstruction::Directory)],
                ..Default::default()
            },
            gat_engine::SyncOutcome {
                missing: vec![(path.clone(), oid)],
                ..Default::default()
            },
            gat_engine::SyncOutcome {
                corrupted: vec![(path, oid)],
                ..Default::default()
            },
        ] {
            for dry_run in [false, true] {
                let report = gat_command::SyncOutcome {
                    scope: gat_command::SelectionScope::Unrestricted,
                    outcome: gat_engine::SyncOutcome {
                        dry_run,
                        ..problems.clone()
                    },
                    fetched: 0,
                    repaired: 0,
                    repair_failures: Vec::new(),
                    reshaped: None,
                    shallow: false,
                };
                assert!(!report.is_clean());
                let synced = Outcome::Synced(report);
                assert_eq!(exit_code(&synced), 1);
                let Outcome::Synced(report) = synced else {
                    unreachable!()
                };
                let pulled = Outcome::Pulled(report);
                assert_eq!(exit_code(&pulled), 1);
                let Outcome::Pulled(report) = pulled else {
                    unreachable!()
                };
                let hooked = Outcome::Hooked(report);
                assert_eq!(exit_code(&hooked), 0);
                let Outcome::Hooked(report) = hooked else {
                    unreachable!()
                };
                assert!(!report.is_clean());
            }
        }
    }

    #[test]
    fn clean_sync_exits_successfully() {
        let outcome = Outcome::Synced(gat_command::SyncOutcome {
            scope: gat_command::SelectionScope::Unrestricted,
            outcome: gat_engine::SyncOutcome::default(),
            fetched: 0,
            repaired: 0,
            repair_failures: Vec::new(),
            reshaped: None,
            shallow: false,
        });
        assert_eq!(exit_code(&outcome), 0);
    }
}
