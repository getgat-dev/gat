use crate::lifecycle::Surface;
use crate::output::{FileListing, RecordFormat};
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{ArgMatches, Args, FromArgMatches, Parser, Subcommand, ValueEnum};
use gat_command::{CachePurge, CleanTarget, LockRepairRequest, RecoveryChoice, RepairTarget};
use gat_core::config::ConfigScope;
use gat_core::git::ManagedHook;
use std::marker::PhantomData;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "gat",
    bin_name = "gat",
    version,
    about = "Simple, fast, versioned large-file storage for Git.",
    max_term_width = 100,
    styles = crate::output::CLAP_STYLES
)]
pub struct Cli {
    /// Show all rows and complete details
    #[arg(short = 'o', long, global = true, display_order = 900)]
    pub full_output: bool,

    /// Disable progress bars and spinners
    #[arg(short = 'p', long, global = true, display_order = 901)]
    pub no_progress: bool,

    #[command(subcommand)]
    pub command: Command,
}

// Clap uses doc comments on flattened Args as the enclosing command's
// description when building it on demand. Keep help on commands and fields.
#[derive(Args, Clone, Copy, Debug, Default)]
pub struct ConfigScopeArgs {
    /// Write user-wide settings in `~/.gat/gat.yaml`
    #[arg(help_heading = "Configuration scope", long, group = "config_scope")]
    global: bool,
    /// Write shared settings in `gat.yaml` (default)
    #[arg(help_heading = "Configuration scope", long, group = "config_scope")]
    project: bool,
    /// Write clone-specific settings in `.gat/gat.yaml`
    #[arg(help_heading = "Configuration scope", long, group = "config_scope")]
    local: bool,
}

impl ConfigScopeArgs {
    /// Resolves the flags to a [`ConfigScope`], defaulting to `Project`
    /// when none was passed.
    #[must_use]
    pub const fn resolve(self) -> ConfigScope {
        if self.global {
            ConfigScope::Global
        } else if self.local {
            ConfigScope::Local
        } else {
            ConfigScope::Project
        }
    }
}

// The app turns these raw flags into a HistorySelection. Scope chooses
// roots. Traversal chooses how far to follow their ancestors. For example,
// --rev v1 selects a single tip, while --rev v1 --depth 5 selects that tip
// and up to four ancestors. Traversal alone starts at HEAD. Date filters,
// --first-parent and --exclude-rev imply a walk, as does --all-history.
#[derive(Args, Clone, Debug, Default)]
pub struct HistoryArgs {
    /// Select a commit, tag or branch tip (repeatable)
    ///
    /// For example, `--rev v1.2 --depth 5` visits that commit and up to four ancestors. Combine tips with `--branches` or `--tags`.
    #[arg(long = "rev", conflicts_with = "all_history")]
    pub(crate) rev: Vec<String>,
    /// Select all local and remote-tracking branch tips
    ///
    /// Use `--rev origin/main` for one branch. Add `--ancestors` to include history.
    #[arg(long, conflicts_with = "all_history")]
    pub(crate) branches: bool,
    /// Select all tags that point to commits
    ///
    /// Add `--ancestors` to include history. Broken refs stop selection.
    #[arg(long, conflicts_with = "all_history")]
    pub(crate) tags: bool,
    /// Walk every commit-bearing ref and its ancestors
    ///
    /// Includes refs beyond branches and tags. Use `--depth` to limit the walk. Conflicts with other tip selectors.
    #[arg(long = "all-history")]
    pub(crate) all_history: bool,
    /// Walk all ancestors of each selected tip (default tip is HEAD)
    #[arg(long, conflicts_with = "depth")]
    pub(crate) ancestors: bool,
    /// Visit up to this many commits per tip, including the tip
    ///
    /// Use a positive integer. Starts at HEAD if no tip is specified and visits closest ancestors first. Commits outside a date filter still count toward the limit.
    #[arg(long, value_parser = parse_depth)]
    pub(crate) depth: Option<std::num::NonZeroUsize>,
    /// Include commits on or after this date
    ///
    /// Walks from the selected tips or HEAD. Accepts Git dates such as `2024-01-01` or `2 weeks ago`.
    #[arg(long)]
    pub(crate) since: Option<String>,
    /// Include commits on or before this date
    ///
    /// Walks history from the selected tips or HEAD.
    #[arg(long)]
    pub(crate) until: Option<String>,
    /// Walk only first parents from the selected tips or HEAD
    #[arg(long)]
    pub(crate) first_parent: bool,
    /// Walk history excluding this revision and its ancestors (repeatable)
    ///
    /// Starts at HEAD when no tip is specified.
    #[arg(long = "exclude-rev", value_name = "REV")]
    pub(crate) exclude_rev: Vec<String>,
}

// `gat status` checks history against a remote only: the local comparison
// is between the working lock and the Git index.
#[derive(Args, Clone, Debug, Default)]
#[command(mut_group("HistoryArgs", |group| group.requires("remote")))]
pub struct RemoteHistoryArgs {
    #[command(flatten)]
    pub(crate) selection: HistoryArgs,
}

fn parse_depth(value: &str) -> Result<std::num::NonZeroUsize, &'static str> {
    value.parse().map_err(|_| "use a positive integer like 5")
}

fn parse_hook(value: &str) -> Result<ManagedHook, &'static str> {
    ManagedHook::ALL
        .into_iter()
        .find(|hook| hook.as_str() == value)
        .ok_or("Gat does not manage this hook")
}

// Commands share these inline selectors. Each command describes its own
// default scope when no selector is given.
#[derive(Args, Clone, Debug, Default)]
pub struct SelectionArgs {
    /// Select a file or subtree
    ///
    /// For repository operations, paths are relative to the current directory. Any inline selector replaces the configured selection. Use `--path .` at the repository root for all paths.
    #[arg(help_heading = "Path selection", long)]
    path: Option<PathBuf>,
    /// Include matching paths under `--path` (repeatable)
    ///
    /// Use `*.bin` for immediate children or `**/*.bin` for recursive matches. The default includes everything.
    #[arg(help_heading = "Path selection", long, value_name = "GLOB")]
    include: Vec<String>,
    /// Exclude matching paths under `--path` (repeatable)
    ///
    /// Exclusions take precedence over includes.
    #[arg(help_heading = "Path selection", long, value_name = "GLOB")]
    exclude: Vec<String>,
}

// A repository operation uses either one named selection or inline selectors.
#[derive(Args, Clone, Debug, Default)]
pub struct RepositorySelectionArgs {
    /// Use this saved selection without changing the default
    ///
    /// Applies to this operation only.
    #[arg(
        help_heading = "Path selection",
        long = "selection",
        conflicts_with_all = ["path", "include", "exclude"]
    )]
    pub(crate) name: Option<String>,
    #[command(flatten)]
    pub(crate) inline: SelectionArgs,
}

impl SelectionArgs {
    /// The `--path` as typed, if given. Each consumer decides what omission
    /// selects.
    pub(crate) fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    pub(crate) const fn is_explicit(&self) -> bool {
        self.path.is_some() || !self.include.is_empty() || !self.exclude.is_empty()
    }

    /// The raw `--include` globs.
    pub(crate) fn include_globs(&self) -> &[String] {
        &self.include
    }

    /// The raw `--exclude` globs.
    pub(crate) fn exclude_globs(&self) -> &[String] {
        &self.exclude
    }
}

#[cfg(test)]
impl SelectionArgs {
    /// Builds `SelectionArgs` directly, for tests that construct
    /// selection-carrying actions instead of parsing a command line.
    pub(crate) fn new(path: PathBuf, include: Vec<String>, exclude: Vec<String>) -> Self {
        Self {
            path: Some(path),
            include,
            exclude,
        }
    }
}

#[derive(Subcommand)]
#[command(defer = true)]
pub enum Command {
    /// Set up this clone's cache, Git hooks and `gat.lock` merge driver.
    /// The hooks run `gat sync` after checkout, merge and history rewrites.
    /// The driver merges independent lock changes automatically.
    ///
    /// Run again to apply different options. A `--no-*` flag removes the
    /// corresponding integration. Omitting it installs that integration.
    /// Gat creates a starter `.gatignore` if missing. While Gat manages
    /// `.gitignore`, Git merges its rules by union.
    #[command(
        about = "Initialize Gat with hooks, merge support, and a local cache.",
        long_about
    )]
    Init {
        /// Remove Gat's Git hooks or leave them disabled
        ///
        /// Removes managed blocks in `post-checkout`, `post-merge` and `post-rewrite`.
        #[arg(long)]
        no_hooks: bool,

        /// Remove the `gat.lock` merge driver or leave it disabled
        ///
        /// Removes the Git configuration and managed lock attributes for the driver.
        #[arg(long)]
        no_merge_driver: bool,

        /// Create a commented example `gat.yaml` if the project has none
        #[arg(long)]
        example_config: bool,
    },

    /// Store file content in the local cache and record each path in `gat.lock`.
    /// For example, `gat add data` tracks eligible files under `data`.
    ///
    /// Gat uses `.gatignore` for exclusions and normally updates the root
    /// `.gitignore` to keep tracked files out of Git. Paths already tracked by
    /// Git, repository infrastructure, mount-owned paths and symlinks are refused.
    #[command(
        about = "Track files and directories and store them in the local cache.",
        long_about
    )]
    Add {
        /// Files, directories, or glob patterns to track
        ///
        /// Relative to the current directory, like Git; tracked paths are
        /// stored relative to the repository root. `*.bin` matches only the
        /// current directory; `**/*.bin` matches recursively.
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Include ignored paths within the selected scope
        ///
        /// Bypass `.gatignore` for all matching paths, including files inside
        /// selected directories. All other restrictions still apply.
        #[arg(short, long)]
        force: bool,
    },

    /// Remove matching entries from `gat.lock` and delete their working files.
    /// Use `gat rm --cached <path>` to keep local files. Patterns match lock
    /// entries even when the working files are absent. If any selected file
    /// has local edits, nothing is removed unless `--force` is given.
    #[command(
        about = "Stop tracking files or directories, optionally keeping local files.",
        long_about
    )]
    Rm {
        /// Tracked files, directories, or glob patterns to stop tracking
        ///
        /// Relative to the current directory, like Git. `*.bin` matches only
        /// the current directory; `**/*.bin` matches recursively.
        #[arg(required = true)]
        paths: Vec<PathBuf>,

        /// Keep working files when removing their lock entries
        #[arg(long, conflicts_with = "force")]
        cached: bool,

        /// Delete working files even if they have local edits
        ///
        /// The edits cannot be recovered.
        #[arg(short, long)]
        force: bool,
    },

    /// Manage named storage endpoints with `list`, `add`, `update`,
    /// `remove`, and `show`, like `gat route` and `gat mount`.
    /// Choose the optional default with `gat remote default <name>`.
    /// Adding a remote never chooses a default. Mutations write the project
    /// scope unless `--global` or `--local` is selected. URL templates
    /// may contain `${VAR}` references expanded immediately before use.
    #[command(
        about = "Configure remote storage including local file remotes.",
        long_about
    )]
    Remote {
        #[command(subcommand)]
        action: RemoteAction,
    },

    /// Manage named path selections and the default selection.
    #[command(
        about = "Manage named path selections and the default selection.",
        long_about
    )]
    Selection {
        #[command(subcommand)]
        action: SelectionAction,
    },

    /// Read an effective setting and its source, or save a value in the
    /// project configuration by default. For example, `gat config cache.location`
    /// shows the active cache location.
    ///
    /// Supply each list item as a separate argument. Use `--clear` to save
    /// an empty list where allowed, or `--unset` to restore inheritance.
    /// Manage resources with `gat remote`, `gat mount`, `gat route` and `gat selection`.
    #[command(
        about = "View or update configuration settings in `gat.yaml`.",
        long_about
    )]
    Config {
        /// Setting to read or write, such as `cache.location`
        key: String,
        /// New values: one for a scalar key, or one per list element
        ///
        /// To read the effective value and its source, supply only the key.
        values: Vec<String>,

        /// Persist an explicit empty list (list-valued keys only)
        ///
        /// Writes to the selected scope. Mutually exclusive with `--unset`
        /// and with passing values.
        #[arg(long, conflicts_with_all = ["unset", "values"])]
        clear: bool,
        /// Remove the key from the selected scope
        ///
        /// The key then inherits from lower layers or uses its built-in
        /// default. Mutually exclusive with `--clear` and with passing values.
        #[arg(long, conflicts_with_all = ["clear", "values"])]
        unset: bool,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },

    /// Compare `gat.lock` with Git's index and check local cache availability.
    /// Use `gat sync --dry-run` to check working files for edits or deletions.
    ///
    /// With `--remote`, check object presence at each destination. By default
    /// Gat reads the current lock, including uncommitted changes. History
    /// options require `--remote` and select committed locks only.
    #[command(
        about = "Compare `gat.lock` with Git's index. Use `gat sync --dry-run` for working files.",
        long_about
    )]
    Status {
        #[command(flatten)]
        selection: RepositorySelectionArgs,

        /// Check remote object presence instead of local status
        ///
        /// With `--remote`, each path uses its most specific route or the
        /// repository default. Use `--remote <NAME>` to check all selected
        /// paths against one remote.
        #[arg(long, num_args = 0..=1)]
        remote: Option<Option<String>>,

        #[command(flatten, next_help_heading = "Remote history")]
        history: RemoteHistoryArgs,
    },

    /// Compare the working `gat.lock` with HEAD or a specified revision.
    /// With two revisions, compare their committed locks directly. For
    /// example, `gat diff HEAD~2 HEAD` shows changes over two commits.
    /// Run `gat sync --dry-run` to check working files.
    #[command(
        about = "Compare tracked files across revisions or against the working lock.",
        long_about
    )]
    Diff {
        /// First revision to compare (default: `HEAD`)
        ///
        /// When only this is given, compares it against the working
        /// `gat.lock`.
        rev1: Option<String>,
        /// Second revision to compare `rev1` against
        ///
        /// Defaults to the working (unstaged) `gat.lock` when omitted.
        rev2: Option<String>,

        #[command(flatten)]
        selection: RepositorySelectionArgs,
    },

    /// List paths in the current `gat.lock`, including missing working files.
    /// Use `gat ls --format jsonl` for scripts.
    #[command(
        name = "ls-files",
        visible_alias = "ls",
        about = "List files with optional path and glob filters.",
        long_about
    )]
    LsFiles {
        /// Output format
        #[arg(long, value_enum, default_value_t, hide_default_value = true)]
        format: ListFormat,

        #[command(flatten)]
        selection: RepositorySelectionArgs,
    },

    /// Upload objects from the current `gat.lock`, including uncommitted
    /// changes. For one destination, use `gat push --remote origin`.
    ///
    /// If both the remote and cache lack an object, Gat can recover it from
    /// a working file that matches the current lock. History options select
    /// committed locks only and use cached objects. A shallow clone can
    /// cover only local history. Gat checks each object once per destination.
    #[command(about = "Upload tracked objects to remote storage.", long_about)]
    Push {
        #[command(flatten)]
        selection: RepositorySelectionArgs,
        /// Remote to push to, overriding path routing
        ///
        /// When omitted, routes choose storage by path, with the configured
        /// default remote as fallback.
        #[arg(long)]
        remote: Option<String>,

        #[command(flatten, next_help_heading = "History")]
        history: HistoryArgs,
    },

    /// Download objects from the current `gat.lock` into the local cache.
    /// Gat leaves working files unread and unchanged. Use `gat fetch --path data`
    /// for a subtree.
    ///
    /// History options select committed locks only. A shallow clone can
    /// cover only local history.
    #[command(
        about = "Download objects from remote storage into the local cache.",
        long_about
    )]
    Fetch {
        #[command(flatten)]
        selection: RepositorySelectionArgs,
        /// Remote to fetch from, overriding path routing
        ///
        /// When omitted, routes choose storage by path, with the configured
        /// default remote as fallback.
        #[arg(long)]
        remote: Option<String>,

        #[command(flatten, next_help_heading = "History")]
        history: HistoryArgs,
    },

    /// Recover missing objects from matching working files, download the
    /// rest, then reconcile working files with the current `gat.lock`.
    /// Use `gat pull --path data` for a subtree.
    ///
    /// History options also download historical objects. A shallow clone can
    /// cover only local history. Working files always follow the current lock.
    /// Use `gat fetch` to download content without changing working files.
    #[command(
        about = "Download objects and materialize files in the working tree.",
        long_about
    )]
    Pull {
        #[command(flatten)]
        selection: RepositorySelectionArgs,
        /// Remote to pull from, overriding path routing
        ///
        /// When omitted, routes choose storage by path, with the configured
        /// default remote as fallback.
        #[arg(long)]
        remote: Option<String>,

        #[command(flatten, next_help_heading = "History")]
        history: HistoryArgs,
    },

    /// Delete objects outside the union of selected Git histories and the current
    /// working lock. Additional repositories must be supplied explicitly with
    /// `--repository`. Shared storage users are not discovered automatically.
    /// Start with `gat gc --dry-run`. Remote deletion and deletion with
    /// incomplete history require `--unsafe`.
    #[command(
        about = "Remove objects from the local cache or remote storage.",
        long_about
    )]
    Gc {
        /// Keep only the working lock and `--repository` HEAD locks
        ///
        /// Keeps the current working lock and the HEAD locks of additional
        /// repositories. Conflicts with every history selection or traversal flag.
        #[arg(long, help_heading = "History", conflicts_with_all = ["rev", "branches", "tags", "all_history", "ancestors", "depth", "since", "until", "first_parent", "exclude_rev"])]
        no_history: bool,

        /// Show what would be deleted without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Allow remote deletion and override incomplete inspection
        ///
        /// Objects still needed by unlisted repositories or earlier history
        /// can be lost. Check the preview and back up shared storage first.
        #[arg(long = "unsafe")]
        r#unsafe: bool,
        /// Collect this remote instead of the local cache
        ///
        /// Deleting remote objects requires `--unsafe`.
        #[arg(long)]
        remote: Option<String>,

        /// Additional Git repository whose selected history is protected
        ///
        /// Repeat for multiple repositories. Local paths and Git URLs are cloned
        /// into temporary repositories; uncommitted peer changes are not included.
        #[arg(long = "repository", value_name = "REPO")]
        repositories: Vec<String>,

        #[command(flatten, next_help_heading = "History")]
        history: HistoryArgs,
    },

    /// Restore, replace or remove working files to match `gat.lock`. Preview
    /// changes with `gat sync --dry-run`. Local edits are preserved by default.
    ///
    /// Gat keeps files that match the lock and can rebuild missing cache
    /// objects from their verified bytes. Use `gat system repair cache` to
    /// check for missing objects across the whole lock without changing files.
    ///
    /// Downloads require `--fetch`, `--repair`, `sync.auto_fetch` or
    /// `sync.auto_repair`. Without selectors, Gat uses the
    /// default selection or the whole repository. Sync also applies changes to
    /// `lock.shard_levels`.
    #[command(
        about = "Reconcile working files with `gat.lock` using the cache by default.",
        long_about
    )]
    Sync {
        #[command(flatten)]
        selection: RepositorySelectionArgs,

        /// Overwrite or remove conflicting files at tracked paths
        ///
        /// Without this flag, locally modified files are left untouched and
        /// reported as conflicts.
        #[arg(long)]
        force: bool,

        /// Show what would change without changing anything
        ///
        /// Reports cache objects that could be recovered, working files that
        /// would change, and unresolved paths. Skips downloads and repairs.
        #[arg(long, conflicts_with_all = ["fetch", "repair"])]
        dry_run: bool,

        /// Trust recorded state for files whose tracked content is unchanged
        ///
        /// By default Gat checks the metadata of every selected file and
        /// hashes content when needed. Files that would be replaced or
        /// removed are always checked.
        #[arg(long)]
        trust_state: bool,

        /// Download missing objects this sync needs, then write their files
        ///
        /// Downloads only content still needed to update working files.
        /// Use `gat fetch` or `gat pull` to fill the whole selection's cache.
        /// Equivalent to `gat config sync.auto_fetch true` for one run.
        #[arg(long)]
        fetch: bool,

        /// Download replacements for corrupt cache objects found during sync
        #[arg(long)]
        repair: bool,

        /// Remote for `--fetch` or `--repair`, overriding path routing
        ///
        /// Fetches missing and repairs corrupted cache objects from this
        /// remote. When omitted, routes choose storage by path, with the
        /// configured default remote as fallback. Only meaningful with
        /// `--fetch`, `--repair`, `sync.auto_fetch` or `sync.auto_repair`.
        #[arg(long)]
        remote: Option<String>,

        /// Recreate up-to-date files with the current materialization strategy
        ///
        /// Rewrites every selected clean file, potentially moving large
        /// amounts of data. Forces validation even with `sync.trust_state`.
        /// Preview with `--dry-run`. Adding `--force` can overwrite local edits.
        #[arg(long)]
        rematerialize: bool,
    },

    /// Inspect, repair or clean the lock, local state, cache and Git integration.
    /// Start with `gat system inspect`. Omit the scope to include all domains.
    #[command(
        about = "Inspect, repair, or clean internals and local cache state.",
        long_about
    )]
    System {
        #[command(subcommand)]
        action: SystemAction,
    },

    /// Internal: invoked by Gat's installed Git hooks
    /// (`post-checkout`/`post-merge`/`post-rewrite`) as `gat hook <name>
    /// "$@"`. Runs the same reconciliation as `gat sync`, but never exits
    /// nonzero for recoverable per-file conditions (local modifications,
    /// missing cache objects) since Git has already completed the
    /// checkout/merge/rewrite by the time the hook runs.
    #[command(hide = true)]
    Hook {
        /// Hook being invoked: `post-checkout`, `post-merge`, or
        /// `post-rewrite`.
        #[arg(value_parser = parse_hook)]
        name: ManagedHook,
        /// Raw arguments Git passed to the hook.
        args: Vec<String>,
    },

    /// Git's custom merge-driver protocol entrypoint for `gat.lock`,
    /// installed by `gat init` as `merge.gat-lock.driver` and invoked by
    /// Git as `gat merge-driver %O %A %B`. Performs a
    /// three-way semantic merge of `gat.lock` (or one `gat.lock/` shard
    /// file) keyed by canonical tracked path instead of Git's default
    /// line-oriented text merge, and writes the clean result back to
    /// `ours`. Exits nonzero, leaving `ours` conflict-marker-free but
    /// unresolved, if the same path changed incompatibly on both sides.
    #[command(hide = true)]
    MergeDriver {
        /// `%O`: the common-ancestor version of the lock file.
        ancestor: PathBuf,
        /// `%A`: our version; also where Git expects the merge result.
        ours: PathBuf,
        /// `%B`: their version.
        theirs: PathBuf,
    },

    /// Rename or move a tracked file or directory: updates the `gat.lock`
    /// rows, moves the real files on disk, and updates `.gitignore` — like
    /// `git mv`, but for Gat-tracked paths. Both paths must be within the
    /// repository; moving into an existing directory (`gat mv a dir/`) is
    /// not supported, name the destination file/directory explicitly.
    #[command(about = "Move or rename files and update `gat.lock`.", long_about)]
    Mv {
        /// Tracked file or directory to rename or move
        ///
        /// Relative to the current directory, like Git.
        src: PathBuf,
        /// New path for `src`
        ///
        /// Relative to the current directory, like Git. Must name the
        /// destination explicitly (not an existing directory to move into).
        dst: PathBuf,
        /// Replace an existing destination file instead of failing
        ///
        /// For a tracked destination, also replace its lock entry and local
        /// state. The destination cannot be an existing directory.
        #[arg(long)]
        force: bool,
    },

    /// Import tracked paths from another Git repository. The mount owns
    /// its target subtree. Only mount commands change the imported lock entries.
    ///
    /// Adding or updating a mount normally sets up a remote and route for
    /// its target. Use `--no-setup` to skip this or `--remote` to select storage.
    /// Routes remain independent. The repository default stays unchanged.
    #[command(
        about = "Import files from another Git repository by path.",
        long_about
    )]
    Mount {
        #[command(subcommand)]
        action: MountAction,
    },

    /// Select storage by tracked path. The most specific matching route wins,
    /// then the repository default (`*` in `gat route list`).
    /// Use `gat route update <name> --remote <remote>` to change the destination.
    #[command(about = "Route files to specific storage remotes by path.", long_about)]
    Route {
        #[command(subcommand)]
        action: RouteAction,
    },
}

impl Command {
    /// Whether Git itself invokes this command (`hook`, `merge-driver`).
    /// Such invocations never show transient progress or an interruption
    /// notice.
    #[must_use]
    pub const fn is_git_entrypoint(&self) -> bool {
        matches!(self, Self::Hook { .. } | Self::MergeDriver { .. })
    }

    /// Where this command finishes an interrupted mount transaction.
    #[must_use]
    pub const fn mount_recovery(&self) -> MountRecovery {
        match self {
            Self::Add { .. }
            | Self::Rm { .. }
            | Self::Mv { .. }
            | Self::Push { .. }
            | Self::Fetch { .. }
            | Self::Pull { .. }
            | Self::Sync { dry_run: false, .. }
            | Self::Hook { .. } => MountRecovery::AtAcquisition,
            Self::Status { .. }
            | Self::Diff { .. }
            | Self::LsFiles { .. }
            | Self::Sync { dry_run: true, .. }
            | Self::Gc { dry_run: true, .. } => MountRecovery::Refused,
            Self::Init { .. }
            | Self::Remote { .. }
            | Self::Selection { .. }
            | Self::Config { .. }
            | Self::Gc { dry_run: false, .. }
            | Self::Mount { .. }
            | Self::Route { .. } => MountRecovery::Upfront,
            Self::System { .. } | Self::MergeDriver { .. } => MountRecovery::Never,
        }
    }

    /// The lifecycle surface this command's dispatch observes. The lifecycle
    /// registry decides whether it warrants a notice.
    #[must_use]
    pub const fn lifecycle_surface(&self) -> Surface<'static> {
        Surface::Command(match self {
            Self::Init { .. } => "init",
            Self::Add { .. } => "add",
            Self::Rm { .. } => "rm",
            Self::Remote { .. } => "remote",
            Self::Selection { .. } => "selection",
            Self::Config { .. } => "config",
            Self::Status { .. } => "status",
            Self::Diff { .. } => "diff",
            Self::LsFiles { .. } => "ls-files",
            Self::Push { .. } => "push",
            Self::Fetch { .. } => "fetch",
            Self::Pull { .. } => "pull",
            Self::Gc { .. } => "gc",
            Self::Sync { .. } => "sync",
            Self::System { .. } => "system",
            Self::Hook { .. } => "hook",
            Self::MergeDriver { .. } => "merge-driver",
            Self::Mv { .. } => "mv",
            Self::Mount { .. } => "mount",
            Self::Route { .. } => "route",
        })
    }
}

/// Where a command finishes a mount transaction that an interrupted
/// invocation left pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountRecovery {
    /// Dispatch recovers before running the command.
    Upfront,
    /// The command's acquisition barrier recovers under the same repository
    /// lock that captures its configuration and state.
    AtAcquisition,
    /// The command changes nothing. Observing the repository reports the
    /// pending transaction instead of finishing it.
    Refused,
    /// The command must not recover: system repair must see an interrupted
    /// reshape before anything else touches the lock, and the Git merge
    /// driver works only on the files Git hands it.
    Never,
}

#[derive(Subcommand, Clone, Debug)]
pub enum SystemAction {
    /// Report system health and findings without changing anything.
    #[command(long_about)]
    Inspect(SystemInspectArgs),
    /// Repair local state and recover interrupted lock changes.
    ///
    /// Rebuilds local databases and managed `.gitignore` rules as needed.
    /// Cache repair also recovers missing objects from regular files that
    /// match the current lock, even when local state is missing.
    /// Run `gat system inspect lock` before choosing which
    /// copy of `gat.lock` to restore. Omit the scope to check all domains.
    #[command(long_about)]
    Repair(Checked<SystemRepairArgs, RepairTarget>),
    /// Remove disposable state. Explicit purge flags can delete needed files.
    ///
    /// The default removes disposable artifacts only. Even `all` requires
    /// separate purge flags to delete cached objects or unverified temporary files.
    #[command(long_about)]
    Clean(Checked<SystemCleanArgs, CleanTarget>),
}

/// How `gat ls-files` writes the selected tracked files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ListFormat {
    /// Report with a heading, limited rows, hints, and a count
    #[default]
    Default,
    /// One `gat.lock` row per file, with a tab between the object ID and escaped path
    Raw,
    /// Every file as a JSON Lines object with `path` and `oid`
    Jsonl,
}

impl ListFormat {
    /// An empty listing in this format; a report is bounded unless
    /// `full_output`.
    #[must_use]
    pub const fn listing(self, full_output: bool) -> FileListing {
        match self {
            Self::Default => FileListing::report(full_output),
            Self::Raw => FileListing::records(RecordFormat::Raw),
            Self::Jsonl => FileListing::records(RecordFormat::Jsonl),
        }
    }
}

/// Which `gat system` maintenance domain to target. `all` (or omitting the
/// scope entirely) means every domain.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SystemScope {
    Lock,
    State,
    Cache,
    Git,
    All,
}

impl From<SystemScope> for gat_command::SystemScope {
    fn from(scope: SystemScope) -> Self {
        match scope {
            SystemScope::Lock => Self::Lock,
            SystemScope::State => Self::State,
            SystemScope::Cache => Self::Cache,
            SystemScope::Git => Self::Git,
            SystemScope::All => Self::All,
        }
    }
}

impl From<SystemAction> for gat_command::SystemRequest {
    fn from(action: SystemAction) -> Self {
        match action {
            SystemAction::Inspect(args) => {
                Self::Inspect(args.scope.unwrap_or(SystemScope::All).into())
            }
            SystemAction::Repair(args) => Self::Repair(args.value),
            SystemAction::Clean(args) => Self::Clean(args.value),
        }
    }
}

/// Arguments of type `A` that parse only if they form a valid `T`, for rules
/// between an option and a positional value that Clap cannot declare.
#[derive(Clone, Debug)]
pub struct Checked<A, T> {
    value: T,
    args: PhantomData<A>,
}

impl<A, T> FromArgMatches for Checked<A, T>
where
    A: FromArgMatches,
    T: TryFrom<A, Error = clap::Error>,
{
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, clap::Error> {
        Ok(Self {
            value: A::from_arg_matches(matches)?.try_into()?,
            args: PhantomData,
        })
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl<A, T> Args for Checked<A, T>
where
    A: Args,
    T: TryFrom<A, Error = clap::Error>,
{
    fn augment_args(command: clap::Command) -> clap::Command {
        A::augment_args(command)
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        A::augment_args_for_update(command)
    }
}

/// `option` does not apply to `scope`; `usage` names the commands it works with.
fn scope_conflict(option: &str, scope: SystemScope, usage: &'static str) -> clap::Error {
    let mut error = clap::Error::new(ErrorKind::ArgumentConflict);
    error.insert(
        ContextKind::InvalidArg,
        ContextValue::String(option.to_owned()),
    );
    if let Some(value) = scope.to_possible_value() {
        error.insert(
            ContextKind::PriorArg,
            ContextValue::String(value.get_name().to_owned()),
        );
    }
    error.insert(
        ContextKind::Usage,
        ContextValue::StyledStr(format!("Usage: {usage}").into()),
    );
    error
}

#[derive(Args, Clone, Debug, Default)]
pub struct SystemInspectArgs {
    /// Maintenance domain to inspect (`all` by default).
    #[arg(value_enum)]
    pub scope: Option<SystemScope>,
}

#[derive(Args, Clone, Debug, Default)]
pub struct SystemRepairArgs {
    /// Maintenance domain to repair (`all` by default).
    #[arg(value_enum)]
    pub scope: Option<SystemScope>,
    /// Restore the backup left by an interrupted `gat.lock` reshape
    ///
    /// Use with `gat system repair lock` to restore the validated backup.
    #[arg(long, group = "recovery")]
    pub restore_backup: bool,
    /// Promote the staged target left by an interrupted `gat.lock` reshape
    ///
    /// Use with `gat system repair lock` to adopt the validated staged lock.
    #[arg(long, group = "recovery")]
    pub promote_staged: bool,
    /// Transaction ID reported by `gat system inspect lock`
    ///
    /// Use with `gat system repair lock` when more than one interrupted
    /// transaction exists.
    #[arg(long, value_name = "ID", requires = "recovery")]
    pub transaction: Option<String>,
}

impl TryFrom<SystemRepairArgs> for RepairTarget {
    type Error = clap::Error;

    fn try_from(args: SystemRepairArgs) -> Result<Self, Self::Error> {
        let (choice, option) = if args.restore_backup {
            (Some(RecoveryChoice::RestoreBackup), "--restore-backup")
        } else if args.promote_staged {
            (Some(RecoveryChoice::PromoteStaged), "--promote-staged")
        } else {
            (None, "")
        };
        let scope = args.scope.unwrap_or(SystemScope::All);
        if choice.is_some() && scope != SystemScope::Lock {
            let usage = "gat system repair lock <--restore-backup|--promote-staged>";
            return Err(scope_conflict(option, scope, usage));
        }
        Ok(match scope {
            SystemScope::Lock => Self::Lock(LockRepairRequest {
                choice,
                transaction: args.transaction,
            }),
            SystemScope::State => Self::State,
            SystemScope::Cache => Self::Cache,
            SystemScope::Git => Self::Git,
            SystemScope::All => Self::All,
        })
    }
}

#[derive(Args, Clone, Debug, Default)]
pub struct SystemCleanArgs {
    /// Maintenance domain to clean (`all` by default).
    #[arg(value_enum)]
    pub scope: Option<SystemScope>,
    /// Remove temporary cache files, including files still being written
    ///
    /// Stop other writers using this cache first. Purging can interrupt an add or fetch.
    #[arg(long)]
    pub purge_temporary: bool,
    /// Delete all cached objects, possibly the only copy of unpublished content
    ///
    /// Upload or back up needed content before purging. Shared caches affect
    /// every repository using them.
    #[arg(long)]
    pub purge_objects: bool,
}

impl TryFrom<SystemCleanArgs> for CleanTarget {
    type Error = clap::Error;

    fn try_from(args: SystemCleanArgs) -> Result<Self, Self::Error> {
        let purge = CachePurge {
            temporary: args.purge_temporary,
            objects: args.purge_objects,
        };
        let target = match args.scope.unwrap_or(SystemScope::All) {
            SystemScope::Cache => return Ok(Self::Cache(purge)),
            SystemScope::All => return Ok(Self::All(purge)),
            SystemScope::Lock => Self::Lock,
            SystemScope::State => Self::State,
            SystemScope::Git => Self::Git,
        };
        let option = match purge {
            CachePurge { objects: true, .. } => "--purge-objects",
            CachePurge {
                temporary: true, ..
            } => "--purge-temporary",
            _ => return Ok(target),
        };
        Err(scope_conflict(
            option,
            args.scope.unwrap_or(SystemScope::All),
            "gat system clean [cache|all] [OPTIONS]",
        ))
    }
}

#[derive(Subcommand)]
pub enum SelectionAction {
    /// List effective selections and mark the default.
    #[command(long_about)]
    List,
    /// Show a selection, its filters, and defining scope.
    #[command(long_about)]
    Show {
        /// Saved selection name.
        name: String,
    },
    /// Save a complete selection without changing the default.
    ///
    /// `--path .` selects the current directory (the whole repository when run from its root).
    /// Filters may match no files yet.
    #[command(
        long_about,
        override_usage = "gat selection add <NAME> [OPTIONS]",
        group(clap::ArgGroup::new("definition")
            .args(["path", "include", "exclude"])
            .required(true)
            .multiple(true)),
        after_help = "Supply at least one of `--path`, `--include` or `--exclude`."
    )]
    Add {
        /// Saved selection name.
        name: String,
        #[command(flatten)]
        selection: SelectionArgs,
        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Update a saved selection. Omitted fields are preserved.
    #[command(
        long_about,
        override_usage = "gat selection update <NAME> [OPTIONS]",
        after_help = "Supply at least one change using a path, a filter or a clear option.",
        group(clap::ArgGroup::new("changes")
            .args(["path", "include", "exclude", "clear_include", "clear_exclude"])
            .required(true)
            .multiple(true))
    )]
    Update {
        /// Saved selection name.
        name: String,
        /// New path, relative to the current directory
        ///
        /// Saved relative to the repository root. `--path .` selects the
        /// current directory (the whole repository when run from its root).
        #[arg(help_heading = "Path selection", long)]
        path: Option<PathBuf>,
        /// Replace include patterns, relative to the saved path.
        #[arg(
            help_heading = "Path selection",
            long,
            value_name = "GLOB",
            conflicts_with = "clear_include"
        )]
        include: Vec<String>,
        /// Replace exclusions, relative to the saved path.
        #[arg(
            help_heading = "Path selection",
            long,
            value_name = "GLOB",
            conflicts_with = "clear_exclude"
        )]
        exclude: Vec<String>,
        /// Remove all saved include restrictions.
        #[arg(help_heading = "Path selection", long)]
        clear_include: bool,
        /// Remove all saved exclusions.
        #[arg(help_heading = "Path selection", long)]
        clear_exclude: bool,
        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Remove this scope's definition; a lower definition may become effective.
    #[command(long_about, alias = "rm")]
    Remove {
        /// Saved selection name.
        name: String,
        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Show or set the default; unset restores inheritance from lower layers.
    #[command(long_about)]
    Default {
        /// Existing selection to choose; omit to show the current choice.
        #[arg(conflicts_with = "unset")]
        name: Option<String>,
        /// Remove this scope's default pointer and restore inheritance.
        #[arg(long)]
        unset: bool,
        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
}

#[derive(Subcommand)]
pub enum RemoteAction {
    /// Show or choose the default remote. Adding a remote never chooses it.
    #[command(long_about)]
    Default {
        /// Existing remote to choose; omit to show the current default.
        #[arg(conflicts_with = "unset")]
        name: Option<String>,
        /// Remove this scope's choice and inherit from lower layers.
        #[arg(long)]
        unset: bool,
        #[command(flatten)]
        scope: ConfigScopeArgs,
    },

    /// List all configured remotes.
    #[command(long_about)]
    List,
    /// Add a named remote.
    #[command(long_about)]
    Add {
        /// Name to add the remote under (`default` is reserved).
        name: String,
        /// Remote URL (`file://`, `s3://`, `azblob://`, `gcs://`, or `oss://`)
        ///
        /// May contain `${VAR}` references, expanded from the environment every time
        /// Gat runs (quote the argument so your shell doesn't expand it
        /// first), instead of writing a secret-bearing URL (e.g. one with a
        /// SAS token or embedded credentials) into `gat.yaml`.
        url: String,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Update an existing remote, preserving its stable name.
    ///
    /// Omitted flags keep their current values.
    #[command(long_about)]
    Update {
        /// Name of the remote to update.
        name: String,
        /// New URL template; may contain `${VAR}` references (see `add`).
        #[arg(long)]
        url: Option<String>,
        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Remove a named remote.
    #[command(long_about, alias = "rm")]
    Remove {
        /// Name of the remote to remove.
        name: String,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Show a remote's redacted URL, default status, and defining scope.
    ///
    /// Reads the effective configuration merged across every scope.
    /// Whole `${VAR}` query references and sanitized Azure endpoints remain
    /// visible. Userinfo, literal query secrets, and fragments are hidden.
    /// Display never reads environment variables or opens a backend.
    #[command(long_about)]
    Show {
        /// Name of the remote to inspect.
        name: String,
    },
}

#[derive(Subcommand)]
pub enum MountAction {
    /// List all configured mounts.
    #[command(long_about)]
    List,
    /// Add a mount that imports `gat.lock` rows from another Git repository.
    ///
    /// Select files in the source repository with `--path`, `--include` and
    /// `--exclude`. Without selectors, import the entire source lock.
    /// Repository selection defaults never apply to mounts.
    ///
    /// Gat reads `gat.lock` and `gat.yaml` from the same commit, ignoring
    /// uncommitted changes in local sources. The target must be free of
    /// root-owned lock entries and cannot sit below a tracked file.
    /// Gat rejects targets and imported paths that would overwrite
    /// repository metadata or contain a `.git` component.
    ///
    /// Gat reuses or imports the source default remote and creates a
    /// target route if needed. Use `--no-setup` to skip storage setup.
    #[command(long_about)]
    Add {
        /// Stable mount identity and `mounts:` config key.
        name: String,
        /// Upstream Git repository: a local path or a remote URL
        ///
        /// Relative local paths start at the current directory. Gat saves
        /// them relative to the destination repository root.
        ///
        /// Remote URLs may use `http://`, `https://`, `ssh://`, `git://`,
        /// `file://`, or scp-like `[user@]host:path`.
        url: String,
        /// Destination target this mount owns in this repository
        ///
        /// Cannot be `.`, and cannot overlap another mount's target. If
        /// omitted, Gat derives it from `URL`'s parsed source repository
        /// path -- its repository name, with a terminal `.git` stripped
        /// where applicable.
        target: Option<PathBuf>,

        #[command(flatten)]
        selection: SelectionArgs,

        /// Git ref (branch, tag, or commit) to track
        ///
        /// Defaults to the source repository's `HEAD`. For a remote
        /// branch, use its name in the source, such as `main`.
        #[arg(long)]
        rev: Option<String>,
        /// Route the target to this remote
        ///
        /// Resolves destination remote names first, then imports or reuses
        /// the source repository's matching remote.
        #[arg(long, conflicts_with = "no_setup")]
        remote: Option<String>,
        /// Skip automatic remote and route setup for this operation.
        #[arg(long)]
        no_setup: bool,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Remove a mount and the `gat.lock` rows it owns.
    ///
    /// Removes the mount's `mounts:` entry in `gat.yaml` and deletes the `gat.lock` rows it owns (every row under its
    /// target, since mount targets never overlap). Pass `--detach-only` to
    /// keep those rows instead: they become root-owned. Never removes a
    /// `routes:` entry at the mount target -- routes are independent
    /// policy, and nested routes inside a mount target remain valid and
    /// resolve independently of mount ownership.
    #[command(long_about, alias = "rm")]
    Remove {
        /// Name of the mount to remove.
        name: String,

        /// Keep the mount's `gat.lock` rows as root-owned rows
        ///
        /// The currently-owned rows are kept instead of deleted; only the
        /// `mounts:` config entry is removed.
        #[arg(long)]
        detach_only: bool,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Update an existing mount in place, preserving its stable `NAME`.
    ///
    /// Resolves the upstream revision again and reads the lock and
    /// project configuration from that commit. Omitted source and
    /// selection fields keep their current values.
    /// Storage setup runs on each invocation unless `--no-setup` is supplied.
    /// Replaces the mount's entries in `gat.lock`. Changing `--target`
    /// moves the mount. Existing routes keep their configured paths.
    /// Gat rejects targets and imported paths that would overwrite
    /// repository metadata or contain a `.git` component.
    #[command(long_about)]
    Update {
        /// Name of the mount to update (its stable `mounts:` config key).
        name: String,

        /// New upstream Git repository URL (keeps the current URL if
        /// omitted).
        ///
        /// Relative local paths start at the current directory. Gat saves
        /// them relative to the destination repository root.
        #[arg(long)]
        url: Option<String>,
        /// New destination target this mount owns (keeps the current one if omitted)
        ///
        /// Cannot be `.`, overlap another mount's target, contain
        /// root-owned entries, or sit below a tracked file.
        #[arg(long)]
        target: Option<PathBuf>,
        /// New subtree to import from the source repository
        #[arg(help_heading = "Path selection", long)]
        path: Option<PathBuf>,
        /// New Git ref to track (keeps the current `--rev` if omitted).
        #[arg(long)]
        rev: Option<String>,
        /// Route the target to this remote
        ///
        /// Resolves destination remote names first, then imports or reuses
        /// the source repository's matching remote.
        #[arg(long, conflicts_with = "no_setup")]
        remote: Option<String>,
        /// Skip automatic remote and route setup for this operation.
        #[arg(long)]
        no_setup: bool,
        /// Replace the mount's `--include` globs; repeatable
        ///
        /// Keeps the current globs if omitted.
        #[arg(
            help_heading = "Path selection",
            long,
            value_name = "GLOB",
            conflicts_with = "clear_include"
        )]
        include: Vec<String>,
        /// Replace the mount's `--exclude` globs; repeatable
        ///
        /// Keeps the current globs if omitted.
        #[arg(
            help_heading = "Path selection",
            long,
            value_name = "GLOB",
            conflicts_with = "clear_exclude"
        )]
        exclude: Vec<String>,
        /// Clear the saved include filters, selecting all source paths not excluded.
        #[arg(help_heading = "Path selection", long)]
        clear_include: bool,
        /// Clear the saved exclude filters.
        #[arg(help_heading = "Path selection", long)]
        clear_exclude: bool,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Show a mount's source, target, filters and storage route.
    ///
    /// Shows the upstream URL, source path, target, requested and locked
    /// revisions, filters, tracked file count and defining scope. Also
    /// shows the matching route and remote, or the repository default
    /// when no route matches.
    #[command(long_about)]
    Show {
        /// Name of the mount to inspect.
        name: String,
    },
}

#[derive(Subcommand)]
pub enum RouteAction {
    /// List all configured routes and the repository default remote.
    ///
    /// The `*` row shows which remote applies when no route matches.
    #[command(long_about)]
    List,
    /// Add a named route that stores tracked paths under `PATH` on `REMOTE`.
    ///
    /// Tracked paths at or beneath `PATH` are served by `REMOTE`, unless a more specific route overrides it.
    /// Use an existing remote from `gat remote list`. To change a route in
    /// the selected scope, use `gat route update`. The name `*` is reserved for
    /// the default remote. Routes leave mount ownership unchanged.
    #[command(long_about)]
    Add {
        /// Stable route identity and `routes:` config key.
        name: String,
        /// Name of an existing remote to route `PATH` to.
        remote: String,
        /// Path this route applies to, relative to the current directory
        ///
        /// Saved relative to the repository root. The route covers everything
        /// beneath the path, unless overridden by a more specific route.
        path: PathBuf,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Update an existing route in place, preserving its stable `NAME`.
    ///
    /// Any flag you omit keeps the route's current value.
    #[command(long_about)]
    Update {
        /// Name of the route to update (its stable `routes:` config
        /// key).
        name: String,
        /// New remote to route to (keeps the current one if omitted)
        ///
        /// Must already be a named remote.
        #[arg(long)]
        remote: Option<String>,
        /// New path this route applies to (keeps the current one if omitted)
        ///
        /// Relative to the current directory, like Git, and saved relative
        /// to the repository root.
        #[arg(long)]
        path: Option<PathBuf>,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Remove a named route from the selected scope.
    ///
    /// Only removes that route definition; never touches mount configuration, `gat.lock`
    /// ownership, remotes, or other routes.
    #[command(long_about, alias = "rm")]
    Remove {
        /// Name of the route to remove.
        name: String,

        #[command(flatten)]
        scope: ConfigScopeArgs,
    },
    /// Show a route's path, remote and defining scope.
    ///
    /// Reports its name, normalized path, remote, and which config layer
    /// defines it. Reads the effective config merged across every scope.
    #[command(long_about)]
    Show {
        /// Name of the route to inspect.
        name: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use gat_command::SystemRequest;
    use std::path::Path;

    fn parse(args: &[&str]) -> Cli {
        let mut full = vec!["gat"];
        full.extend_from_slice(args);
        Cli::try_parse_from(full).unwrap()
    }

    #[test]
    fn help_and_usage_use_the_canonical_name_even_when_invoked_by_an_alias() {
        for arg in ["--help", "--invalid-option"] {
            let error = Cli::try_parse_from(["other\nname", "status", arg])
                .err()
                .unwrap();
            let text = error.to_string();
            assert!(text.contains("Usage: gat status"), "{text}");
            assert!(!text.contains("other\nname"), "{text}");
        }
    }

    #[test]
    fn progress_can_be_disabled_by_shorthand_before_or_after_the_command() {
        for args in [["gat", "-p", "status"], ["gat", "status", "-p"]] {
            assert!(Cli::try_parse_from(args).unwrap().no_progress, "{args:?}");
        }
        let combined = Cli::try_parse_from(["gat", "status", "-op"]).unwrap();
        assert!(combined.full_output && combined.no_progress);
    }

    #[test]
    fn help_groups_related_flags_and_preserves_selection_requirements() {
        for flag in ["-h", "--help"] {
            let help = |args: &[&str]| {
                let error = Cli::command()
                    .term_width(100)
                    .try_get_matches_from(std::iter::once("gat").chain(args.iter().copied()))
                    .expect_err("display help");
                assert_eq!(error.kind(), clap::error::ErrorKind::DisplayHelp);
                error.to_string()
            };
            let status = help(&["status", flag]);
            assert!(status.contains("gat sync --dry-run"));
            assert!(status.contains("Remote history:"));
            assert!(status.find("--remote [").unwrap() < status.find("Path selection:").unwrap());
            for command in ["push", "pull", "fetch", "gc"] {
                assert!(help(&[command, flag]).contains("History:"));
            }
            let sync = help(&["sync", flag]);
            assert!(sync.contains("--no-progress"));
            assert!(sync.find("--force").unwrap() < sync.find("Path selection:").unwrap());
            assert!(!sync.contains("Local-cache only"));
            assert!(help(&["system", "clean", flag]).contains("unpublished"));
            for action in ["add", "update"] {
                let text = help(&["selection", action, flag]);
                assert!(text.contains("Supply at least one"));
                assert!(text.contains("Configuration scope:"));
                assert!(text.contains(&format!("Usage: gat selection {action} <NAME> [OPTIONS]")));
            }
        }
    }

    #[test]
    fn saved_selection_mutations_require_explicit_fields_not_just_scope() {
        for action in ["add", "update"] {
            for scope in [None, Some("--local"), Some("--project"), Some("--global")] {
                let mut args = vec!["gat", "selection", action, "runtime"];
                args.extend(scope);
                let error = Cli::try_parse_from(&args).err().expect("missing fields");
                assert_eq!(
                    error.kind(),
                    clap::error::ErrorKind::MissingRequiredArgument
                );
                for fields in [
                    vec!["--path", "."],
                    vec!["--include", "**/*.bin"],
                    vec!["--exclude", "scratch/**"],
                    vec![
                        "--path",
                        "models",
                        "--include",
                        "*.bin",
                        "--exclude",
                        "old.bin",
                    ],
                ] {
                    let mut explicit = args.clone();
                    explicit.extend(fields);
                    assert!(Cli::try_parse_from(explicit).is_ok());
                }
                if action == "update" {
                    for clear in ["--clear-include", "--clear-exclude"] {
                        let mut explicit = args.clone();
                        explicit.push(clear);
                        assert!(Cli::try_parse_from(explicit).is_ok());
                    }
                }
            }
        }
        for args in [
            vec![
                "selection",
                "update",
                "runtime",
                "--include",
                "**",
                "--clear-include",
            ],
            vec![
                "selection",
                "update",
                "runtime",
                "--exclude",
                "**",
                "--clear-exclude",
            ],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("gat").chain(args)).is_err());
        }
    }

    #[test]
    fn saved_selection_requirements_do_not_change_operation_or_mount_defaults() {
        for command in [
            "ls-files", "status", "diff", "push", "fetch", "pull", "sync",
        ] {
            assert!(Cli::try_parse_from(["gat", command]).is_ok());
        }
        assert!(Cli::try_parse_from(["gat", "mount", "add", "assets", "../source"]).is_ok());
        assert!(Cli::try_parse_from(["gat", "mount", "update", "assets"]).is_ok());
        let help = Cli::try_parse_from(["gat", "selection", "add", "--help"])
            .err()
            .expect("help display");
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(help.to_string().contains("--path ."));
    }

    #[test]
    fn mount_setup_options_are_mutually_exclusive() {
        for args in [
            vec!["gat", "mount", "add", "assets", "../source"],
            vec!["gat", "mount", "update", "assets"],
        ] {
            let mut no_setup = args.clone();
            no_setup.push("--no-setup");
            assert!(Cli::try_parse_from(&no_setup).is_ok());
            no_setup.extend(["--remote", "archive"]);
            assert!(Cli::try_parse_from(&no_setup).is_err());
            let mut explicit = args;
            explicit.extend(["--remote", "archive"]);
            assert!(Cli::try_parse_from(&explicit).is_ok());
        }
    }

    #[test]
    fn no_history_is_only_available_for_gc() {
        for command in ["push", "fetch", "pull", "status"] {
            assert!(Cli::try_parse_from(["gat", command, "--no-history"]).is_err());
        }
        for args in [
            vec!["gat", "gc", "--no-history", "--dry-run"],
            vec![
                "gat",
                "gc",
                "--remote",
                "origin",
                "--no-history",
                "--dry-run",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_ok());
        }
    }

    #[test]
    fn no_history_conflicts_with_every_history_flag() {
        let mut command = Cli::command();
        command.build();
        let gc = command.find_subcommand("gc").unwrap();
        let group = gc
            .get_groups()
            .find(|group| group.get_id() == "HistoryArgs")
            .unwrap();
        let mut flags = 0;
        for id in group.get_args() {
            let arg = gc.get_arguments().find(|arg| arg.get_id() == id).unwrap();
            let flag = format!("--{}", arg.get_long().unwrap());
            let mut args = vec!["gat", "gc", "--no-history", &flag];
            if arg.get_action().takes_values() {
                args.push("1");
            }
            let error = Cli::try_parse_from(args).err().expect("must conflict");
            assert_eq!(error.kind(), ErrorKind::ArgumentConflict, "{flag}");
            flags += 1;
        }
        assert!(flags > 0);
    }

    #[test]
    fn top_level_command_descriptions_are_concise_and_canonical() {
        let root = Cli::command();
        let expected = [
            (
                "init",
                "Initialize Gat with hooks, merge support, and a local cache.",
            ),
            (
                "add",
                "Track files and directories and store them in the local cache.",
            ),
            (
                "rm",
                "Stop tracking files or directories, optionally keeping local files.",
            ),
            (
                "remote",
                "Configure remote storage including local file remotes.",
            ),
            (
                "config",
                "View or update configuration settings in `gat.yaml`.",
            ),
            (
                "selection",
                "Manage named path selections and the default selection.",
            ),
            (
                "status",
                "Compare `gat.lock` with Git's index. Use `gat sync --dry-run` for working files.",
            ),
            (
                "diff",
                "Compare tracked files across revisions or against the working lock.",
            ),
            (
                "ls-files",
                "List files with optional path and glob filters.",
            ),
            ("push", "Upload tracked objects to remote storage."),
            (
                "fetch",
                "Download objects from remote storage into the local cache.",
            ),
            (
                "pull",
                "Download objects and materialize files in the working tree.",
            ),
            (
                "gc",
                "Remove objects from the local cache or remote storage.",
            ),
            (
                "sync",
                "Reconcile working files with `gat.lock` using the cache by default.",
            ),
            (
                "system",
                "Inspect, repair, or clean internals and local cache state.",
            ),
            ("mv", "Move or rename files and update `gat.lock`."),
            ("mount", "Import files from another Git repository by path."),
            ("route", "Route files to specific storage remotes by path."),
        ];
        assert_eq!(
            root.get_subcommands()
                .filter(|command| !command.is_hide_set())
                .count(),
            18
        );
        for (name, about) in expected {
            assert_eq!(
                root.find_subcommand(name)
                    .and_then(|command| command.get_about())
                    .map(ToString::to_string)
                    .as_deref(),
                Some(about)
            );
        }
    }

    #[test]
    fn every_visible_command_has_short_and_long_help() {
        fn collect_missing_help(
            command: &clap::Command,
            parent_path: &[String],
            visible_count: &mut usize,
            missing: &mut Vec<String>,
        ) {
            for subcommand in command
                .get_subcommands()
                .filter(|subcommand| subcommand.get_name() != "help" && !subcommand.is_hide_set())
            {
                let mut path = parent_path.to_vec();
                path.push(subcommand.get_name().to_owned());
                *visible_count += 1;

                if subcommand.get_about().is_none() {
                    missing.push(format!("gat {} (short help)", path.join(" ")));
                }
                if subcommand.get_long_about().is_none() {
                    missing.push(format!("gat {} (long help)", path.join(" ")));
                }

                collect_missing_help(subcommand, &path, visible_count, missing);
            }
        }

        let mut root = Cli::command();
        root.build();
        let mut visible_count = 0;
        let mut missing = Vec::new();
        collect_missing_help(&root, &[], &mut visible_count, &mut missing);

        assert_eq!(visible_count, 43);
        assert!(
            missing.is_empty(),
            "visible commands missing help:\n{}",
            missing.join("\n")
        );
    }

    /// Short help (`-h`) must stay a concise one-line summary; details belong
    /// in later doc paragraphs, which clap shows only in long help (`--help`).
    #[test]
    fn every_visible_short_help_is_one_concise_line() {
        const MAX_SHORT_HELP: usize = 100;

        fn check(label: &str, text: &str, problems: &mut Vec<String>) {
            if text.trim().is_empty() || text.contains('\n') {
                problems.push(format!("{label}: not a single line: {text:?}"));
            } else if text.chars().count() > MAX_SHORT_HELP {
                problems.push(format!(
                    "{label}: {} chars (max {MAX_SHORT_HELP}): {text}",
                    text.chars().count()
                ));
            }
        }

        fn collect(command: &clap::Command, path: &str, problems: &mut Vec<String>) {
            for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
                if matches!(
                    arg.get_action(),
                    clap::ArgAction::Help
                        | clap::ArgAction::HelpShort
                        | clap::ArgAction::HelpLong
                        | clap::ArgAction::Version
                ) {
                    continue;
                }
                let label = format!("{path} {}", arg.get_id());
                match arg.get_help() {
                    Some(help) => check(&label, &help.to_string(), problems),
                    None => problems.push(format!("{label}: missing short help")),
                }
            }
            for subcommand in command
                .get_subcommands()
                .filter(|subcommand| subcommand.get_name() != "help" && !subcommand.is_hide_set())
            {
                let sub_path = format!("{path} {}", subcommand.get_name());
                match subcommand.get_about() {
                    Some(about) => check(&sub_path, &about.to_string(), problems),
                    None => problems.push(format!("{sub_path}: missing about")),
                }
                collect(subcommand, &sub_path, problems);
            }
        }

        let mut root = Cli::command();
        root.build();
        let mut problems = Vec::new();
        collect(&root, "gat", &mut problems);
        assert!(
            problems.is_empty(),
            "short help must be one line of at most {MAX_SHORT_HELP} chars:\n{}",
            problems.join("\n")
        );
    }

    #[test]
    fn parses_add_with_multiple_paths() {
        let cli = parse(&["add", "big.bin", "data/"]);
        let Command::Add { paths, force } = cli.command else {
            panic!("expected Add");
        };
        assert_eq!(
            paths,
            vec![PathBuf::from("big.bin"), PathBuf::from("data/")]
        );
        assert!(!force);
    }

    #[test]
    fn parses_add_with_force_flag() {
        let cli = parse(&["add", "--force", "big.bin"]);
        let Command::Add { paths, force } = cli.command else {
            panic!("expected Add");
        };
        assert_eq!(paths, vec![PathBuf::from("big.bin")]);
        assert!(force);
    }

    #[test]
    fn parses_rm() {
        for (args, forced) in [
            (&["rm", "big.bin"][..], false),
            (&["rm", "--force", "big.bin"], true),
            (&["rm", "-f", "big.bin"], true),
        ] {
            let Command::Rm {
                paths,
                cached,
                force,
            } = parse(args).command
            else {
                panic!("expected Rm");
            };
            assert_eq!(paths, vec![PathBuf::from("big.bin")]);
            assert!(!cached);
            assert_eq!(force, forced, "{args:?}");
        }
    }

    #[test]
    fn rm_cannot_both_keep_and_force_delete_files() {
        let error = Cli::try_parse_from(["gat", "rm", "--cached", "--force", "big.bin"])
            .err()
            .expect("contradictory flags");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parses_rm_cached_flag() {
        let cli = parse(&["rm", "--cached", "big.bin", "data/"]);
        let Command::Rm {
            paths,
            cached,
            force,
        } = cli.command
        else {
            panic!("expected Rm");
        };
        assert!(!force);
        assert_eq!(
            paths,
            vec![PathBuf::from("big.bin"), PathBuf::from("data/")]
        );
        assert!(cached);
    }

    #[test]
    fn remote_requires_an_action() {
        assert!(Cli::try_parse_from(["gat", "remote"]).is_err());
    }

    #[test]
    fn parses_remote_list_and_add() {
        let cli = parse(&["remote", "list"]);
        let Command::Remote { action, .. } = cli.command else {
            panic!("expected Remote");
        };
        assert!(matches!(action, RemoteAction::List));

        assert!(Cli::try_parse_from(["gat", "remote", "-v"]).is_err());

        let cli = parse(&["remote", "add", "backup", "s3://bucket/backup"]);
        let Command::Remote { action, .. } = cli.command else {
            panic!("expected Remote");
        };
        let RemoteAction::Add { name, url, .. } = action else {
            panic!("expected Add");
        };
        assert_eq!(name, "backup");
        assert_eq!(url, "s3://bucket/backup");
    }

    #[test]
    fn parses_remote_update_and_show() {
        let cli = parse(&[
            "remote",
            "update",
            "backup",
            "--url",
            "s3://bucket/new",
            "--local",
        ]);
        let Command::Remote {
            action: RemoteAction::Update {
                name, url, scope, ..
            },
        } = cli.command
        else {
            panic!("expected update");
        };
        assert_eq!(name, "backup");
        assert_eq!(url.as_deref(), Some("s3://bucket/new"));
        assert_eq!(scope.resolve(), ConfigScope::Local);
        let cli = parse(&["remote", "show", "backup"]);
        assert!(
            matches!(cli.command, Command::Remote { action: RemoteAction::Show { name } } if name == "backup")
        );
        for args in [
            vec!["remote", "get-url", "backup"],
            vec!["remote", "set-url", "backup", "s3://bucket"],
            vec!["remote", "rename", "backup", "archive"],
            vec!["remote", "show", "backup", "--local"],
        ] {
            assert!(Cli::try_parse_from(std::iter::once("gat").chain(args)).is_err());
        }
    }

    #[test]
    fn parses_remote_remove() {
        let cli = parse(&["remote", "remove", "backup"]);
        let Command::Remote { action, .. } = cli.command else {
            panic!("expected Remote");
        };
        let RemoteAction::Remove { name, .. } = action else {
            panic!("expected Remove");
        };
        assert_eq!(name, "backup");

        let cli = parse(&["remote", "rm", "backup"]);
        let Command::Remote { action, .. } = cli.command else {
            panic!("expected Remote");
        };
        assert!(matches!(action, RemoteAction::Remove { name, .. } if name == "backup"));
    }

    #[test]
    fn parses_config_get_and_set() {
        let cli = parse(&["config", "cache.materialization_strategy"]);
        let Command::Config { key, values, .. } = cli.command else {
            panic!("expected Config");
        };
        assert_eq!(key, "cache.materialization_strategy");
        assert_eq!(values, Vec::<String>::new());

        let cli = parse(&["config", "cache.location", ".gat-cache"]);
        let Command::Config { key, values, .. } = cli.command else {
            panic!("expected Config");
        };
        assert_eq!(key, "cache.location");
        assert_eq!(values, vec![".gat-cache".to_string()]);
    }

    /// A list-valued key accepts one positional argument per element --
    /// no `,`-delimited value.
    #[test]
    fn parses_config_set_with_multiple_positional_values() {
        let cli = parse(&[
            "config",
            "cache.materialization_strategy",
            "reflink",
            "hardlink",
            "copy",
        ]);
        let Command::Config { key, values, .. } = cli.command else {
            panic!("expected Config");
        };
        assert_eq!(key, "cache.materialization_strategy");
        assert_eq!(
            values,
            vec![
                "reflink".to_string(),
                "hardlink".to_string(),
                "copy".to_string(),
            ]
        );
    }

    #[test]
    fn parses_config_clear_and_unset_flags() {
        let cli = parse(&["config", "git.ignore_patterns", "--clear"]);
        let Command::Config { clear, unset, .. } = cli.command else {
            panic!("expected Config");
        };
        assert!(clear);
        assert!(!unset);

        let cli = parse(&["config", "git.ignore_patterns", "--unset"]);
        let Command::Config { clear, unset, .. } = cli.command else {
            panic!("expected Config");
        };
        assert!(!clear);
        assert!(unset);
    }

    #[test]
    fn parses_config_rejects_clear_and_unset_together() {
        let result =
            Cli::try_parse_from(["gat", "config", "git.ignore_patterns", "--clear", "--unset"]);
        assert!(result.is_err());
    }

    /// `--clear`/`--unset` must also conflict with positional values --
    /// otherwise `gat config git.ignore_patterns '*.bin' --clear` could
    /// silently discard the positional value in favor of `Clear`.
    #[test]
    fn parses_config_rejects_clear_or_unset_with_positional_values() {
        let result = Cli::try_parse_from([
            "gat",
            "config",
            "git.ignore_patterns",
            "models/**",
            "--clear",
        ]);
        assert!(result.is_err());

        let result = Cli::try_parse_from([
            "gat",
            "config",
            "git.ignore_patterns",
            "models/**",
            "--unset",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn config_scope_defaults_to_project_when_no_flag_is_given() {
        let cli = parse(&["config", "cache.materialization_strategy"]);
        let Command::Config { scope, .. } = cli.command else {
            panic!("expected Config");
        };
        assert_eq!(scope.resolve(), ConfigScope::Project);
    }

    #[test]
    fn config_scope_flags_select_global_project_and_local() {
        let cli = parse(&["config", "cache.materialization_strategy", "--global"]);
        let Command::Config { scope, .. } = cli.command else {
            panic!("expected Config");
        };
        assert_eq!(scope.resolve(), ConfigScope::Global);

        let cli = parse(&["config", "cache.materialization_strategy", "--project"]);
        let Command::Config { scope, .. } = cli.command else {
            panic!("expected Config");
        };
        assert_eq!(scope.resolve(), ConfigScope::Project);

        let cli = parse(&["config", "cache.materialization_strategy", "--local"]);
        let Command::Config { scope, .. } = cli.command else {
            panic!("expected Config");
        };
        assert_eq!(scope.resolve(), ConfigScope::Local);
    }

    #[test]
    fn config_scope_flags_are_mutually_exclusive() {
        assert!(
            Cli::try_parse_from([
                "gat",
                "config",
                "cache.materialization_strategy",
                "--global",
                "--local"
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "gat",
                "config",
                "cache.materialization_strategy",
                "--project",
                "--global"
            ])
            .is_err()
        );
    }

    #[test]
    fn mutating_remote_and_mount_actions_accept_scope_flags() {
        let cli = parse(&["remote", "add", "backup", "s3://bucket", "--global"]);
        let Command::Remote { action, .. } = cli.command else {
            panic!("expected Remote");
        };
        let RemoteAction::Add { scope, .. } = action else {
            panic!("expected Remote::Add");
        };
        assert_eq!(scope.resolve(), ConfigScope::Global);

        let cli = parse(&["mount", "remove", "models", "--local"]);
        let Command::Mount { action } = cli.command else {
            panic!("expected Mount");
        };
        let MountAction::Remove { scope, .. } = action else {
            panic!("expected Mount::Remove");
        };
        assert_eq!(scope.resolve(), ConfigScope::Local);
    }

    #[test]
    fn read_only_remote_and_mount_list_reject_scope_flags() {
        // Read-only `list` actions carry no write-scope flags.
        assert!(Cli::try_parse_from(["gat", "remote", "list", "--global"]).is_err());
        assert!(Cli::try_parse_from(["gat", "mount", "list", "--local"]).is_err());
    }

    #[test]
    fn parses_gc_dry_run_flag() {
        let cli = parse(&["gc"]);
        let Command::Gc {
            dry_run,
            r#unsafe,
            remote,
            ..
        } = cli.command
        else {
            panic!("expected Gc");
        };
        assert!(!dry_run);
        assert!(!r#unsafe);
        assert_eq!(remote, None);

        let cli = parse(&["gc", "--dry-run"]);
        let Command::Gc {
            dry_run,
            r#unsafe,
            remote,
            ..
        } = cli.command
        else {
            panic!("expected Gc");
        };
        assert!(dry_run);
        assert!(!r#unsafe);
        assert_eq!(remote, None);
    }

    #[test]
    fn parses_repeatable_gc_repositories() {
        let cli = parse(&[
            "gc",
            "--repository",
            "../peer",
            "--repository",
            "file:///other",
            "--depth",
            "2",
        ]);
        let Command::Gc { repositories, .. } = cli.command else {
            panic!("expected Gc");
        };
        assert_eq!(repositories, vec!["../peer", "file:///other"]);
    }

    #[test]
    fn parses_gc_remote_flag() {
        let cli = parse(&["gc", "--remote", "backup"]);
        let Command::Gc { remote, .. } = cli.command else {
            panic!("expected Gc");
        };
        assert_eq!(remote.as_deref(), Some("backup"));
    }

    #[test]
    fn parses_gc_unsafe_flag() {
        let cli = parse(&["gc", "--unsafe"]);
        let Command::Gc { r#unsafe, .. } = cli.command else {
            panic!("expected Gc");
        };
        assert!(r#unsafe);
    }

    #[test]
    fn parses_gc_history_flags() {
        let cli = parse(&["gc"]);
        let Command::Gc { history, .. } = cli.command else {
            panic!("expected Gc");
        };
        assert_eq!(history.rev, Vec::<String>::new());
        assert!(!history.branches);
        assert!(!history.tags);
        assert!(!history.all_history);
        assert!(!history.ancestors);
        assert_eq!(history.depth, None);
        assert_eq!(history.since, None);
        assert_eq!(history.until, None);
        assert!(!history.first_parent);
        assert_eq!(history.exclude_rev, Vec::<String>::new());

        let cli = parse(&[
            "gc",
            "--rev",
            "abc123",
            "--rev",
            "def456",
            "--branches",
            "--tags",
            "--depth",
            "5",
            "--since",
            "2024-01-01",
            "--until",
            "2024-12-31",
            "--first-parent",
            "--exclude-rev",
            "badcommit",
        ]);
        let Command::Gc { history, .. } = cli.command else {
            panic!("expected Gc");
        };
        assert_eq!(history.rev, vec!["abc123", "def456"]);
        assert!(history.branches);
        assert!(history.tags);
        assert!(!history.all_history);
        assert_eq!(history.depth, std::num::NonZeroUsize::new(5));
        assert_eq!(history.since.as_deref(), Some("2024-01-01"));
        assert_eq!(history.until.as_deref(), Some("2024-12-31"));
        assert!(history.first_parent);
        assert_eq!(history.exclude_rev, vec!["badcommit"]);
    }

    #[test]
    fn parses_gc_all_history_flag() {
        let cli = parse(&["gc", "--all-history", "--depth", "5"]);
        let Command::Gc { history, .. } = cli.command else {
            panic!("expected Gc");
        };
        assert!(history.all_history);
        assert_eq!(history.depth, std::num::NonZeroUsize::new(5));
    }

    #[test]
    fn parses_simple_subcommands() {
        assert!(matches!(
            parse(&["init"]).command,
            Command::Init {
                no_hooks: false,
                no_merge_driver: false,
                example_config: false
            }
        ));
        assert!(matches!(
            parse(&["init", "--no-hooks"]).command,
            Command::Init {
                no_hooks: true,
                no_merge_driver: false,
                example_config: false
            }
        ));
        assert!(matches!(
            parse(&["init", "--no-merge-driver"]).command,
            Command::Init {
                no_hooks: false,
                no_merge_driver: true,
                example_config: false
            }
        ));
        assert!(matches!(
            parse(&["init", "--example-config"]).command,
            Command::Init {
                no_hooks: false,
                no_merge_driver: false,
                example_config: true
            }
        ));
        assert!(matches!(
            parse(&["status"]).command,
            Command::Status { remote: None, .. }
        ));
        assert!(matches!(
            parse(&["ls-files"]).command,
            Command::LsFiles { .. }
        ));
        assert!(matches!(
            parse(&["push"]).command,
            Command::Push { remote: None, .. }
        ));
        assert!(matches!(
            parse(&["fetch"]).command,
            Command::Fetch { remote: None, .. }
        ));
        assert!(matches!(
            parse(&["pull"]).command,
            Command::Pull { remote: None, .. }
        ));
        assert!(matches!(
            parse(&["sync"]).command,
            Command::Sync {
                force: false,
                dry_run: false,
                trust_state: false,
                fetch: false,
                repair: false,
                remote: None,
                rematerialize: false,
                ..
            }
        ));
    }

    #[test]
    fn parses_sync_include_and_exclude_flags() {
        let cli = parse(&["sync", "--include", "**/*.onnx", "--exclude", "tests/**"]);
        let Command::Sync { selection, .. } = cli.command else {
            panic!("expected Sync");
        };
        assert_eq!(selection.inline.include, vec!["**/*.onnx".to_string()]);
        assert_eq!(selection.inline.exclude, vec!["tests/**".to_string()]);
    }

    #[test]
    fn parses_sync_flags() {
        let cli = parse(&["sync", "--path", "data", "--force", "--dry-run"]);
        let Command::Sync {
            selection,
            force,
            dry_run,
            trust_state,
            ..
        } = cli.command
        else {
            panic!("expected Sync");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data")));
        assert!(force);
        assert!(dry_run);
        assert!(!trust_state);
    }

    #[test]
    fn parses_sync_trust_state_flag() {
        let cli = parse(&["sync", "--trust-state"]);
        let Command::Sync { trust_state, .. } = cli.command else {
            panic!("expected Sync");
        };
        assert!(trust_state);
    }

    #[test]
    fn parses_sync_repair_and_remote_flags() {
        let cli = parse(&["sync", "--repair", "--remote", "backup"]);
        let Command::Sync { repair, remote, .. } = cli.command else {
            panic!("expected Sync");
        };
        assert!(repair);
        assert_eq!(remote, Some("backup".to_string()));
    }

    #[test]
    fn parses_sync_fetch_flag() {
        let cli = parse(&["sync", "--fetch"]);
        let Command::Sync { fetch, .. } = cli.command else {
            panic!("expected Sync");
        };
        assert!(fetch);
    }

    #[test]
    fn parses_sync_rematerialize_flag() {
        let cli = parse(&["sync", "--rematerialize"]);
        let Command::Sync { rematerialize, .. } = cli.command else {
            panic!("expected Sync");
        };
        assert!(rematerialize);
    }

    #[test]
    fn parses_sync_rematerialize_with_dry_run_and_force() {
        let cli = parse(&["sync", "--rematerialize", "--dry-run", "--force"]);
        let Command::Sync {
            rematerialize,
            dry_run,
            force,
            ..
        } = cli.command
        else {
            panic!("expected Sync");
        };
        assert!(rematerialize);
        assert!(dry_run);
        assert!(force);
    }

    #[test]
    fn parses_system_scopes_and_flags() {
        let cli = parse(&["system", "inspect"]);
        let Command::System { action } = cli.command else {
            panic!("expected System");
        };
        let SystemAction::Inspect(args) = action else {
            panic!("expected System::Inspect");
        };
        assert_eq!(args.scope, None);

        let cli = parse(&["system", "inspect", "cache"]);
        let Command::System { action } = cli.command else {
            panic!("expected System");
        };
        let SystemAction::Inspect(args) = action else {
            panic!("expected System::Inspect");
        };
        assert_eq!(args.scope, Some(SystemScope::Cache));

        for (args, expected) in [
            (&["repair"][..], RepairTarget::All),
            (&["repair", "cache"], RepairTarget::Cache),
            (
                &[
                    "repair",
                    "lock",
                    "--restore-backup",
                    "--transaction",
                    "txn-1",
                ],
                RepairTarget::Lock(LockRepairRequest {
                    choice: Some(RecoveryChoice::RestoreBackup),
                    transaction: Some("txn-1".into()),
                }),
            ),
        ] {
            assert_eq!(system_request(args), SystemRequest::Repair(expected));
        }
        let temporary = CachePurge {
            temporary: true,
            objects: false,
        };
        let objects = CachePurge {
            temporary: false,
            objects: true,
        };
        for (args, expected) in [
            (&["clean", "git"][..], CleanTarget::Git),
            (&["clean", "--purge-objects"], CleanTarget::All(objects)),
            (
                &["clean", "all", "--purge-objects"],
                CleanTarget::All(objects),
            ),
            (
                &["clean", "cache", "--purge-temporary"],
                CleanTarget::Cache(temporary),
            ),
        ] {
            assert_eq!(system_request(args), SystemRequest::Clean(expected));
        }
    }

    fn system_request(args: &[&str]) -> SystemRequest {
        let Command::System { action } = parse(&[&["system"], args].concat()).command else {
            panic!("expected System");
        };
        action.into()
    }

    /// Contradictory flags are usage errors, which exit 2 before any
    /// repository work.
    #[test]
    fn contradictory_flags_are_usage_errors() {
        use ErrorKind::{ArgumentConflict, MissingRequiredArgument, ValueValidation};
        for (args, kind, mentions) in [
            (
                &["sync", "--dry-run", "--fetch"][..],
                ArgumentConflict,
                "--fetch",
            ),
            (
                &["sync", "--dry-run", "--repair"],
                ArgumentConflict,
                "--repair",
            ),
            (
                &["status", "--branches"],
                MissingRequiredArgument,
                "--remote",
            ),
            (
                &["status", "--rev", "HEAD"],
                MissingRequiredArgument,
                "--remote",
            ),
            (
                &["system", "repair", "lock", "--transaction", "id"],
                MissingRequiredArgument,
                "--restore-backup",
            ),
            (
                &[
                    "system",
                    "repair",
                    "lock",
                    "--restore-backup",
                    "--promote-staged",
                ],
                ArgumentConflict,
                "--promote-staged",
            ),
            (
                &["system", "repair", "--promote-staged"],
                ArgumentConflict,
                "gat system repair lock",
            ),
            (
                &["system", "repair", "state", "--restore-backup"],
                ArgumentConflict,
                "gat system repair lock",
            ),
            (
                &["system", "clean", "lock", "--purge-objects"],
                ArgumentConflict,
                "gat system clean [cache|all]",
            ),
            (
                &["system", "clean", "git", "--purge-temporary"],
                ArgumentConflict,
                "gat system clean [cache|all]",
            ),
            (&["hook", "pre-commit"], ValueValidation, "pre-commit"),
        ] {
            let error = Cli::try_parse_from([&["gat"], args].concat())
                .err()
                .unwrap_or_else(|| panic!("{args:?} must be rejected"));
            assert_eq!(error.kind(), kind, "{args:?}");
            assert_eq!(error.exit_code(), 2, "{args:?}");
            let text = error.to_string();
            assert!(text.contains(mentions), "{args:?}: {text}");
        }
    }

    /// One invocation of every command, named by its first argument.
    const EVERY_COMMAND: [&[&str]; 20] = [
        &["init"],
        &["add", "a.bin"],
        &["rm", "a.bin"],
        &["remote", "list"],
        &["selection", "list"],
        &["config", "cache.location"],
        &["status"],
        &["diff"],
        &["ls-files"],
        &["push"],
        &["fetch"],
        &["pull"],
        &["gc"],
        &["sync"],
        &["system", "inspect"],
        &["hook", "post-checkout"],
        &["merge-driver", "O", "A", "B"],
        &["mv", "a.bin", "b.bin"],
        &["mount", "list"],
        &["route", "list"],
    ];

    #[test]
    fn every_command_observes_the_lifecycle_surface_named_like_its_subcommand() {
        let root = Cli::command();
        assert_eq!(
            root.get_subcommands()
                .filter(|sub| sub.get_name() != "help")
                .count(),
            EVERY_COMMAND.len()
        );
        for args in EVERY_COMMAND {
            assert!(root.find_subcommand(args[0]).is_some(), "{args:?}");
            assert_eq!(
                parse(args).command.lifecycle_surface(),
                Surface::Command(args[0]),
                "{args:?}"
            );
        }
        assert_eq!(
            parse(&["ls"]).command.lifecycle_surface(),
            Surface::Command("ls-files")
        );
    }

    #[test]
    fn only_commands_without_an_acquisition_barrier_recover_mounts_upfront() {
        for (args, expected) in [
            (&["status"][..], MountRecovery::Refused),
            (&["status", "--remote"], MountRecovery::Refused),
            (&["diff"], MountRecovery::Refused),
            (&["diff", "HEAD~1", "HEAD"], MountRecovery::Refused),
            (&["ls-files"], MountRecovery::Refused),
            (&["sync", "--dry-run"], MountRecovery::Refused),
            (&["sync"], MountRecovery::AtAcquisition),
            (&["gc", "--dry-run"], MountRecovery::Refused),
            (&["gc"], MountRecovery::Upfront),
            (&["push"], MountRecovery::AtAcquisition),
            (&["hook", "post-merge"], MountRecovery::AtAcquisition),
            (&["mount", "list"], MountRecovery::Upfront),
            (&["system", "repair"], MountRecovery::Never),
            (&["merge-driver", "O", "A", "B"], MountRecovery::Never),
        ] {
            assert_eq!(parse(args).command.mount_recovery(), expected, "{args:?}");
        }
    }

    #[test]
    fn git_entrypoints_are_exactly_hook_and_merge_driver() {
        for (args, expected) in [
            (&["hook", "post-checkout", "abc", "def", "1"][..], true),
            (&["merge-driver", "O", "A", "B"][..], true),
            (&["push"][..], false),
            (&["status"][..], false),
        ] {
            assert_eq!(
                parse(args).command.is_git_entrypoint(),
                expected,
                "{args:?}"
            );
        }
    }

    #[test]
    fn parses_hook_with_args() {
        let cli = parse(&["hook", "post-checkout", "abc", "def", "1"]);
        let Command::Hook { name, args } = cli.command else {
            panic!("expected Hook");
        };
        assert_eq!(name, ManagedHook::PostCheckout);
        assert_eq!(args, vec!["abc", "def", "1"]);
    }

    #[test]
    fn parses_mv() {
        let cli = parse(&["mv", "a.bin", "b.bin"]);
        let Command::Mv { src, dst, force } = cli.command else {
            panic!("expected Mv");
        };
        assert_eq!(src, PathBuf::from("a.bin"));
        assert_eq!(dst, PathBuf::from("b.bin"));
        assert!(!force);
    }

    #[test]
    fn parses_mv_with_force() {
        let cli = parse(&["mv", "--force", "a.bin", "b.bin"]);
        let Command::Mv { src, dst, force } = cli.command else {
            panic!("expected Mv");
        };
        assert_eq!(src, PathBuf::from("a.bin"));
        assert_eq!(dst, PathBuf::from("b.bin"));
        assert!(force);
    }

    #[test]
    fn parses_mount_add_with_all_options() {
        let cli = parse(&[
            "mount",
            "add",
            "resnet50",
            // hygiene-ok: pure CLI-arg string fed straight into the parser under test; never dialed as a real URL.
            "https://github.com/acme/models",
            "releases/resnet50",
            "--rev",
            "main",
            "--include",
            "**/*.onnx",
            "--exclude",
            "tests/**",
        ]);
        let Command::Mount { action } = cli.command else {
            panic!("expected Mount");
        };
        let MountAction::Add {
            name,
            url,
            target,
            selection,
            rev,
            ..
        } = action
        else {
            panic!("expected Mount::Add");
        };
        assert_eq!(name, "resnet50");
        // hygiene-ok: asserting the parser round-tripped the pure CLI-arg string above; never dialed as a real URL.
        assert_eq!(url, "https://github.com/acme/models");
        assert_eq!(target, Some(PathBuf::from("releases/resnet50")));
        assert_eq!(selection.path(), None);
        assert_eq!(rev, Some("main".to_string()));
        assert_eq!(selection.include, vec!["**/*.onnx".to_string()]);
        assert_eq!(selection.exclude, vec!["tests/**".to_string()]);
    }

    #[test]
    fn parses_mount_add_with_explicit_path() {
        let cli = parse(&[
            "mount",
            "add",
            "tf",
            "../my_models_repo",
            "models/tf",
            "--path",
            "models",
        ]);
        let Command::Mount { action } = cli.command else {
            panic!("expected Mount");
        };
        let MountAction::Add {
            name,
            url,
            target,
            selection,
            ..
        } = action
        else {
            panic!("expected Mount::Add");
        };
        assert_eq!(name, "tf");
        assert_eq!(url, "../my_models_repo");
        assert_eq!(target, Some(PathBuf::from("models/tf")));
        assert_eq!(selection.path(), Some(Path::new("models")));
    }

    #[test]
    fn parses_mount_add_with_omitted_target() {
        let cli = parse(&[
            "mount",
            "add",
            "models",
            // hygiene-ok: pure CLI-arg string fed straight into the parser under test; never dialed as a real URL.
            "https://github.com/acme/model-assets.git",
        ]);
        let Command::Mount { action } = cli.command else {
            panic!("expected Mount");
        };
        let MountAction::Add {
            name, url, target, ..
        } = action
        else {
            panic!("expected Mount::Add");
        };
        assert_eq!(name, "models");
        // hygiene-ok: asserting the parser round-tripped the pure CLI-arg string above; never dialed as a real URL.
        assert_eq!(url, "https://github.com/acme/model-assets.git");
        assert_eq!(target, None);
    }

    #[test]
    fn parses_mount_list_and_remove() {
        let cli = parse(&["mount", "list"]);
        assert!(matches!(
            cli.command,
            Command::Mount {
                action: MountAction::List,
            }
        ));

        let cli = parse(&["mount", "remove", "models"]);
        let Command::Mount { action } = cli.command else {
            panic!("expected Mount");
        };
        assert!(matches!(action, MountAction::Remove { name, .. } if name == "models"));
    }

    #[test]
    fn parses_route_list() {
        let cli = parse(&["route", "list"]);
        assert!(matches!(
            cli.command,
            Command::Route {
                action: RouteAction::List,
            }
        ));
    }

    #[test]
    fn parses_route_add_with_required_and_optional_args() {
        let cli = parse(&["route", "add", "models", "backup", "vendor/models"]);
        let Command::Route { action } = cli.command else {
            panic!("expected Route");
        };
        let RouteAction::Add {
            name,
            remote,
            path,
            scope,
        } = action
        else {
            panic!("expected Route::Add");
        };
        assert_eq!(name, "models");
        assert_eq!(remote, "backup");
        assert_eq!(path, PathBuf::from("vendor/models"));
        assert_eq!(scope.resolve(), ConfigScope::Project);

        let cli = parse(&[
            "route",
            "add",
            "models",
            "backup",
            "vendor/models",
            "--global",
        ]);
        let Command::Route { action } = cli.command else {
            panic!("expected Route");
        };
        let RouteAction::Add { scope, .. } = action else {
            panic!("expected Route::Add");
        };
        assert_eq!(scope.resolve(), ConfigScope::Global);
    }

    /// `route add` requires a positional `PATH`; without it, parsing
    /// fails rather than silently defaulting to some path.
    #[test]
    fn parses_route_add_requires_path_argument() {
        assert!(Cli::try_parse_from(["gat", "route", "add", "models", "backup"]).is_err());
    }

    #[test]
    fn parses_route_update_with_optional_fields() {
        // Every mutable field may be omitted -- only `NAME` is required.
        let cli = parse(&["route", "update", "models"]);
        let Command::Route { action } = cli.command else {
            panic!("expected Route");
        };
        let RouteAction::Update {
            name, remote, path, ..
        } = action
        else {
            panic!("expected Route::Update");
        };
        assert_eq!(name, "models");
        assert_eq!(remote, None);
        assert_eq!(path, None);

        let cli = parse(&[
            "route",
            "update",
            "models",
            "--remote",
            "cold",
            "--path",
            "vendor/models2",
            "--local",
        ]);
        let Command::Route { action } = cli.command else {
            panic!("expected Route");
        };
        let RouteAction::Update {
            name,
            remote,
            path,
            scope,
        } = action
        else {
            panic!("expected Route::Update");
        };
        assert_eq!(name, "models");
        assert_eq!(remote, Some("cold".to_string()));
        assert_eq!(path, Some(PathBuf::from("vendor/models2")));
        assert_eq!(scope.resolve(), ConfigScope::Local);
    }

    #[test]
    fn parses_route_remove_and_its_rm_alias() {
        let cli = parse(&["route", "remove", "models"]);
        let Command::Route { action } = cli.command else {
            panic!("expected Route");
        };
        assert!(matches!(action, RouteAction::Remove { name, .. } if name == "models"));

        let cli = parse(&["route", "rm", "models"]);
        let Command::Route { action } = cli.command else {
            panic!("expected Route");
        };
        assert!(matches!(action, RouteAction::Remove { name, .. } if name == "models"));
    }

    #[test]
    fn parses_route_show() {
        let cli = parse(&["route", "show", "models"]);
        let Command::Route { action } = cli.command else {
            panic!("expected Route");
        };
        assert!(matches!(action, RouteAction::Show { name } if name == "models"));
    }

    /// Read-only `route` actions (`list`, `show`) carry no write-scope
    /// flags, matching `remote`/`mount`'s read-only actions.
    #[test]
    fn read_only_route_actions_reject_scope_flags() {
        assert!(Cli::try_parse_from(["gat", "route", "list", "--global"]).is_err());
        assert!(Cli::try_parse_from(["gat", "route", "show", "models", "--local"]).is_err());
    }

    /// Mutating `route` actions accept the shared `--global`/`--project`/
    /// `--local` scope flags, exactly like `remote`/`mount`.
    #[test]
    fn mutating_route_actions_accept_scope_flags() {
        let cli = parse(&[
            "route",
            "add",
            "models",
            "backup",
            "vendor/models",
            "--local",
        ]);
        let Command::Route { action } = cli.command else {
            panic!("expected Route");
        };
        let RouteAction::Add { scope, .. } = action else {
            panic!("expected Route::Add");
        };
        assert_eq!(scope.resolve(), ConfigScope::Local);
    }

    /// A path is a selection option, never a positional argument: the stale
    /// `gat status <path>` spelling must fail instead of being reinterpreted.
    #[test]
    fn status_rejects_a_positional_path() {
        assert!(Cli::try_parse_from(["gat", "status", "data/"]).is_err());
        assert!(Cli::try_parse_from(["gat", "status", "--path", "data/"]).is_ok());
    }

    #[test]
    fn parses_path_filter_on_status_and_sync() {
        let cli = parse(&["status", "--path", "data"]);
        let Command::Status {
            selection, remote, ..
        } = cli.command
        else {
            panic!("expected Status");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data")));
        assert_eq!(remote, None);

        let cli = parse(&["ls-files", "--path", "data"]);
        let Command::LsFiles { selection, format } = cli.command else {
            panic!("expected LsFiles");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data")));
        assert_eq!(format, ListFormat::Default);

        for (value, expected) in [
            ("default", ListFormat::Default),
            ("raw", ListFormat::Raw),
            ("jsonl", ListFormat::Jsonl),
        ] {
            // `ls` is the same command as `ls-files`.
            for command in ["ls-files", "ls"] {
                let cli = parse(&[command, "--format", value]);
                let Command::LsFiles { format, .. } = cli.command else {
                    panic!("expected LsFiles");
                };
                assert_eq!(format, expected);
            }
        }
        assert!(Cli::try_parse_from(["gat", "ls-files", "--format", "csv"]).is_err());
        assert!(Cli::try_parse_from(["gat", "status", "--format", "raw"]).is_err());

        let cli = parse(&["sync", "--path", "data/big.bin"]);
        let Command::Sync { selection, .. } = cli.command else {
            panic!("expected Sync");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data/big.bin")));
    }

    #[test]
    fn selection_include_exclude_parse_on_every_selection_aware_command() {
        // Every selection-aware command flattens the same `SelectionArgs`,
        // so `--path`/`--include`/`--exclude` parse identically on all of
        // them.
        for cmd in [
            "status", "ls-files", "diff", "push", "fetch", "pull", "sync",
        ] {
            let cli = parse(&[
                cmd,
                "--path",
                "data",
                "--include",
                "**/*.onnx",
                "--exclude",
                "tests/**",
            ]);
            let (Command::Status { selection, .. }
            | Command::LsFiles { selection, .. }
            | Command::Diff { selection, .. }
            | Command::Push { selection, .. }
            | Command::Fetch { selection, .. }
            | Command::Pull { selection, .. }
            | Command::Sync { selection, .. }) = cli.command
            else {
                panic!("unexpected command for {cmd}");
            };
            assert_eq!(
                selection.inline.path(),
                Some(Path::new("data")),
                "path for {cmd}"
            );
            assert_eq!(
                selection.inline.include,
                vec!["**/*.onnx".to_string()],
                "include for {cmd}"
            );
            assert_eq!(
                selection.inline.exclude,
                vec!["tests/**".to_string()],
                "exclude for {cmd}"
            );
        }
    }

    #[test]
    fn status_remote_bare_flag_selects_the_default_remote() {
        let cli = parse(&["status", "--remote"]);
        let Command::Status {
            remote, history, ..
        } = cli.command
        else {
            panic!("expected Status");
        };
        assert_eq!(remote, Some(None));
        assert!(history.selection.rev.is_empty());
        assert!(!history.selection.branches);

        let cli = parse(&["status", "--remote", ""]);
        let Command::Status { remote, .. } = cli.command else {
            panic!("expected Status");
        };
        assert_eq!(remote, Some(Some(String::new())));
    }

    #[test]
    fn status_remote_named_flag_parses_the_name_and_shared_history_args() {
        let cli = parse(&["status", "--remote", "backup", "--rev", "HEAD~1"]);
        let Command::Status {
            remote, history, ..
        } = cli.command
        else {
            panic!("expected Status");
        };
        assert_eq!(remote, Some(Some("backup".to_string())));
        assert_eq!(history.selection.rev, vec!["HEAD~1"]);
    }

    #[test]
    fn parses_diff_with_zero_one_and_two_revisions_and_a_path_flag() {
        let cli = parse(&["diff"]);
        let Command::Diff {
            rev1,
            rev2,
            selection,
        } = cli.command
        else {
            panic!("expected Diff");
        };
        assert_eq!(rev1, None);
        assert_eq!(rev2, None);
        assert_eq!(selection.inline.path(), None);

        let cli = parse(&["diff", "v1"]);
        let Command::Diff { rev1, rev2, .. } = cli.command else {
            panic!("expected Diff");
        };
        assert_eq!(rev1, Some("v1".to_string()));
        assert_eq!(rev2, None);

        let cli = parse(&["diff", "v1", "v2", "--path", "data/big.bin"]);
        let Command::Diff {
            rev1,
            rev2,
            selection,
        } = cli.command
        else {
            panic!("expected Diff");
        };
        assert_eq!(rev1, Some("v1".to_string()));
        assert_eq!(rev2, Some("v2".to_string()));
        assert_eq!(selection.inline.path(), Some(Path::new("data/big.bin")));
    }

    #[test]
    fn parses_remote_flag_on_push_fetch_pull() {
        let cli = parse(&["push", "--path", "data", "--remote", "backup"]);
        let Command::Push {
            selection,
            remote,
            history,
        } = cli.command
        else {
            panic!("expected Push");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data")));
        assert_eq!(remote, Some("backup".to_string()));
        assert!(history.rev.is_empty());

        let cli = parse(&["fetch", "--remote", "backup"]);
        let Command::Fetch {
            selection,
            remote,
            history,
        } = cli.command
        else {
            panic!("expected Fetch");
        };
        assert_eq!(selection.inline.path(), None);
        assert_eq!(remote, Some("backup".to_string()));
        assert!(history.rev.is_empty());

        let cli = parse(&["pull", "--path", "data", "--remote", "backup"]);
        let Command::Pull {
            selection,
            remote,
            history,
        } = cli.command
        else {
            panic!("expected Pull");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data")));
        assert_eq!(remote, Some("backup".to_string()));
        assert!(history.rev.is_empty());
    }

    /// `push`/`fetch`/`pull` all flatten the exact same `HistoryArgs` as
    /// `gc`: one representative history flag proves reuse rather
    /// than repeating every `HistoryArgs` field/permutation for each
    /// command (`gc`'s own tests already own that matrix).
    #[test]
    fn push_fetch_pull_reuse_history_args_alongside_path_and_remote() {
        let cli = parse(&[
            "push", "--path", "data", "--remote", "backup", "--rev", "HEAD~1",
        ]);
        let Command::Push {
            selection,
            remote,
            history,
        } = cli.command
        else {
            panic!("expected Push");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data")));
        assert_eq!(remote, Some("backup".to_string()));
        assert_eq!(history.rev, vec!["HEAD~1".to_string()]);

        let cli = parse(&["fetch", "--path", "data", "--rev", "HEAD~1"]);
        let Command::Fetch {
            selection, history, ..
        } = cli.command
        else {
            panic!("expected Fetch");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data")));
        assert_eq!(history.rev, vec!["HEAD~1".to_string()]);

        let cli = parse(&["pull", "--path", "data", "--rev", "HEAD~1"]);
        let Command::Pull {
            selection, history, ..
        } = cli.command
        else {
            panic!("expected Pull");
        };
        assert_eq!(selection.inline.path(), Some(Path::new("data")));
        assert_eq!(history.rev, vec!["HEAD~1".to_string()]);
    }

    #[test]
    fn rejects_unknown_subcommand() {
        assert!(Cli::try_parse_from(["gat", "bogus"]).is_err());
    }
}
