use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gat_core::config::Config;
use gat_core::git::{GitCommitId, GitRevisionSpec};
use gat_core::git_location::GitLocationSpec;
use gat_core::lexical_path::GatSubpath;
use gat_core::lock::validated::ValidatedLockFile;
use gat_core::progress::ProgressHandle;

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
}

impl std::fmt::Debug for GitLocation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GitLocation")
            .field("kind", &self.kind())
            .finish_non_exhaustive()
    }
}

impl GitLocation {
    /// Direct opens and bare clones must use the same anchored path.
    fn path(&self) -> &Path {
        // HTTP queries and fragments can contain credentials. Gix retains
        // both in `Url::path` and knows which delimiters were percent-encoded.
        gix::path::from_byte_slice(self.parsed.path_query_fragment().path)
            .expect("Git locations carry a validated platform path")
    }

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
    pub fn repository_name(&self) -> Result<&str, GitLocationError> {
        repo_basename(self.path()).ok_or(GitLocationError::NoRepositoryName)
    }

    /// Return the spelling to save and the location to open. Only relative
    /// local paths need a directory inside the destination repository.
    pub fn for_mount(
        layout: &crate::RepositoryLayout,
        spec: &GitLocationSpec,
        directory: Option<&GatSubpath>,
    ) -> Result<(GitLocationSpec, Self), GitLocationError> {
        let mut location = parse_location(spec)?;
        if location.kind() != GitLocationKind::LocalPath || location.path().is_absolute() {
            return Ok((spec.clone(), location));
        }
        let directory = match directory.ok_or(GitLocationError::Invalid)? {
            GatSubpath::Root => Path::new(""),
            GatSubpath::Path(prefix) => Path::new(prefix.as_str()),
        };
        let path = mount_path_from_root(directory, location.path())?;
        location.parsed.path = gix::path::into_bstr(layout.root_path().join(&path))
            .map_err(|_| GitLocationError::Invalid)?
            .into_owned();
        Ok((GitLocationSpec::from_string(path), location))
    }
}

fn mount_path_from_root(mut directory: &Path, path: &Path) -> Result<String, GitLocationError> {
    // Cancel only leading parent steps against the known working directory.
    // A later `..` may follow a symlink, so let the filesystem resolve it.
    let mut suffix = path.strip_prefix(".").unwrap_or(path);
    while let (Some(parent), Ok(rest)) = (directory.parent(), suffix.strip_prefix("..")) {
        directory = parent;
        suffix = rest;
    }
    // A drive-relative path like `D:models` would replace the base of
    // the join and depend on the caller's working directory on that drive.
    if matches!(
        suffix.components().next(),
        Some(std::path::Component::Prefix(_))
    ) {
        return Err(GitLocationError::Invalid);
    }
    let mut text = directory
        .join(suffix)
        .into_os_string()
        .into_string()
        .map_err(|_| GitLocationError::Invalid)?;
    if cfg!(windows) {
        text = text.replace('\\', "/");
    }
    if text.is_empty() {
        text.push('.');
    } else if text
        .split('/')
        .next()
        .is_some_and(|first| first.contains(':'))
    {
        // A local name containing a colon must stay local when parsed again.
        text.insert_str(0, "./");
    }
    Ok(text)
}

/// Parses and classifies a semantic Git location.
///
/// Parse failures deliberately retain neither the raw input nor Gix's
/// error because either may contain credentials.
pub fn parse_location(spec: &GitLocationSpec) -> Result<GitLocation, GitLocationError> {
    let parsed = gix::url::parse(spec.as_location_str()).map_err(|_| GitLocationError::Invalid)?;
    gix::path::from_byte_slice(&parsed.path).map_err(|_| GitLocationError::Invalid)?;
    Ok(GitLocation { parsed })
}

/// Semantic stage at which repository cloning failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitCloneErrorKind {
    Cancelled,
    PrepareClone,
    Fetch,
}

impl std::fmt::Display for GitCloneErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cancelled => "cancelled",
            Self::PrepareClone => "preparing to clone",
            Self::Fetch => "fetching",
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
        destination: Option<&Path>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            destination: destination.map(Path::to_path_buf),
            source: Box::new(source),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn test_error(
        kind: GitCloneErrorKind,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::new(kind, None, source)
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
fn check_interrupt(
    interrupt: &AtomicBool,
    destination: Option<&Path>,
) -> Result<(), GitCloneError> {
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

/// The commits a caller needs from a cloned source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloneHistory {
    /// Every branch and tag with all ancestors.
    Full,
    /// Only the commit at `HEAD`.
    Head,
}

fn clone_bare_impl(
    location: &GitLocation,
    history: CloneHistory,
    destination: &Path,
    interrupt: &AtomicBool,
    progress: &ProgressHandle,
) -> Result<(), GitCloneError> {
    check_interrupt(interrupt, Some(destination))?;
    let mut prepare = gix::clone::PrepareFetch::new(
        location.parsed.clone(),
        destination,
        gix::create::Kind::Bare,
        gix::create::Options::default(),
        gix::open::Options::default(),
    )
    .map_err(|source| {
        GitCloneError::new(GitCloneErrorKind::PrepareClone, Some(destination), source)
    })?;
    if history == CloneHistory::Head {
        #[cfg(any(test, feature = "test-support"))]
        gat_core::fault::hit("git.shallow_fetch").map_err(|source| {
            GitCloneError::new(GitCloneErrorKind::Fetch, Some(destination), source)
        })?;
        prepare = prepare.with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(
            std::num::NonZeroU32::MIN,
        ));
    }
    prepare
        .fetch_only(CloneProgress::new(progress), interrupt)
        .map_err(|source| {
            GitCloneError::new(
                stage_or_cancelled(interrupt, GitCloneErrorKind::Fetch),
                Some(destination),
                source,
            )
        })?;
    Ok(())
}

/// Repository metadata captured from one resolved commit.
pub struct GitProject {
    pub revision: GitCommitId,
    pub config: Config,
    pub lock: crate::ValidatedLock,
}

/// Failed to read a complete committed Gat project.
#[derive(Debug, thiserror::Error)]
pub enum GitProjectError {
    #[error(transparent)]
    Resolve(#[from] super::ResolveCommitError),
    #[error("could not load the committed project configuration")]
    Config(#[source] BoxedSource),
    #[error("the committed gat.yaml is not a regular file")]
    InvalidConfigKind,
    #[error(transparent)]
    Lock(#[from] super::LockSnapshotError),
}

impl GitProjectError {
    fn config(source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Config(Box::new(source))
    }
}

/// An open local repository or a private bare clone. All Git handles
/// must drop before the temporary directory, including on Windows.
pub struct PreparedGitRepository {
    reader: super::GitReader,
    _temporary: Option<tempfile::TempDir>,
}

impl PreparedGitRepository {
    /// Resolve the requested revision (or `HEAD`) once so a moving branch
    /// and uncommitted changes cannot alter the configuration or lock.
    pub fn project_at(
        &self,
        revision: Option<&GitRevisionSpec>,
    ) -> Result<GitProject, GitProjectError> {
        let revision = revision.map_or("HEAD", GitRevisionSpec::as_str);
        let super::GitReader { repo, root } = &self.reader;
        let (id, commit) = super::resolve_commit(repo, revision)?;
        let tree = commit.tree().map_err(GitProjectError::config)?;
        let config =
            match super::find_unique_entry(&tree, "gat.yaml").map_err(GitProjectError::config)? {
                None => Config::default(),
                Some(entry) if entry.mode().is_blob() => {
                    let blob = repo
                        .find_blob(entry.object_id())
                        .map_err(GitProjectError::config)?;
                    crate::ConfigStore::decode(&root.join("gat.yaml"), &blob.data)
                        .map_err(GitProjectError::config)?
                }
                Some(_) => return Err(GitProjectError::InvalidConfigKind),
            };
        let snapshot =
            super::lock_snapshot::TreeReader::new(&self.reader).at_tree(&tree, revision)?;
        let lock = snapshot.read_project_lock()?;
        Ok(GitProject {
            revision: id,
            config,
            lock,
        })
    }

    /// Lend each distinct validated lock file or shard in the selected history.
    pub fn visit_history_lock_files<E>(
        &self,
        selection: &gat_core::history::HistorySelection,
        visit: impl FnMut(&ValidatedLockFile<'_>) -> Result<(), E>,
    ) -> Result<super::HistoryCoverage, E>
    where
        E: From<super::GitHistoryError> + From<gat_core::lock::LockDomainError>,
    {
        self.reader.visit_history_lock_files(selection, visit)
    }
}

/// Failure to open a local source or prepare a private clone.
#[derive(Debug, thiserror::Error)]
pub enum PrepareGitRepositoryError {
    #[error("the local source `{}` does not exist", path.display())]
    LocalSourceMissing { path: PathBuf },
    #[error("could not resolve the local source path `{}`", path.display())]
    ResolveLocal {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not create a temporary bare clone directory")]
    CreateTemporary(#[source] std::io::Error),
    #[error(transparent)]
    Clone(#[from] GitCloneError),
    #[error(transparent)]
    Open(#[from] super::GitOpenError),
}

/// Opens a local source directly. Other locations need only Git objects
/// and refs, so clone without checking out a worktree. The clone holds at
/// least the commits that `history` asks for.
pub fn prepare_git_repository(
    location: &GitLocation,
    history: CloneHistory,
    interrupt: &AtomicBool,
    progress: &ProgressHandle,
) -> Result<PreparedGitRepository, PrepareGitRepositoryError> {
    if location.kind() == GitLocationKind::Clone {
        // Some servers and transports reject shallow fetches. The full clone
        // succeeds there, and reports any failure that has another cause.
        if history == CloneHistory::Head {
            match clone_bare_repository(location, history, interrupt, progress) {
                Err(PrepareGitRepositoryError::Clone(error))
                    if error.kind() == GitCloneErrorKind::Fetch => {}
                outcome => return outcome,
            }
        }
        return prepare_bare_repository(location, interrupt, progress);
    }
    check_interrupt(interrupt, None)?;
    let local = location.path();
    let root = std::fs::canonicalize(local).map_err(|source| {
        if source.kind() == std::io::ErrorKind::NotFound {
            PrepareGitRepositoryError::LocalSourceMissing {
                path: local.to_path_buf(),
            }
        } else {
            PrepareGitRepositoryError::ResolveLocal {
                path: local.to_path_buf(),
                source,
            }
        }
    })?;
    Ok(PreparedGitRepository {
        reader: super::GitReader::open_at_path(&root)?,
        _temporary: None,
    })
}

/// Bare-clones even local locations when an independent repository with its
/// full history is needed.
pub fn prepare_bare_repository(
    location: &GitLocation,
    interrupt: &AtomicBool,
    progress: &ProgressHandle,
) -> Result<PreparedGitRepository, PrepareGitRepositoryError> {
    clone_bare_repository(location, CloneHistory::Full, interrupt, progress)
}

fn clone_bare_repository(
    location: &GitLocation,
    history: CloneHistory,
    interrupt: &AtomicBool,
    progress: &ProgressHandle,
) -> Result<PreparedGitRepository, PrepareGitRepositoryError> {
    check_interrupt(interrupt, None)?;
    let temporary = private_staging_dir("gat-bare-", None)
        .map_err(PrepareGitRepositoryError::CreateTemporary)?;
    prepare_bare_repository_in_owner(location, history, temporary, interrupt, progress)
}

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
    history: CloneHistory,
    temporary: tempfile::TempDir,
    interrupt: &AtomicBool,
    progress: &ProgressHandle,
) -> Result<PreparedGitRepository, PrepareGitRepositoryError> {
    clone_bare_impl(location, history, temporary.path(), interrupt, progress)?;
    let reader = super::GitReader::open_at_path(temporary.path())?;
    Ok(PreparedGitRepository {
        reader,
        _temporary: Some(temporary),
    })
}

fn repo_basename(path: &Path) -> Option<&str> {
    let file_name = path.file_name()?;
    let file_name = if file_name == ".git" {
        path.parent()?.file_name()?
    } else {
        file_name
    };
    let name = file_name.to_str()?;
    let name = name.strip_suffix(".git").unwrap_or(name);
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gat_core::progress::ProgressActivity;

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
    ) -> Result<PreparedGitRepository, PrepareGitRepositoryError> {
        let temporary = private_staging_dir("gat-bare-", Some(parent))
            .map_err(PrepareGitRepositoryError::CreateTemporary)?;
        prepare_bare_repository_in_owner(
            location,
            CloneHistory::Full,
            temporary,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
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
    fn mount_paths_rebase_only_relative_local_arguments() {
        let parent = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(parent.path().to_path_buf());
        let cwd = GatSubpath::normalize("app/sub").unwrap();
        for (input, expected) in [
            ("./models", "app/sub/models"),
            ("../models", "app/models"),
            ("../../../models", "../models"),
            ("../../model:one", "./model:one"),
            ("link/../models", "app/sub/link/../models"),
            ("../..", "."),
        ] {
            let (saved, location) =
                GitLocation::for_mount(&layout, &input.into(), Some(&cwd)).unwrap();
            assert_eq!(saved.as_location_str(), expected);
            assert_eq!(location.path(), parent.path().join(expected));
            let (again, reopened) =
                GitLocation::for_mount(&layout, &saved, Some(&GatSubpath::Root)).unwrap();
            assert_eq!(again, saved);
            assert_eq!(reopened.kind(), GitLocationKind::LocalPath);
            assert_eq!(reopened.path(), location.path());
        }

        for input in [
            parent.path().to_str().unwrap(),
            // hygiene-ok: these clone locations are parsed without fetching.
            "https://example.test/team/models.git",
            "git@example.test:models.git",
            "file:///tmp/models.git",
        ] {
            let spec = GitLocationSpec::from(input);
            let (saved, location) = GitLocation::for_mount(&layout, &spec, Some(&cwd)).unwrap();
            assert_eq!(saved, spec);
            assert_eq!(location.path(), parse(input).unwrap().path());
        }
    }

    #[test]
    fn relative_mount_paths_are_stable_at_the_repository_root() {
        let parent = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(parent.path().to_path_buf());
        let source = GitLocationSpec::from(r"..\models");
        let (saved, location) =
            GitLocation::for_mount(&layout, &source, Some(&GatSubpath::Root)).unwrap();
        let expected = if cfg!(windows) {
            "../models"
        } else {
            r"..\models"
        };
        assert_eq!(saved.as_location_str(), expected);
        assert_eq!(location.path(), parent.path().join(expected));
    }

    #[cfg(windows)]
    #[test]
    fn drive_relative_mounts_cannot_discard_the_repository_anchor() {
        let parent = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(parent.path().to_path_buf());
        let source = GitLocationSpec::from("D:models");
        for cwd in [GatSubpath::Root, GatSubpath::normalize("app").unwrap()] {
            assert!(matches!(
                GitLocation::for_mount(&layout, &source, Some(&cwd)),
                Err(GitLocationError::Invalid)
            ));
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
            // hygiene-ok: synthetic HTTP suffixes are parsed without fetching.
            (
                "https://example.test/models.git?token=private#section",
                "models",
            ),
            ("https://example.test/a%23b.git#private", "a#b"),
            ("./local#models.git", "local#models"),
        ] {
            assert_eq!(parse(raw).unwrap().repository_name().unwrap(), expected);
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
        assert!(matches!(
            prepare_git_repository(&location, CloneHistory::Head, &interrupt, &progress),
            Err(PrepareGitRepositoryError::Clone(error))
                if error.kind() == GitCloneErrorKind::Cancelled && error.destination().is_none()
        ));
        let error = clone_bare_impl(
            &location,
            CloneHistory::Full,
            &destination,
            &interrupt,
            &progress,
        )
        .unwrap_err();
        assert_eq!(error.kind(), GitCloneErrorKind::Cancelled);
        assert_eq!(error.destination(), Some(destination.as_path()));
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"preserve");
        let owner = tempfile::tempdir_in(parent.path()).unwrap();
        let staged = owner.path().to_path_buf();
        assert!(
            matches!(prepare_bare_repository_in_owner(&location, CloneHistory::Full, owner, &interrupt, &progress),
            Err(PrepareGitRepositoryError::Clone(error)) if error.kind() == GitCloneErrorKind::Cancelled)
        );
        assert!(!staged.exists());
    }

    #[test]
    fn local_source_resolution_distinguishes_absence_from_io_failure() {
        let root = tempfile::tempdir().unwrap();
        let prepare = |path: &Path| {
            let spec = GitLocationSpec::from_string(path.to_str().unwrap().to_owned());
            let location = parse_location(&spec).unwrap();
            prepare_git_repository(
                &location,
                CloneHistory::Head,
                &AtomicBool::new(false),
                &ProgressHandle::default(),
            )
        };
        let missing = root.path().join("missing");
        assert!(matches!(
            prepare(&missing),
            Err(PrepareGitRepositoryError::LocalSourceMissing { path }) if path == missing
        ));
        #[cfg(unix)]
        {
            let obstruction = root.path().join("file");
            std::fs::write(&obstruction, b"preserve").unwrap();
            let invalid = obstruction.join("child");
            assert!(matches!(
                prepare(&invalid),
                Err(PrepareGitRepositoryError::ResolveLocal { path, source })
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
        git(&source, &["init", "-q"]);
        let location = {
            let spec = GitLocationSpec::from_string(source.to_str().unwrap().to_owned());
            parse_location(&spec).unwrap()
        };
        let prepared = prepare_git_repository(
            &location,
            CloneHistory::Head,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
        .unwrap();
        assert_eq!(prepared.reader.root, std::fs::canonicalize(source).unwrap());
    }

    #[test]
    fn prepared_local_repository_exposes_committed_configuration() {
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
        let prepared = prepare_git_repository(
            &location,
            CloneHistory::Head,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
        .unwrap();

        let project = prepared.project_at(None).unwrap();
        assert!(project.config.sync.auto_fetch());
        assert!(project.lock.is_empty());
    }

    #[test]
    fn cloning_counts_received_objects_and_reports_delta_resolution() {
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
        prepare_git_repository(
            &location,
            CloneHistory::Head,
            &AtomicBool::new(false),
            &task.handle(),
        )
        .unwrap();

        // Three blobs, one tree and one commit.
        assert_eq!(recording.objects.load(Ordering::Relaxed), 5);
        assert_eq!(
            *recording.activities.lock().unwrap(),
            [ProgressActivity::ResolvingDeltas]
        );
    }

    /// A file URL for a source whose lock changed in its second commit.
    fn source_with_two_locks() -> (tempfile::TempDir, GitLocation) {
        let source = test_support_git::empty_git_repo();
        for name in ["old", "new"] {
            std::fs::write(
                source.path().join("gat.lock"),
                format!("{}\n{}\t{name}\n", gat_core::lock::VERSION, "a".repeat(64)),
            )
            .unwrap();
            test_support_git::commit_all(source.path(), name);
        }
        let location = parse(&file_url(source.path())).unwrap();
        (source, location)
    }

    fn commits(prepared: &PreparedGitRepository) -> usize {
        let head = prepared.reader.repo.head_commit().unwrap();
        let ancestors: Result<Vec<_>, _> = head.ancestors().all().unwrap().collect();
        ancestors.unwrap().len()
    }

    fn locked_path(prepared: &PreparedGitRepository, revision: Option<&str>) -> String {
        let revision = revision.map(GitRevisionSpec::from);
        let project = prepared.project_at(revision.as_ref()).unwrap();
        project
            .lock
            .ordered_paths()
            .next()
            .unwrap()
            .as_str()
            .to_owned()
    }

    #[test]
    fn a_source_without_a_revision_transfers_only_its_head_commit() {
        let (_source, location) = source_with_two_locks();
        let prepare = |history| {
            prepare_git_repository(
                &location,
                history,
                &AtomicBool::new(false),
                &ProgressHandle::default(),
            )
            .unwrap()
        };

        let head = prepare(CloneHistory::Head);
        assert_eq!(commits(&head), 1);
        assert!(head.reader.repo.is_shallow().unwrap());
        assert_eq!(locked_path(&head, None), "new");

        let full = prepare(CloneHistory::Full);
        assert_eq!(commits(&full), 2);
        assert_eq!(locked_path(&full, Some("HEAD^")), "old");
    }

    #[test]
    fn a_rejected_shallow_fetch_falls_back_to_a_full_clone() {
        let (_source, location) = source_with_two_locks();
        let _fault = gat_core::fault::armed("git.shallow_fetch");

        let prepared = prepare_git_repository(
            &location,
            CloneHistory::Head,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
        .unwrap();

        assert_eq!(commits(&prepared), 2);
        assert_eq!(locked_path(&prepared, None), "new");
    }

    #[test]
    fn an_independent_clone_keeps_full_history() {
        let (_source, location) = source_with_two_locks();
        let prepared = prepare_bare_repository(
            &location,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
        .unwrap();
        assert_eq!(commits(&prepared), 2);
        assert!(!prepared.reader.repo.is_shallow().unwrap());
    }

    #[test]
    fn temporary_clone_reads_head_without_checking_out_files() {
        let source = test_support_git::empty_git_repo();
        std::fs::write(source.path().join("tracked"), b"content").unwrap();
        git(source.path(), &["add", "-A"]);
        git(source.path(), &["commit", "-q", "-m", "initial"]);

        let spec = GitLocationSpec::from_string(file_url(source.path()));
        let location = parse_location(&spec).unwrap();
        let prepared = prepare_git_repository(
            &location,
            CloneHistory::Head,
            &AtomicBool::new(false),
            &ProgressHandle::default(),
        )
        .unwrap();
        let cloned_root = prepared.reader.root.clone();

        assert!(!cloned_root.join("tracked").exists());
        assert!(prepared.project_at(None).is_ok());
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
    fn temporary_bare_clone_uses_the_mount_anchor_and_is_removed_on_drop() {
        let source = test_support_git::empty_git_repo();
        std::fs::write(source.path().join("tracked"), b"content").unwrap();
        git(source.path(), &["add", "-A"]);
        git(source.path(), &["commit", "-q", "-m", "initial"]);
        let layout = crate::RepositoryLayout::at(source.path().parent().unwrap().to_path_buf());
        let spec = GitLocationSpec::from(source.path().file_name().unwrap().to_str().unwrap());
        let (_, location) =
            GitLocation::for_mount(&layout, &spec, Some(&GatSubpath::Root)).unwrap();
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
