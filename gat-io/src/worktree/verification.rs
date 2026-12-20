//! Worktree identity checks. Only regular files can supply object bytes.
//! Metadata may preserve an identity, but publication always checks the
//! digest of the bytes actually staged for the requested object.

use super::{
    Access, Ancestry, Destination, WorktreeCheckout, WorktreeClient, WorktreeGuard,
    WorktreeMutationError, WorktreePathError, WorktreeSource, check_ancestors, confine_read,
    managed_link_matches, resolve_worktree_path,
};
use crate::cache::client::{CacheReuse, RecoveryHistory, ReuseChecks, VerificationGeneration};
use crate::cache::object::{self, CacheProbe, CheckedIngest, FinalizedObject, LocalPublication};
use crate::cache::{CacheClient, CachePresence, CachePublication, CacheWriter, ObjectVerification};
use crate::file_state::{
    CoherentObservation, StatCheck, StatProof, check_stat, coherent_observation,
    stat_proof_from_metadata,
};
use crate::state::{PendingRecovery, ReplacementTargets};
use crate::{MaterializedRow, StateMutation, StateStore, StateStoreError};
use gat_core::lexical_path::GatPath;
use gat_core::lock::Entry;
use gat_core::oid::Oid;
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

type Result<T> = std::result::Result<T, WorktreeMutationError>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub(crate) oid: Oid,
    pub(crate) proof: Option<StatProof>,
}

impl From<&MaterializedRow> for FileIdentity {
    fn from(row: &MaterializedRow) -> Self {
        Self {
            oid: row.oid(),
            proof: row.proof().copied(),
        }
    }
}

impl FileIdentity {
    pub(super) fn contradicted_by(self, actual: Oid, stat: StatProof) -> bool {
        self.oid != actual && self.proof.is_some_and(|proof| proof.matches(&stat))
    }

    /// A coherent digest can refute the stat shortcut even when a file was
    /// edited within a single timestamp tick. Retain the exact refuted row.
    pub(super) fn disproved_by(
        self,
        path: &GatPath,
        actual: Oid,
        stat: StatProof,
    ) -> Option<MaterializedRow> {
        self.contradicted_by(actual, stat).then(|| {
            MaterializedRow::from_entry(
                Entry {
                    path: path.clone(),
                    oid: self.oid,
                },
                self.proof,
            )
        })
    }
}

/// Both identities travel with the path. A file can already contain the
/// new desired bytes even when its size differs from the previous version.
#[derive(Clone, Copy)]
pub enum WorktreeCheck<'a> {
    Desired {
        entry: &'a Entry,
        prior: Option<&'a MaterializedRow>,
    },
    Removed(&'a MaterializedRow),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryMode {
    Preview,
    Publish,
    /// Publish for a later checkout that must recheck the destination.
    PrepareCheckout,
}

/// Validation scope for one ordered pass, shared by all of its windows.
/// A normal cache rebuild needs one source per object. Before replacing
/// working files, each copy of a reconstructed object must prove its bytes.
pub struct WorktreeValidation<'a> {
    cache: &'a CacheClient,
    mode: RecoveryMode,
    policy: ProofPolicy,
    checkpoint: Option<RecoveryCheckpoint<'a>>,
    late: LatePublications,
    // Keep the worker allocation for the pass. A full window can be large
    // enough for a separate OS mapping on every collect and drop.
    results: Vec<VerificationResult>,
    window: Option<CacheWindow>,
}

/// Keep receipts only when an earlier window might need those bytes.
/// A filter collision can retain an extra successful receipt, but only
/// an actual publication can resolve a miss in the final path list.
#[derive(Default)]
struct LatePublications {
    missing: RecoveryHistory,
    recovered: HashSet<Oid>,
}

impl LatePublications {
    fn observe(&mut self, oid: &Oid, status: ObjectVerification) {
        // A later failure supersedes an earlier receipt, including one
        // retained on a filter collision. Corruption needs explicit repair.
        if status != ObjectVerification::Valid {
            self.recovered.remove(oid);
        }
        if status == ObjectVerification::Missing {
            self.missing.insert(oid);
        }
    }

    fn published(&mut self, receipts: &HashSet<Oid>) {
        if !self.missing.is_empty() {
            self.recovered
                .extend(receipts.iter().filter(|oid| self.missing.may_contain(oid)));
        }
    }
}

struct CacheWindow {
    generation: VerificationGeneration,
    objects: HashMap<Oid, ObjectRecovery>,
}

struct RecoveryCheckpoint<'a> {
    store: &'a StateStore,
    targets: ReplacementTargets,
}

/// Metadata can prove a match, but neither a fresh publication nor a
/// retry may use an older version's stat to authorize replacement.
#[derive(Default)]
struct ProofPolicy {
    pending: PendingRecovery,
    rematerialize: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Availability {
    Warm,
    Recovered,
    Missing,
}

impl ProofPolicy {
    const fn recheck_all(&self) -> bool {
        matches!(self.pending, PendingRecovery::Files)
    }

    /// Retiring files have no cache dependency. An interrupted checkout
    /// can still leave one with disproved metadata.
    const fn accepts_match(&self, desired: bool) -> bool {
        !self.recheck_all()
            && !(desired && (self.rematerialize || matches!(self.pending, PendingRecovery::Cache)))
    }

    fn accepts_previous(&self, target: &Oid, availability: Availability) -> bool {
        availability == Availability::Warm
            && match &self.pending {
                PendingRecovery::None => true,
                PendingRecovery::Replacements(ids) => !ids.may_contain(target),
                PendingRecovery::Cache | PendingRecovery::Files => false,
            }
    }

    fn requires_bytes(&self, availability: Availability) -> bool {
        self.recheck_all() || (self.rematerialize && availability != Availability::Warm)
    }
}

impl<'a> WorktreeValidation<'a> {
    /// A trusted ledger needs only the pending cache checks. It has no
    /// working-file recovery or checkpoint to discharge.
    #[must_use]
    pub fn trusted(cache: &'a CacheClient) -> Self {
        Self {
            cache,
            mode: RecoveryMode::Preview,
            policy: ProofPolicy::default(),
            checkpoint: None,
            late: LatePublications::default(),
            results: Vec::new(),
            window: None,
        }
    }

    #[must_use]
    pub const fn cache(&self) -> &'a CacheClient {
        self.cache
    }

    #[cfg(test)]
    pub(crate) fn rebuild(cache: &'a CacheClient) -> Self {
        Self {
            mode: RecoveryMode::Publish,
            policy: ProofPolicy {
                pending: PendingRecovery::Cache,
                ..ProofPolicy::default()
            },
            ..Self::trusted(cache)
        }
    }

    /// Start one ordered pass before opening the checkout cursor. A failed
    /// pass can leave successfully published objects behind. Their presence
    /// alone must never let a retry skip an outstanding file check.
    pub fn begin(
        cache: &'a CacheClient,
        store: Option<&'a StateStore>,
        mode: RecoveryMode,
        rematerialize: bool,
    ) -> std::result::Result<Self, StateStoreError> {
        let resume = match store.map_or(PendingRecovery::None, StateStore::pending_recovery) {
            PendingRecovery::None | PendingRecovery::Replacements(_)
                if cache.object_namespace_missing() =>
            {
                PendingRecovery::Cache
            }
            pending => pending,
        };
        let checkout = store.filter(|_| mode != RecoveryMode::Preview);
        let checkpoint = if let Some(store) = checkout {
            // A clean warm sync still needs no write. Preserve the stronger
            // interruption marker until the ordered walk has completed.
            if rematerialize
                || matches!(
                    resume,
                    PendingRecovery::Files | PendingRecovery::Replacements(_)
                )
                || store.has_dirty()?
            {
                store.set_pending_recovery(PendingRecovery::Files)?;
                Some(RecoveryCheckpoint {
                    store,
                    targets: ReplacementTargets::default(),
                })
            } else {
                store.set_pending_recovery(resume.clone())?;
                None
            }
        } else {
            None
        };
        let policy = ProofPolicy {
            pending: resume,
            rematerialize,
        };
        Ok(Self {
            mode,
            policy,
            checkpoint,
            ..Self::trusted(cache)
        })
    }

    /// Resolve the distinct cache dependencies of the current file window.
    /// A missing object might have been published while checking a sibling.
    /// Only a positive regular-file observation can survive that transition.
    pub fn verify_cache(
        &mut self,
        oids: &[Oid],
    ) -> std::result::Result<Vec<ObjectVerification>, crate::CacheError> {
        let cache = self.cache;
        let window = self
            .window
            .as_ref()
            .filter(|w| w.generation.is_current(cache));
        let statuses =
            cache.verify_checkout(oids, self.policy.rematerialize, |oid| {
                match window?.objects.get(oid)?.probe.get()? {
                    CacheProbe::Regular(stat) => Some(*stat),
                    CacheProbe::Missing | CacheProbe::Unknown => None,
                }
            })?;
        if self.mode != RecoveryMode::Preview {
            for (oid, &status) in oids.iter().zip(&statuses) {
                self.late.observe(oid, status);
                // A follow-up transfer can supply these after the pass ends.
                if status != ObjectVerification::Valid
                    && let Some(checkpoint) = &mut self.checkpoint
                {
                    checkpoint.targets.insert(oid);
                }
            }
        }
        Ok(statuses)
    }

    /// Only a complete traversal discharges the checks begun by this pass.
    /// An older interruption may cover paths outside the current selection.
    /// Returns verified publications that may resolve an earlier cache miss.
    pub fn complete(
        self,
        full_checkout: bool,
    ) -> std::result::Result<HashSet<Oid>, StateStoreError> {
        if let Some(checkpoint) = self.checkpoint {
            // After a full traversal even conflicts have retired their
            // stale proofs. Outstanding cache misses can still need a retry.
            let resume = match self.policy.pending {
                PendingRecovery::Files if full_checkout => PendingRecovery::Cache,
                PendingRecovery::Replacements(_) if full_checkout => PendingRecovery::None,
                pending
                    if !full_checkout
                        && !checkpoint.targets.is_empty()
                        && checkpoint.store.has_dirty()? =>
                {
                    pending.with_replacements(checkpoint.targets)
                }
                pending => pending,
            };
            checkpoint.store.set_pending_recovery(resume)?;
            // Preparation already checked each selected copy. Keep the
            // per-file observations for checkout without forcing a reread.
            if self.mode == RecoveryMode::PrepareCheckout {
                self.cache.published.take();
            }
        }
        Ok(self.late.recovered)
    }

    #[must_use]
    pub const fn checks_proven_files(&self) -> bool {
        !self.policy.accepts_match(true)
    }

    #[must_use]
    pub const fn rematerialize(&self) -> bool {
        self.policy.rematerialize
    }
}

impl RecoveryMode {
    pub(super) fn writer(self, cache: &CacheClient) -> Option<CacheWriter> {
        match self {
            Self::Preview => None,
            Self::Publish | Self::PrepareCheckout => Some(cache.writer()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeStatusKind {
    /// Nothing to lose at this path. Publication checks for obstructions.
    Absent,
    /// A match that needs no more checks before adoption or removal.
    Matches,
    /// The file matches the desired content but the object still needs verification.
    MatchesPendingCache,
    /// The previous content, when the desired object has changed.
    MatchesPrior,
    Differs,
}

pub struct WorktreeFileStatus {
    kind: WorktreeStatusKind,
    guard: WorktreeGuard,
    evidence: FileEvidence,
}

// A matching file can update the ledger. A mismatch can still prove
// ownership under another spelling. These never need storage together.
enum FileEvidence {
    None,
    Change(StateMutation),
    Mismatch(Oid),
    Blocked(PathBuf),
}

impl std::fmt::Debug for WorktreeFileStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorktreeFileStatus")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl WorktreeFileStatus {
    pub(super) const fn new(kind: WorktreeStatusKind, destination: Destination) -> Self {
        Self {
            kind,
            guard: WorktreeGuard(destination),
            evidence: FileEvidence::None,
        }
    }

    #[must_use]
    pub const fn kind(&self) -> WorktreeStatusKind {
        self.kind
    }

    #[must_use]
    pub const fn guard(&self) -> WorktreeGuard {
        self.guard
    }

    fn disproved_stat(&self, check: WorktreeCheck<'_>) -> Option<MaterializedRow> {
        let Destination::Regular(observed) = self.guard.0 else {
            return None;
        };
        let actual = match (&self.evidence, check) {
            (FileEvidence::Mismatch(oid), _) => *oid,
            // Adopting a different checkout also refutes the old digest,
            // even if the operation stops before the adoption is recorded.
            (FileEvidence::Change(_), WorktreeCheck::Desired { entry, .. }) => entry.oid,
            _ => return None,
        };
        let prior = check.prior()?;
        FileIdentity::from(prior).disproved_by(prior.path(), actual, observed)
    }

    /// A newly desired name may refer to a managed file under its former
    /// spelling. Reuse the digest already observed for this destination.
    pub fn recognize_prior(
        &mut self,
        checkout: &mut WorktreeCheckout<'_>,
        cache: &CacheClient,
        path: &GatPath,
        prior: &MaterializedRow,
    ) -> Result<bool> {
        if self.kind != WorktreeStatusKind::Differs {
            return Ok(false);
        }
        let guard = match self.evidence {
            FileEvidence::Mismatch(oid) if oid == prior.oid() => self.guard,
            FileEvidence::None if matches!(self.guard.0, Destination::Vacant) => {
                let link = WorktreeGuard(Destination::ManagedLink(prior.oid()));
                if !link.matches(&confine_read(checkout.root, path)?, cache.objects_dir()) {
                    return Ok(false);
                }
                link
            }
            _ => return Ok(false),
        };
        if !checkout.same_entry(path, prior.path())? {
            return Ok(false);
        }
        self.guard = guard;
        self.kind = WorktreeStatusKind::MatchesPrior;
        Ok(true)
    }

    /// The materialized row or refreshed proof for precisely the file and
    /// desired identity that were checked. A warm match needs no write.
    #[must_use]
    pub fn into_state_change(self) -> Option<StateMutation> {
        match self.evidence {
            FileEvidence::Change(change) => Some(change),
            FileEvidence::None | FileEvidence::Mismatch(_) | FileEvidence::Blocked(_) => None,
        }
    }
}

/// Results are aligned with the requests, including failures. Publications
/// are durable independently of a later path failing reconciliation.
pub struct WorktreeBatch {
    pub files: Vec<Result<WorktreeFileStatus>>,
    pub recovered: HashSet<Oid>,
    /// A failed proof update prevents checkout, but independent objects
    /// already published by workers still count as recovered.
    pub state_error: Option<crate::StateStoreError>,
}

/// A retry can trust a stale stat as soon as the missing object reappears.
/// Workers finalize shared objects, leaving only the rename for the
/// coordinator once all contradictions in this window are durable.
#[derive(Default)]
struct WindowPublications {
    published: Vec<CachePublication>,
    shared: Vec<(usize, FinalizedObject)>,
    disproved: Vec<MaterializedRow>,
}

impl WindowPublications {
    fn push(&mut self, index: usize, publication: LocalPublication) {
        match publication {
            LocalPublication::Published(receipt) => self.published.push(receipt),
            LocalPublication::AfterValidation(object) => self.shared.push((index, object)),
        }
    }

    fn finish(
        mut self,
        root: &Path,
        cache: &CacheClient,
        mut files: Vec<Result<WorktreeFileStatus>>,
    ) -> WorktreeBatch {
        let state_error = if self.disproved.is_empty() {
            None
        } else {
            let layout = crate::RepositoryLayout::at(root.to_path_buf());
            super::DisprovedStats::commit(&layout, &self.disproved).err()
        };
        if state_error.is_none() {
            for (index, object) in self.shared {
                match object.publish_local() {
                    Ok(receipt) => self.published.push(receipt),
                    Err(error) => files[index] = Err(error.into()),
                }
            }
        }
        cache.record_publications(&self.published);
        let recovered = self.published.iter().map(CachePublication::oid).collect();
        WorktreeBatch {
            files,
            recovered,
            state_error,
        }
    }
}

/// Earlier reads prove individual files only while their stats still
/// match. Preview publications can satisfy other paths for the same OID.
pub(super) struct WindowProofs<'a> {
    pub files: Vec<Option<CoherentObservation<Oid>>>,
    pub preview: Option<&'a HashMap<Oid, ObjectVerification>>,
}

impl WorktreeClient<'_> {
    /// A scoped checkout may have replaced a directory with a managed
    /// file while leaving unselected child rows in the ledger. A link
    /// published earlier in this pass may also precede its ledger write.
    /// Never access a child through a symlink.
    pub fn stale_descendant(
        self,
        error: &WorktreeMutationError,
        cache: &CacheClient,
        spellings: &crate::CheckoutSpellings<'_>,
    ) -> std::result::Result<bool, crate::StateStoreError> {
        let WorktreeMutationError::Path(WorktreePathError::SymlinkAncestor { ancestor, .. }) =
            error
        else {
            return Ok(false);
        };
        let Some(parent) = self.relative_ancestor(ancestor) else {
            return Ok(false);
        };
        // Reject unrelated links before consulting the ledger. Only a
        // canonical link to a regular or evicted object rules out children.
        let Ok(link) = std::fs::read_link(ancestor) else {
            return Ok(false);
        };
        let Some(target) = link
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| Oid::from_hex(s).ok())
        else {
            return Ok(false);
        };
        if !managed_link_matches(&link, cache.objects_dir(), &target)
            || cache.presence().inspect_regular(&target).is_err()
        {
            return Ok(false);
        }
        spellings.has_owner(&parent, |path, oid| {
            oid == target
                && (path == &parent || self.checkout().same_entry(&parent, path).unwrap_or(false))
        })
    }

    fn relative_ancestor(self, ancestor: &Path) -> Option<GatPath> {
        GatPath::normalize(ancestor.strip_prefix(self.root).ok()?).ok()
    }

    /// Reconcile a blocked child without inspecting it through its parent.
    /// A regular blocker can be reported at publication. An unselected
    /// symlink must fail immediately, even when no object is available.
    pub fn after_parent_removals<E: From<WorktreeMutationError>>(
        self,
        file: Result<WorktreeFileStatus>,
        removing: impl FnOnce(&GatPath) -> std::result::Result<bool, E>,
    ) -> std::result::Result<WorktreeFileStatus, E> {
        let ancestor = match &file {
            Err(WorktreeMutationError::Path(WorktreePathError::SymlinkAncestor {
                ancestor,
                ..
            })) => ancestor,
            Ok(WorktreeFileStatus {
                evidence: FileEvidence::Blocked(ancestor),
                ..
            }) => ancestor,
            _ => return file.map_err(Into::into),
        };
        if let Some(parent) = self.relative_ancestor(ancestor)
            && removing(&parent)?
        {
            return Ok(WorktreeFileStatus::new(
                WorktreeStatusKind::Absent,
                Destination::Vacant,
            ));
        }
        file.map_err(Into::into)
    }
}

impl WorktreeValidation<'_> {
    /// Recheck a selected parent that obstructs its differently spelled
    /// descendants with the same policy as its row in the ordered walk.
    pub fn verify_removal(
        &self,
        source: &WorktreeSource,
        prior: &MaterializedRow,
    ) -> Result<WorktreeFileStatus> {
        let cache = self.cache;
        let checks = [WorktreeCheck::Removed(prior)];
        let rejected = cache.rejected_staging.borrow();
        let published = cache.published.borrow();
        let recovery = Recovery::new(
            source,
            cache,
            RecoveryMode::Preview,
            &checks,
            None,
            &published,
            &rejected,
        );
        let (file, _) = checks[0].verify(
            &SiblingChecks::default(),
            cache.objects_dir(),
            &recovery,
            &self.policy,
            None,
        )?;
        Ok(file)
    }

    /// Check one bounded window in parallel. The calling thread owns the
    /// proof connection and records all successful publications together.
    /// Mutating passes run under the repository mutation lock.
    /// Workers call `on_match` when a desired match needs no more checks.
    /// The caller resolves the remaining paths after batch cache verification.
    #[must_use]
    pub fn verify_files(
        &mut self,
        source: &WorktreeSource,
        checks: &[WorktreeCheck<'_>],
        on_match: impl Fn() + Sync,
    ) -> WorktreeBatch {
        self.verify_files_while(source, checks, on_match, || ()).0
    }

    /// The caller can advance its own cursor while workers verify these
    /// files. Only the current window may publish or change the ledger.
    #[must_use]
    pub fn verify_files_while<T>(
        &mut self,
        source: &WorktreeSource,
        checks: &[WorktreeCheck<'_>],
        on_match: impl Fn() + Sync,
        prefetch: impl FnOnce() -> T,
    ) -> (WorktreeBatch, T) {
        let proofs = WindowProofs {
            // The preparation pass produces observations for the following
            // checkout. Its own ordered windows never repeat a destination.
            files: match self.mode {
                RecoveryMode::PrepareCheckout => Vec::new(),
                RecoveryMode::Preview | RecoveryMode::Publish => self
                    .cache
                    .worktree_proofs
                    .borrow_mut()
                    .take(&source.root, checks),
            },
            preview: None,
        };
        self.verify_window(source, checks, proofs, on_match, prefetch)
    }

    pub(super) fn verify_window<T>(
        &mut self,
        source: &WorktreeSource,
        checks: &[WorktreeCheck<'_>],
        proofs: WindowProofs<'_>,
        on_match: impl Fn() + Sync,
        prefetch: impl FnOnce() -> T,
    ) -> (WorktreeBatch, T) {
        #[cfg(any(test, feature = "test-support"))]
        super::test_support::record_status_probes(checks.len());

        let cache = self.cache;
        // A lock preview can only simulate publication, even if its
        // caller holds a validation session with write access.
        let mode = if proofs.preview.is_some() {
            RecoveryMode::Preview
        } else {
            self.mode
        };
        let mut rejected = cache.rejected_staging.borrow_mut();
        let published = cache.published.borrow();
        let recovery = Recovery::new(
            source,
            cache,
            mode,
            checks,
            proofs.preview,
            &published,
            &rejected,
        );
        let siblings = SiblingChecks::new(checks, &self.policy);
        let objects = cache.objects_dir();
        let verify = |index: usize| -> VerificationResult {
            let check = checks[index];
            let proof = proofs.files.get(index).copied().flatten();
            let result = check.verify(&siblings, objects, &recovery, &self.policy, proof)?;
            if matches!(check, WorktreeCheck::Desired { .. })
                && result.0.kind() == WorktreeStatusKind::Matches
            {
                on_match();
            }
            Ok(result)
        };
        let next = rayon::in_place_scope(|scope| {
            scope.spawn(|_| {
                (0..checks.len())
                    .into_par_iter()
                    .map(verify)
                    .collect_into_vec(&mut self.results);
            });
            prefetch()
        });

        let mut publications = WindowPublications::default();
        let mut matches = cache.matches.borrow_mut();
        let mut retained =
            (mode == RecoveryMode::PrepareCheckout).then(|| cache.worktree_proofs.borrow_mut());
        let files = self
            .results
            .drain(..)
            .enumerate()
            .map(|(index, result)| {
                let (mut status, mut read) = result?;
                // Only revisit a proven sibling if the worker with the
                // staging claim failed. No worker waits for that file's I/O.
                if let CheckedRead::Alternate(oid) = read
                    && recovery.needs_source(&oid)
                {
                    (status, read) = verify(index)?;
                }
                if let CheckedRead::Observed(read) = read {
                    if let Some(proofs) = &mut retained {
                        checks[index].remember(proofs, &source.root, &read);
                    }
                    if let Some(publication) = read.publication {
                        publications.push(index, publication);
                    }
                }
                if mode == RecoveryMode::Publish
                    && status.kind() == WorktreeStatusKind::Matches
                    && let WorktreeCheck::Desired { entry, .. } = checks[index]
                {
                    matches.insert(&entry.oid);
                }
                if mode != RecoveryMode::Preview
                    && let Some(row) = status.disproved_stat(checks[index])
                {
                    publications.disproved.push(row);
                }
                Ok(status)
            })
            .collect();
        let objects = recovery.objects.into_inner();
        drop(published);
        let mut batch = publications.finish(&source.root, cache, files);
        self.late.published(&batch.recovered);
        if let Some(checkpoint) = &mut self.checkpoint {
            for oid in &batch.recovered {
                checkpoint.targets.insert(oid);
            }
        }
        self.window = objects.map(|mut objects| {
            for (&oid, object) in &mut objects {
                let stage = std::mem::take(
                    object
                        .stage
                        .get_mut()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                if mode != RecoveryMode::Preview {
                    stage.record(oid, &mut rejected);
                } else if stage == Stage::Recovered {
                    batch.recovered.insert(oid);
                }
            }
            CacheWindow {
                generation: cache.generation(),
                objects,
            }
        });
        (batch, next)
    }
}

type VerificationResult = Result<(WorktreeFileStatus, CheckedRead)>;

enum CheckedRead {
    Skipped,
    Observed(FileRead),
    /// Another worker is already staging this proven content.
    Alternate(Oid),
}

/// Siblings can share evidence of absence or a stat-only match for this
/// window. Opening a file or publishing one always checks ancestry afresh.
#[derive(Default)]
struct SiblingChecks<'a> {
    parents: HashMap<&'a str, OnceLock<SharedParent>>,
}

#[derive(Debug, PartialEq, Eq)]
enum SharedParent {
    Missing,
    Directory,
    /// Obstructions and errors need a path-specific diagnostic.
    CheckIndividually,
}

impl<'a> SiblingChecks<'a> {
    fn new(checks: &[WorktreeCheck<'a>], policy: &ProofPolicy) -> Self {
        let mut siblings = Self::default();
        if checks.len() < 2 {
            return siblings;
        }
        // A rebuild or interrupted checkout can require a read of every
        // materialized file. Avoid an extra walk for those files.
        let rechecking = matches!(
            policy.pending,
            PendingRecovery::Cache | PendingRecovery::Files
        );
        // In path order, another sibling is possible only if the next
        // candidate is still under this directory. A child subtree can
        // intervene. Disjoint directories need no allocation or lookup.
        let mut previous = None;
        for check in checks {
            if rechecking && !matches!(check, WorktreeCheck::Desired { prior: None, .. }) {
                continue;
            }
            let Some((prefix, _)) = check.sibling() else {
                continue;
            };
            if let Some(parent) = previous.replace(prefix)
                && prefix.starts_with(parent)
            {
                siblings.parents.entry(parent).or_default();
            }
        }
        siblings
    }

    fn inspect(
        &self,
        root: &Path,
        path: &GatPath,
        check: WorktreeCheck<'_>,
        stat_only: impl FnOnce() -> bool,
    ) -> Result<File> {
        let full = resolve_worktree_path(root, path)?;
        if !self.parents.is_empty()
            && let Some((parent, proof)) = check.sibling()
            && let Some(checked) = self.parents.get(parent)
        {
            let parent = checked.get_or_init(|| match check_ancestors(root, &full, Access::Read) {
                Ok(Ancestry::Missing(_)) => SharedParent::Missing,
                Ok(Ancestry::Directories) => SharedParent::Directory,
                Ok(Ancestry::Obstructed(_)) | Err(_) => SharedParent::CheckIndividually,
            });
            let proof = match (parent, proof) {
                (SharedParent::Missing, _) => return Ok(File::Absent),
                (SharedParent::Directory, Some(proof)) => proof,
                _ => return inspect_leaf(root, path, full, None),
            };
            let metadata = std::fs::symlink_metadata(&full);
            if let Ok(meta) = &metadata
                && let Some(observed) = stat_proof_from_metadata(meta)
                && proof.matches(&observed)
                && stat_only()
            {
                return Ok(File::Regular(RegularFile {
                    full,
                    observed: Some(observed),
                }));
            }
            return inspect_leaf(root, path, full, Some(metadata));
        }
        inspect_leaf(root, path, full, None)
    }
}

impl<'a> WorktreeCheck<'a> {
    fn sibling(self) -> Option<(&'a str, Option<&'a StatProof>)> {
        let Self::Desired { entry, .. } = self else {
            return None;
        };
        let proof = match self.prior() {
            None => None,
            Some(prior) if entry.oid == prior.oid() => Some(prior.proof()?),
            Some(_) => return None,
        };
        let path = entry.path.as_str();
        let prefix = &path[..=path.rfind('/')?];
        Some((prefix, proof))
    }

    fn prior(self) -> Option<&'a MaterializedRow> {
        match self {
            Self::Desired { entry, prior } => prior.filter(|row| row.path() == &entry.path),
            Self::Removed(row) => Some(row),
        }
    }

    fn remember(
        self,
        proofs: &mut super::WorktreeProofs,
        root: &std::sync::Arc<Path>,
        read: &FileRead,
    ) {
        let prior = self.prior().map(FileIdentity::from);
        if let Self::Desired { entry, .. } = self
            && let Some(observation) = read.observation(entry.oid, prior)
        {
            proofs.record(root, entry.path.clone(), entry.oid, prior, observation);
        }
    }

    fn verify(
        self,
        siblings: &SiblingChecks<'_>,
        objects: &Path,
        recovery: &Recovery<'_>,
        policy: &ProofPolicy,
        recovered: Option<CoherentObservation<Oid>>,
    ) -> VerificationResult {
        use WorktreeStatusKind as Kind;
        if recovery.source.is_cancelled() {
            return Err(WorktreeMutationError::Cancelled);
        }
        let (path, target) = match self {
            Self::Desired { entry, .. } => (&entry.path, entry.oid),
            Self::Removed(row) => (row.path(), row.oid()),
        };
        let prior = self.prior();
        let previous = prior.map(MaterializedRow::oid).filter(|oid| *oid != target);
        let desired = matches!(self, Self::Desired { .. });
        let mut observed_file = CheckedRead::Skipped;
        let mut evidence = FileEvidence::None;
        let mut destination = Destination::Vacant;
        let inspected = siblings.inspect(&recovery.source.root, path, self, || {
            policy.accepts_match(desired) || recovery.can_skip_read(&target, policy)
        })?;
        let kind = match inspected {
            File::Absent => Kind::Absent,
            File::Blocked(ancestor) => {
                evidence = FileEvidence::Blocked(ancestor);
                Kind::Absent
            }
            File::Other => Kind::Differs,
            File::Link(full) => {
                let link =
                    std::fs::read_link(full).map_err(|source| WorktreeMutationError::Io {
                        operation: "reading symlink",
                        path: path.to_string(),
                        source,
                    })?;
                if managed_link_matches(&link, objects, &target) {
                    destination = Destination::ManagedLink(target);
                    // A link supplies no bytes of its own. Even a warm
                    // match depends on the target, unless removing it.
                    if desired {
                        Kind::MatchesPendingCache
                    } else {
                        Kind::Matches
                    }
                } else if let Some(oid) = previous
                    && managed_link_matches(&link, objects, &oid)
                {
                    destination = Destination::ManagedLink(oid);
                    Kind::MatchesPrior
                } else {
                    Kind::Differs
                }
            }
            File::Regular(file) => {
                if let Some(proof) = file.observed {
                    destination = Destination::Regular(proof);
                }
                let mut classify = |actual: Oid, matched| {
                    if actual == target {
                        matched
                    } else if Some(actual) == previous {
                        Kind::MatchesPrior
                    } else {
                        evidence = FileEvidence::Mismatch(actual);
                        Kind::Differs
                    }
                };
                let observed = recovered.filter(|read| {
                    check_stat(Some(&read.proof), file.observed) == StatCheck::Proven
                });
                if let Some(read) = observed {
                    classify(read.value, Kind::MatchesPendingCache)
                } else {
                    match file.compare(target, prior.map(FileIdentity::from)) {
                        // Only a warm target with no outstanding publication
                        // can rely on the previous checkout's metadata.
                        FileMatch::Previous
                            if policy.accepts_previous(&target, recovery.availability(&target)) =>
                        {
                            Kind::MatchesPrior
                        }
                        FileMatch::DifferentSize => Kind::Differs,
                        FileMatch::Desired(_) if policy.accepts_match(desired) => Kind::Matches,
                        known => {
                            let read = if desired {
                                let Some(read) = recovery.verify(&file, target, known, policy)?
                                else {
                                    let status = WorktreeFileStatus::new(
                                        Kind::MatchesPendingCache,
                                        destination,
                                    );
                                    return Ok((status, CheckedRead::Alternate(target)));
                                };
                                read
                            } else {
                                file.hash()?
                            };
                            destination = Destination::Regular(read.proof);
                            // A warm regular file stands alone. Publication also
                            // proves the exact bytes stored for this object.
                            let warm = prior.is_some()
                                && previous.is_none()
                                && policy.accepts_match(desired);
                            let matched = if desired && !warm && read.publication.is_none() {
                                Kind::MatchesPendingCache
                            } else {
                                Kind::Matches
                            };
                            let kind = classify(read.oid, matched);
                            observed_file = CheckedRead::Observed(read);
                            kind
                        }
                    }
                }
            }
        };
        let mut status = WorktreeFileStatus::new(kind, destination);
        status.evidence = evidence;
        if let Self::Desired { entry, .. } = self
            && matches!(kind, Kind::Matches | Kind::MatchesPendingCache)
        {
            let proof = match destination {
                Destination::Regular(proof) => Some(proof),
                Destination::Vacant | Destination::ManagedLink(_) => None,
            };
            if let Some(change) = record_match(entry, prior, proof) {
                status.evidence = FileEvidence::Change(change);
            }
        }
        Ok((status, observed_file))
    }
}

/// Rebuilding the cache from an unchanged file leaves its proof intact.
fn record_match(
    entry: &Entry,
    prior: Option<&MaterializedRow>,
    observed: Option<StatProof>,
) -> Option<StateMutation> {
    let Some(prior) = prior.filter(|row| row.oid() == entry.oid) else {
        return Some(StateMutation::upsert(MaterializedRow::from_entry(
            entry.clone(),
            observed,
        )));
    };
    let proof = observed?;
    if prior.proof().is_some_and(|old| proof.matches(old)) {
        return None;
    }
    Some(StateMutation::refresh_stat(entry.path.clone(), proof))
}

enum File {
    Absent,
    Blocked(PathBuf),
    Other,
    Link(PathBuf),
    Regular(RegularFile),
}

struct RegularFile {
    full: PathBuf,
    observed: Option<StatProof>,
}

pub(super) struct FileRead {
    pub(super) oid: Oid,
    pub(super) proof: StatProof,
    pub(super) publication: Option<LocalPublication>,
}

impl FileRead {
    /// Only a stat proving the desired bytes can stand in for this read.
    /// Keep both edits and confirmed older versions for the checkout pass.
    pub(super) fn observation(
        &self,
        target: Oid,
        prior: Option<FileIdentity>,
    ) -> Option<CoherentObservation<Oid>> {
        let identity = FileIdentity {
            oid: self.oid,
            proof: Some(self.proof),
        };
        (self.oid != target || prior != Some(identity)).then_some(CoherentObservation {
            value: self.oid,
            proof: self.proof,
        })
    }
}

/// What the current stat proves about the file at this path, relative
/// to the requested content. A change in size only rules out the previous
/// digest, which may be different from the one requested now.
enum FileMatch {
    Desired(StatProof),
    Previous,
    DifferentSize,
    Unknown,
}

impl RegularFile {
    fn compare(&self, target: Oid, prior: Option<FileIdentity>) -> FileMatch {
        let Some(FileIdentity {
            oid,
            proof: Some(proof),
        }) = prior
        else {
            return FileMatch::Unknown;
        };
        match check_stat(Some(&proof), self.observed) {
            StatCheck::Proven if oid == target => FileMatch::Desired(proof),
            StatCheck::Proven => FileMatch::Previous,
            StatCheck::SizeMismatch if oid == target => FileMatch::DifferentSize,
            StatCheck::SizeMismatch | StatCheck::Unknown => FileMatch::Unknown,
        }
    }

    fn hash(&self) -> Result<FileRead> {
        self.hash_with(|path, size| Ok(object::hash_file_oid(path, size)?))
    }

    fn hash_with(&self, hash: impl FnOnce(&Path, u64) -> Result<Oid>) -> Result<FileRead> {
        let read = coherent_observation(&self.full, |before| hash(&self.full, before.size))?;
        Ok(FileRead {
            oid: read.value,
            proof: read.proof,
            publication: None,
        })
    }

    /// Read once. A source rewrite invalidates the observation before
    /// publication. A mismatch still supplies a digest for deciding whether
    /// this is the previous version or a local edit.
    fn stage(
        &self,
        writer: &CacheWriter,
        expected: Oid,
        defer: bool,
        cancelled: impl Fn() -> bool,
    ) -> Result<Option<FileRead>> {
        let staged = coherent_observation(&self.full, |before| {
            writer
                .stage_candidate(&self.full, before.size, &cancelled)
                .map_err(WorktreeMutationError::from)
        })?;
        let Some(ingest) = staged.value else {
            return Ok(None);
        };
        let Some(result) = ingest.check_unless_cancelled(expected, cancelled)? else {
            return Ok(None);
        };
        let (actual, publication) = match result {
            CheckedIngest::Mismatch(actual) => (actual, None),
            CheckedIngest::Verified(object) => (expected, Some(object.prepare(defer)?)),
        };
        Ok(Some(FileRead {
            oid: actual,
            proof: staged.proof,
            publication,
        }))
    }
}

/// Selection, verification and recovery must agree about what constitutes a
/// regular file. In particular a cache symlink can never supply bytes.
fn inspect(root: &Path, path: &GatPath) -> Result<File> {
    inspect_leaf(root, path, resolve_worktree_path(root, path)?, None)
}

/// A sibling probe can classify the leaf, including a missing one. It
/// cannot authorize opening it. Every content read additionally checks
/// the regular file's metadata immediately before and after the read.
fn inspect_leaf(
    root: &Path,
    path: &GatPath,
    full: PathBuf,
    probe: Option<std::io::Result<std::fs::Metadata>>,
) -> Result<File> {
    match check_ancestors(root, &full, Access::Read)? {
        Ancestry::Missing(_) => return Ok(File::Absent),
        Ancestry::Obstructed(ancestor) => return Ok(File::Blocked(ancestor)),
        Ancestry::Directories => {}
    }
    match probe.unwrap_or_else(|| std::fs::symlink_metadata(&full)) {
        Ok(meta) if meta.is_file() => Ok(File::Regular(RegularFile {
            full,
            observed: stat_proof_from_metadata(&meta),
        })),
        Ok(meta) if meta.is_symlink() => Ok(File::Link(full)),
        Ok(meta) if meta.is_dir() => Ok(File::Absent),
        Ok(_) => Ok(File::Other),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(File::Absent)
        }
        Err(source) => Err(WorktreeMutationError::Io {
            operation: "reading",
            path: path.to_string(),
            source,
        }),
    }
}

pub(crate) enum FileReuse {
    Match(StatProof, CacheReuse),
    /// Keep a coherent mismatch even if staging the new version fails.
    Changed(Oid, StatProof),
    /// A size-compatible file from a different checkout may be a new edit.
    /// Decide reuse from the staged digest rather than a separate hash.
    CheckStaged,
    Ingest,
}

pub(crate) fn check_regular_file(
    root: &Path,
    path: &GatPath,
    expected: Oid,
    prior: Option<FileIdentity>,
    objects: &ReuseChecks<'_>,
) -> Result<FileReuse> {
    let File::Regular(file) = inspect(root, path)? else {
        return Ok(FileReuse::Ingest);
    };
    match file.compare(expected, prior) {
        FileMatch::Desired(proof) => match objects.check(&expected)? {
            Some(CacheReuse::Existing) => return Ok(FileReuse::Match(proof, CacheReuse::Existing)),
            None => return Ok(FileReuse::Ingest),
            // A sibling can restore the object, but only a read of this file
            // can justify accepting it as a pending match.
            Some(CacheReuse::Pending) => {}
        },
        FileMatch::Previous | FileMatch::DifferentSize => return Ok(FileReuse::Ingest),
        FileMatch::Unknown => {
            if !objects.should_hash(&expected, file.observed.map(|stat| stat.size)) {
                return Ok(FileReuse::Ingest);
            }
            if prior.is_some_and(|identity| identity.oid != expected) {
                return Ok(FileReuse::CheckStaged);
            }
        }
    }
    let read = file.hash()?;
    if read.oid != expected {
        return Ok(FileReuse::Changed(read.oid, read.proof));
    }
    Ok(objects
        .check(&expected)?
        .map_or(FileReuse::Ingest, |reuse| {
            FileReuse::Match(read.proof, reuse)
        }))
}

impl WorktreeSource {
    /// A proven previous version cannot supply this object. Every actual
    /// publication still requires a coherent read and a matching digest.
    pub(super) fn read_source(
        &self,
        stage: &mut Stage,
        writer: Option<&CacheWriter>,
        path: &GatPath,
        prior: Option<FileIdentity>,
        expected: Oid,
    ) -> crate::CacheResult<Option<FileRead>> {
        let Ok(File::Regular(file)) = inspect(&self.root, path) else {
            return Ok(None);
        };
        if matches!(
            file.compare(expected, prior),
            FileMatch::Previous | FileMatch::DifferentSize
        ) {
            return Ok(None);
        }
        let candidate = RecoveryCandidate {
            source: self,
            file: &file,
            writer,
            target: expected,
            shared: false,
        };
        match candidate.recover(stage) {
            Ok(read) => Ok(Some(read)),
            Err(WorktreeMutationError::Cache(error)) if error.is_unreadable_source() => Ok(None),
            Err(WorktreeMutationError::Cache(error)) => Err(error),
            Err(_) => Ok(None),
        }
    }
}

/// Each object has one lazy presence check and at most one staging file.
/// The common case reads each working file once. Only a sibling replacing
/// a mismatching source needs to be read again to stage its verified bytes.
struct Recovery<'a> {
    source: &'a WorktreeSource,
    presence: CachePresence,
    writer: Option<CacheWriter>,
    checks: &'a [WorktreeCheck<'a>],
    preview: Option<&'a HashMap<Oid, ObjectVerification>>,
    published: &'a RecoveryHistory,
    rejected: &'a HashSet<Oid>,
    objects: OnceLock<HashMap<Oid, ObjectRecovery>>,
}

#[derive(Default)]
struct ObjectRecovery {
    shared: bool,
    probe: OnceLock<CacheProbe>,
    stage: Mutex<Stage>,
}

impl ObjectRecovery {
    fn missing(&self, presence: &CachePresence, target: &Oid) -> bool {
        matches!(
            self.probe.get_or_init(|| presence.probe(target)),
            CacheProbe::Missing
        )
    }
}

/// One speculative write per missing object. Keep this state across source
/// pages. After a miss only a matching digest merits another staging file.
#[derive(Default, PartialEq, Eq)]
pub(super) enum Stage {
    #[default]
    Untried,
    NeedMatch,
    Recovered,
}

impl Stage {
    pub(super) fn resume(oid: &Oid, rejected: &HashSet<Oid>) -> Self {
        if rejected.contains(oid) {
            Self::NeedMatch
        } else {
            Self::Untried
        }
    }

    fn record(self, oid: Oid, rejected: &mut HashSet<Oid>) {
        match self {
            Self::Untried => {}
            Self::NeedMatch => {
                rejected.insert(oid);
            }
            Self::Recovered => {
                rejected.remove(&oid);
            }
        }
    }
}

/// The same read policy serves an exclusive search across pages and a
/// shared claim among workers. Only the latter needs synchronization.
struct RecoveryCandidate<'a> {
    source: &'a WorktreeSource,
    file: &'a RegularFile,
    writer: Option<&'a CacheWriter>,
    target: Oid,
    shared: bool,
}

impl RecoveryCandidate<'_> {
    fn hash(&self) -> Result<FileRead> {
        self.file.hash_with(|path, size| {
            object::hash_candidate(path, size, || self.source.is_cancelled())?
                .ok_or(WorktreeMutationError::Cancelled)
        })
    }

    fn recover(&self, state: &mut Stage) -> Result<FileRead> {
        if self.source.is_cancelled() {
            return Err(WorktreeMutationError::Cancelled);
        }
        if *state == Stage::Untried {
            *state = Stage::NeedMatch;
            if let Some(writer) = self.writer {
                return self.publish(state, writer);
            }
        }
        self.after_hash(state, self.hash()?)
    }

    /// Siblings can hash concurrently. Recheck the claim before a second
    /// read, as another worker may already have published this object.
    fn after_hash(&self, state: &mut Stage, read: FileRead) -> Result<FileRead> {
        if read.oid == self.target && *state != Stage::Recovered {
            if let Some(writer) = self.writer {
                // The first read may have finished well before we acquired
                // the claim. Recheck confinement before reopening the file.
                check_ancestors(&self.source.root, &self.file.full, Access::Read)?;
                return self.publish(state, writer);
            }
            *state = Stage::Recovered;
        }
        Ok(read)
    }

    fn publish(&self, state: &mut Stage, writer: &CacheWriter) -> Result<FileRead> {
        let read = self
            .file
            .stage(writer, self.target, self.shared, || {
                self.source.is_cancelled()
            })?
            .ok_or(WorktreeMutationError::Cancelled)?;
        if read.oid == self.target {
            *state = Stage::Recovered;
        }
        Ok(read)
    }
}

impl<'a> Recovery<'a> {
    fn new(
        source: &'a WorktreeSource,
        cache: &CacheClient,
        mode: RecoveryMode,
        checks: &'a [WorktreeCheck<'a>],
        preview: Option<&'a HashMap<Oid, ObjectVerification>>,
        published: &'a RecoveryHistory,
        rejected: &'a HashSet<Oid>,
    ) -> Self {
        Self {
            source,
            presence: cache.presence(),
            writer: mode.writer(cache),
            checks,
            preview,
            published,
            rejected,
            objects: OnceLock::new(),
        }
    }

    /// Warm and empty windows need no per-object coordination at all.
    fn object(&self, oid: &Oid) -> &ObjectRecovery {
        let objects = self.objects.get_or_init(|| {
            let mut objects = HashMap::<_, ObjectRecovery>::with_capacity(self.checks.len());
            for check in self.checks {
                if let WorktreeCheck::Desired { entry, .. } = check {
                    objects
                        .entry(entry.oid)
                        .and_modify(|group| group.shared = true)
                        .or_insert_with(|| ObjectRecovery {
                            stage: Mutex::new(Stage::resume(&entry.oid, self.rejected)),
                            ..ObjectRecovery::default()
                        });
                }
            }
            objects
        });
        &objects[oid]
    }

    fn availability(&self, target: &Oid) -> Availability {
        let preview = self.preview.and_then(|map| map.get(target));
        if preview == Some(&ObjectVerification::Valid) {
            return Availability::Recovered;
        }
        if self.object(target).missing(&self.presence, target) {
            return Availability::Missing;
        }
        if preview.is_some() || self.published.may_contain(target) {
            Availability::Recovered
        } else {
            Availability::Warm
        }
    }

    /// Only stat-only hits can share an ancestor walk. If recovery may
    /// need to open a file, inspect its complete ancestry first.
    fn can_skip_read(&self, target: &Oid, policy: &ProofPolicy) -> bool {
        let availability = self.availability(target);
        availability != Availability::Missing && !policy.requires_bytes(availability)
    }

    fn needs_source(&self, target: &Oid) -> bool {
        *self
            .object(target)
            .stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            == Stage::NeedMatch
    }

    /// A busy claim can defer a proven copy. Unproven siblings always
    /// check their own bytes, even after another source wins.
    fn verify(
        &self,
        file: &RegularFile,
        target: Oid,
        known: FileMatch,
        policy: &ProofPolicy,
    ) -> Result<Option<FileRead>> {
        let availability = self.availability(&target);
        let proven = match known {
            FileMatch::Desired(proof) if !policy.requires_bytes(availability) => Some(FileRead {
                oid: target,
                proof,
                publication: None,
            }),
            _ => None,
        };
        if availability != Availability::Missing {
            return proven.map_or_else(|| file.hash(), Ok).map(Some);
        }
        let object = self.object(&target);

        // A proven sibling only needs its stat. If the selected source is
        // unreadable, the next sibling can take its place. An unproven file
        // must always validate its own bytes, even after another copy wins.
        let candidate = RecoveryCandidate {
            source: self.source,
            file,
            writer: self.writer.as_ref(),
            target,
            shared: object.shared,
        };
        let stage = &object.stage;
        if let Some(proof) = proven {
            let Ok(mut state) = stage.try_lock() else {
                return Ok(None);
            };
            if *state == Stage::Recovered {
                return Ok(Some(proof));
            }
            return match candidate.recover(&mut state) {
                Err(WorktreeMutationError::Cache(error)) if error.is_unreadable_source() => {
                    Ok(Some(proof))
                }
                result => result.map(Some),
            };
        }
        // An older version is unlikely to supply the desired bytes. Leave
        // the speculative write to another copy unless this digest matches.
        if !matches!(known, FileMatch::Previous)
            && let Ok(mut state) = stage.try_lock()
            && *state == Stage::Untried
        {
            return candidate.recover(&mut state).map(Some);
        }
        let read = candidate.hash()?;
        if read.oid != target {
            return Ok(Some(read));
        }
        let mut state = stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        candidate.after_hash(&mut state, read).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_verified_late_publication_can_resolve_an_earlier_miss() {
        let missing = Oid::from_bytes([1; 32]);
        let mut bytes = *missing.as_bytes();
        bytes[31] ^= 1;
        let collision = Oid::from_bytes(bytes);
        let unrelated = Oid::from_bytes([2; 32]);
        let mut late = LatePublications::default();
        late.published(&HashSet::from([missing]));
        assert!(late.recovered.is_empty());
        late.observe(&missing, ObjectVerification::Missing);
        assert!(late.missing.may_contain(&collision));
        late.published(&HashSet::from([unrelated, collision]));
        assert_eq!(late.recovered, HashSet::from([collision]));
        late.observe(&collision, ObjectVerification::Missing);
        late.published(&HashSet::from([missing]));
        assert_eq!(late.recovered, HashSet::from([missing]));
        late.observe(&missing, ObjectVerification::Corrupt);
        assert!(late.recovered.is_empty());
    }

    #[test]
    fn a_replacement_reuses_the_cache_probe_only_with_a_matching_proof() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_owned());
        let root = layout.resolve_cache_root(None);
        let (object, receipt) = root.writer().ingest(&b"new"[..]).unwrap();
        root.open_client().record_publications(&[receipt]);
        let desired = Entry {
            path: GatPath::parse_canonical("file").unwrap(),
            oid: object.oid,
        };
        let file = tmp.path().join("file");
        std::fs::write(&file, b"old").unwrap();
        let prior = MaterializedRow::from_entry(
            Entry {
                path: desired.path.clone(),
                oid: Oid::from_bytes(*blake3::hash(b"old").as_bytes()),
            },
            crate::file_state::observe_regular_file_no_follow(&file),
        );
        let checks = [WorktreeCheck::Desired {
            entry: &desired,
            prior: Some(&prior),
        }];
        for stale in [false, true] {
            if stale {
                // Same size, different bytes and mtime. A presence hit
                // cannot supply either a valid status or a verified size.
                root.make_object_writable_for_test(&object.oid).unwrap();
                let path = root.object_path_for_test(&object.oid);
                std::fs::write(&path, b"bad").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(path)
                    .unwrap()
                    .set_modified(std::time::UNIX_EPOCH)
                    .unwrap();
            }
            for rematerialize in [false, true] {
                let cache = root.open_client();
                let mut validation =
                    WorktreeValidation::begin(&cache, None, RecoveryMode::Preview, rematerialize)
                        .unwrap();
                let batch =
                    validation.verify_files(&layout.worktree_client().source(), &checks, || {});
                assert_eq!(
                    batch.files[0].as_ref().unwrap().kind(),
                    WorktreeStatusKind::MatchesPrior
                );
                assert!(matches!(
                    validation.window.as_ref().unwrap().objects[&object.oid]
                        .probe
                        .get(),
                    Some(CacheProbe::Regular(_))
                ));
                let expected = if stale {
                    ObjectVerification::Corrupt
                } else {
                    ObjectVerification::Valid
                };
                assert_eq!(validation.verify_cache(&[object.oid]).unwrap(), [expected]);
                assert_eq!(
                    cache.object(&object.oid).verified_size(),
                    (!rematerialize && !stale).then_some(3)
                );
            }
        }
    }

    #[test]
    fn checkout_probes_expire_with_their_cache_generation() {
        for foreign in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let layout = crate::RepositoryLayout::at(tmp.path().to_owned());
            let root = layout.resolve_cache_root(None);
            let (object, receipt) = root.writer().ingest(&b"bytes"[..]).unwrap();
            let client = root.open_client();
            client.record_publications(&[receipt]);
            let entry = Entry {
                path: GatPath::parse_canonical("file").unwrap(),
                oid: object.oid,
            };
            std::fs::write(tmp.path().join("file"), b"bytes").unwrap();
            let mut validation =
                WorktreeValidation::begin(&client, None, RecoveryMode::Preview, true).unwrap();
            let batch = validation.verify_files(
                &layout.worktree_client().source(),
                &[WorktreeCheck::Desired {
                    entry: &entry,
                    prior: None,
                }],
                || {},
            );
            assert!(batch.files[0].is_ok());
            assert_eq!(
                validation.verify_cache(&[entry.oid]).unwrap(),
                [ObjectVerification::Valid]
            );

            // The persisted proof still matches the old probe. Another
            // client or an invalidated ticket must inspect the leaf anew.
            root.make_object_writable_for_test(&entry.oid).unwrap();
            std::fs::remove_file(root.object_path_for_test(&entry.oid)).unwrap();
            let next = root.open_client();
            let mut other = WorktreeValidation::trusted(&next);
            let pass = if foreign {
                other.window = validation.window.take();
                &mut other
            } else {
                client.remove_proofs(&[Oid::from_bytes([7; 32])]).unwrap();
                &mut validation
            };
            assert_eq!(
                pass.verify_cache(&[entry.oid]).unwrap(),
                [ObjectVerification::Missing]
            );
        }
    }

    #[test]
    fn verification_reuses_worker_storage_without_carrying_over_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_owned());
        let _lock = crate::RepoLock::acquire_repository(&layout).unwrap();
        let cache = layout.resolve_cache_root(None).open_client();
        let source = layout.worktree_client().source();
        let oid = Oid::from_bytes(*blake3::hash(b"old").as_bytes());
        let entries = ["a", "b", "c"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid,
        });
        let checks = entries
            .each_ref()
            .map(|entry| WorktreeCheck::Desired { entry, prior: None });
        std::fs::write(tmp.path().join("a"), b"old").unwrap();
        std::fs::write(tmp.path().join("c"), b"new").unwrap();

        let mut pass = WorktreeValidation::rebuild(&cache);
        let first = pass.verify_files(&source, &checks[..2], || {});
        assert_eq!(first.recovered, HashSet::from([oid]));
        assert!(pass.results.is_empty());
        assert!(pass.results.capacity() >= 2);
        let storage = pass.results.as_ptr();

        let last = pass.verify_files(&source, &checks[2..], || {});
        assert!(pass.results.is_empty());
        assert_eq!(pass.results.as_ptr(), storage);
        assert!(last.recovered.is_empty());
        assert_eq!(last.files.len(), 1);
        assert_eq!(
            last.files[0].as_ref().unwrap().kind(),
            WorktreeStatusKind::Differs
        );
        assert_eq!(
            first.files[1].as_ref().unwrap().kind(),
            WorktreeStatusKind::Absent
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_managed_link_only_owns_its_physical_spellings() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = crate::RepositoryLayout::at(tmp.path().to_owned());
        let cache = layout.resolve_cache_root(None).open_client();
        let entry = Entry {
            path: GatPath::parse_canonical("Data").unwrap(),
            oid: Oid::from_bytes(*blake3::hash(b"payload").as_bytes()),
        };
        let target = object::cache_path_oid(cache.objects_dir(), &entry.oid);
        std::os::unix::fs::symlink(&target, tmp.path().join("Data")).unwrap();
        let alias = tmp.path().join("data");
        let same_entry = alias.is_symlink();
        if !same_entry {
            // Two different symlinks can point at exactly the same object.
            std::os::unix::fs::symlink(&target, &alias).unwrap();
        }
        let mut store = crate::StateStore::open(&layout).unwrap();
        store
            .apply_batch(&[StateMutation::upsert(MaterializedRow::from_entry(
                entry, None,
            ))])
            .unwrap();
        let spellings = crate::CheckoutSpellings::new(&store, None);
        let child = GatPath::parse_canonical("data/item").unwrap();
        let Err(error) = inspect(tmp.path(), &child) else {
            panic!("a child must never be inspected through a symlink")
        };
        let stale = layout
            .worktree_client()
            .stale_descendant(&error, &cache, &spellings)
            .unwrap();
        assert_eq!(stale, same_entry);
    }

    #[test]
    fn sibling_checks_skip_disjoint_directories_and_span_child_subtrees() {
        let entries =
            ["a/first", "a/folder/item", "a/last", "ab/item", "abc/item"].map(|name| Entry {
                path: GatPath::parse_canonical(name).unwrap(),
                oid: Oid::from_bytes([1; 32]),
            });
        let proof = StatProof::for_test(1, 0, 0);
        let rows = entries
            .each_ref()
            .map(|entry| MaterializedRow::from_entry(entry.clone(), Some(proof)));
        let checks = [0, 1, 2, 3, 4].map(|i| WorktreeCheck::Desired {
            entry: &entries[i],
            prior: Some(&rows[i]),
        });
        let policy = ProofPolicy::default();
        assert!(SiblingChecks::new(&checks[2..], &policy).parents.is_empty());
        let siblings = SiblingChecks::new(&checks, &policy);
        assert_eq!(siblings.parents.len(), 1);
        assert!(siblings.parents.contains_key("a/"));
    }

    #[test]
    fn new_paths_share_a_missing_directory_only_within_the_window() {
        let tmp = tempfile::tempdir().unwrap();
        let entries = ["a/b/first", "a/b/second"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes(*blake3::hash(b"data").as_bytes()),
        });
        let checks = entries
            .each_ref()
            .map(|entry| WorktreeCheck::Desired { entry, prior: None });
        let policy = ProofPolicy {
            pending: PendingRecovery::Cache,
            ..ProofPolicy::default()
        };
        let siblings = SiblingChecks::new(&checks, &policy);
        for (check, entry) in checks.into_iter().zip(&entries) {
            assert!(matches!(
                siblings.inspect(tmp.path(), &entry.path, check, || false),
                Ok(File::Absent)
            ));
        }
        assert_eq!(siblings.parents["a/b/"].get(), Some(&SharedParent::Missing));

        std::fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        std::fs::write(tmp.path().join("a/b/second"), b"new edit").unwrap();
        let next = SiblingChecks::new(&checks, &policy);
        assert!(matches!(
            next.inspect(tmp.path(), &entries[1].path, checks[1], || false),
            Ok(File::Regular(_))
        ));
    }

    #[test]
    fn materialized_siblings_share_a_directory_check_for_stat_matches_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let entries = ["a/b/first", "a/b/second"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes(*blake3::hash(b"data").as_bytes()),
        });
        let rows = entries.each_ref().map(|entry| {
            let full = root.join(entry.path.as_str());
            std::fs::write(&full, b"data").unwrap();
            let proof = crate::file_state::observe_regular_file_no_follow(&full);
            MaterializedRow::from_entry(entry.clone(), proof)
        });
        let checks = [0, 1].map(|i| WorktreeCheck::Desired {
            entry: &entries[i],
            prior: Some(&rows[i]),
        });
        for rematerialize in [false, true] {
            let warm = ProofPolicy {
                rematerialize,
                ..ProofPolicy::default()
            };
            assert_eq!(SiblingChecks::new(&checks, &warm).parents.len(), 1);
            for pending in [PendingRecovery::Cache, PendingRecovery::Files] {
                let policy = ProofPolicy {
                    pending,
                    rematerialize,
                };
                assert!(SiblingChecks::new(&checks, &policy).parents.is_empty());
            }
        }
        let siblings = SiblingChecks::new(&checks, &ProofPolicy::default());
        for (check, entry) in checks.into_iter().zip(&entries) {
            assert!(matches!(
                siblings.inspect(root, &entry.path, check, || true),
                Ok(File::Regular(_))
            ));
        }
        assert_eq!(
            siblings.parents["a/b/"].get(),
            Some(&SharedParent::Directory)
        );

        #[cfg(unix)]
        {
            // Reusing a directory observation must never authorize a read
            // through a link installed since the previous sibling.
            let external = tempfile::tempdir().unwrap();
            std::fs::write(external.path().join("second"), b"outside").unwrap();
            std::fs::rename(root.join("a/b"), root.join("saved")).unwrap();
            std::os::unix::fs::symlink(external.path(), root.join("a/b")).unwrap();
            // Both the missing first leaf and the changed second leaf
            // must recheck the parent before acting on the observation.
            for (check, entry) in checks.into_iter().zip(&entries) {
                assert!(matches!(
                    siblings.inspect(root, &entry.path, check, || true),
                    Err(WorktreeMutationError::Path(
                        WorktreePathError::SymlinkAncestor { .. }
                    ))
                ));
            }
        }
    }
}
