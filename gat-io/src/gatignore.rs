//! The repository's `.gatignore`: the one file that says what `gat add`
//! skips. It is written in Git's ignore syntax and matched by Git's rules,
//! but Git itself never reads it, and Gat reads none of Git's.

use std::path::PathBuf;

use gat_core::lexical_path::GatPath;

use crate::{GitIgnoreMatcher, RepositoryLayout};

/// Failure to load a repository's optional `.gatignore`.
#[derive(Debug, thiserror::Error)]
#[error("could not read {}", path.display())]
pub struct GatIgnoreError {
    path: PathBuf,
    #[source]
    source: std::io::Error,
}

impl GatIgnoreError {
    #[must_use]
    pub fn into_source(self) -> std::io::Error {
        self.source
    }
}

/// A parsed root `.gatignore`. The default skips nothing.
#[derive(Default)]
pub struct GatIgnore(Option<GitIgnoreMatcher>);

impl GatIgnore {
    /// Writes `contents` as the repository's `.gatignore` unless it has
    /// one, and returns whether it was written.
    pub fn create_if_absent(
        layout: &RepositoryLayout,
        contents: &str,
    ) -> Result<bool, crate::atomic::AtomicError> {
        crate::atomic::write_atomic_if_absent(&layout.gatignore_path(), contents)
    }

    /// Read the root ignore file, treating an absent file as empty.
    ///
    /// # Errors
    ///
    /// Returns an error if the file exists but cannot be read as UTF-8.
    pub fn load(layout: &RepositoryLayout) -> Result<Self, GatIgnoreError> {
        let path = layout.gatignore_path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(source) => return Err(GatIgnoreError { path, source }),
        };
        // Parse the whole file so only a leading byte order mark is special.
        Ok(Self(Some(GitIgnoreMatcher::from_buffer(
            &text,
            ".gatignore",
        ))))
    }

    /// Whether the file `path` is ignored, by a rule matching it or a
    /// directory above it.
    #[must_use]
    pub fn is_ignored(&self, path: &GatPath) -> bool {
        self.0
            .as_ref()
            .is_some_and(|matcher| matcher.is_ignored(path.as_str()))
    }

    /// Whether the directory `path` is ignored, by a rule matching it or a
    /// directory above it.
    #[must_use]
    pub fn is_ignored_directory(&self, path: &GatPath) -> bool {
        self.0.as_ref().is_some_and(|matcher| {
            matcher.ignored_above(path.as_str()).is_some() || matcher.matches(path.as_str(), true)
        })
    }

    /// Whether a rule matches the entry `path` itself. This decides for a
    /// walk that never descends into an ignored directory.
    #[must_use]
    pub(crate) fn matches(&self, path: &str, directory: bool) -> bool {
        self.0
            .as_ref()
            .is_some_and(|matcher| matcher.matches(path, directory))
    }
}
