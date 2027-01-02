//! Coherent physical access to the repository's root `.gitignore`, the
//! file holding the block of rules Gat manages.

use std::path::{Path, PathBuf};

use gat_core::managed_block::{self, Edit};
use gat_core::newline;

use crate::RepositoryLayout;
use crate::atomic::AtomicError;
use crate::file_state::{CoherentObservation, FileStateError, StatProof};
use crate::state::GitIgnoreRecord;

const CONCURRENT_MODIFICATION_RETRIES: u32 = 3;

/// Receipt of a `.gitignore` mutation: whether it changed the file, and
/// the evidence that later proves the result still in place.
pub struct GitIgnoreUpdate {
    changed: bool,
    proof: Option<StatProof>,
    // Keep the bytes we just observed or published until the caller records
    // the update. Maintenance only needs `changed` and never hashes them.
    contents: Option<Vec<u8>>,
}

impl GitIgnoreUpdate {
    #[must_use]
    pub const fn changed(&self) -> bool {
        self.changed
    }

    pub(crate) const fn proof(&self) -> Option<StatProof> {
        self.proof
    }

    /// Content identity of the managed block the mutation left, if any.
    pub(crate) fn block_identity(&self) -> Option<[u8; 32]> {
        managed_block::extract_body(self.contents.as_deref()?).map(block_identity)
    }

    #[cfg(test)]
    pub(crate) fn for_test(proof: Option<StatProof>, body: Option<&str>) -> Self {
        Self {
            changed: true,
            proof,
            contents: Some(body.map_or_else(Vec::new, |body| managed_block::upsert(b"", body, 0))),
        }
    }
}

/// Whether the managed block on record is the one `.gitignore` holds.
pub(crate) enum GitIgnoreVerification {
    /// It is. A read that established it leaves its stat proof to record;
    /// where the recorded proof already held, there is none.
    Current(Option<StatProof>),
    /// It is not. What the verification read is where the mutation that
    /// reconciles the block can start from.
    Stale(GitIgnoreObservation),
}

/// One coherent read of `.gitignore`, or of its absence.
pub struct GitIgnoreObservation(Source);

impl GitIgnoreObservation {
    /// Reuse an observed stale file when planning a read-only reconciliation.
    /// As in a mutation, a missing file starts with an empty body.
    #[must_use]
    pub fn into_contents(self) -> Vec<u8> {
        self.0.into_contents().unwrap_or_default()
    }
}

/// Physical failures while observing or publishing `.gitignore`.
#[derive(Debug, thiserror::Error)]
pub enum GitIgnoreFileError {
    #[error("could not read `{}`", path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("`{}` is not a regular file; refusing to manage it", path.display())]
    NotRegularFile { path: PathBuf },

    #[error(transparent)]
    Write(#[from] AtomicError),

    #[error("could not remove `{}`", path.display())]
    Remove {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "`{}` was modified concurrently by another process; giving up after {attempts} attempts",
        path.display()
    )]
    ConcurrentModification { path: PathBuf, attempts: u32 },
}

impl GitIgnoreFileError {
    fn concurrent_modification(path: &Path) -> Self {
        Self::ConcurrentModification {
            path: path.to_path_buf(),
            attempts: CONCURRENT_MODIFICATION_RETRIES,
        }
    }
}

enum Source {
    Missing,
    Present(CoherentObservation<Vec<u8>>),
}

impl Source {
    fn into_contents(self) -> Option<Vec<u8>> {
        match self {
            Self::Missing => None,
            Self::Present(observation) => Some(observation.value),
        }
    }

    fn contents(&self) -> &[u8] {
        match self {
            Self::Missing => &[],
            Self::Present(observation) => &observation.value,
        }
    }

    const fn proof(&self) -> Option<StatProof> {
        match self {
            Self::Missing => None,
            Self::Present(observation) => Some(observation.proof),
        }
    }
}

fn acquire(path: &Path) -> Result<Source, GitIgnoreFileError> {
    for _ in 0..CONCURRENT_MODIFICATION_RETRIES {
        if let Some(source) = try_acquire(path)? {
            return Ok(source);
        }
    }
    Err(GitIgnoreFileError::concurrent_modification(path))
}

/// Reads the file once, returning `None` when it changed during the read.
fn try_acquire(path: &Path) -> Result<Option<Source>, GitIgnoreFileError> {
    match std::fs::symlink_metadata(path) {
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(Some(Source::Missing)),
        Err(source) => Err(GitIgnoreFileError::Read {
            path: path.to_path_buf(),
            source,
        }),
        Ok(metadata) if !metadata.is_file() => Err(GitIgnoreFileError::NotRegularFile {
            path: path.to_path_buf(),
        }),
        Ok(_) => {
            let observed = crate::file_state::coherent_observation(path, |_| {
                #[cfg(any(test, feature = "test-support"))]
                {
                    test_support::record_content_read();
                    test_support::fire_before_read(path);
                }
                Ok::<_, FileStateError>(std::fs::read(path))
            });
            // Whatever replaced the file, the next attempt inspects it anew.
            let Ok(CoherentObservation { value, proof }) = observed else {
                return Ok(None);
            };
            let value = value.map_err(|source| GitIgnoreFileError::Read {
                path: path.to_path_buf(),
                source,
            })?;
            Ok(Some(Source::Present(CoherentObservation { value, proof })))
        }
    }
}

fn source_is_current(path: &Path, source: &Source) -> bool {
    match source {
        // No regular-file proof can also mean a symlink, directory, or stat
        // failure. Only NotFound confirms an originally absent source.
        Source::Missing => matches!(std::fs::symlink_metadata(path), Err(error)
            if error.kind() == std::io::ErrorKind::NotFound),
        Source::Present(prior) => crate::file_state::observe_regular_file_no_follow(path)
            .is_some_and(|current| current.matches(&prior.proof)),
    }
}

/// Coherently reads `.gitignore`'s contents, `None` only when it is absent.
///
/// # Errors
///
/// Returns [`GitIgnoreFileError`] when the path is not a regular file or the
/// file keeps changing while it is read.
pub fn read_gitignore(layout: &RepositoryLayout) -> Result<Option<Vec<u8>>, GitIgnoreFileError> {
    Ok(acquire(&layout.gitignore_path())?.into_contents())
}

/// Hash the canonical LF body. A complete block always terminates its
/// final line, so the common LF case can hash the entire slice at once.
fn block_identity(body: &[u8]) -> [u8; 32] {
    if !body.contains(&b'\r') {
        return *blake3::hash(body).as_bytes();
    }
    let mut hasher = blake3::Hasher::new();
    for line in newline::lines(body) {
        hasher.update(line);
        hasher.update(b"\n");
    }
    *hasher.finalize().as_bytes()
}

/// Verify the recorded managed block without exposing filesystem evidence.
///
/// A proof hit performs only one no-follow stat. A proof miss coherently reads
/// the file once and refreshes its proof only when the managed block identity
/// still matches.
pub(crate) fn verify_gitignore(
    layout: &RepositoryLayout,
    record: &GitIgnoreRecord,
) -> Result<GitIgnoreVerification, GitIgnoreFileError> {
    let path = layout.gitignore_path();
    if let Some(prior) = record.proof
        && let Some(current) = crate::file_state::observe_regular_file_no_follow(&path)
        && current.matches(&prior)
    {
        return Ok(GitIgnoreVerification::Current(None));
    }

    let source = acquire(&path)?;
    let (before, body) = managed_block::split(source.contents());
    // A union merge can prepend a fragment while leaving the complete
    // block identical. Only reconciliation can decide which lines it owns.
    if let Some(body) = body
        && !newline::lines(before).any(|line| line == managed_block::BEGIN.as_bytes())
        && Some(block_identity(body)) == record.block
    {
        Ok(GitIgnoreVerification::Current(source.proof()))
    } else {
        Ok(GitIgnoreVerification::Stale(GitIgnoreObservation(source)))
    }
}

/// Applies a caller-provided transformation to one coherent source
/// generation, revalidating and retrying before physical publication.
/// `derive` may run once per attempt; what it returns beside the edit
/// comes back from the attempt that settled. The first attempt starts
/// from `observed` where the caller already read the file.
///
/// # Errors
///
/// Returns `derive`'s error, or a [`GitIgnoreFileError`] when the file
/// cannot be observed or published, is not a regular file, or keeps
/// changing concurrently across every attempt.
pub fn mutate_gitignore<T, E: From<GitIgnoreFileError>>(
    layout: &RepositoryLayout,
    observed: Option<GitIgnoreObservation>,
    mut derive: impl FnMut(&[u8]) -> Result<(Edit, T), E>,
) -> Result<(GitIgnoreUpdate, T), E> {
    let path = layout.gitignore_path();
    let mut observed = observed.map(|observation| observation.0);
    for _ in 0..CONCURRENT_MODIFICATION_RETRIES {
        let source = match observed.take() {
            Some(source) => source,
            None => match try_acquire(&path)? {
                Some(source) => source,
                None => continue,
            },
        };
        let (edit, derived) = derive(source.contents())?;
        let replacement = match edit {
            Edit::Unchanged => {
                // The file as observed already is the result.
                let update = GitIgnoreUpdate {
                    changed: false,
                    proof: source.proof(),
                    contents: source.into_contents(),
                };
                return Ok((update, derived));
            }
            Edit::Replace(contents) => Some(contents),
            Edit::Remove => None,
        };
        #[cfg(any(test, feature = "test-support"))]
        test_support::fire_before_revalidate(&path);
        if !source_is_current(&path, &source) {
            continue;
        }

        let update = if let Some(contents) = replacement {
            let proof = crate::atomic::write_atomic_with_proof(&path, &contents)
                .map_err(GitIgnoreFileError::from)?;
            GitIgnoreUpdate {
                changed: true,
                proof: Some(proof),
                contents: Some(contents),
            }
        } else {
            std::fs::remove_file(&path).map_err(|source| GitIgnoreFileError::Remove {
                path: path.clone(),
                source,
            })?;
            GitIgnoreUpdate {
                changed: true,
                proof: None,
                contents: None,
            }
        };
        return Ok((update, derived));
    }
    Err(GitIgnoreFileError::concurrent_modification(&path).into())
}

#[cfg(any(test, feature = "test-support"))]
/// Thread-local hooks: each fires only for `.gitignore` reads and publications
/// made on the thread that installed it, so concurrent tests never observe
/// each other's hooks.
pub mod test_support {
    use std::cell::{Cell, RefCell};
    use std::path::Path;
    use std::thread::LocalKey;

    type Hook = Box<dyn FnMut(&Path)>;
    type Slot = RefCell<Option<Hook>>;

    thread_local! {
        static CONTENT_READS: Cell<usize> = const { Cell::new(0) };
        static BEFORE_READ: Slot = const { RefCell::new(None) };
        static BEFORE_REVALIDATE: Slot = const { RefCell::new(None) };
    }

    pub(crate) fn record_content_read() {
        CONTENT_READS.with(|count| count.set(count.get() + 1));
    }

    pub fn content_read_count() -> usize {
        CONTENT_READS.with(Cell::get)
    }

    /// Runs `hook` immediately before each coherent content read.
    pub fn set(hook: impl FnMut(&Path) + 'static) {
        install(&BEFORE_READ, Some(Box::new(hook)));
    }

    pub fn clear() {
        install(&BEFORE_READ, None);
    }

    pub(crate) fn fire_before_read(path: &Path) {
        fire(&BEFORE_READ, path);
    }

    /// Runs `hook` immediately before a mutation revalidates its source.
    pub fn set_before_revalidate(hook: impl FnMut(&Path) + 'static) {
        install(&BEFORE_REVALIDATE, Some(Box::new(hook)));
    }

    pub fn clear_before_revalidate() {
        install(&BEFORE_REVALIDATE, None);
    }

    pub(crate) fn fire_before_revalidate(path: &Path) {
        fire(&BEFORE_REVALIDATE, path);
    }

    fn install(slot: &'static LocalKey<Slot>, hook: Option<Hook>) {
        slot.with(|slot| *slot.borrow_mut() = hook);
    }

    fn fire(slot: &'static LocalKey<Slot>, path: &Path) {
        slot.with(|slot| {
            if let Some(hook) = slot.borrow_mut().as_mut() {
                hook(path);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_identity_normalizes_line_endings_but_preserves_embedded_cr() {
        let expected = block_identity(b"/one\n/two\n");
        assert_eq!(block_identity(b"/one\r\n/two\r\n"), expected);
        assert_eq!(block_identity(b"/one\r\n/two\n"), expected);
        assert_ne!(block_identity(b"/one\n/t\rwo\n"), expected);
    }
}
