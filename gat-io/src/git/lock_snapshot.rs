use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gat_core::git::GitRevisionSpec;
use gat_core::lexical_path::GatPathRef;
use gat_core::lock::{Entry, LockShardId, LockShardLevels, ShardContentIdentity};
use gat_core::selection::Selection;
use gix::bstr::ByteSlice;
use gix::index::entry::Mode;

use super::{BoxedSource, GitReader};
use crate::lock::DecodedShard;
use crate::{PinnedDesired, RepositoryLayout, StateStoreError, ValidatedLock};

/// Semantic stage at which a persisted Git lock snapshot could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockSnapshotErrorKind {
    OpenRepository,
    IndexLookup,
    UnmergedIndex,
    RevisionResolution,
    ObjectRead,
    InvalidSnapshot,
}

/// Failure to discover or read a staged or committed `gat.lock` snapshot.
#[derive(Debug)]
pub struct LockSnapshotError {
    kind: LockSnapshotErrorKind,
    // `Box<Path>` rather than `PathBuf`: the error is immutable, and `PathBuf`
    // is 8 bytes larger on Windows (`Wtf8Buf`), which pushes this error past
    // clippy's `result_large_err` threshold on that target only.
    root: Box<Path>,
    label: String,
    operation: String,
    detail: Option<String>,
    source: Option<BoxedSource>,
}

impl LockSnapshotError {
    #[must_use]
    pub const fn kind(&self) -> LockSnapshotErrorKind {
        self.kind
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn operation(&self) -> &str {
        &self.operation
    }

    #[must_use]
    pub fn detail(&self) -> Option<&str> {
        self.detail.as_deref()
    }

    fn open(root: &Path, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self {
            kind: LockSnapshotErrorKind::OpenRepository,
            root: root.into(),
            label: "gat.lock".to_string(),
            operation: "opening git repository".to_string(),
            detail: None,
            source: Some(Box::new(source)),
        }
    }

    fn index(
        root: &Path,
        operation: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind: LockSnapshotErrorKind::IndexLookup,
            root: root.into(),
            label: "gat.lock".to_string(),
            operation: operation.into(),
            detail: None,
            source: Some(Box::new(source)),
        }
    }

    fn unmerged_index(root: &Path, path: &gix::bstr::BStr) -> Self {
        Self {
            kind: LockSnapshotErrorKind::UnmergedIndex,
            root: root.into(),
            label: "gat.lock".to_string(),
            operation: format!("reading unmerged index entry `{path}`"),
            detail: None,
            source: None,
        }
    }

    fn revision(
        root: &Path,
        revision: &str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::revision_with_boxed_source(root, revision, Box::new(source))
    }

    fn revision_with_boxed_source(root: &Path, revision: &str, source: BoxedSource) -> Self {
        Self {
            kind: LockSnapshotErrorKind::RevisionResolution,
            root: root.into(),
            label: format!("gat.lock at `{revision}`"),
            operation: revision.to_string(),
            detail: None,
            source: Some(source),
        }
    }

    fn object(
        root: &Path,
        label: &str,
        operation: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind: LockSnapshotErrorKind::ObjectRead,
            root: root.into(),
            label: label.to_string(),
            operation: operation.into(),
            detail: None,
            source: Some(Box::new(source)),
        }
    }

    fn invalid(
        root: &Path,
        label: &str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        let detail = source.to_string();
        Self::invalid_with_detail(root, label, detail, source)
    }

    fn invalid_with_detail(
        root: &Path,
        label: &str,
        detail: impl Into<String>,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            kind: LockSnapshotErrorKind::InvalidSnapshot,
            root: root.into(),
            label: label.to_string(),
            operation: "validating persisted lock snapshot".to_string(),
            detail: Some(detail.into()),
            source: Some(Box::new(source)),
        }
    }
}

impl std::fmt::Display for LockSnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.kind {
            LockSnapshotErrorKind::OpenRepository => {
                write!(
                    f,
                    "could not open the git repository at `{}`",
                    self.root.display()
                )
            }
            LockSnapshotErrorKind::IndexLookup
            | LockSnapshotErrorKind::UnmergedIndex
            | LockSnapshotErrorKind::ObjectRead => {
                write!(f, "{} failed", self.operation)
            }
            LockSnapshotErrorKind::RevisionResolution => {
                write!(f, "could not resolve revision `{}`", self.operation)
            }
            LockSnapshotErrorKind::InvalidSnapshot => write!(
                f,
                "{} is not a valid gat lock file: {}",
                self.label,
                self.detail.as_deref().unwrap_or("invalid snapshot")
            ),
        }
    }
}

impl std::error::Error for LockSnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("duplicate lock shard `{0}`")]
struct DuplicateShard(LockShardId);

/// One logical shard of a persisted snapshot.
#[derive(Clone, PartialEq, Eq)]
pub struct SnapshotShard {
    pub id: LockShardId,
    blob: gix::ObjectId,
}

impl std::fmt::Debug for SnapshotShard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SnapshotShard")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl SnapshotShard {
    fn from_entry(
        root: &Path,
        label: &str,
        path: &str,
        mode: Mode,
        blob: gix::ObjectId,
    ) -> Result<Self, LockSnapshotError> {
        // A symlink also points to a Git blob. Its target bytes are never
        // lock data, even when they happen to match a validated shard.
        if !matches!(mode, Mode::FILE | Mode::FILE_EXECUTABLE) {
            let kind = if mode == Mode::SYMLINK {
                crate::OnDiskKind::Symlink
            } else {
                crate::OnDiskKind::NotRegularFile
            };
            return Err(LockSnapshotError::invalid(
                root,
                label,
                crate::LockError::UnsupportedOnDiskKind {
                    path: path.into(),
                    kind,
                },
            ));
        }
        let id = LockShardId::parse_canonical(path)
            .map_err(|source| LockSnapshotError::invalid(root, label, source))?;
        Ok(Self { id, blob })
    }
}

/// Inputs still needing comparison, plus selected modifications from
/// files whose path sequences already agreed. Shared path sets need
/// only one file for validation. It lives on the right when retained.
#[derive(Default)]
pub struct ComparedSnapshots {
    pub before: ValidatedLock,
    pub after: ValidatedLock,
    pub modified: Vec<Entry>,
    shared: HashSet<LockShardId>,
}

impl ComparedSnapshots {
    /// One copy of the paths suffices for both snapshots. Keep the new
    /// IDs for selected changes only after checking every decoded path.
    fn collect_content_edit(
        &mut self,
        (_, before): &DecodedShard,
        (id, after): &DecodedShard,
        selection: &Selection,
    ) -> bool {
        if before.len() != after.len()
            || !before
                .entries()
                .map(|row| row.path)
                .eq(after.entries().map(|row| row.path))
        {
            return false;
        }
        self.shared.insert(*id);
        self.modified.extend(
            before
                .oids()
                .zip(after.entries())
                .filter(|(old, row)| *old != row.oid && selection.matches_str(row.path.as_str()))
                .map(|(_, row)| Entry::from(row)),
        );
        true
    }

    #[must_use]
    pub fn is_shared(&self, id: LockShardId) -> bool {
        self.shared.contains(&id)
    }
}

/// A Git snapshot relative to a pinned current generation. Only differing
/// files need row storage. Unmatched current shards may be new or changed.
pub struct SnapshotChanges<'a> {
    pub git: ValidatedLock,
    pub unmatched: HashSet<LockShardId>,
    pub current: &'a PinnedDesired,
}

impl SnapshotChanges<'_> {
    #[must_use]
    pub fn has_shared_shards(&self) -> bool {
        self.unmatched.len() < self.current.refresh().shard_identities().len()
    }

    /// The path must come from the pinned generation. Clean comparisons
    /// and wholly different layouts avoid hashing individual names.
    #[must_use]
    pub fn is_shared_path(&self, path: GatPathRef<'_>) -> bool {
        if self.unmatched.is_empty() {
            return true;
        }
        if !self.has_shared_shards() {
            return false;
        }
        let levels = self.current.refresh().shard_levels();
        let id = gat_core::lock::validated::shard_id_for_path(path.as_str(), levels);
        !self.unmatched.contains(&id)
    }
}

/// A staged or committed `gat.lock` snapshot with all Gix state owned privately.
pub struct LockSnapshot {
    repo: Rc<gix::Repository>,
    root: PathBuf,
    shard_levels: LockShardLevels,
    shards: Vec<SnapshotShard>,
    label: String,
}

impl LockSnapshot {
    pub fn staged(layout: &RepositoryLayout) -> Result<Self, LockSnapshotError> {
        let root = layout.root_path();
        let reader = super::GitReader::open(layout)
            .map_err(|source| LockSnapshotError::open(root, source))?;
        reader.staged_lock_snapshot()
    }

    pub(super) fn staged_with(reader: &GitReader) -> Result<Self, LockSnapshotError> {
        use gix::index::entry::{Flags, Stage};

        let GitReader { repo, root } = reader;
        let index = repo
            .index_or_empty()
            .map_err(|source| LockSnapshotError::index(root, "opening git index", source))?;
        let label = "staged gat.lock";
        let mut shards = Vec::new();
        let candidates = index
            .prefixed_entries(b"gat.lock".as_bstr())
            .unwrap_or_default();
        for entry in candidates {
            let path = entry.path(&index);
            if path == "gat.lock" || path.starts_with(b"gat.lock/") {
                // A conflict can supply up to three versions of one shard.
                // Only stage zero represents the lock Git would commit.
                if entry.stage() != Stage::Unconflicted {
                    return Err(LockSnapshotError::unmerged_index(root, path));
                }
                // Git omits intent-to-add placeholders from the staged tree.
                if entry.flags.contains(Flags::INTENT_TO_ADD) {
                    continue;
                }
                let text = std::str::from_utf8(path).map_err(|source| {
                    LockSnapshotError::invalid_with_detail(
                        root,
                        label,
                        "staged gat.lock path is not valid UTF-8",
                        source,
                    )
                })?;
                if entry.mode.is_sparse() {
                    // A sparse index can store a whole subtree in one entry.
                    collect_tree_shards(repo, root, label, text, entry.id, &mut shards)?;
                } else {
                    shards.push(SnapshotShard::from_entry(
                        root, label, text, entry.mode, entry.id,
                    )?);
                }
            }
        }
        Self::new(reader, shards, label.to_owned())
    }

    pub fn at_rev(
        layout: &RepositoryLayout,
        revision: &GitRevisionSpec,
    ) -> Result<Self, LockSnapshotError> {
        let root = layout.root_path();
        let reader = super::GitReader::open(layout)
            .map_err(|source| LockSnapshotError::open(root, source))?;
        reader.lock_snapshot_at(revision)
    }

    pub(super) fn at_rev_with(
        reader: &GitReader,
        revision: &GitRevisionSpec,
    ) -> Result<Self, LockSnapshotError> {
        let GitReader { repo, root } = reader;
        let revision = revision.as_str();
        let commit = super::resolve_commit_object(repo, revision).map_err(|source| {
            LockSnapshotError::revision_with_boxed_source(root, revision, source)
        })?;
        let tree = commit
            .tree()
            .map_err(|source| LockSnapshotError::revision(root, revision, source))?;
        Self::at_tree(reader, &tree, revision)
    }

    pub(super) fn at_tree(
        reader: &GitReader,
        tree: &gix::Tree<'_>,
        revision: &str,
    ) -> Result<Self, LockSnapshotError> {
        let label = format!("gat.lock at `{revision}`");
        let shards = committed_shards(&reader.repo, &reader.root, tree, &label)?;
        Self::new(reader, shards, label)
    }

    fn read_shard(&self, shard: &SnapshotShard) -> Result<DecodedShard, LockSnapshotError> {
        self.decode_shard(shard.id, self.read_blob(shard)?.detach().data)
    }

    fn decode_shard(
        &self,
        id: LockShardId,
        bytes: Vec<u8>,
    ) -> Result<DecodedShard, LockSnapshotError> {
        let text =
            String::from_utf8(bytes).map_err(|source| self.invalid_utf8(source.utf8_error()))?;
        crate::lock::decode_shard(id, text).map_err(|error| self.invalid(error))
    }

    /// Validate the complete source before a mount can select rows.
    pub fn read_lock(&self) -> Result<ValidatedLock, LockSnapshotError> {
        let files = self
            .shards
            .iter()
            .map(|shard| self.read_shard(shard))
            .collect::<Result<_, _>>()?;
        ValidatedLock::from_files(files).map_err(|error| self.invalid(error))
    }

    /// An immutable content-only diff can skip byte-identical files.
    /// It reports changes without diagnosing a pre-existing conflict
    /// involving an untouched file. A path change or a request for all
    /// rows requires validating both complete snapshots.
    pub fn compare_to(
        &self,
        other: &Self,
        selection: &Selection,
        include_unchanged: bool,
    ) -> Result<ComparedSnapshots, LockSnapshotError> {
        if self.shards == other.shards {
            return if include_unchanged {
                Ok(ComparedSnapshots {
                    after: self.read_lock()?,
                    shared: self.shards.iter().map(|s| s.id).collect(),
                    ..ComparedSnapshots::default()
                })
            } else {
                Ok(ComparedSnapshots::default())
            };
        }
        if self.shard_levels.is_flat() || self.shard_levels != other.shard_levels {
            return Ok(ComparedSnapshots {
                before: self.read_lock()?,
                after: other.read_lock()?,
                ..ComparedSnapshots::default()
            });
        }

        let mut pair = ComparedSnapshots::default();
        let mut common = Vec::new();
        let mut left = Vec::new();
        let mut right = Vec::new();
        let mut pending = other.shards.iter().peekable();
        for shard in &self.shards {
            while let Some(earlier) = pending.next_if(|next| next.id < shard.id) {
                right.push(other.read_shard(earlier)?);
            }
            if pending.next_if(|next| *next == shard).is_some() {
                common.push(shard);
                continue;
            }

            let before = self.read_shard(shard)?;
            if let Some(next) = pending.next_if(|next| next.id == shard.id) {
                let after = other.read_shard(next)?;
                if !include_unchanged && pair.collect_content_edit(&before, &after, selection) {
                    // A later rename may still require both complete path sets.
                    left.push(after);
                    continue;
                }
                right.push(after);
            }
            left.push(before);
        }
        for shard in pending {
            right.push(other.read_shard(shard)?);
        }
        if !include_unchanged && right.is_empty() && left.len() == pair.shared.len() {
            ValidatedLock::from_files(left).map_err(|error| self.invalid(error))?;
            return Ok(pair);
        }

        for shard in common {
            pair.shared.insert(shard.id);
            left.push(self.read_shard(shard)?);
        }
        (pair.before, pair.after) = ValidatedLock::from_file_pair(
            left,
            right,
            &pair.shared,
            |error| self.invalid(error),
            |error| other.invalid(error),
        )?;
        Ok(pair)
    }

    /// Reuse only exact same-shard bytes from the pinned generation.
    /// The other files must agree both with each other and with the
    /// certified paths retained from the index.
    pub fn changes_from_current<'a, E>(
        &self,
        current: &'a PinnedDesired,
    ) -> Result<SnapshotChanges<'a>, E>
    where
        E: From<LockSnapshotError> + From<StateStoreError>,
    {
        let catalog = current.refresh();
        let mut unmatched: HashSet<_> = catalog.shard_identities().map(|(id, _)| id).collect();
        let mut files = Vec::new();
        let mut bytes = 0u128;
        for shard in &self.shards {
            let blob = self.read_blob(shard)?;
            if catalog
                .shard_identity(shard.id)
                .is_some_and(|id| ShardContentIdentity::hash(&blob.data) == id)
            {
                unmatched.remove(&shard.id);
            } else {
                bytes += blob.data.len() as u128;
                files.push(self.decode_shard(shard.id, blob.detach().data)?);
            }
        }
        let changed = ValidatedLock::from_files(files).map_err(|error| self.invalid(error))?;
        let changes = SnapshotChanges {
            git: changed,
            unmatched,
            current,
        };
        if changes.has_shared_shards() && !changes.git.is_empty() {
            current.check_snapshot_changes(&changes.git, &changes.unmatched, bytes, |error| {
                E::from(self.invalid(error))
            })?;
        }
        Ok(changes)
    }

    fn new(
        reader: &GitReader,
        mut shards: Vec<SnapshotShard>,
        label: String,
    ) -> Result<Self, LockSnapshotError> {
        shards.sort_unstable_by_key(|shard| shard.id);
        if let Some([a, _]) = shards.array_windows().find(|[a, b]| a.id == b.id) {
            return Err(LockSnapshotError::invalid(
                &reader.root,
                &label,
                DuplicateShard(a.id),
            ));
        }
        let shard_levels =
            crate::lock::shard_levels_for_ids(shards.iter().map(|shard| shard.id))
                .map_err(|source| LockSnapshotError::invalid(&reader.root, &label, source))?;
        Ok(Self {
            repo: Rc::clone(&reader.repo),
            root: reader.root.clone(),
            shard_levels,
            shards,
            label,
        })
    }

    #[must_use]
    pub const fn shard_levels(&self) -> LockShardLevels {
        self.shard_levels
    }

    #[must_use]
    pub fn shards(&self) -> &[SnapshotShard] {
        &self.shards
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.shards.is_empty()
    }

    fn invalid(&self, source: impl std::error::Error + Send + Sync + 'static) -> LockSnapshotError {
        LockSnapshotError::invalid(&self.root, &self.label, source)
    }

    fn invalid_utf8(&self, source: std::str::Utf8Error) -> LockSnapshotError {
        LockSnapshotError::invalid_with_detail(
            &self.root,
            &self.label,
            format!("shard blob is not valid UTF-8: {source}"),
            source,
        )
    }

    fn read_blob(&self, shard: &SnapshotShard) -> Result<gix::Blob<'_>, LockSnapshotError> {
        #[cfg(any(test, feature = "test-support"))]
        test_support::record_shard_blob_read();
        self.repo.find_blob(shard.blob).map_err(|source| {
            LockSnapshotError::object(
                &self.root,
                &self.label,
                format!("reading {} blob", self.label),
                source,
            )
        })
    }
}

/// Lists the lock shards of a committed `gat.lock` blob or tree.
fn committed_shards(
    repo: &gix::Repository,
    root: &Path,
    tree: &gix::Tree<'_>,
    label: &str,
) -> Result<Vec<SnapshotShard>, LockSnapshotError> {
    let mut shards = Vec::new();
    if let Some(entry) = tree.find_entry("gat.lock") {
        if entry.mode().is_tree() {
            collect_tree_shards(
                repo,
                root,
                label,
                "gat.lock",
                entry.object_id(),
                &mut shards,
            )?;
        } else {
            shards.push(SnapshotShard::from_entry(
                root,
                label,
                "gat.lock",
                entry.mode().into(),
                entry.object_id(),
            )?);
        }
    }
    Ok(shards)
}

/// Traverse a committed lock directory or the portion of a staged lock
/// represented by a sparse index directory.
fn collect_tree_shards(
    repo: &gix::Repository,
    root: &Path,
    label: &str,
    prefix: &str,
    tree_id: gix::ObjectId,
    shards: &mut Vec<SnapshotShard>,
) -> Result<(), LockSnapshotError> {
    let tree = repo.find_tree(tree_id).map_err(|source| {
        LockSnapshotError::object(root, label, format!("reading {label} tree"), source)
    })?;
    let files = tree.traverse().breadthfirst.files().map_err(|source| {
        LockSnapshotError::object(root, label, format!("traversing {label} tree"), source)
    })?;
    let prefix = prefix.trim_end_matches('/');
    for file in files {
        if file.mode.is_tree() {
            continue;
        }
        let path = format!("{prefix}/{}", file.filepath);
        shards.push(SnapshotShard::from_entry(
            root,
            label,
            &path,
            file.mode.into(),
            file.oid,
        )?);
    }
    Ok(())
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::cell::Cell;

    thread_local! {
        static SHARD_BLOB_READS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn record_shard_blob_read() {
        SHARD_BLOB_READS.with(|counter| counter.set(counter.get() + 1));
    }

    pub fn shard_blob_reads() -> usize {
        SHARD_BLOB_READS.with(Cell::get)
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use gat_core::git::GitRevisionSpec;
    use gat_core::lexical_path::{GatPath, GatSubpath};
    use gat_core::lock::{Entry, Lock, LockShardLevels};
    use gat_core::oid::Oid;
    use gat_core::selection::Selection;

    fn layout(root: &Path) -> crate::RepositoryLayout {
        crate::RepositoryLayout::at(root.to_path_buf())
    }

    fn scoped_selection(path: &Path) -> Selection {
        Selection::from_scope_patterns(GatSubpath::normalize(path).unwrap(), Vec::new(), Vec::new())
    }

    fn git(root: &Path, args: &[&str]) {
        test_support_git::GitCommand::empty(root)
            .args(["-c", "core.autocrlf=false"])
            .args(args)
            .run();
    }

    fn test_repo() -> tempfile::TempDir {
        let tmp = test_support_git::empty_git_repo();
        git(tmp.path(), &["config", "user.name", "Test"]);
        git(
            tmp.path(),
            &["config", "user.email", "test@example.invalid"],
        );
        tmp
    }

    fn commit_all(root: &Path, message: &str) {
        git(root, &["add", "-A"]);
        git(root, &["commit", "-q", "-m", message]);
    }

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    fn oid(value: String) -> Oid {
        Oid::from_hex(&value).unwrap()
    }

    fn snapshot_repo(
        shard_levels: LockShardLevels,
        paths: &[&str],
    ) -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let lock = Lock {
            entries: paths
                .iter()
                .enumerate()
                .map(|(i, path)| Entry {
                    path: gp(path),
                    oid: oid(format!("{:064x}", i + 1)),
                })
                .collect(),
        };
        crate::StateStore::publish_repository_for_test(
            &crate::RepositoryLayout::at(root.clone()),
            &lock,
            shard_levels,
        )
        .unwrap();
        commit_all(&root, "persist lock");
        (tmp, root)
    }

    #[test]
    fn duplicate_shard_ids_are_rejected_before_reusing_any_blob() {
        let (_tmp, root) = snapshot_repo(LockShardLevels::new(1).unwrap(), &["a", "z"]);
        let reader = GitReader::open(&layout(&root)).unwrap();
        let staged = reader.staged_lock_snapshot().unwrap();
        let mut shards = staged.shards;
        assert_eq!(shards.len(), 2);
        shards[1].id = shards[0].id;
        let error = LockSnapshot::new(&reader, shards, "gat.lock".into())
            .err()
            .unwrap();
        assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
        assert!(error.detail().unwrap().contains("duplicate lock shard"));
    }

    #[test]
    fn complete_git_lock_rejects_a_directory_conflict_across_valid_shards() {
        let repo = test_repo();
        let levels = LockShardLevels::new(1).unwrap();
        std::fs::create_dir(repo.path().join("gat.lock")).unwrap();
        for path in ["weights", "weights/part"] {
            let id = LockShardId::for_path(&gp(path), levels);
            let lock = Lock {
                entries: vec![Entry {
                    path: gp(path),
                    oid: Oid::from_bytes([7; 32]),
                }],
            };
            std::fs::write(repo.path().join(id.to_canonical_string()), lock.to_string()).unwrap();
        }
        commit_all(repo.path(), "individually valid shards");
        let snapshot = LockSnapshot::at_rev(&layout(repo.path()), &"HEAD".into()).unwrap();
        assert_eq!(snapshot.shards().len(), 2);
        let error = snapshot.read_lock().unwrap_err();
        assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
        assert!(matches!(
            std::error::Error::source(&error)
                .unwrap()
                .downcast_ref::<crate::LockError>(),
            Some(crate::LockError::Domain(
                gat_core::lock::LockDomainError::DirectoryPrefixConflict { .. }
            ))
        ));
    }

    fn paths(lock: &ValidatedLock) -> Vec<&str> {
        lock.ordered_entries(None)
            .map(|row| row.path.as_str())
            .collect()
    }

    #[test]
    fn flat_snapshot_is_one_logical_shard() {
        let (_tmp, gix_repo) = snapshot_repo(LockShardLevels::FLAT, &["a.bin", "data/b.bin"]);
        let snapshot =
            LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD")).unwrap();
        assert!(snapshot.shard_levels().is_flat());
        assert_eq!(snapshot.shards().len(), 1);
        assert_eq!(snapshot.shards()[0].id, "gat.lock");
        assert_eq!(
            paths(&snapshot.read_lock().unwrap()),
            ["a.bin", "data/b.bin"]
        );
    }

    #[test]
    fn packed_snapshots_preserve_shard_depth_and_path_order() {
        let paths: Vec<_> = (0..40).map(|i| format!("data/f{i:03}.bin")).collect();
        let refs: Vec<_> = paths.iter().map(String::as_str).collect();
        let depth = LockShardLevels::new(2).unwrap();
        let (_tmp, root) = snapshot_repo(depth, &refs);
        git(&root, &["repack", "-adq"]);
        let layout = layout(&root);

        // A staged read may open the first packed blob without first
        // resolving a commit or a tree in the object database.
        let staged = LockSnapshot::staged(&layout).unwrap();
        assert_eq!(staged.shard_levels(), depth);
        assert!(staged.shards().len() > 1);
        let loaded = staged.read_lock().unwrap();
        assert!(
            loaded
                .ordered_entries(None)
                .map(|row| row.path.as_str())
                .eq(refs.iter().copied())
        );

        let committed = LockSnapshot::at_rev(&layout, &GitRevisionSpec::from("HEAD")).unwrap();
        assert_eq!(committed.shards(), staged.shards());
        let lock = committed.read_lock().unwrap();
        assert!(
            lock.ordered_entries(None)
                .map(|row| row.path.as_str())
                .eq(refs)
        );
    }

    #[test]
    fn committed_snapshot_rejects_a_tree_mixing_the_flat_sentinel_with_sharded_leaves() {
        // A committed `gat.lock` tree that somehow has *both* a flat
        // blob leaf directly under `gat.lock/` (not the flat sentinel,
        // which is a plain `gat.lock` blob -- this is a nested single
        // hex-pair leaf, still depth 1) and a deeper depth-2 leaf is a
        // mixed-topology tree: reject it via
        // `gat_core::lock::shard_levels_for_ids`, never derive a shape
        // from whichever leaf `detect_shape` sees first.
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let dir = root.join("gat.lock");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("00.tsv"),
            format!("{0}\n{1}\tfoo\n", gat_core::lock::VERSION, "a".repeat(64)),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("11")).unwrap();
        std::fs::write(
            dir.join("11").join("22.tsv"),
            format!("{0}\n{1}\tbar\n", gat_core::lock::VERSION, "b".repeat(64)),
        )
        .unwrap();
        git(&root, &["add", "-A"]);
        commit_all(&root, "mixed depth lock");
        let gix_repo = root;

        let err = LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD"))
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("more than one shard depth"),
            "expected a mixed-shard-topology error, got {err:#}"
        );
    }

    #[test]
    fn staged_snapshot_rejects_a_tree_mixing_the_flat_sentinel_with_sharded_leaves() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let dir = root.join("gat.lock");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("00.tsv"),
            format!("{0}\n{1}\tfoo\n", gat_core::lock::VERSION, "a".repeat(64)),
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("11")).unwrap();
        std::fs::write(
            dir.join("11").join("22.tsv"),
            format!("{0}\n{1}\tbar\n", gat_core::lock::VERSION, "b".repeat(64)),
        )
        .unwrap();
        git(&root, &["add", "-A"]);
        let gix_repo = root;

        let err = LockSnapshot::staged(&layout(&gix_repo)).err().unwrap();
        assert!(
            format!("{err:#}").contains("more than one shard depth"),
            "expected a mixed-shard-topology error, got {err:#}"
        );
    }

    #[test]
    fn scoped_and_exact_lookups_borrow_the_same_certified_names() {
        let paths = ["a.bin", "data/b.bin", "data/c.bin", "z.bin"];
        let selection = scoped_selection(Path::new("data"));
        for (_tmp, root) in [
            snapshot_repo(LockShardLevels::FLAT, &paths),
            snapshot_repo(LockShardLevels::new(1).unwrap(), &paths),
            crlf_snapshot_repo(&paths),
        ] {
            let snapshot =
                LockSnapshot::at_rev(&layout(&root), &GitRevisionSpec::from("HEAD")).unwrap();
            let parses = crate::lock::test_support::file_validation_parses;
            let before = parses();
            let loaded = snapshot.read_lock().unwrap();
            assert!(
                loaded
                    .ordered_entries(Some(&selection))
                    .map(|row| row.path.as_str())
                    .eq(["data/b.bin", "data/c.bin"])
            );
            let (id, mut first) = loaded.selected_shards(None).next().unwrap();
            let entry = first.next().unwrap();
            assert_eq!(
                LockShardId::for_path(&entry.path.to_owned(), snapshot.shard_levels()),
                id
            );
            for row in loaded.entries() {
                assert_eq!(loaded.find(row.path.as_str()), Some(row));
            }
            assert_eq!(loaded.find("data/absent"), None);
            assert_eq!(parses() - before, snapshot.shards().len());
        }
    }

    #[test]
    fn exact_path_lookups_reuse_the_certified_git_shards() {
        let paths: Vec<String> = (0..40).map(|i| format!("data/f{i:03}.bin")).collect();
        let refs: Vec<_> = paths.iter().map(String::as_str).collect();
        let levels = LockShardLevels::new(2).unwrap();
        let (_tmp, root) = snapshot_repo(levels, &refs);
        let snapshot = LockSnapshot::at_rev(&layout(&root), &"HEAD".into()).unwrap();
        let before = test_support::shard_blob_reads();
        let loaded = snapshot.read_lock().unwrap();
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(
                loaded.find(path).unwrap().oid,
                oid(format!("{:064x}", i + 1))
            );
        }
        assert_eq!(loaded.find("data/absent.bin"), None);
        assert_eq!(
            test_support::shard_blob_reads() - before,
            snapshot.shards().len()
        );
    }

    /// A committed `gat.lock` blob containing invalid UTF-8 must be
    /// reported as a typed invalid-snapshot error, never
    /// silently repaired via lossy replacement-character substitution
    /// (which would corrupt paths/oids instead of failing loudly).
    #[test]
    fn committed_lock_blob_with_invalid_utf8_is_reported_not_lossily_repaired() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        let mut bytes = format!("{}\n", gat_core::lock::VERSION).into_bytes();
        bytes.extend_from_slice("a".repeat(64).as_bytes());
        bytes.extend_from_slice(b"\t\xffbad.bin\n");
        std::fs::write(root.join("gat.lock"), &bytes).unwrap();
        git(&root, &["add", "-A"]);
        commit_all(&root, "invalid utf8 lock");
        let gix_repo = root;
        let snapshot =
            LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD")).unwrap();
        let error = snapshot.read_lock().unwrap_err();
        assert_eq!(error.kind(), LockSnapshotErrorKind::InvalidSnapshot);
        assert!(format!("{error:#}").contains("not valid UTF-8"));
    }

    #[test]
    fn missing_persisted_lock_is_an_empty_snapshot() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("readme.txt"), b"hi").unwrap();
        commit_all(&root, "no lock");
        let gix_repo = root;
        let snapshot =
            LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD")).unwrap();
        assert!(snapshot.is_empty());
        assert!(snapshot.shard_levels().is_flat());
        assert!(snapshot.read_lock().unwrap().is_empty());
    }

    #[test]
    fn staged_snapshot_sees_staged_but_uncommitted_shards() {
        let (tmp, _committed) =
            snapshot_repo(LockShardLevels::new(1).unwrap(), &["a.bin", "data/b.bin"]);
        let root = tmp.path().to_path_buf();

        let mut lock = crate::LockStore::load_all(&root).unwrap();
        lock.upsert(gp("c.bin"), oid(format!("{:064x}", 99)));
        crate::StateStore::publish_repository_for_test(
            &crate::RepositoryLayout::at(root.clone()),
            &lock,
            gat_core::lock::LockShardLevels::new(1).unwrap(),
        )
        .unwrap();
        std::fs::write(root.join("gat.lock.backup"), b"not a shard").unwrap();
        git(&root, &["add", "-A"]);

        let gix_repo = root;
        let staged = LockSnapshot::staged(&layout(&gix_repo)).unwrap();
        assert_eq!(
            staged.shard_levels(),
            gat_core::lock::LockShardLevels::new(1).unwrap()
        );
        let loaded = staged.read_lock().unwrap();
        assert_eq!(paths(&loaded), ["a.bin", "c.bin", "data/b.bin"]);
        assert_eq!(
            loaded.find("c.bin").unwrap().oid,
            gat_core::oid::Oid::from_hex(&format!("{:064x}", 99)).unwrap()
        );
    }

    /// A flat snapshot whose committed `gat.lock` blob is itself CRLF
    /// (not merely checkout-converted -- the blob bytes actually stored
    /// in git are `\r\n`-terminated), the same shape a real
    /// `core.autocrlf=true` `git add` would produce. Every persisted-
    /// state read path (exact, scoped, streaming/merge-walk, and a plain
    /// full traversal) must parse it identically to the canonical LF
    /// case.
    fn crlf_snapshot_repo(paths: &[&str]) -> (tempfile::TempDir, std::path::PathBuf) {
        let (tmp, _committed) = snapshot_repo(LockShardLevels::FLAT, paths);
        let root = tmp.path().to_path_buf();
        let lf = std::fs::read_to_string(root.join("gat.lock")).unwrap();
        let crlf = lf.replace('\n', "\r\n");
        std::fs::write(root.join("gat.lock"), &crlf).unwrap();
        git(&root, &["add", "-A"]);
        commit_all(&root, "crlf lock");
        (tmp, root)
    }

    #[test]
    fn committed_crlf_snapshot_parses_the_same_as_the_lf_committed_one() {
        let (_tmp, gix_repo) = crlf_snapshot_repo(&["a.bin", "data/b.bin", "data/c.bin", "z.bin"]);
        let snapshot =
            LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD")).unwrap();
        let loaded = snapshot.read_lock().unwrap();
        assert_eq!(
            paths(&loaded),
            ["a.bin", "data/b.bin", "data/c.bin", "z.bin"]
        );
    }

    #[test]
    fn staged_crlf_snapshot_parses_the_same_as_the_lf_staged_one() {
        let (tmp, _committed) = crlf_snapshot_repo(&["a.bin", "data/b.bin"]);
        let root = tmp.path().to_path_buf();

        let mut lock = crate::LockStore::load_all(&root).unwrap();
        lock.upsert(gp("c.bin"), oid(format!("{:064x}", 99)));
        crate::StateStore::publish_repository_for_test(
            &crate::RepositoryLayout::at(root.clone()),
            &lock,
            gat_core::lock::LockShardLevels::new(0).unwrap(),
        )
        .unwrap();
        let lf = std::fs::read_to_string(root.join("gat.lock")).unwrap();
        std::fs::write(root.join("gat.lock"), lf.replace('\n', "\r\n")).unwrap();
        git(&root, &["add", "-A"]);

        let gix_repo = root;
        let staged = LockSnapshot::staged(&layout(&gix_repo)).unwrap();
        let loaded = staged.read_lock().unwrap();
        assert_eq!(paths(&loaded), ["a.bin", "c.bin", "data/b.bin"]);
    }

    #[test]
    fn invalid_persisted_shard_reports_the_snapshot_label() {
        let tmp = test_repo();
        let root = tmp.path().to_path_buf();
        std::fs::write(root.join("gat.lock"), "not a lock file\n").unwrap();
        git(&root, &["add", "-A"]);
        commit_all(&root, "bad lock");
        let gix_repo = root;

        let err = LockSnapshot::at_rev(&layout(&gix_repo), &GitRevisionSpec::from("HEAD"))
            .unwrap()
            .read_lock()
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("gat.lock at `HEAD` is not a valid gat lock file"),
            "{err:#}"
        );
        let err = LockSnapshot::staged(&layout(&gix_repo))
            .unwrap()
            .read_lock()
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("staged gat.lock is not a valid gat lock file"),
            "{err:#}"
        );
    }
}

#[cfg(test)]
mod error_tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn invalid_snapshot_retains_typed_source_and_repository_context() {
        let root = Path::new("/repo");
        let source = LockShardId::parse_canonical("gat.lock/not-a-shard").unwrap_err();
        let error = LockSnapshotError::invalid(root, "gat.lock at `HEAD`", source);

        assert_eq!(error.root(), root);
        assert_eq!(error.label(), "gat.lock at `HEAD`");
        assert!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<gat_core::lock::LockShardIdError>())
                .is_some()
        );
    }
}
