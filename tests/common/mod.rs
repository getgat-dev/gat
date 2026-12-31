//! Shared helpers for external integration-test binaries. Each test file is
//! compiled as its own crate and cannot reach the library's crate-private
//! unit-test fixtures, so this module owns reusable integration-only process
//! isolation without exposing production APIs.
//!
//! [`gat_bin`] is also the single place that resolves *which* `gat`
//! executable gets spawned: ordinary test runs use Cargo's own
//! `CARGO_BIN_EXE_gat`, while release validation can point every helper
//! in this module at an explicit packaged candidate binary via
//! `GAT_TEST_BIN`.
//!
//! Not every helper here is used by every test binary that imports this
//! module, hence `#![allow(dead_code)]`.
#![allow(dead_code)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

#[allow(unused_imports)]
pub use gat_core::progress::test_support::RecordingProgress;
/// The fixture for tests that call the library directly: unlike
/// [`init_repo`], it has not run `gat init`.
#[allow(unused_imports)]
pub use test_support::git_repo_with_initial_commit as test_repo;

/// An edit indistinguishable from the original by size and modification time.
pub fn edit_preserving_stat(path: &Path, bytes: &[u8]) {
    let before = path.metadata().unwrap();
    assert_eq!(before.len(), bytes.len() as u64);
    std::fs::write(path, bytes).unwrap();
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(before.modified().unwrap())
        .unwrap();
}

/// A `.gitignore` that holds only Gat's managed block, ignoring by `rules`:
/// one line each. Spelled out in full to pin what Gat writes.
pub fn managed_gitignore(rules: &str) -> String {
    format!(
        "# >>> gat >>>\n\
         # Managed by Gat: edits are overwritten. Configure git.ignore_patterns to add patterns.\n\
         {rules}\
         # Keep Gat's own files in Git.\n\
         !/gat.lock\n!/gat.lock/**\n!/gat.yaml\n!/.gitignore\n!/.gatignore\n\
         # <<< gat <<<\n"
    )
}

/// Enters a fresh Tokio runtime until the end of the enclosing block and
/// registers the remote backends as the binary does at startup; remote
/// transfers block on the entered runtime's handle. Pass an identifier to
/// also bind the runtime itself.
#[allow(unused_macros)]
macro_rules! enter_remote_runtime {
    () => {
        $crate::common::enter_remote_runtime!(runtime);
    };
    ($runtime:ident) => {
        let $runtime = tokio::runtime::Runtime::new().unwrap();
        let _remote_runtime_guard = $runtime.enter();
        gat_engine::initialize_backends();
    };
}
#[allow(unused_imports)]
pub(crate) use enter_remote_runtime;

/// Runtime override for the `gat` executable under test. Ordinary `cargo
/// test`/nextest runs leave this unset and exercise Cargo's own compiled
/// binary (`CARGO_BIN_EXE_gat`); release validation sets `GAT_TEST_BIN` to
/// the executable extracted from a just-packaged candidate release
/// archive, so the exact packaged bytes -- not merely another `cargo
/// build` output -- are what gets spawned.
const GAT_TEST_BIN_ENV: &str = "GAT_TEST_BIN";

/// The environment variable a spawned `gat` reads to find its home
/// directory: `USERPROFILE` on Windows, `HOME` everywhere else. Shared by
/// every helper below that needs to isolate a spawned `gat` from the
/// developer/CI machine's real home directory.
#[cfg(windows)]
pub const HOME_ENV_VAR: &str = "USERPROFILE";
#[cfg(not(windows))]
pub const HOME_ENV_VAR: &str = "HOME";

/// Path to the `gat` binary under test: [`GAT_TEST_BIN_ENV`] if set,
/// otherwise the binary Cargo built for this test run
/// (`CARGO_BIN_EXE_gat`). This is the single place that resolves which
/// `gat` executable every helper in this module spawns.
pub fn gat_bin() -> PathBuf {
    match std::env::var_os(GAT_TEST_BIN_ENV) {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => PathBuf::from(env!("CARGO_BIN_EXE_gat")),
    }
}

/// `PATH` with the built `gat` binary's directory prepended, so shell
/// dispatcher lines (`gat hook post-checkout "$@"`) installed by `gat
/// init` resolve to this build rather than whatever (if anything) is on
/// the ambient `PATH`. Built with
/// [`std::env::join_paths`]/`split_paths` rather than a literal `:`
/// separator, so this works unmodified on Windows (`;`-separated `PATH`).
pub fn path_with_gat() -> OsString {
    let gat_dir = gat_bin()
        .parent()
        .expect("gat binary path has a parent directory")
        .to_path_buf();
    let existing = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs = vec![gat_dir];
    dirs.extend(std::env::split_paths(&existing));
    std::env::join_paths(dirs).expect("PATH components must not contain the path separator")
}

/// Applies the single default isolated child environment
/// shared by every helper in this module that spawns a process capable of
/// executing `gat`, whether directly (a spawned `gat`) or indirectly (a
/// spawned `git` that can invoke `gat` through an installed hook or the
/// semantic merge driver): the child's home directory ([`HOME_ENV_VAR`])
/// uses the test thread's own temporary directory, the
/// global/system git config is redirected to [`isolated_gitconfig`], every
/// `GAT_*` settings override the test *process* happens to have inherited is
/// stripped from the child rather than passed through, as are the color
/// overrides (`NO_COLOR`, `CLICOLOR`, `CLICOLOR_FORCE`) so rendered bytes
/// never depend on the caller's terminal preferences, and `PATH` is set
/// via [`path_with_gat`] so any hook dispatcher/merge-driver invocation
/// resolves `gat` to the build under test.
///
/// [`gat_with_env`] and [`git`]/[`git_with_env`] all build on this one
/// helper, so a subprocess spawned either way is isolated from ambient
/// Gat/Git state identically -- no ordinary test exercising some other
/// behavior silently depends on (or is broken by) the developer/CI
/// machine's real global Gat/Git config or an inherited cache relocation.
pub fn isolated_child_env(cmd: &mut Command) {
    for key in gat_core::settings::SettingKey::CANONICAL {
        cmd.env_remove(key.environment_name());
    }
    test_support_git::isolated_git_env(cmd);
    // Even repository-local edits acquire the global configuration lock.
    // Share a home within one test without serializing unrelated tests.
    thread_local! {
        static HOME: tempfile::TempDir = tempfile::tempdir().expect("creating isolated test home");
    }
    HOME.with(|home| {
        cmd.env(HOME_ENV_VAR, home.path());
    });
    cmd.env("PATH", path_with_gat())
        .env_remove("NO_COLOR")
        .env_remove("CLICOLOR")
        .env_remove("CLICOLOR_FORCE");
}

/// Runs `git` with `args` in `dir`, returning the raw captured [`Output`]
/// regardless of exit status (callers assert success themselves via
/// [`assert_ok`]). Built on the shared `test-support` crate's
/// [`test_support_git::GitCommand`] primitive -- which supplies the fixed,
/// non-config-dependent git author/committer identity -- layered with
/// this module's own [`isolated_child_env`], the same default isolation
/// [`gat_with_env`] applies, so a `git` subprocess that transitively
/// invokes `gat` through an installed hook or the semantic merge driver
/// is isolated from ambient Gat/Git state exactly like a direct
/// [`gat_with_env`] spawn.
pub fn git(dir: &Path, args: &[&str]) -> Output {
    test_support_git::GitCommand::new(dir, args)
        .with_command(isolated_child_env)
        .output()
}

/// [`git`]'s counterpart to [`gat_with_env`]: runs `git` with `args` in
/// `dir` under the same default isolated child environment, then applies
/// `extra_env` overrides strictly *after* that default isolation is
/// established, so a test can give the `git` child -- and, transitively,
/// any `gat` process it invokes through an installed hook or the semantic
/// merge driver -- a deliberately conflicting environment without ever
/// mutating this test process's own environment. Each entry is `(name,
/// Some(value))` to set/override a variable for the child, or `(name,
/// None)` to explicitly unset one of the defaulted variables above for
/// the child, mirroring [`gat_with_env`]'s `extra_env` semantics exactly.
pub fn git_with_env(dir: &Path, args: &[&str], extra_env: &[(&str, Option<&str>)]) -> Output {
    test_support_git::GitCommand::new(dir, args)
        .with_command(|cmd| {
            isolated_child_env(cmd);
            apply_env_overrides(cmd, extra_env);
        })
        .output()
}

/// Sets each `(name, Some(value))` and removes each `(name, None)` on the child.
fn apply_env_overrides(cmd: &mut Command, overrides: &[(&str, Option<&str>)]) {
    for (key, value) in overrides {
        match value {
            Some(value) => cmd.env(key, value),
            None => cmd.env_remove(key),
        };
    }
}

/// Runs the compiled `gat` binary with `args` in `dir`, plus any
/// `extra_env` overrides applied on top of [`isolated_child_env`]'s
/// default isolation -- see that helper's doc comment for exactly what
/// isolation every spawned `gat` gets by default.
///
/// `extra_env` is applied strictly *after* the default isolation
/// environment is established, so a test that specifically needs to
/// characterize `HOME`/`GAT_CACHE_LOCATION` handling can still override
/// either for the child process, without ever mutating this test
/// process's own environment (unsound to do concurrently across test
/// threads). Each entry is `(name, Some(value))` to set/override a
/// variable for the child, or `(name, None)` to explicitly *unset* one
/// of the two defaulted variables above for the child -- e.g. to
/// characterize the unset-`GAT_CACHE_LOCATION` path -- rather than falling
/// back to whatever this test process's own environment happens to
/// contain.
pub fn gat_with_env(dir: &Path, args: &[&str], extra_env: &[(&str, Option<&str>)]) -> Output {
    let mut cmd = Command::new(gat_bin());
    cmd.args(args).current_dir(dir);
    isolated_child_env(&mut cmd);
    apply_env_overrides(&mut cmd, extra_env);
    cmd.output()
        .unwrap_or_else(|e| panic!("running gat {args:?}: {e}"))
}

/// Runs the compiled `gat` binary with `args` in `dir`.
pub fn gat(dir: &Path, args: &[&str]) -> Output {
    gat_with_env(dir, args, &[])
}

/// Asserts `out` succeeded, panicking with the captured stdout/stderr
/// (labeled by `what`) otherwise.
pub fn assert_ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// Renders every diagnostic a failing assertion below should print:
/// which command, in which directory, its exit code, and both full
/// output streams -- so a failure is debuggable from the test output
/// alone, without needing to reproduce it locally.
fn full_diagnostics(dir: &Path, args: &[&str], out: &Output) -> String {
    format!(
        "command: gat {}\ncwd: {}\nexit code: {:?}\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        dir.display(),
        out.status.code(),
        stdout(out),
        stderr(out)
    )
}

/// Asserts `out`'s process exited with exactly `code`, with full
/// diagnostics on mismatch.
pub fn assert_failure_code(dir: &Path, args: &[&str], out: &Output, code: i32) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "expected exit code {code}\n{}",
        full_diagnostics(dir, args, out)
    );
}

/// Asserts `out`'s stderr contains `needle`, with full diagnostics on
/// mismatch.
pub fn assert_stderr_contains(dir: &Path, args: &[&str], out: &Output, needle: &str) {
    assert!(
        stderr(out).contains(needle),
        "expected stderr to contain {needle:?}\n{}",
        full_diagnostics(dir, args, out)
    );
}

/// A repo with `git init` + `gat init` (hooks installed), no commits yet.
/// Built on the shared `test-support` crate's `TestRepo::empty_gat_repo`
/// (in-process `gat init` against the real production entry point)
/// rather than spawning `gat init` as a subprocess: repo setup itself
/// isn't the process-boundary behavior most callers of this helper are
/// testing (they go on to spawn `gat`/`git` for the command actually
/// under test), so it doesn't need an extra process.
///
/// The one exception is release-artifact acceptance: a test
/// asserting the *packaged* binary works must have the packaged binary
/// itself perform `gat init`, not this in-process fixture -- see
/// [`init_repo_spawned`].
pub fn init_repo() -> test_support::TestRepo {
    test_support::TestRepo::empty_gat_repo()
}

/// [`init_repo`]'s spawned-binary counterpart: an isolated `git init`
/// (via [`test_support::TestRepo::empty_git_repo`], not `gat`) followed
/// by `gat init` run through the actual binary under test ([`gat_bin`],
/// honoring `GAT_TEST_BIN` for release-artifact acceptance). Every
/// subsequent Gat operation in a test built on this helper
/// -- not merely the commands it explicitly spawns afterward -- is then
/// provably reachable through the same packaged executable, including
/// initialization itself: a broken packaged `gat init` (hook
/// installation or merge-driver/`info/attributes` wiring) cannot be silently masked by falling back to
/// in-process fixture setup, unlike [`init_repo`].
///
/// Reserved for `tests/cli_integration/release_artifact.rs`'s
/// `release_artifact_`-prefixed subset: every
/// other caller should keep using the cheaper in-process [`init_repo`],
/// since ordinary command-behavior tests are not asserting anything
/// about `gat init` itself.
pub fn init_repo_spawned() -> test_support::TestRepo {
    let repo = test_support::TestRepo::empty_git_repo();
    assert_ok(&gat(repo.path(), &["init"]), "gat init");
    repo
}

/// Stages and commits every file currently in the working tree (`git add
/// -A; git commit -q -m msg`) through [`git`], so hooks installed by `gat
/// init` run the binary under test in the isolated child environment.
pub fn commit_all(dir: &Path, msg: &str) {
    assert_ok(&git(dir, &["add", "-A"]), "git add");
    assert_ok(&git(dir, &["commit", "-q", "-m", msg]), "git commit");
}

/// Configures `remote_dir` as the `origin` file remote and chooses it as the
/// project default, through the binary under test.
pub fn add_default_file_remote(dir: &Path, remote_dir: &Path) {
    let url = test_support::file_remote_url(remote_dir);
    assert_ok(
        &gat(dir, &["remote", "add", "origin", &url]),
        "gat remote add",
    );
    assert_ok(
        &gat(dir, &["remote", "default", "origin"]),
        "choose default remote",
    );
}

/// A home directory whose global `gat.yaml` relocates the cache to
/// [`Self::cache_location`]. Default child isolation never points at it, so
/// a child reaches it only through an explicit [`Self::env`] override.
pub struct ConflictingHome {
    dir: tempfile::TempDir,
}

impl ConflictingHome {
    pub fn new() -> Self {
        let home = Self {
            dir: tempfile::tempdir().expect("creating conflicting home"),
        };
        let config_dir = home.dir.path().join(".gat");
        std::fs::create_dir_all(&config_dir).expect("creating conflicting global config directory");
        std::fs::write(
            config_dir.join("gat.yaml"),
            format!("cache:\n  location: {}\n", home.cache_location().display()),
        )
        .expect("writing conflicting global config");
        home
    }

    /// The cache directory the global configuration selects.
    pub fn cache_location(&self) -> PathBuf {
        self.dir.path().join("conflicting-global-cache")
    }

    /// The child environment override that makes this the home directory.
    pub fn env(&self) -> (&'static str, Option<&str>) {
        (
            HOME_ENV_VAR,
            Some(self.dir.path().to_str().expect("UTF-8 temporary path")),
        )
    }
}

pub fn gp(path: &str) -> gat_core::lexical_path::GatPath {
    gat_core::lexical_path::GatPath::parse_canonical(path).unwrap()
}

pub fn layout(root: &Path) -> gat_io::RepositoryLayout {
    gat_io::RepositoryLayout::at(root.to_path_buf())
}

pub fn cache_root(repo: &gat_engine::Repository) -> gat_io::CacheRoot {
    gat_engine::test_support::cache_root(repo)
}

pub fn cache_path(repo: &gat_engine::Repository) -> PathBuf {
    cache_root(repo).display_path().to_path_buf()
}

/// Everything beneath `path`, without include or exclude patterns.
pub fn scoped_selection(path: &Path) -> gat_core::selection::Selection {
    gat_core::selection::Selection::from_scope_patterns(
        gat_core::lexical_path::GatSubpath::normalize(path).unwrap(),
        Vec::new(),
        Vec::new(),
    )
}

/// Pushes the current state of `selection`, or of the configured selection.
pub fn push(
    repo: &gat_engine::Repository,
    selection: Option<&gat_core::selection::Selection>,
    remote: Option<&gat_core::name::RemoteName>,
    progress: &dyn gat_core::progress::ProgressReporter,
) -> Result<gat_command::PushOutcome, gat_command::PushError> {
    gat_command::push(
        repo,
        gat_command::TransferRequest {
            selection: selection.cloned().map(Into::into).unwrap_or_default(),
            remote: remote.cloned(),
            history: None,
        },
        progress,
    )
}

/// Configures a new, empty file remote called `name` and returns its
/// directory. The first remote of a repository becomes its default.
pub fn file_remote(repo: &gat_engine::Repository, name: &str) -> tempfile::TempDir {
    let remote = tempfile::tempdir().unwrap();
    let url = test_support::file_remote_url(remote.path());
    test_support::remote_add_with_default(repo, name, url).unwrap();
    remote
}

/// Whether the file remote at `root` stores the object `oid`.
pub fn remote_has(root: &Path, oid: &gat_core::oid::Oid) -> bool {
    root.join(gat_io::object_key_oid(oid)).exists()
}

/// Counts regular files anywhere beneath `dir`; a missing directory has none.
pub fn count_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| {
            let path = entry.path();
            if path.is_dir() {
                count_files(&path)
            } else {
                usize::from(path.is_file())
            }
        })
        .sum()
}

/// Whether any regular file exists beneath `dir`.
pub fn has_any_file(dir: &Path) -> bool {
    count_files(dir) > 0
}

/// The only object id `dir`'s `gat.lock` tracks, at one or several paths.
pub fn only_tracked_oid(dir: &Path) -> gat_core::oid::Oid {
    let entries = gat_io::LockStore::load_repository(&layout(dir))
        .expect("loading gat.lock")
        .entries;
    let oid = entries.first().expect("no tracked file").oid;
    assert!(
        entries.iter().all(|entry| entry.oid == oid),
        "expected exactly one tracked object"
    );
    oid
}

/// The repo-local cache path of the only object `dir` tracks.
pub fn only_cached_object_path(dir: &Path) -> PathBuf {
    layout(dir)
        .resolve_cache_root(None)
        .object_path_for_test(&only_tracked_oid(dir))
}

/// Overwrites the only object `dir` tracks in its cache with bytes
/// that no longer match its content address, returning the object's path.
pub fn corrupt_only_cached_object(dir: &Path) -> PathBuf {
    let path = only_cached_object_path(dir);
    // Cached objects are read-only; restore write permission first.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("making the cached object writable");
    }
    std::fs::write(&path, b"corrupted!!").expect("corrupting the cached object");
    path
}

/// Baseline implementation/backend vocabulary that must never reach a
/// user-facing stream: crate/module identifiers, low-level error-kind
/// names, and raw-panic/backtrace markers. Kept case-sensitive and
/// deliberately narrow (real identifiers, not ordinary English words)
/// so this doesn't false-positive on legitimate product wording.
const FORBIDDEN_LOW_LEVEL_VOCABULARY: &[&str] = &[
    "rusqlite",
    "SqliteFailure",
    "opendal",
    "ErrorKind",
    "gix::",
    "gix_",
    "tokio",
    "JoinError",
    "PRAGMA",
    "os error",
    "raw_os_error",
    "Caused by:",
    "cause:",
    "backtrace",
    "panicked at",
];

/// Asserts that neither stream of `out` contains any of `needles`, described
/// by `what`. Escape sequences are stripped first, so that styling cannot
/// split a forbidden substring; tests of raw terminal injection must inspect
/// the bytes themselves.
fn assert_streams_lack<'a>(
    out: &Output,
    what: &str,
    needles: impl IntoIterator<Item = &'a str> + Clone,
) {
    for (stream, bytes) in [("stdout", &out.stdout), ("stderr", &out.stderr)] {
        let text = String::from_utf8_lossy(bytes);
        let plain = anstream::adapter::strip_str(&text).to_string();
        for needle in needles.clone() {
            assert!(
                !plain.contains(needle),
                "{stream} must never contain {what} {needle:?}\nstdout:\n{}\nstderr:\n{}",
                stdout(out),
                stderr(out)
            );
        }
    }
}

/// Asserts that neither stream contains any of `secrets` verbatim, such as a
/// configured credential, URL password, API token, or query-string value.
/// Kept apart from [`assert_no_low_level_error_leak`]: a secret leak is a
/// distinct, higher-severity failure.
pub fn assert_no_secret_leak(out: &Output, secrets: &[&str]) {
    assert_streams_lack(out, "the configured secret", secrets.iter().copied());
}

/// Asserts that neither stream contains implementation vocabulary
/// ([`FORBIDDEN_LOW_LEVEL_VOCABULARY`]) or any of `extra_sentinels`: unique
/// markers a test injected, such as a distinctive `std::io::Error` message,
/// that must never surface verbatim.
pub fn assert_no_low_level_error_leak(out: &Output, extra_sentinels: &[&str]) {
    let forbidden = FORBIDDEN_LOW_LEVEL_VOCABULARY.iter().chain(extra_sentinels);
    assert_streams_lack(out, "low-level/sentinel text", forbidden.copied());
}

/// A repository for walk-versus-transfer failure precedence: `good` is a
/// working file remote, `bad` a file remote whose root is a regular file,
/// so every transfer through it fails. A `*-bad.bin` file routes to `bad`,
/// a `*-good.bin` file to `good`, and any other file has no remote at all,
/// so selecting it fails the walk. There is no default remote.
pub struct PrecedenceRepo {
    pub tmp: test_support::TestRepo,
    pub repo: gat_engine::Repository,
    _good: tempfile::TempDir,
    _bad: tempfile::NamedTempFile,
}

pub fn precedence_repo(files: &[&str]) -> PrecedenceRepo {
    let tmp = ::test_support::git_repo_with_initial_commit();
    let repo = ::test_support::repository(tmp.path());
    let good = tempfile::tempdir().unwrap();
    let bad = tempfile::NamedTempFile::new().unwrap();
    ::test_support::remote_add_with_default(
        &repo,
        "good",
        test_support_git::file_remote_url(good.path()),
    )
    .unwrap();
    ::test_support::remote_add_with_default(
        &repo,
        "bad",
        test_support_git::file_remote_url(bad.path()),
    )
    .unwrap();
    for file in files {
        std::fs::write(tmp.path().join(file), format!("precedence {file}")).unwrap();
        for remote in ["good", "bad"] {
            if file.ends_with(&format!("-{remote}.bin")) {
                ::test_support::route_add(&repo, file, remote, file).unwrap();
            }
        }
    }
    let paths: Vec<_> = files.iter().map(PathBuf::from).collect();
    ::test_support::add(&repo, &paths, &gat_core::progress::NoopProgress).unwrap();
    let mut config = repo.load_config().unwrap();
    config.remotes.default = None;
    repo.write_config_fixture(&config).unwrap();
    PrecedenceRepo {
        tmp,
        repo,
        _good: good,
        _bad: bad,
    }
}
