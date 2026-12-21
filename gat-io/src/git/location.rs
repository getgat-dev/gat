use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gat_core::git_location::GitLocationSpec;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::progress::{ProgressActivity, ProgressHandle};

use super::BoxedSource;
use super::clone_progress::CloneProgress;

/// Semantic classification of a parsed Git repository location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitLocationKind {
    /// A bare local filesystem path that can be opened directly.
    LocalPath,
    /// A URL or scp-like location that must be cloned.
    Clone,
}

/// An invalid or under-specified Git repository location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GitLocationError {
    /// Gix could not parse the input as a recognized Git location.
    #[error(
        "not a recognized Git repository location (expected a local path, an \
         `https://`/`http://`/`ssh://`/`git://`/`file://` URL, or an scp-like \
         `[user@]host:path`)"
    )]
    Invalid,
    /// The parsed repository path has no usable basename.
    #[error(
        "has no usable repository name to infer a mount target from; specify TARGET explicitly"
    )]
    NoRepositoryName,
}

/// A validated Git repository location.
///
/// The parsed Gix URL remains private; callers can inspect only Gat's
/// semantic classification and derived repository name.
#[derive(Clone)]
pub struct GitLocation {
    parsed: gix::Url,
    /// `parsed.path` decoded once at parse time, so a location whose path is
    /// not a platform path is rejected up front rather than at each use.
    path: PathBuf,
}

impl std::fmt::Debug for GitLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitLocation")
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

impl GitLocation {
    /// Returns whether this location is opened directly or cloned.
    #[must_use]
    pub const fn kind(&self) -> GitLocationKind {
        if matches!(self.parsed.scheme, gix::url::Scheme::File)
            && self.parsed.serialize_alternative_form
        {
            GitLocationKind::LocalPath
        } else {
            GitLocationKind::Clone
        }
    }

    /// Infers Gat's default mount-target basename.
    pub fn repository_name(&self) -> Result<PathBuf, GitLocationError> {
        repo_basename(&self.path)
            .map(PathBuf::from)
            .ok_or(GitLocationError::NoRepositoryName)
    }
}

/// Parses and classifies a semantic Git location.
///
/// Parse failures deliberately retain neither the raw input nor Gix's
/// error because either may contain credentials.
pub fn parse_location(spec: &GitLocationSpec) -> Result<GitLocation, GitLocationError> {
    let parsed = gix::url::parse(spec.as_location_str()).map_err(|_| GitLocationError::Invalid)?;
    let path = gix::path::from_bstr(&parsed.path)
        .map_err(|_| GitLocationError::Invalid)?
        .into_owned();
    Ok(GitLocation { parsed, path })
}

/// Semantic stage at which repository cloning failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitCloneErrorKind {
    Cancelled,
    PrepareClone,
    Fetch,
    Checkout,
}

impl std::fmt::Display for GitCloneErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "cancelled",
            Self::PrepareClone => "preparing to clone",
            Self::Fetch => "fetching",
            Self::Checkout => "checking out",
        })
    }
}

/// Failure to clone a repository.
#[derive(Debug)]
pub struct GitCloneError {
    kind: GitCloneErrorKind,
    destination: Option<PathBuf>,
    source: BoxedSource,
}

impl GitCloneError {
    #[must_use]
    pub const fn kind(&self) -> GitCloneErrorKind {
        self.kind
    }

    #[must_use]
    pub fn destination(&self) -> Option<&Path> {
        self.destination.as_deref()
    }

    fn new(
        kind: GitCloneErrorKind,
        destination: &Path,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            destination: Some(destination.to_path_buf()),
            source: Box::new(source),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn test_error(
        kind: GitCloneErrorKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            destination: None,
            source: Box::new(source),
        }
    }
}

impl std::fmt::Display for GitCloneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(destination) = &self.destination {
            write!(
                f,
                "could not clone repository into `{}` ({})",
                destination.display(),
                self.kind
            )
        } else {
            write!(f, "could not clone repository ({})", self.kind)
        }
    }
}

impl std::error::Error for GitCloneError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

// Clone destinations are privately owned staging directories. Cancellation here
// cannot interrupt publication into a user's repository.
fn check_interrupt(interrupt: &AtomicBool, destination: &Path) -> Result<(), GitCloneError> {
    if interrupt.load(Ordering::Acquire) {
        Err(GitCloneError::new(
            GitCloneErrorKind::Cancelled,
            destination,
            std::io::Error::from(std::io::ErrorKind::Interrupted),
        ))
    } else {
        Ok(())
    }
}

/// Classifies a failed clone stage, preferring cancellation when the
/// interrupt flag caused it.
fn stage_or_cancelled(interrupt: &AtomicBool, stage: GitCloneErrorKind) -> GitCloneErrorKind {
    if interrupt.load(Ordering::Acquire) {
        GitCloneErrorKind::Cancelled
    } else {
        stage
    }
}

fn clone_with_worktree_impl(
    location: &GitLocation,
    destination: &Path,
    interrupt: &AtomicBool,
    progress: &ProgressHandle,
) -> Result<(), GitCloneError> {
    check_interrupt(interrupt, destination)?;
    let mut prepare = gix::clone::PrepareFetch::new(
        location.parsed.clone(),
        destination,
        gix::create::Kind::WithWorktree,
        gix::create::Options::default(),
        gix::open::Options::default(),
    )
    .map_err(|source| GitCloneError::new(GitCloneErrorKind::PrepareClone, destination, source))?;
    let (mut checkout, _) = prepare
        .fetch_then_checkout(CloneProgress::new(progress), interrupt)
        .map_err(|source| {
            GitCloneError::new(
                stage_or_cancelled(interrupt, GitCloneErrorKind::Fetch),
                destination,
                source,
            )
        })?;
    progress.set_activity(ProgressActivity::CheckingOutFiles);
    checkout
        .main_worktree(gix::progress::Discard, interrupt)
        .map_err(|source| {
            GitCloneError::new(
                stage_or_cancelled(interrupt, GitCloneErrorKind::Checkout),
                destination,
                source,
            )
        })?;
    Ok(())
}

/// A local worktree prepared from either a local path or a temporary clone.
pub struct PreparedGitWorktree {
    root: PathBuf,
    _temporary: Option<tempfile::TempDir>,
}

impl PreparedGitWorktree {
    /// Read and validate this worktree's entire lock before projecting a selection.
    pub fn read_lock(&self) -> Result<crate::ValidatedLock, crate::LockError> {
        crate::LockStore::read_at(&self.root)
    }

    /// Strictly resolves a revision in this prepared repository.
    pub fn resolve_commit(
        &self,
        revision: &gat_core::git::GitRevisionSpec,
    ) -> Result<gat_core::git::GitCommitId, super::ResolveCommitError> {
        super::resolve_commit_at_path(&self.root, revision)
    }

    /// Loads this prepared repository's project configuration.
    pub fn load_project_config(&self) -> Result<gat_core::config::Config, crate::ConfigError> {
        crate::ConfigStore::load_file(&self.root.join("gat.yaml"))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PrepareGitWorktreeError {
    #[error("the local source `{}` does not exist", path.display())]
    LocalSourceMissing { path: PathBuf },
    #[error("could not resolve the local source path `{}`", path.display())]
    ResolveLocal {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not create a temporary clone directory")]
    CreateTemporary(#[source] std::io::Error),
    #[error(transparent)]
    Clone(#[from] GitCloneError),
    #[error("could not resolve the cloned source path `{}`", path.display())]
    ResolveClone {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Prepares a repository location for semantic engine access.
/// The parsed location owns the source path; callers cannot substitute a
/// different raw specification after validation. `progress` counts the Git
/// objects a clone receives.
pub fn prepare_worktree(
    location: &GitLocation,
    interrupt: &AtomicBool,
    progress: &ProgressHandle,
) -> Result<PreparedGitWorktree, PrepareGitWorktreeError> {
    let local = location.path.as_path();
    check_interrupt(interrupt, local)?;
    if location.kind() == GitLocationKind::LocalPath {
        let root = std::fs::canonicalize(local).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                PrepareGitWorktreeError::LocalSourceMissing {
                    path: local.to_path_buf(),
                }
            } else {
                PrepareGitWorktreeError::ResolveLocal {
                    path: local.to_path_buf(),
                    source,
                }
            }
        })?;
        return Ok(PreparedGitWorktree {
            root,
            _temporary: None,
        });
    }

    let temporary = private_staging_dir("gat-clone-", None)
        .map_err(PrepareGitWorktreeError::CreateTemporary)?;
    clone_with_worktree_impl(location, temporary.path(), interrupt, progress)?;
    let root = std::fs::canonicalize(temporary.path()).map_err(|source| {
        PrepareGitWorktreeError::ResolveClone {
            path: temporary.path().to_path_buf(),
            source,
        }
    })?;
    Ok(PreparedGitWorktree {
        root,
        _temporary: Some(temporary),
    })
}

fn clone_bare_impl(
    location: &GitLocation,
    destination: &Path,
    interrupt: &AtomicBool,
) -> Result<(), GitCloneError> {
    check_interrupt(interrupt, destination)?;
    let mut prepare = gix::clone::PrepareFetch::new(
        location.parsed.clone(),
        destination,
        gix::create::Kind::Bare,
        gix::create::Options::default(),
        gix::open::Options::default(),
    )
    .map_err(|source| GitCloneError::new(GitCloneErrorKind::PrepareClone, destination, source))?;
    prepare
        .fetch_only(gix::progress::Discard, interrupt)
        .map_err(|source| {
            GitCloneError::new(
                stage_or_cancelled(interrupt, GitCloneErrorKind::Fetch),
                destination,
                source,
            )
        })?;
    Ok(())
}

/// A temporary bare repository prepared for semantic history inspection.
///
/// The reader is declared before the temporary directory so all Gix handles
/// close before cleanup, including on Windows.
pub struct PreparedBareGitRepository {
    reader: super::GitReader,
    _temporary: tempfile::TempDir,
}

impl PreparedBareGitRepository {
    /// Lend each distinct validated lock file or shard in the selected history.
    pub fn visit_history_lock_files<E>(
        &self,
        selection: &gat_core::history::HistorySelection,
        visit: impl FnMut(&ValidatedLockFile<'_>) -> Result<(), E>,
    ) -> Result<super::HistoryStats, E>
    where
        E: From<super::GitHistoryError> + From<gat_core::lock::LockError>,
    {
        self.reader.visit_history_lock_files(selection, visit)
    }
}

/// Failure to prepare a temporary bare repository.
#[derive(Debug, thiserror::Error)]
pub enum PrepareBareGitRepositoryError {
    #[error("could not create a temporary bare clone directory")]
    CreateTemporary(#[source] std::io::Error),
    #[error(transparent)]
    Clone(#[from] GitCloneError),
    #[error(transparent)]
    Open(#[from] super::GitOpenError),
}

/// Bare-clones a location into an independently owned temporary repository.
pub fn prepare_bare_repository(
    location: &GitLocation,
    interrupt: &AtomicBool,
) -> Result<PreparedBareGitRepository, PrepareBareGitRepositoryError> {
    let temporary = private_staging_dir("gat-bare-", None)
        .map_err(PrepareBareGitRepositoryError::CreateTemporary)?;
    prepare_bare_repository_in_owner(location, temporary, interrupt)
}

/// Creates an owner-only clone staging directory: clones may contain private
/// repository contents and usually live in a shared temporary directory.
fn private_staging_dir(prefix: &str, parent: Option<&Path>) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    match parent {
        Some(parent) => builder.tempdir_in(parent),
        None => builder.tempdir(),
    }
}

fn prepare_bare_repository_in_owner(
    location: &GitLocation,
    temporary: tempfile::TempDir,
    interrupt: &AtomicBool,
) -> Result<PreparedBareGitRepository, PrepareBareGitRepositoryError> {
    clone_bare_impl(location, temporary.path(), interrupt)?;
    let reader = super::GitReader::open_at_path(temporary.path())?;
    Ok(PreparedBareGitRepository {
        reader,
        _temporary: temporary,
    })
}

fn repo_basename(path: &Path) -> Option<std::ffi::OsString> {
    let file_name = path.file_name()?;
    let file_name = if file_name == ".git" {
        path.parent()?.file_name()?
    } else {
        file_name
    };
    let name = file_name.to_str()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    (!name.is_empty()).then(|| std::ffi::OsString::from(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<GitLocation, GitLocationError> {
        parse_location(&GitLocationSpec::from(raw))
    }

    fn git(root: &Path, args: &[&str]) {
        test_support_git::run_git(root, args);
    }

    use test_support_git::file_remote_url as file_url;

    fn prepare_bare_repository_in(
        location: &GitLocation,
        parent: &Path,
    ) -> Result<PreparedBareGitRepository, PrepareBareGitRepositoryError> {
        let temporary = private_staging_dir("gat-bare-", Some(parent))
            .map_err(PrepareBareGitRepositoryError::CreateTemporary)?;
        prepare_bare_repository_in_owner(location, temporary, &AtomicBool::new(false))
    }

    #[test]
    fn classifies_local_paths_and_clone_locations() {
        // hygiene-ok: path strings are parsed only and never touched on disk.
        for path in ["../models", "/tmp/models", "models"] {
            assert_eq!(parse(path).unwrap().kind(), GitLocationKind::LocalPath);
        }
        for url in [
            // hygiene-ok: URL strings are parsed only and never fetched.
            "https://github.com/acme/models",
            "ssh://git@github.com/acme/models.git",
            "git@github.com:acme/models.git",
            "file:///tmp/models.git",
        ] {
            assert_eq!(parse(url).unwrap().kind(), GitLocationKind::Clone);
        }
    }

    #[test]
    fn infers_repository_names_from_supported_forms() {
        for (raw, expected) in [
            // hygiene-ok: URL strings are parsed only and never fetched.
            ("https://github.com/acme/models.git", "models"),
            ("git@github.com:acme/models.git", "models"),
            ("../my_models_repo", "my_models_repo"),
            // hygiene-ok: path strings are parsed only and never touched on disk.
            ("/tmp/my-repo/.git", "my-repo"),
            // hygiene-ok: URL strings are parsed only and never fetched.
            ("https://github.com/acme/my%20models.git", "my models"),
        ] {
            assert_eq!(
                parse(raw).unwrap().repository_name().unwrap(),
                PathBuf::from(expected)
            );
        }
    }

    #[test]
    fn invalid_location_error_never_contains_raw_input() {
        // hygiene-ok: malformed URL text is parsed only to test redaction.
        let raw = "https://exa mple.com/path?token=marker-xyz-should-not-leak";
        let message = parse(raw).unwrap_err().to_string();
        assert!(!message.contains("marker-xyz-should-not-leak"));
        assert!(!message.contains("exa mple.com"));
    }

    #[test]
    fn cancelled_clones_leave_destinations_untouched_and_remove_temporary_owners() {
        let source = tempfile::tempdir().unwrap();
        let spec = GitLocationSpec::from_string(file_url(source.path()));
        let location = parse_location(&spec).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let destination = parent.path().join("existing");
        std::fs::create_dir(&destination).unwrap();
        let sentinel = destination.join("keep");
        std::fs::write(&sentinel, b"preserve").unwrap();
        let interrupt = AtomicBool::new(true);
        let progress = ProgressHandle::default();
        for cloned in [
            clone_bare_impl(&location, &destination, &interrupt),
            clone_with_worktree_impl(&location, &destination, &interrupt, &progress),
        ] {
            let error = cloned.unwrap_err();
            assert_eq!(error.kind(), GitCloneErrorKind::Cancelled);
            assert_eq!(std::fs::read(&sentinel).unwrap(), b"preserve");
        }
        let owner = tempfile::tempdir_in(parent.path()).unwrap();
        let staged = owner.path().to_path_buf();
        assert!(
            matches!(prepare_bare_repository_in_owner(&location, owner, &interrupt),
            Err(PrepareBareGitRepositoryError::Clone(error)) if error.kind() == GitCloneErrorKind::Cancelled)
        );
        assert!(!staged.exists());
    }

    #[test]
    fn local_worktree_resolution_distinguishes_absence_from_io_failure() {
        let root = tempfile::tempdir().unwrap();
        let prepare = |path: &Path| {
            let spec = GitLocationSpec::from_string(path.to_str().unwrap().to_owned());
            let location = parse_location(&spec).unwrap();
            prepare_worktree(
                &location,
                &AtomicBool::new(false),
                &ProgressHandle::default(),
            )
        };
        let missing = root.path().join("missing");
        assert!(matches!(
            prepare(&missing),
            Err(PrepareGitWorktreeError::LocalSourceMissing { path }) if path == missing
        ));
        #[cfg(unix)]
        {
            let obstruction = root.path().join("file");
            std::fs::write(&obstruction, b"preserve").unwrap();
            let invalid = obstruction.join("child");
            assert!(matches!(
                prepare(&invalid),
                Err(PrepareGitWorktreeError::ResolveLocal { path, source })
                    if path == invalid && source.kind() == std::io::ErrorKind::NotADirectory
            ));
            assert_eq!(std::fs::read(obstruction).unwrap(), b"preserve");
        }
    }

    #[test]
    fn prepared_location_owns_literal_local_path_after_input_is_dropped() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("space é %20");
        std::fs::create_dir(&source).unwrap();
        let location = {
            let spec = GitLocationSpec::from_string(source.to_str().unwrap().to_owned());
            parse_location(&spec).unwrap()
        };
        let prepared = prepare_worktree(
            &location,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
        .unwrap();
        assert_eq!(prepared.root, std::fs::canonicalize(source).unwrap());
    }

    #[test]
    fn prepared_local_worktree_exposes_semantic_revision_and_config() {
        let source = test_support_git::empty_git_repo();
        std::fs::write(source.path().join("tracked"), b"content").unwrap();
        std::fs::write(
            source.path().join("gat.yaml"),
            b"version: 1\nsync:\n  auto_fetch: true\n",
        )
        .unwrap();
        git(source.path(), &["add", "-A"]);
        git(source.path(), &["commit", "-q", "-m", "initial"]);

        let spec = GitLocationSpec::from_string(source.path().display().to_string());
        let location = parse_location(&spec).unwrap();
        let prepared = prepare_worktree(
            &location,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
        .unwrap();

        assert!(
            prepared
                .resolve_commit(&gat_core::git::GitRevisionSpec::from("HEAD"))
                .is_ok()
        );
        assert!(prepared.load_project_config().unwrap().sync.auto_fetch());
    }

    /// Counts match what Git says the source holds, and the steps after
    /// receiving, which report no counts, are named in order.
    #[test]
    fn cloning_counts_received_objects_then_names_the_remaining_steps() {
        use gat_core::progress::{ActivityBackend, ProgressTask};
        use std::sync::atomic::AtomicU64;
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct Recording {
            objects: AtomicU64,
            activities: Mutex<Vec<ProgressActivity>>,
        }
        impl ActivityBackend for Recording {
            fn inc(&self, delta: u64) {
                self.objects.fetch_add(delta, Ordering::Relaxed);
            }
            fn set_activity(&self, activity: &ProgressActivity) {
                self.activities.lock().unwrap().push(activity.clone());
            }
            fn finish(&self) {}
        }

        let source = test_support_git::empty_git_repo();
        for file in ["a", "b", "c"] {
            std::fs::write(source.path().join(file), file).unwrap();
        }
        git(source.path(), &["add", "-A"]);
        git(source.path(), &["commit", "-q", "-m", "initial"]);

        let spec = GitLocationSpec::from_string(file_url(source.path()));
        let location = parse_location(&spec).unwrap();
        let recording = Arc::new(Recording::default());
        let task = ProgressTask::from_backend(recording.clone());
        prepare_worktree(&location, &AtomicBool::new(false), &task.handle()).unwrap();

        // Three blobs, one tree and one commit.
        assert_eq!(recording.objects.load(Ordering::Relaxed), 5);
        assert_eq!(
            *recording.activities.lock().unwrap(),
            [
                ProgressActivity::ResolvingDeltas,
                ProgressActivity::CheckingOutFiles
            ]
        );
    }

    #[test]
    fn temporary_clone_lives_exactly_as_long_as_prepared_worktree() {
        let source = test_support_git::empty_git_repo();
        std::fs::write(source.path().join("tracked"), b"content").unwrap();
        git(source.path(), &["add", "-A"]);
        git(source.path(), &["commit", "-q", "-m", "initial"]);

        let spec = GitLocationSpec::from_string(file_url(source.path()));
        let location = parse_location(&spec).unwrap();
        let prepared = prepare_worktree(
            &location,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
        .unwrap();
        let cloned_root = prepared.root.clone();

        assert!(cloned_root.join("tracked").is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cloned_root)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        drop(prepared);
        assert!(!cloned_root.exists());
    }

    #[test]
    fn temporary_bare_clone_is_opened_once_and_removed_on_drop() {
        let source = test_support_git::empty_git_repo();
        std::fs::write(source.path().join("tracked"), b"content").unwrap();
        git(source.path(), &["add", "-A"]);
        git(source.path(), &["commit", "-q", "-m", "initial"]);
        let spec = GitLocationSpec::from_string(file_url(source.path()));
        let location = parse_location(&spec).unwrap();
        let parent = tempfile::tempdir().unwrap();
        let opens_before = super::super::test_support::repository_opens();

        let prepared = prepare_bare_repository_in(&location, parent.path()).unwrap();

        assert_eq!(
            super::super::test_support::repository_opens(),
            opens_before + 1
        );
        assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 1);
        drop(prepared);
        assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 0);
    }

    /// The clone is written into the owner-only staging directory in place,
    /// never into a recreated directory with default permissions.
    #[cfg(unix)]
    #[test]
    fn bare_clone_keeps_its_private_temporary_directory() {
        use std::os::unix::fs::PermissionsExt;

        let source = test_support_git::empty_git_repo();
        std::fs::write(source.path().join("tracked"), b"content").unwrap();
        git(source.path(), &["add", "-A"]);
        git(source.path(), &["commit", "-q", "-m", "initial"]);
        let spec = GitLocationSpec::from_string(file_url(source.path()));
        let location = parse_location(&spec).unwrap();
        let parent = tempfile::tempdir().unwrap();

        let _prepared = prepare_bare_repository_in(&location, parent.path()).unwrap();

        let owned = std::fs::read_dir(parent.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        let mode = owned.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn failed_bare_clone_removes_its_partial_temporary_directory() {
        let missing = tempfile::tempdir().unwrap().path().join("missing.git");
        let spec = GitLocationSpec::from_string(file_url(&missing));
        let location = parse_location(&spec).unwrap();
        let parent = tempfile::tempdir().unwrap();

        assert!(prepare_bare_repository_in(&location, parent.path()).is_err());
        assert_eq!(std::fs::read_dir(parent.path()).unwrap().count(), 0);
    }
}
