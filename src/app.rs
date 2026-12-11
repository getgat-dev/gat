//! The application boundary between process bootstrap and command
//! orchestration (`gat-command`): takes an already-parsed [`Cli`] and an
//! explicit [`Context`], dispatches to the right command, and returns a
//! structured [`Outcome`] instead of printing anything itself. Keeping
//! this separate from process bootstrap means every command can be
//! exercised end-to-end (dispatch included) without going through real
//! bootstrap (opendal registry init, a Tokio runtime, actual argv), and
//! it's the one place command-selection policy -- which commands sync
//! `.git/info/exclude` first, which suppress routine sync output, how
//! `gat sync`'s validation/fetch defaults are resolved -- lives, instead
//! of being spread across process adapters and individual commands.
//! Process adapters render an `Outcome` through `output::render` and obtain
//! its completion status through `exit_code`. Dispatch never prints.

use crate::cli::{
    Cli, Command, HistoryArgs, MountAction, RemoteAction, RepositorySelectionArgs, RouteAction,
    SelectionAction, SelectionArgs, SystemAction, SystemScope as CliSystemScope,
};
use crate::error::Failure;
use crate::lifecycle::{self, Lifecycle, LifecycleObserve};
use gat_command::{
    AddRequest, DiffRequest, DiffTarget, GcRequest, HookRequest, LsFilesRequest,
    MergeDriverRequest, MountAddRequest, MountRequest, MountUpdateRequest, MoveRequest,
    PullRequest, RemoteRequest, RemoteStatusRequest, RemoveRequest, RouteRequest, StatusRequest,
    SyncRequest,
};
use gat_core::endpoint::RemoteUrlTemplate;
use gat_core::git::GitRevisionSpec;
use gat_core::globs::GatGlobPattern;
use gat_core::history::{
    HistoryRequest, HistoryRoot, HistorySelection, HistoryTraversal, ParentMode, TimeWindow,
};
use gat_core::lexical_path::GatSubpath;
use gat_core::name::RemoteName;
use gat_core::pathspec::{Pathspec, PathspecBase};
use gat_core::progress::{NoopProgress, ProgressReporter};
use gat_core::selection::Selection;
use gat_engine::{DefaultAction, Repository, parse_cli_date};

/// Every dispatch/policy function in this module returns this alias
/// rather than spelling out `Failure` everywhere: every typed subsystem
/// command error propagates through it via `?` (each has its own
/// `From<SubsystemError> for Failure` in `crate::error::map`), while this
/// module's own app-level policy errors ([`AppError`]) construct a typed
/// [`Failure`] directly instead of ever formatting an anonymous error
/// string.
type Result<T> = std::result::Result<T, Failure>;

/// Typed application-level policy errors: cross-flag/cross-command policy
/// decisions `app::run`'s dispatch enforces itself, independent of any
/// subsystem command, kept separately constructible/testable from the
/// full CLI dispatch path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AppError {
    /// `gat status` was given a history-selection flag
    /// (`--rev`/`--branches`/`--tags`/`--all-history`/`--ancestors`/
    /// `--depth`/`--since`/`--until`/`--first-parent`/`--exclude-rev`)
    /// without `--remote`: history only has meaning when comparing
    /// against a remote's history, not the local working tree.
    HistoryRequiresRemote,
    /// `gat sync --dry-run --fetch`: dry-run's whole point is "touch
    /// nothing", so an explicit `--fetch` alongside it is a contradiction,
    /// not a stricter request.
    DryRunConflictsWithFetch,
    /// `gat sync --dry-run --repair`, for the same reason.
    DryRunConflictsWithRepair,
}

/// Rejects `gat sync --dry-run` combined with an explicit `--fetch`/
/// `--repair`.
/// Kept as app-level policy (not a `commands::sync` concern) since it's a
/// cross-flag contradiction, not anything about executing a sync;
/// `AppError`'s variants make it independently testable without going
/// through the full CLI dispatch path.
fn reject_dry_run_conflicts(dry_run: bool, fetch: bool, repair: bool) -> Result<()> {
    if dry_run && fetch {
        return Err(AppError::DryRunConflictsWithFetch.into());
    }
    if dry_run && repair {
        return Err(AppError::DryRunConflictsWithRepair.into());
    }
    Ok(())
}

/// Resolve an explicit repository selection: `--path` against the current
/// directory (the root when omitted), with patterns relative to it.
/// Repository commands preserve omission through `resolve_default_selection`
/// until their configuration is available.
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

/// Preserve omission until the command's effective configuration is available.
fn resolve_default_selection(
    repo: &Repository,
    args: RepositorySelectionArgs,
) -> Result<Option<Selection>> {
    if let Some(name) = args.name {
        return Ok(Some(gat_command::named_selection(repo, &name.into())?));
    }
    args.inline
        .is_explicit()
        .then(|| resolve_selection(&args.inline, repo.pathspec_base()))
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
            include: if clear_include || !include.is_empty() {
                Some(selection_globs(&include)?)
            } else {
                None
            },
            exclude: if clear_exclude || !exclude.is_empty() {
                Some(selection_globs(&exclude)?)
            } else {
                None
            },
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

fn resolve_system_scope(scope: Option<CliSystemScope>) -> gat_command::SystemScope {
    match scope.unwrap_or(CliSystemScope::All) {
        CliSystemScope::Lock => gat_command::SystemScope::Lock,
        CliSystemScope::State => gat_command::SystemScope::State,
        CliSystemScope::Cache => gat_command::SystemScope::Cache,
        CliSystemScope::Git => gat_command::SystemScope::Git,
        CliSystemScope::All => gat_command::SystemScope::All,
    }
}

fn resolve_system_request(action: SystemAction) -> gat_command::SystemRequest {
    match action {
        SystemAction::Inspect(args) => gat_command::SystemRequest::Inspect {
            scope: resolve_system_scope(args.scope),
        },
        SystemAction::Repair(args) => gat_command::SystemRequest::Repair {
            scope: resolve_system_scope(args.scope),
            transaction: args.transaction,
            recovery: if args.restore_backup {
                Some(gat_command::RecoveryChoice::RestoreBackup)
            } else if args.promote_staged {
                Some(gat_command::RecoveryChoice::PromoteStaged)
            } else {
                None
            },
        },
        SystemAction::Clean(args) => gat_command::SystemRequest::Clean {
            scope: resolve_system_scope(args.scope),
            purge_temporary: args.purge_temporary,
            purge_objects: args.purge_objects,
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

fn mount_globs(
    name: &gat_core::name::MountName,
    field: &'static str,
    patterns: &[String],
) -> Result<Vec<GatGlobPattern>> {
    patterns
        .iter()
        .map(|pattern| {
            GatGlobPattern::parse(pattern).map_err(|source| {
                gat_core::config::ConfigError::InvalidMountGlobPattern {
                    name: name.to_string(),
                    field,
                    pattern: pattern.clone(),
                    source: Box::new(source),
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
    use gat_core::name::MountName;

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
                include: mount_globs(&name, "include", selection.include_globs())?,
                exclude: mount_globs(&name, "exclude", selection.exclude_globs())?,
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
                include: (clear_include || !include.is_empty())
                    .then(|| mount_globs(&name, "include", &include))
                    .transpose()?,
                exclude: (clear_exclude || !exclude.is_empty())
                    .then(|| mount_globs(&name, "exclude", &exclude))
                    .transpose()?,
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
        /// Tracked files in repository order, shaped for the output format.
        listing: crate::output::FileListing,
    },
    Pushed(gat_command::PushOutcome),
    /// `fetch` (standalone, or the implicit fetch inside `sync`) pulled
    /// `count` objects; rendered as the "sync complete" summary line.
    Fetched {
        scope: gat_command::SelectionScope,
        count: usize,
        /// Whether an explicit historical selection may be incomplete
        /// because the repository is a shallow clone. Always `false` for
        /// no-history fetch and the implicit fetch inside `sync`.
        shallow: bool,
    },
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
/// through this return value: the specific match arms below (and the
/// typed commands they call (for example, `gat_command::config`) report which product
/// surface they actually observed directly into `context.lifecycle`
/// as dispatch happens, and the process adapter renders/drains that sink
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

    // No blanket `.git/info/exclude` refresh here: reconciling excludes on
    // every invocation (even read-only ones like `status`/`ls-files`, or
    // ones that don't touch `gat.lock` like `push`/`fetch`/`gc`) would
    // write to `.git/info/exclude` when nothing warrants it, and could
    // fail outright if that file happens to be unwritable. Instead, every
    // command that can actually change `gat.lock` (`add`/`rm`/`mv`) or
    // that reconciles the working tree against it (`sync`/`pull`, and Git
    // hooks via `hook`) refreshes excludes itself, right after saving the
    // lock. That per-command choice is the explicit exclude-sync policy;
    // this dispatcher deliberately does not add a second, blanket one.
    let progress = if cli.command.is_git_entrypoint() {
        &NoopProgress as &dyn ProgressReporter
    } else {
        progress
    };
    // Commands with a coherent acquisition barrier recover there, under
    // the same lock as config/state capture. System repair must enter
    // unrecovered so it can repair an interrupted reshape first. Recovery
    // here takes the repository lock only when a mount transaction record
    // exists; otherwise this step neither waits for the lock nor creates the
    // global configuration directory.
    if !matches!(
        cli.command,
        Command::System { .. }
            | Command::Add { .. }
            | Command::Rm { .. }
            | Command::Mv { .. }
            | Command::Push { .. }
            | Command::Fetch { .. }
            | Command::Pull { .. }
            | Command::Sync { .. }
            | Command::Hook { .. }
            | Command::Status {
                remote: Some(_),
                ..
            }
    ) {
        repo.mounts().recover_pending(progress)?;
    }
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
                paths: resolve_pathspecs(&paths, context.repo.pathspec_base())?,
                force,
            },
            progress,
            &|surface| lifecycle_sink.observe(surface),
        )?)),
        Command::Rm { paths, cached } => Ok(Outcome::Removed(gat_command::remove(
            repo,
            RemoveRequest {
                paths: resolve_pathspecs(&paths, context.repo.pathspec_base())?,
                cached,
            },
            progress,
        )?)),
        Command::Selection { action } => {
            lifecycle_sink.observe(lifecycle::Surface::Command("selection"));
            Ok(Outcome::Selection(gat_command::saved_selection(
                repo,
                resolve_selection_request(action, context.repo.pathspec_base())?,
            )?))
        }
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
            let history_selection = resolve_history_selection(history)?;
            if remote.is_none() && history_selection.is_some() {
                return Err(AppError::HistoryRequiresRemote.into());
            }
            let selection = resolve_default_selection(repo, selection)?;
            match remote {
                None => Ok(Outcome::Status(gat_command::status(
                    repo,
                    StatusRequest { selection },
                    progress,
                )?)),
                Some(name) => {
                    let remote_name = if name.is_empty() {
                        None
                    } else {
                        Some(RemoteName::from_string(name))
                    };
                    Ok(Outcome::RemoteStatus(gat_command::remote_status(
                        repo,
                        RemoteStatusRequest {
                            selection: selection.as_ref(),
                            remote: remote_name.as_ref(),
                            history: history_selection.as_ref(),
                        },
                        progress,
                    )?))
                }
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
                selection: resolve_default_selection(repo, selection)?,
            };
            Ok(Outcome::Diff(gat_command::diff(repo, request, progress)?))
        }
        Command::LsFiles { format, selection } => {
            let request = LsFilesRequest {
                selection: resolve_default_selection(repo, selection)?,
            };
            use crate::cli::ListFormat;
            use crate::output::{FileListing, RecordFormat};
            let mut listing = match format {
                ListFormat::Default => FileListing::report(cli.full_output),
                ListFormat::Raw => FileListing::records(RecordFormat::Raw),
                ListFormat::Jsonl => FileListing::records(RecordFormat::Jsonl),
            };
            let scope =
                gat_command::visit_ls_files(repo, request, progress, |entry| listing.push(entry))?;
            Ok(Outcome::ListedFiles { scope, listing })
        }
        Command::Push {
            selection,
            remote,
            history,
        } => {
            let selection = resolve_default_selection(repo, selection)?;
            let history = resolve_history_selection(history)?;
            let remote = remote.map(RemoteName::from_string);
            let source = match history.as_ref() {
                Some(history) => gat_command::PushSource::History(history),
                None => gat_command::PushSource::Current,
            };
            Ok(Outcome::Pushed(gat_command::push(
                repo,
                gat_command::PushRequest {
                    selection: selection.as_ref(),
                    remote: remote.as_ref(),
                    source,
                },
                progress,
            )?))
        }
        Command::Fetch {
            selection,
            remote,
            history,
        } => {
            let selection = resolve_default_selection(repo, selection)?;
            let history = resolve_history_selection(history)?;
            let remote = remote.map(RemoteName::from_string);
            let source = match history.as_ref() {
                Some(history) => gat_command::FetchSource::History(history),
                None => gat_command::FetchSource::Current,
            };
            let outcome = gat_command::fetch(
                repo,
                gat_command::FetchRequest {
                    selection: selection.as_ref(),
                    remote: remote.as_ref(),
                    source,
                },
                progress,
            )?;
            Ok(Outcome::Fetched {
                scope: outcome.scope,
                count: outcome.fetched,
                shallow: outcome.shallow,
            })
        }
        Command::Pull {
            selection,
            remote,
            history,
        } => Ok(Outcome::Pulled(gat_command::pull(
            repo,
            PullRequest {
                selection: resolve_default_selection(repo, selection)?,
                remote: remote.map(RemoteName::from_string),
                history: resolve_history_selection(history)?,
            },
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
        } => {
            reject_dry_run_conflicts(dry_run, fetch, repair)?;
            Ok(Outcome::Synced(gat_command::sync(
                repo,
                SyncRequest {
                    selection: resolve_default_selection(repo, selection)?,
                    force,
                    dry_run,
                    trust_state,
                    fetch,
                    repair,
                    remote: remote.map(RemoteName::from_string),
                    rematerialize,
                },
                progress,
            )?))
        }
        Command::System { action } => Ok(Outcome::System(gat_command::system(
            repo,
            resolve_system_request(action),
            progress,
            &|surface| lifecycle_sink.observe(surface),
        )?)),
        Command::Hook { name, args: _ } => {
            if name == "post-rewrite" {
                // Git pipes the rewritten-commit list to this hook. Drain it so
                // Git never sees a broken pipe; its content is not needed and
                // a read failure must not fail the hook.
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            }
            Ok(Outcome::Hooked(gat_command::hook(
                repo,
                HookRequest,
                progress,
            )?))
        }
        Command::MergeDriver {
            ancestor,
            ours,
            theirs,
        } => {
            gat_command::merge_driver(MergeDriverRequest {
                ancestor: &ancestor,
                ours: &ours,
                theirs: &theirs,
            })?;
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
            &|surface| lifecycle_sink.observe(surface),
        )?)),
        Command::Mv { src, dst, force } => Ok(Outcome::Moved(gat_command::move_path(
            repo,
            MoveRequest {
                src: context.repo.pathspec_base().path(&src)?,
                dst: context.repo.pathspec_base().path(&dst)?,
                force,
            },
            progress,
        )?)),
        Command::Mount { action } => {
            lifecycle_sink.observe(lifecycle::Surface::Command("mount"));
            Ok(Outcome::Mount(gat_command::mount(
                repo,
                resolve_mount_request(action, context.repo.pathspec_base())?,
                progress,
            )?))
        }
        Command::Route { action } => {
            lifecycle_sink.observe(lifecycle::Surface::Command("route"));
            Ok(Outcome::Route(gat_command::route(
                repo,
                resolve_route_request(action, context.repo.pathspec_base())?,
            )?))
        }
    }
}

/// Exit status for a completed report, independent of diagnostic rendering.
/// An incomplete outcome has already supplied its own explanation; it must not
/// be turned into a second fatal diagnostic after rendering. Hooks tolerate
/// unresolved paths while preserving them in the report.
#[must_use]
pub fn exit_code(outcome: &Outcome) -> u8 {
    match outcome {
        Outcome::Pulled(outcome) | Outcome::Synced(outcome) => u8::from(!outcome.is_clean()),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use crate::error::ErrorCode;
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
                        resolve_default_selection(&repo(), selection)
                            .unwrap()
                            .is_some(),
                        !selectors.is_empty(),
                        "{command} {selectors:?}"
                    );
                }
            }
            let parsed = Cli::parse_from(["gat", "fetch", "--remote", "backup", "--all-history"]);
            let Command::Fetch { selection, .. } = parsed.command else {
                unreachable!()
            };
            assert!(
                resolve_default_selection(&repo(), selection)
                    .unwrap()
                    .is_none()
            );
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

        fn repo() -> Repository {
            ::test_support::repository(&std::env::temp_dir())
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
                failure.diagnostic().code(),
                ErrorCode::PathOutsideRepository
            );
            assert_eq!(failure.diagnostic().subject(), Some("../.."));
        }

        #[test]
        fn rejects_the_path_before_attempting_to_parse_globs() {
            let failure = resolve_selection(&args("../escape", &["["], &[]), &root()).unwrap_err();
            assert_eq!(failure.diagnostic().subject(), Some("../escape"));
            assert_eq!(
                failure.diagnostic().code(),
                ErrorCode::PathOutsideRepository
            );
        }

        #[test]
        fn preserves_invalid_glob_context_and_source_chain() {
            let failure = resolve_selection(&args(".", &["data/["], &[]), &root()).unwrap_err();
            assert_eq!(failure.diagnostic().subject(), Some("data/["));
            assert!(failure.technical_source().is_some());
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
            assert_eq!(failure.diagnostic().code(), ErrorCode::InvalidPath);
        }
    }

    mod history_selection {
        use super::*;
        use crate::cli::HistoryArgs;
        use gat_core::history::{HistoryRoot, HistoryTraversal, ParentMode};
        use std::num::NonZeroUsize;

        fn args() -> HistoryArgs {
            HistoryArgs::default()
        }

        #[test]
        fn no_history_flags_returns_none() {
            assert!(resolve_history_selection(args()).unwrap().is_none());
        }

        #[test]
        fn rev_alone_selects_exactly_that_revision_via_tips() {
            let selection = resolve_history_selection(HistoryArgs {
                rev: vec!["HEAD~1".to_string()],
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                selection.roots,
                vec![HistoryRoot::Revision("HEAD~1".into())]
            );
            assert_eq!(selection.traversal, HistoryTraversal::Tips);
        }

        #[test]
        fn repeated_rev_selects_both_roots_via_tips() {
            let selection = resolve_history_selection(HistoryArgs {
                rev: vec!["HEAD~1".to_string(), "HEAD~2".to_string()],
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                selection.roots,
                vec![
                    HistoryRoot::Revision("HEAD~1".into()),
                    HistoryRoot::Revision("HEAD~2".into())
                ]
            );
            assert_eq!(selection.traversal, HistoryTraversal::Tips);
        }

        #[test]
        fn branches_alone_selects_branch_tips_only() {
            let selection = resolve_history_selection(HistoryArgs {
                branches: true,
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Branches]);
            assert_eq!(selection.traversal, HistoryTraversal::Tips);
        }

        #[test]
        fn tags_alone_selects_tagged_commits_only() {
            let selection = resolve_history_selection(HistoryArgs {
                tags: true,
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Tags]);
            assert_eq!(selection.traversal, HistoryTraversal::Tips);
        }

        #[test]
        fn branches_and_tags_selects_both_root_kinds_via_tips() {
            let selection = resolve_history_selection(HistoryArgs {
                branches: true,
                tags: true,
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                selection.roots,
                vec![HistoryRoot::Branches, HistoryRoot::Tags]
            );
            assert_eq!(selection.traversal, HistoryTraversal::Tips);
        }

        #[test]
        fn rev_with_depth_walks_ancestors_limited_to_depth() {
            let selection = resolve_history_selection(HistoryArgs {
                rev: vec!["HEAD".to_string()],
                depth: NonZeroUsize::new(3),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors {
                    per_root: NonZeroUsize::new(3)
                }
            );
        }

        #[test]
        fn branches_with_depth_walks_ancestors_limited_per_root() {
            let selection = resolve_history_selection(HistoryArgs {
                branches: true,
                depth: NonZeroUsize::new(5),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Branches]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors {
                    per_root: NonZeroUsize::new(5)
                }
            );
        }

        #[test]
        fn tags_with_depth_walks_ancestors_limited_per_root() {
            let selection = resolve_history_selection(HistoryArgs {
                tags: true,
                depth: NonZeroUsize::new(2),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Tags]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors {
                    per_root: NonZeroUsize::new(2)
                }
            );
        }

        #[test]
        fn rev_with_ancestors_walks_unbounded_ancestry() {
            let selection = resolve_history_selection(HistoryArgs {
                rev: vec!["HEAD".to_string()],
                ancestors: true,
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors { per_root: None }
            );
        }

        #[test]
        fn all_history_selects_every_ref_with_unbounded_ancestry() {
            let selection = resolve_history_selection(HistoryArgs {
                all_history: true,
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::AllRefs]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors { per_root: None }
            );
        }

        /// Deliberately preserved combination: `--all-history --depth N`
        /// means "up to N ancestors from every ref", not a conflict --
        /// `--depth` still narrows whatever roots were selected, exactly
        /// like `--branches --depth N` does.
        #[test]
        fn all_history_with_depth_narrows_ancestry_to_depth_per_root() {
            let selection = resolve_history_selection(HistoryArgs {
                all_history: true,
                depth: NonZeroUsize::new(5),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::AllRefs]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors {
                    per_root: NonZeroUsize::new(5)
                }
            );
        }

        #[test]
        fn history_dates_reject_reversed_bounds_and_accept_equal_instants() {
            let error = resolve_history_selection(HistoryArgs {
                since: Some("2025-01-01T00:00:00Z".to_string()),
                until: Some("2024-01-01T00:00:00Z".to_string()),
                ..args()
            })
            .unwrap_err();
            assert_eq!(
                error.diagnostic().code(),
                crate::error::ErrorCode::InvalidArgumentValue
            );
            assert!(
                error
                    .technical_source()
                    .unwrap()
                    .is::<gat_core::history::ReversedTimeWindow>()
            );

            let selection = resolve_history_selection(HistoryArgs {
                since: Some("2025-01-01T00:00:00Z".to_string()),
                until: Some("2025-01-01T01:00:00+01:00".to_string()),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.time.since(), selection.time.until());
            assert!(selection.time.contains(selection.time.since().unwrap()));
        }

        #[test]
        fn since_alone_defaults_to_head_and_walks_ancestors() {
            let selection = resolve_history_selection(HistoryArgs {
                since: Some("2020-01-01".to_string()),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Head]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors { per_root: None }
            );
            assert!(selection.time.since().is_some());
        }

        #[test]
        fn until_alone_defaults_to_head_and_walks_ancestors() {
            let selection = resolve_history_selection(HistoryArgs {
                until: Some("2030-01-01".to_string()),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Head]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors { per_root: None }
            );
            assert!(selection.time.until().is_some());
        }

        /// `--depth` alone (no scope selector) must default its root to
        /// `HEAD`, not to every ref -- only `--all-history` implies that
        /// broader root set.
        #[test]
        fn depth_alone_defaults_to_head_and_bounds_its_ancestry() {
            let selection = resolve_history_selection(HistoryArgs {
                depth: NonZeroUsize::new(5),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Head]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors {
                    per_root: NonZeroUsize::new(5)
                }
            );
        }

        /// `--ancestors` alone (no scope selector) must default its root
        /// to `HEAD`, not to every ref.
        #[test]
        fn ancestors_alone_defaults_to_head_and_walks_unbounded_ancestry() {
            let selection = resolve_history_selection(HistoryArgs {
                ancestors: true,
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Head]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors { per_root: None }
            );
        }

        #[test]
        fn rev_with_since_walks_ancestors_from_that_root_with_the_time_filter() {
            let selection = resolve_history_selection(HistoryArgs {
                rev: vec!["HEAD".to_string()],
                since: Some("2020-01-01".to_string()),
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Revision("HEAD".into())]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors { per_root: None }
            );
            assert!(selection.time.since().is_some());
        }

        #[test]
        fn first_parent_alone_defaults_to_head_ancestors_and_first_parent_mode() {
            let selection = resolve_history_selection(HistoryArgs {
                first_parent: true,
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Head]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors { per_root: None }
            );
            assert_eq!(selection.parents, ParentMode::First);
        }

        #[test]
        fn exclude_rev_alone_defaults_to_head_ancestors_and_hides_the_excluded_revision() {
            let selection = resolve_history_selection(HistoryArgs {
                exclude_rev: vec!["HEAD~1".to_string()],
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.roots, vec![HistoryRoot::Head]);
            assert_eq!(
                selection.traversal,
                HistoryTraversal::Ancestors { per_root: None }
            );
            assert_eq!(selection.excluded, vec!["HEAD~1".into()]);
        }

        /// A pure scope selection (`--rev`/`--branches`/`--tags` alone or
        /// combined) must never accidentally become ancestor traversal
        /// just because more than one scope selector was given.
        #[test]
        fn combined_scope_only_selectors_stay_tips() {
            let selection = resolve_history_selection(HistoryArgs {
                rev: vec!["HEAD".to_string()],
                branches: true,
                tags: true,
                ..args()
            })
            .unwrap()
            .unwrap();
            assert_eq!(selection.traversal, HistoryTraversal::Tips);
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
                listing: crate::output::FileListing::Report(paths),
                ..
            } = &outcome
            else {
                panic!("expected a listed-files report");
            };
            assert_eq!((paths.total(), paths.retained().len()), (25, retained));
            let paths = paths.retained();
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
            assert_eq!(text.contains("(... 6 more rows)"), omitted);
            assert_eq!(text.contains("data-24.bin"), full);
            assert!(text.contains("25 files"));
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
        let url = gat_io::remote_file_url_for_test(remote_dir.path());
        remote_add_with_default(&repo, "origin", url).unwrap();
        let selection = Selection::root();
        gat_command::push(
            &repo,
            gat_command::PushRequest {
                selection: Some(&selection),
                remote: None,
                source: gat_command::PushSource::Current,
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

    /// Every [`AppError`] variant converts to a [`Failure`] whose
    /// diagnostic is specific, stable, and mentions no low-level/
    /// third-party text (there is none to mention -- `AppError` carries
    /// no technical source at all), directly, without going through the
    /// full CLI dispatch path.
    #[test]
    fn every_app_error_variant_converts_to_a_specific_diagnostic() {
        let history: Failure = AppError::HistoryRequiresRemote.into();
        assert_eq!(
            history.diagnostic().summary(),
            "History flags require `--remote`"
        );
        assert!(history.diagnostic().detail().is_some());
        assert_eq!(history.diagnostic().hints().len(), 1);

        let fetch: Failure = AppError::DryRunConflictsWithFetch.into();
        assert!(fetch.diagnostic().summary().contains("--dry-run"));
        assert!(fetch.diagnostic().summary().contains("--fetch"));

        let repair: Failure = AppError::DryRunConflictsWithRepair.into();
        assert!(repair.diagnostic().summary().contains("--dry-run"));
        assert!(repair.diagnostic().summary().contains("--repair"));
    }

    /// Every `Failure` produced from an `AppError` still exits `1`, same
    /// as any other application failure: app-level policy
    /// errors don't get their own exit-code carve-out.
    #[test]
    fn app_error_failures_still_exit_code_one() {
        let failure: Failure = AppError::HistoryRequiresRemote.into();
        assert_eq!(failure.exit_code(), 1);
    }

    #[test]
    fn reject_dry_run_conflicts_allows_every_non_conflicting_combination() {
        assert!(reject_dry_run_conflicts(false, false, false).is_ok());
        assert!(reject_dry_run_conflicts(true, false, false).is_ok());
        assert!(reject_dry_run_conflicts(false, true, false).is_ok());
        assert!(reject_dry_run_conflicts(false, false, true).is_ok());
    }

    #[test]
    fn reject_dry_run_conflicts_rejects_dry_run_with_fetch() {
        let err = reject_dry_run_conflicts(true, true, false).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.diagnostic().summary().contains("--fetch"));
    }

    #[test]
    fn reject_dry_run_conflicts_rejects_dry_run_with_repair() {
        let err = reject_dry_run_conflicts(true, false, true).unwrap_err();
        assert_eq!(err.exit_code(), 1);
        assert!(err.diagnostic().summary().contains("--repair"));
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
