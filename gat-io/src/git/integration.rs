use std::path::{Path, PathBuf};

use super::BoxedSource;
use crate::RepositoryLayout;
use gat_core::git::ManagedHook;

use gat_core::managed_block::{self, Edit};

/// Which merge attributes Gat keeps in this clone's `info/attributes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergeAttributes {
    /// `gat.lock` merges through Gat's semantic merge driver.
    pub lock: bool,
    /// The root `.gitignore` merges by Git's built-in union. Two branches
    /// extend Gat's managed block there side by side; a union keeps both
    /// sides' rules instead of conflicting, and the next reconciliation
    /// drops whatever the merged lock no longer needs.
    pub gitignore: bool,
}

impl MergeAttributes {
    const LOCK: &str = "/gat.lock merge=gat-lock text eol=lf\n\
                        /gat.lock/** merge=gat-lock text eol=lf\n";
    const GITIGNORE: &str = "/.gitignore merge=union\n";

    /// Whether no attribute is wanted at all.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        !self.lock && !self.gitignore
    }

    fn body(self) -> String {
        [(self.lock, Self::LOCK), (self.gitignore, Self::GITIGNORE)]
            .into_iter()
            .filter_map(|(wanted, lines)| wanted.then_some(lines))
            .collect()
    }
}

const MERGE_DRIVER_HUMAN_NAME: &str = "gat.lock semantic merge driver";
const MERGE_DRIVER_COMMAND: &str = "gat merge-driver %O %A %B";
/// Repository-local record that `gat init` converged this clone's Git
/// integration, whatever hooks and merge-driver choices it applied. Git never
/// copies local configuration, so a fresh clone lacks it.
const INITIALIZED_SECTION: &str = "gat";
const INITIALIZED_KEY: &str = "initialized";

/// Whether an idempotent Git integration mutation changed its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitIntegrationStatus {
    Changed,
    Unchanged,
}

/// Semantic category for a Git integration failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitIntegrationErrorKind {
    OpenRepository,
    Read,
    Write,
    Config,
    ConfigLocked,
}

/// Failure to access repository-local Git integration files.
#[derive(Debug)]
pub struct GitIntegrationError {
    kind: GitIntegrationErrorKind,
    path: PathBuf,
    operation: String,
    source: Option<BoxedSource>,
    io_kind: Option<std::io::ErrorKind>,
}

impl GitIntegrationError {
    #[must_use]
    pub const fn kind(&self) -> GitIntegrationErrorKind {
        self.kind
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn operation(&self) -> &str {
        &self.operation
    }

    fn new(
        kind: GitIntegrationErrorKind,
        path: &Path,
        operation: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind,
            path: path.to_path_buf(),
            operation: operation.into(),
            source: Some(Box::new(source)),
            io_kind: None,
        }
    }

    #[must_use]
    pub const fn io_kind(&self) -> Option<std::io::ErrorKind> {
        self.io_kind
    }

    fn io(
        kind: GitIntegrationErrorKind,
        path: &Path,
        operation: impl Into<String>,
        source: std::io::Error,
    ) -> Self {
        let io_kind = Some(source.kind());
        let mut error = Self::new(kind, path, operation, source);
        error.io_kind = io_kind;
        error
    }
}

impl std::fmt::Display for GitIntegrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} failed", self.operation)
    }
}

impl std::error::Error for GitIntegrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// A hook file as Git would find it.
#[derive(Debug, PartialEq, Eq)]
pub struct GitHook {
    /// A hook need not be text: it may be a compiled program.
    pub contents: Vec<u8>,
    /// Whether Git may execute it. Git skips a hook that it may not.
    pub executable: bool,
}

/// Physical access to files in a repository's common Git directory.
#[derive(Debug)]
pub struct GitIntegration {
    root: PathBuf,
    common_dir: PathBuf,
}

impl GitIntegration {
    pub fn open(layout: &RepositoryLayout) -> Result<Self, GitIntegrationError> {
        let repo = open_repository(layout.root_path())?;
        Ok(Self {
            root: layout.root_path().to_path_buf(),
            common_dir: repo.common_dir().to_path_buf(),
        })
    }

    /// Whether [`Self::record_initialized`] has run for the repository at
    /// `layout`.
    ///
    /// Opens the repository once and reads the flag from the local
    /// configuration that opening already parsed; it neither re-reads the
    /// config file nor takes Git's config lock.
    pub fn initialized_at(layout: &RepositoryLayout) -> Result<bool, GitIntegrationError> {
        let repo = open_repository(layout.root_path())?;
        Ok(matches!(
            repo.config_snapshot().plumbing().boolean_by(
                INITIALIZED_SECTION,
                None::<&gix::bstr::BStr>,
                INITIALIZED_KEY
            ),
            Ok(Some(true))
        ))
    }

    /// Only managed hook names can address the hook storage capability.
    ///
    /// ```compile_fail
    /// fn escape(integration: &gat_io::GitIntegration) {
    ///     integration.read_hook("../config");
    /// }
    /// ```
    pub fn read_hook(&self, name: ManagedHook) -> Result<Option<GitHook>, GitIntegrationError> {
        let path = self.hook_path(name);
        Ok(
            if_present(&path, std::fs::read(&path))?.map(|contents| GitHook {
                contents,
                executable: is_executable(&path),
            }),
        )
    }

    /// The directory Git runs hooks from when `core.hooksPath` points away
    /// from this repository's own, which [`Self::write_hook`] publishes to.
    ///
    /// The setting is often a user-wide one, so this reads the complete Git
    /// configuration, unlike [`Self::open`].
    ///
    /// # Errors
    ///
    /// Returns an error if the configuration cannot be read or the configured
    /// path cannot be resolved.
    pub fn overriding_hooks_dir(&self) -> Result<Option<PathBuf>, GitIntegrationError> {
        const KEY: &str = "core.hooksPath";
        let failed = |source| {
            GitIntegrationError::new(
                GitIntegrationErrorKind::Config,
                &self.root,
                "resolving core.hooksPath",
                source,
            )
        };
        let repo = gix::open(&self.root).map_err(failed)?;
        let config = repo.config_snapshot();
        // Git puts an empty path in front of `/post-merge` as it stands.
        if config.string(KEY).is_some_and(|value| value.is_empty()) {
            return Ok(Some(PathBuf::from("/")));
        }
        let configured = config.trusted_path(KEY).map_err(failed)?;
        // Git runs hooks at the worktree root, where a relative path starts.
        let Some(configured) = configured.map(|path| self.root.join(path)) else {
            return Ok(None);
        };
        let own = self.common_dir.join("hooks");
        let same = std::path::absolute(&configured).ok() == std::path::absolute(&own).ok()
            || matches!(
                (configured.canonicalize(), own.canonicalize()),
                (Ok(configured), Ok(own)) if configured == own
            );
        Ok((!same).then_some(configured))
    }

    #[must_use]
    pub fn hook_path(&self, name: ManagedHook) -> PathBuf {
        self.common_dir.join("hooks").join(name.as_str())
    }

    /// Publishes an executable hook. A replaced hook keeps its other
    /// permissions.
    pub fn write_hook(
        &self,
        name: ManagedHook,
        contents: &[u8],
    ) -> Result<(), GitIntegrationError> {
        let path = self.hook_path(name);
        crate::atomic::write_atomic_executable(&path, contents)
            .map_err(|source| write_error(&path, source))
    }

    pub fn remove_hook(&self, name: ManagedHook) -> Result<(), GitIntegrationError> {
        remove_file(&self.hook_path(name))
    }

    pub fn install_merge_driver(&self) -> Result<GitIntegrationStatus, GitIntegrationError> {
        let path = self.common_dir.join("config");
        mutate_config(&path, |file| {
            let mut section = file
                .section_mut_or_create_new("merge", "gat-lock")
                .map_err(|source| {
                    GitIntegrationError::new(
                        GitIntegrationErrorKind::Config,
                        &path,
                        "editing merge.gat-lock section",
                        source,
                    )
                })?;
            if value_is(&section, "name", MERGE_DRIVER_HUMAN_NAME)
                && value_is(&section, "driver", MERGE_DRIVER_COMMAND)
            {
                return Ok(GitIntegrationStatus::Unchanged);
            }
            section
                .set("name", MERGE_DRIVER_HUMAN_NAME)
                .map_err(|source| {
                    GitIntegrationError::new(
                        GitIntegrationErrorKind::Config,
                        &path,
                        "setting merge.gat-lock.name",
                        source,
                    )
                })?;
            section
                .set("driver", MERGE_DRIVER_COMMAND)
                .map_err(|source| {
                    GitIntegrationError::new(
                        GitIntegrationErrorKind::Config,
                        &path,
                        "setting merge.gat-lock.driver",
                        source,
                    )
                })?;
            Ok(GitIntegrationStatus::Changed)
        })
    }

    pub fn uninstall_merge_driver(&self) -> Result<GitIntegrationStatus, GitIntegrationError> {
        let path = self.common_dir.join("config");
        mutate_config(&path, |file| {
            let mut status = GitIntegrationStatus::Unchanged;
            // Git merges repeated sections, and each call removes only one.
            while file
                .remove_section("merge", Some("gat-lock".into()))
                .is_some()
            {
                status = GitIntegrationStatus::Changed;
            }
            Ok(status)
        })
    }

    /// Records that `gat init` has converged this repository's integration.
    pub fn record_initialized(&self) -> Result<GitIntegrationStatus, GitIntegrationError> {
        let path = self.common_dir.join("config");
        mutate_config(&path, |file| {
            let mut section = file
                .section_mut_or_create_new(INITIALIZED_SECTION, None::<&gix::bstr::BStr>)
                .map_err(|source| {
                    GitIntegrationError::new(
                        GitIntegrationErrorKind::Config,
                        &path,
                        "editing gat section",
                        source,
                    )
                })?;
            if value_is(&section, INITIALIZED_KEY, "true") {
                return Ok(GitIntegrationStatus::Unchanged);
            }
            section.set(INITIALIZED_KEY, "true").map_err(|source| {
                GitIntegrationError::new(
                    GitIntegrationErrorKind::Config,
                    &path,
                    "setting gat.initialized",
                    source,
                )
            })?;
            Ok(GitIntegrationStatus::Changed)
        })
    }

    /// Converges Gat's block in `info/attributes` on exactly the `wanted`
    /// attributes; with none wanted the block goes, and the file with it
    /// once nothing else is left.
    pub fn set_merge_attributes(
        &self,
        wanted: MergeAttributes,
    ) -> Result<GitIntegrationStatus, GitIntegrationError> {
        let path = self.common_dir.join("info").join("attributes");
        let existing = if_present(&path, std::fs::read(&path))?.unwrap_or_default();
        match managed_block::converge(&existing, &wanted.body()) {
            Edit::Unchanged => return Ok(GitIntegrationStatus::Unchanged),
            Edit::Replace(updated) => crate::atomic::write_atomic(&path, &updated)
                .map_err(|source| write_error(&path, source))?,
            Edit::Remove => remove_file(&path)?,
        }
        Ok(GitIntegrationStatus::Changed)
    }
}

fn open_repository(root: &Path) -> Result<gix::Repository, GitIntegrationError> {
    super::open_isolated(root).map_err(|source| GitIntegrationError {
        kind: GitIntegrationErrorKind::OpenRepository,
        io_kind: source.io_kind(),
        path: root.to_path_buf(),
        operation: format!("opening git repository at {}", root.display()),
        source: Some(Box::new(source)),
    })
}

/// The contents `read` from `path`, or `None` without a file there.
fn if_present<T>(path: &Path, read: std::io::Result<T>) -> Result<Option<T>, GitIntegrationError> {
    match read {
        Ok(contents) => Ok(Some(contents)),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(GitIntegrationError::io(
            GitIntegrationErrorKind::Read,
            path,
            format!("reading {}", path.display()),
            source,
        )),
    }
}

/// Whether this process may execute `path`, which is what Git asks before it
/// runs a hook.
#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok()
}

/// Windows has no execute permission, so Git runs any hook it finds.
#[cfg(not(unix))]
const fn is_executable(_path: &Path) -> bool {
    true
}

fn write_error(path: &Path, source: crate::AtomicError) -> GitIntegrationError {
    let io_kind = source.io_kind();
    let mut error = GitIntegrationError::new(
        GitIntegrationErrorKind::Write,
        path,
        format!("writing {}", path.display()),
        source,
    );
    error.io_kind = io_kind;
    error
}

fn remove_file(path: &Path) -> Result<(), GitIntegrationError> {
    std::fs::remove_file(path).map_err(|source| {
        GitIntegrationError::io(
            GitIntegrationErrorKind::Write,
            path,
            format!("removing {}", path.display()),
            source,
        )
    })
}

fn value_is(section: &gix::config::file::SectionMut<'_>, key: &str, expected: &str) -> bool {
    section.value(key).is_some_and(|value| {
        let bytes: &[u8] = value.as_ref();
        bytes == expected.as_bytes()
    })
}

fn load_config(path: &Path) -> Result<gix::config::File, GitIntegrationError> {
    let existing = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(source) => {
            return Err(GitIntegrationError::io(
                GitIntegrationErrorKind::Config,
                path,
                format!("reading {}", path.display()),
                source,
            ));
        }
    };
    let meta = gix::config::file::Metadata::try_from_path(path, gix::config::Source::Local)
        .unwrap_or_else(|_| gix::config::Source::Local.into());
    gix::config::File::from_bytes_no_includes(&existing, meta, Default::default()).map_err(
        |source| {
            GitIntegrationError::new(
                GitIntegrationErrorKind::Config,
                path,
                format!("parsing {}", path.display()),
                source,
            )
        },
    )
}

/// Takes Git's `config.lock` for `path`, failing immediately when it is held.
///
/// Like Git, follows a symlinked configuration to the file it names.
fn lock_config(path: &Path) -> Result<gix::lock::File, gix::Error> {
    gix::lock::File::acquire(
        path,
        gix::lock::acquire::Fail::Immediately,
        None,
        // `SharedPermissions::Umask`; gix does not re-export the type.
        Default::default(),
        Some(&gix::lock::acquire::resolve_symlink),
    )
}

/// Hold Git's config lock across the complete read–modify–write operation.
fn mutate_config(
    path: &Path,
    edit: impl FnOnce(&mut gix::config::File) -> Result<GitIntegrationStatus, GitIntegrationError>,
) -> Result<GitIntegrationStatus, GitIntegrationError> {
    let mut lock = lock_config(path).map_err(|source| {
        let io_kind = source
            .downcast_any_ref::<std::io::Error>()
            .map(std::io::Error::kind);
        let kind = if io_kind == Some(std::io::ErrorKind::AlreadyExists) {
            GitIntegrationErrorKind::ConfigLocked
        } else {
            GitIntegrationErrorKind::Config
        };
        let mut error = GitIntegrationError::new(kind, path, "locking Git configuration", source);
        error.io_kind = io_kind;
        error
    })?;
    let mut file = load_config(path)?;
    if edit(&mut file)? == GitIntegrationStatus::Unchanged {
        return Ok(GitIntegrationStatus::Unchanged);
    }
    // The lock file becomes the configuration. Take over the old mode before
    // writing, so a file kept private for its credentials is never exposed.
    let existing = lock.resource_path();
    lock.with_mut(|lock| crate::atomic::inherit_mode(lock, &existing))
        .and_then(|()| file.write_to(&mut lock))
        .and_then(|()| lock.with_mut(|lock| lock.sync_all()))
        .map_err(|source| {
            GitIntegrationError::io(
                GitIntegrationErrorKind::Config,
                path,
                format!("writing {}", path.display()),
                source,
            )
        })?;
    lock.commit().map_err(|source| {
        GitIntegrationError::io(
            GitIntegrationErrorKind::Config,
            path,
            format!("publishing {}", path.display()),
            source.error,
        )
    })?;
    Ok(GitIntegrationStatus::Changed)
}

#[cfg(test)]
mod error_tests {
    use super::*;

    #[test]
    fn merge_attributes_converge_on_exactly_the_wanted_set() {
        let temp = test_support_git::empty_git_repo();
        let integration = GitIntegration::open(&RepositoryLayout::at(temp.path().into())).unwrap();
        let path = temp.path().join(".git/info/attributes");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let block = |wanted: MergeAttributes| {
            let status = integration.set_merge_attributes(wanted).unwrap();
            assert_eq!(
                integration.set_merge_attributes(wanted).unwrap(),
                GitIntegrationStatus::Unchanged
            );
            let text = std::fs::read_to_string(&path).ok();
            let body = text
                .as_deref()
                .and_then(|text| managed_block::extract_body(text.as_bytes()))
                .map(|body| String::from_utf8(body.to_vec()).unwrap());
            (status, body)
        };
        let both = MergeAttributes {
            lock: true,
            gitignore: true,
        };
        let neither = MergeAttributes {
            lock: false,
            gitignore: false,
        };

        assert_eq!(block(neither), (GitIntegrationStatus::Unchanged, None));
        assert!(!path.exists());
        let (status, body) = block(both);
        assert_eq!(status, GitIntegrationStatus::Changed);
        assert_eq!(
            body.unwrap(),
            "/gat.lock merge=gat-lock text eol=lf\n\
             /gat.lock/** merge=gat-lock text eol=lf\n\
             /.gitignore merge=union\n"
        );
        let (status, body) = block(MergeAttributes {
            lock: false,
            ..both
        });
        assert_eq!(status, GitIntegrationStatus::Changed);
        assert_eq!(body.unwrap(), "/.gitignore merge=union\n");
        assert_eq!(block(neither), (GitIntegrationStatus::Changed, None));
        assert!(!path.exists(), "a file holding nothing else goes too");
    }

    #[test]
    #[cfg(unix)]
    fn config_edits_keep_the_mode_and_a_symlinked_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = test_support_git::empty_git_repo();
        let integration = GitIntegration::open(&RepositoryLayout::at(temp.path().into())).unwrap();
        let config = temp.path().join(".git/config");
        let target = temp.path().join("private-config");
        std::fs::rename(&config, &target).unwrap();
        std::os::unix::fs::symlink(&target, &config).unwrap();
        for mode in [0o600, 0o640] {
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode)).unwrap();
            for edit in [
                GitIntegration::install_merge_driver,
                GitIntegration::uninstall_merge_driver,
            ] {
                assert_eq!(edit(&integration).unwrap(), GitIntegrationStatus::Changed);
                assert_eq!(
                    std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
                    mode
                );
            }
        }
        assert!(config.is_symlink());
    }

    #[test]
    #[cfg(unix)]
    fn writing_a_hook_only_adds_execute_access_for_its_readers() {
        use std::os::unix::fs::PermissionsExt as _;
        let temp = test_support_git::empty_git_repo();
        let integration = GitIntegration::open(&RepositoryLayout::at(temp.path().into())).unwrap();
        let hook = ManagedHook::PostMerge;
        let path = integration.hook_path(hook);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (existing, published) in [(0o600, 0o700), (0o700, 0o700), (0o644, 0o755)] {
            std::fs::write(&path, "old").unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(existing)).unwrap();
            integration.write_hook(hook, b"new").unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, published, "{existing:o} became {mode:o}");
        }
        std::fs::remove_file(&path).unwrap();
        integration.write_hook(hook, b"new").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o700, 0o700);
    }

    #[test]
    fn only_a_hooks_path_naming_another_directory_overrides_the_repository_hooks() {
        let temp = test_support_git::empty_git_repo();
        let integration = GitIntegration::open(&RepositoryLayout::at(temp.path().into())).unwrap();
        let own = temp.path().join(".git/hooks");
        for (configured, expected) in [
            (".githooks", Some(temp.path().join(".githooks"))),
            (".git/hooks", None),
            (own.to_str().unwrap(), None),
        ] {
            test_support_git::run_git(
                temp.path(),
                &["config", "--local", "core.hooksPath", configured],
            );
            assert_eq!(integration.overriding_hooks_dir().unwrap(), expected);
        }
    }

    #[test]
    fn config_lock_io_failure_retains_its_os_category() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path().join("not-a-directory");
        std::fs::write(&parent, b"file").unwrap();
        let error = mutate_config(&parent.join("config"), |_| {
            panic!("editing must not start when locking fails")
        })
        .unwrap_err();
        assert_eq!(error.kind(), GitIntegrationErrorKind::Config);
        assert!(error.io_kind().is_some());
        assert!(std::error::Error::source(&error).is_some());
    }

    #[test]
    fn config_lock_precedes_reading_and_is_released_on_every_exit() {
        let temp = test_support_git::empty_git_repo();
        let integration = GitIntegration::open(&RepositoryLayout::at(temp.path().into())).unwrap();
        let config = temp.path().join(".git/config");
        let original = std::fs::read(&config).unwrap();
        let lock_path = config.with_extension("lock");
        std::fs::write(&config, b"[unterminated").unwrap();
        let lock = lock_config(&config).unwrap();
        for mutate in [
            GitIntegration::install_merge_driver,
            GitIntegration::uninstall_merge_driver,
        ] {
            // A held lock must be reported before malformed content is parsed.
            assert_eq!(
                mutate(&integration).unwrap_err().kind(),
                GitIntegrationErrorKind::ConfigLocked
            );
        }
        drop(lock);
        assert_eq!(
            integration.install_merge_driver().unwrap_err().kind(),
            GitIntegrationErrorKind::Config
        );
        assert!(
            !lock_path.exists(),
            "parse failure must release the acquired lock"
        );
        std::fs::write(&config, &original).unwrap();
        for (mutate, expected) in [
            (
                GitIntegration::install_merge_driver as fn(&GitIntegration) -> _,
                GitIntegrationStatus::Changed,
            ),
            (
                GitIntegration::install_merge_driver,
                GitIntegrationStatus::Unchanged,
            ),
            (
                GitIntegration::uninstall_merge_driver,
                GitIntegrationStatus::Changed,
            ),
            (
                GitIntegration::uninstall_merge_driver,
                GitIntegrationStatus::Unchanged,
            ),
        ] {
            assert_eq!(mutate(&integration).unwrap(), expected);
            assert!(!lock_path.exists());
        }
    }

    #[test]
    fn uninstalling_the_merge_driver_removes_every_section_that_names_it() {
        let temp = test_support_git::empty_git_repo();
        let integration = GitIntegration::open(&RepositoryLayout::at(temp.path().into())).unwrap();
        let config = temp.path().join(".git/config");
        let section = "[merge \"gat-lock\"]\n\tdriver = gat merge-driver %O %A %B\n";
        std::fs::write(&config, format!("{section}[user]\n\tname = Me\n{section}")).unwrap();

        assert_eq!(
            integration.uninstall_merge_driver().unwrap(),
            GitIntegrationStatus::Changed
        );
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            "[user]\n\tname = Me\n"
        );
    }

    #[test]
    fn config_mutation_holds_the_lock_while_editing_and_keeps_unrelated_values() {
        let temp = test_support_git::empty_git_repo();
        let config = temp.path().join(".git/config");
        std::fs::write(&config, "[user]\n\tname = Keep Me\n").unwrap();
        mutate_config(&config, |file| {
            assert!(lock_config(&config).is_err());
            file.section_mut_or_create_new("merge", "gat-lock")
                .unwrap()
                .set("driver", MERGE_DRIVER_COMMAND)
                .unwrap();
            Ok(GitIntegrationStatus::Changed)
        })
        .unwrap();
        let contents = std::fs::read_to_string(&config).unwrap();
        assert!(contents.contains("Keep Me"));
        assert!(contents.contains(MERGE_DRIVER_COMMAND));
        assert!(!config.with_extension("lock").exists());
    }

    #[test]
    fn io_constructors_preserve_os_kinds_and_keep_messages_private() {
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::StorageFull,
        ] {
            let error = GitIntegrationError::io(
                GitIntegrationErrorKind::Write,
                Path::new("hook"),
                "writing hook",
                std::io::Error::new(kind, "SENTINEL"),
            );
            assert_eq!(error.io_kind(), Some(kind));
            assert!(!error.to_string().contains("SENTINEL"));
        }
    }
}
