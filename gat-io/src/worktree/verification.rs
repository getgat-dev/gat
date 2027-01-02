//! Worktree identity checks. Only regular files can supply object bytes.
//! Metadata may preserve an identity, but publication always checks the
//! digest of the bytes actually staged for the requested object.

mod window;

use super::{
    Access, Ancestry, Destination, WorktreeCheckout, WorktreeClient, WorktreeGuard,
    WorktreeMutationError, WorktreePathError, WorktreeSource, check_ancestors, confine_read,
    resolve_worktree_path,
};
use crate::cache::client::{CacheReuse, RecoveryHistory, ReuseChecks, VerificationGeneration};
use crate::cache::object::{self, CacheProbe, CheckedIngest, LocalPublication};
use crate::cache::{
    CacheClient, CachePresenceChecker, CacheWriter, ObjectVerification, StagingWindow,
};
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

/// Content last recorded for a file, with the private stat proof that can
/// spare a read of it. The path always comes from the row that carries it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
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
    #[must_use]
    pub const fn oid(&self) -> Oid {
        self.oid
    }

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
        prior: Option<&'a FileIdentity>,
    },
    Removed(&'a MaterializedRow),
    /// A path about to leave the lock. Nothing publishes its content again,
    /// so either identity makes the file expendable, cached or not.
    Untracked {
        entry: &'a Entry,
        prior: Option<&'a FileIdentity>,
    },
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
    staging_limit: u64,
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

    fn accepts_previous(&self, target: &Oid, desired: bool) -> bool {
        match &self.pending {
            PendingRecovery::None => true,
            PendingRecovery::Replacements(ids) => !ids.may_contain(target),
            PendingRecovery::Cache => !desired,
            PendingRecovery::Files => false,
        }
    }

    fn requires_bytes(&self, availability: Availability) -> bool {
        self.recheck_all() || (self.rematerialize && availability != Availability::Warm)
    }
}

impl<'a> WorktreeValidation<'a> {
    /// Read-only checks with no ledger, and so nothing to resume or record.
    pub(crate) fn unscoped(cache: &'a CacheClient) -> Self {
        Self {
            cache,
            mode: RecoveryMode::Preview,
            policy: ProofPolicy::default(),
            checkpoint: None,
            late: LatePublications::default(),
            results: Vec::new(),
            window: None,
            staging_limit: StagingWindow::DEFAULT_LIMIT,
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
            ..Self::unscoped(cache)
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
            ..Self::unscoped(cache)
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
    /// Content Gat may replace: the previous version, or a link to where the
    /// desired object used to be.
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
        check.prior()?.disproved_by(check.path(), actual, observed)
    }

    /// A newly desired name may refer to a managed file under its former
    /// spelling. Reuse the digest already observed for this destination.
    pub fn recognize_prior(
        &mut self,
        checkout: &WorktreeCheckout<'_>,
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
                if !link.matches(&confine_read(checkout.root, path)?) {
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
        // link to a regular or evicted object rules out children.
        let Ok(link) = std::fs::read_link(ancestor) else {
            return Ok(false);
        };
        let Some(target) = crate::cache::object_at(&link) else {
            return Ok(false);
        };
        if cache.presence().inspect_regular(&target).is_err() {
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
            self,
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
            self,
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

        let completed = recovery.resolve(cache, mode, &mut self.results, verify);
        let objects = recovery.objects.into_inner();
        drop(published);
        let mut batch = completed.record(cache);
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
                } else if stage.attempt == Attempt::Recovered {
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

type VerificationResult = Result<(WorktreeFileStatus, Option<CandidateRead>)>;

/// Siblings can share evidence of absence or a stat-only match for this
/// window. Opening a file or publishing one always checks ancestry afresh.
#[derive(Default)]
pub(crate) struct SiblingChecks<P> {
    parents: HashMap<P, OnceLock<SharedParent>>,
}

#[derive(Debug, PartialEq, Eq)]
enum SharedParent {
    Missing,
    Directory,
    /// Obstructions and errors need a path-specific diagnostic.
    CheckIndividually,
}

impl<'a> SiblingChecks<&'a str> {
    fn new(checks: &[WorktreeCheck<'a>], policy: &ProofPolicy) -> Self {
        if checks.len() < 2 {
            return Self::default();
        }
        // A rebuild or interrupted checkout can require a read of every
        // materialized file. Avoid an extra walk for those files.
        let rechecking = matches!(
            policy.pending,
            PendingRecovery::Cache | PendingRecovery::Files
        );
        Self::from_prefixes(checks.iter().filter_map(|check| {
            if rechecking && !matches!(check, WorktreeCheck::Desired { prior: None, .. }) {
                return None;
            }
            check.sibling().map(|(prefix, _)| prefix)
        }))
    }
}

fn parent_prefix(path: &GatPath) -> Option<&str> {
    let path = path.as_str();
    Some(&path[..=path.rfind('/')?])
}

impl SiblingChecks<String> {
    /// Add moves each path into a worker, so retain just the shared prefixes.
    pub(crate) fn for_add<'a>(paths: impl Iterator<Item = &'a GatPath>) -> Self {
        Self::from_prefixes(paths.filter_map(parent_prefix))
    }
}

impl<P: std::borrow::Borrow<str> + Eq + std::hash::Hash> SiblingChecks<P> {
    fn from_prefixes<'a>(prefixes: impl Iterator<Item = &'a str>) -> Self
    where
        P: From<&'a str>,
    {
        let mut parents = HashMap::new();
        // In path order, another sibling is possible only if the next
        // candidate is still under this directory. A child subtree can
        // intervene. Disjoint directories need no allocation or lookup.
        // Consecutive siblings need just one insertion for the whole run.
        let mut previous = None;
        let mut shared = None;
        for prefix in prefixes {
            if let Some(parent) = previous.replace(prefix)
                && shared != Some(parent)
                && prefix.starts_with(parent)
            {
                parents.entry(P::from(parent)).or_default();
                shared = Some(parent);
            }
        }
        Self { parents }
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
            let parent = checked.get_or_init(|| match check_ancestors(root, path, Access::Read) {
                Ok(Ancestry::Missing(_)) => SharedParent::Missing,
                Ok(Ancestry::Directories) => SharedParent::Directory,
                Ok(Ancestry::Obstructed(_)) | Err(_) => SharedParent::CheckIndividually,
            });
            let proof = match (parent, proof) {
                (SharedParent::Missing, _) => return Ok(File::Absent),
                (SharedParent::Directory, proof) => proof,
                (SharedParent::CheckIndividually, _) => {
                    return inspect_leaf(root, path, full, None);
                }
            };
            let metadata = std::fs::symlink_metadata(&full);
            // An absent new file involves neither recorded content nor a read.
            // Its publication checks the ancestors again.
            if proof.is_none()
                && matches!(&metadata, Err(error) if error.kind() == std::io::ErrorKind::NotFound)
            {
                return Ok(File::Absent);
            }
            if let Some(proof) = proof
                && let Ok(meta) = &metadata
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
        let (Self::Desired { entry, prior } | Self::Untracked { entry, prior }) = self else {
            return None;
        };
        let proof = match prior {
            None => None,
            Some(prior) if entry.oid == prior.oid => Some(prior.proof.as_ref()?),
            Some(_) => return None,
        };
        Some((parent_prefix(&entry.path)?, proof))
    }

    const fn path(self) -> &'a GatPath {
        match self {
            Self::Desired { entry, .. } | Self::Untracked { entry, .. } => &entry.path,
            Self::Removed(row) => row.path(),
        }
    }

    fn prior(self) -> Option<FileIdentity> {
        match self {
            Self::Desired { prior, .. } | Self::Untracked { prior, .. } => prior.copied(),
            Self::Removed(row) => Some(row.into()),
        }
    }

    fn remember(
        self,
        proofs: &mut super::WorktreeProofs,
        root: &std::sync::Arc<Path>,
        read: &FileRead,
    ) {
        let prior = self.prior();
        if let Self::Desired { entry, .. } = self
            && let Some(observation) = read.observation(entry.oid, prior)
        {
            proofs.record(root, entry.path.clone(), entry.oid, prior, observation);
        }
    }

    fn verify(
        self,
        siblings: &SiblingChecks<&str>,
        objects: &Path,
        recovery: &Recovery<'_>,
        policy: &ProofPolicy,
        recovered: Option<CoherentObservation<Oid>>,
    ) -> VerificationResult {
        use WorktreeStatusKind as Kind;
        if recovery.source.is_cancelled() {
            return Err(WorktreeMutationError::Cancelled);
        }
        let path = self.path();
        let target = match self {
            Self::Desired { entry, .. } | Self::Untracked { entry, .. } => entry.oid,
            Self::Removed(row) => row.oid(),
        };
        let prior = self.prior();
        let previous = prior.map(|prior| prior.oid).filter(|oid| *oid != target);
        let desired = matches!(self, Self::Desired { .. });
        let mut observed_file = None;
        let mut evidence = FileEvidence::None;
        let mut destination = Destination::Vacant;
        let inspected = siblings.inspect(&recovery.source.root, path, self, || {
            policy.accepts_match(desired) || (desired && recovery.can_skip_read(&target, policy))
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
                        path: path.clone(),
                        source,
                    })?;
                match crate::cache::object_at(&link) {
                    Some(oid) if oid == target || Some(oid) == previous => {
                        destination = Destination::ManagedLink(oid);
                        if oid != target {
                            Kind::MatchesPrior
                        } else if !desired {
                            Kind::Matches
                        } else if link == object::cache_path_oid(objects, &oid) {
                            // A link supplies no bytes of its own. Even a
                            // warm match depends on its target.
                            Kind::MatchesPendingCache
                        } else {
                            // The repository or its cache moved.
                            Kind::MatchesPrior
                        }
                    }
                    _ => Kind::Differs,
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
                    match file.compare(target, prior) {
                        // Only a target with no outstanding publication can rely
                        // on the previous checkout's metadata. One that is to
                        // be published must be warm as well.
                        FileMatch::Previous
                            if policy.accepts_previous(&target, desired)
                                && (!desired
                                    || recovery.availability(&target) == Availability::Warm) =>
                        {
                            Kind::MatchesPrior
                        }
                        FileMatch::DifferentSize => Kind::Differs,
                        FileMatch::Desired(_) if policy.accepts_match(desired) => Kind::Matches,
                        known => {
                            let read = if desired {
                                recovery.verify(path, &file, target, known, policy)?
                            } else {
                                CandidateRead::Read(file.hash()?)
                            };
                            let kind = match &read {
                                CandidateRead::Read(file) => {
                                    destination = Destination::Regular(file.proof);
                                    // A warm regular file stands alone. Publication also
                                    // proves the exact bytes stored for this object.
                                    let warm = prior.is_some()
                                        && previous.is_none()
                                        && policy.accepts_match(desired);
                                    let matched = if desired && !warm && file.publication.is_none()
                                    {
                                        Kind::MatchesPendingCache
                                    } else {
                                        Kind::Matches
                                    };
                                    classify(file.oid, matched)
                                }
                                CandidateRead::Alternate(Some(proof)) => {
                                    // A completed hash may already contradict the
                                    // previous identity, even when staging must wait.
                                    destination = Destination::Regular(*proof);
                                    Kind::MatchesPendingCache
                                }
                                CandidateRead::Alternate(None) => {
                                    let status = WorktreeFileStatus::new(
                                        Kind::MatchesPendingCache,
                                        destination,
                                    );
                                    return Ok((status, Some(read)));
                                }
                            };
                            observed_file = Some(read);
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
    prior: Option<FileIdentity>,
    observed: Option<StatProof>,
) -> Option<StateMutation> {
    let Some(prior) = prior.filter(|prior| prior.oid == entry.oid) else {
        return Some(StateMutation::upsert(MaterializedRow::from_entry(
            entry.clone(),
            observed,
        )));
    };
    let proof = observed?;
    if prior.proof.is_some_and(|old| proof.matches(&old)) {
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
        self.hash_with(|path, size| Ok(object::hash_live_file_oid(path, size)?))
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
        window: Option<&StagingWindow>,
        cancelled: impl Fn() -> bool,
    ) -> Result<StagedRead> {
        let staged = coherent_observation(&self.full, |before| {
            if window.is_some_and(|budget| !budget.admit(before.size)) {
                return Ok(None);
            }
            writer
                .stage_candidate(&self.full, before.size, &cancelled)?
                .ok_or(WorktreeMutationError::Cancelled)
                .map(Some)
        })?;
        let Some(ingest) = staged.value else {
            return Ok(StagedRead::Deferred(staged.proof.size));
        };
        let result = ingest
            .check_unless_cancelled(expected, cancelled)?
            .ok_or(WorktreeMutationError::Cancelled)?;
        let (actual, publication) = match result {
            CheckedIngest::Mismatch(actual) => (actual, None),
            CheckedIngest::Verified(object) => (expected, Some(object.prepare(window.is_some())?)),
        };
        Ok(StagedRead::Read(FileRead {
            oid: actual,
            proof: staged.proof,
            publication,
        }))
    }
}

enum StagedRead {
    Read(FileRead),
    Deferred(u64),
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
    match check_ancestors(root, path, Access::Read)? {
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
            path: path.clone(),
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
    siblings: &SiblingChecks<String>,
    root: &Path,
    entry: &Entry,
    prior: Option<FileIdentity>,
    objects: &ReuseChecks<'_>,
    cancelled: impl Fn() -> bool,
) -> Result<FileReuse> {
    let path = &entry.path;
    let expected = entry.oid;
    let check = WorktreeCheck::Desired {
        entry,
        prior: prior.as_ref(),
    };
    let File::Regular(file) = siblings.inspect(root, path, check, || true)? else {
        return Ok(FileReuse::Ingest);
    };
    match file.compare(expected, prior) {
        FileMatch::Desired(proof) => match objects.check(&expected)? {
            Some(CacheReuse::Existing) => return Ok(FileReuse::Match(proof, CacheReuse::Existing)),
            None => return Ok(FileReuse::Ingest),
            // A sibling can restore the object, but only a read of this file
            // can prove a pending match. A shared parent check cannot
            // authorize that read. Ingestion also checks ancestry afresh.
            Some(CacheReuse::Pending) => {
                if check_ancestors(root, path, Access::Read)? != Ancestry::Directories {
                    return Ok(FileReuse::Ingest);
                }
            }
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
    let read = file
        .hash_with(|path, size| {
            object::hash_live_file_unless_cancelled(path, size, cancelled)?
                .ok_or(WorktreeMutationError::Cancelled)
        })
        .map_err(WorktreeMutationError::reading(path))?;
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
            path,
            file: &file,
            writer,
            target: expected,
            window: None,
        };
        match candidate.recover(stage) {
            Ok(CandidateRead::Read(read)) => Ok(Some(read)),
            Ok(CandidateRead::Alternate(_)) => unreachable!("exclusive recovery never waits"),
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
    presence: CachePresenceChecker,
    writer: Option<CacheWriter>,
    checks: &'a [WorktreeCheck<'a>],
    preview: Option<&'a HashMap<Oid, ObjectVerification>>,
    published: &'a RecoveryHistory,
    rejected: &'a HashSet<Oid>,
    objects: OnceLock<HashMap<Oid, ObjectRecovery>>,
    window: StagingWindow,
}

#[derive(Default)]
struct ObjectRecovery {
    shared: bool,
    probe: OnceLock<CacheProbe>,
    stage: Mutex<Stage>,
}

impl ObjectRecovery {
    fn missing(&self, presence: &CachePresenceChecker, target: &Oid) -> bool {
        matches!(
            self.probe.get_or_init(|| presence.probe(target)),
            CacheProbe::Missing
        )
    }
}

/// One speculative write per missing object. Keep this state across source
/// pages. After a miss only a matching digest merits another staging file.
#[derive(Default)]
pub(super) struct Stage {
    attempt: Attempt,
    // Suspending a claim preserves the result of earlier attempts.
    waiting: Option<Box<window::WaitingObject>>,
}

#[derive(Default, PartialEq, Eq)]
enum Attempt {
    #[default]
    Untried,
    NeedMatch,
    Recovered,
}

impl Stage {
    pub(super) fn resume(oid: &Oid, rejected: &HashSet<Oid>) -> Self {
        Self {
            attempt: if rejected.contains(oid) {
                Attempt::NeedMatch
            } else {
                Attempt::Untried
            },
            waiting: None,
        }
    }

    fn record(self, oid: Oid, rejected: &mut HashSet<Oid>) {
        match self.attempt {
            Attempt::Untried => {}
            Attempt::NeedMatch => {
                rejected.insert(oid);
            }
            Attempt::Recovered => {
                rejected.remove(&oid);
            }
        }
    }
}

/// The same read policy serves an exclusive search across pages and a
/// shared claim among workers. Only the latter needs synchronization.
struct RecoveryCandidate<'a> {
    source: &'a WorktreeSource,
    path: &'a GatPath,
    file: &'a RegularFile,
    writer: Option<&'a CacheWriter>,
    target: Oid,
    window: Option<&'a StagingWindow>,
}

enum CandidateRead {
    Read(FileRead),
    /// Another worker holds the object or its staging window is full.
    /// Preserve any matching digest that was already observed.
    Alternate(Option<StatProof>),
}

impl RecoveryCandidate<'_> {
    fn hash(&self) -> Result<FileRead> {
        self.file.hash_with(|path, size| {
            object::hash_candidate(path, size, || self.source.is_cancelled())?
                .ok_or(WorktreeMutationError::Cancelled)
        })
    }

    fn recover(&self, state: &mut Stage) -> Result<CandidateRead> {
        if self.source.is_cancelled() {
            return Err(WorktreeMutationError::Cancelled);
        }
        if state.waiting.is_some() {
            return Ok(CandidateRead::Alternate(None));
        }
        if state.attempt == Attempt::Untried {
            if let Some(writer) = self.writer {
                return self.publish(state, writer, None);
            }
            state.attempt = Attempt::NeedMatch;
        }
        self.after_hash(state, self.hash()?)
    }

    /// Siblings can hash concurrently. Recheck the claim before a second
    /// read, as another worker may already have published this object.
    fn after_hash(&self, state: &mut Stage, read: FileRead) -> Result<CandidateRead> {
        if read.oid == self.target && state.attempt != Attempt::Recovered {
            if state.waiting.is_some() {
                return Ok(CandidateRead::Alternate(Some(read.proof)));
            }
            if let Some(writer) = self.writer {
                // The first read may have finished well before we acquired
                // the claim. Recheck confinement before reopening the file.
                check_ancestors(&self.source.root, self.path, Access::Read)?;
                return self.publish(state, writer, Some(read.proof));
            }
            state.attempt = Attempt::Recovered;
        }
        Ok(CandidateRead::Read(read))
    }

    fn publish(
        &self,
        state: &mut Stage,
        writer: &CacheWriter,
        matched: Option<StatProof>,
    ) -> Result<CandidateRead> {
        let resume = std::mem::replace(&mut state.attempt, Attempt::NeedMatch);
        match self.file.stage(writer, self.target, self.window, || {
            self.source.is_cancelled()
        })? {
            StagedRead::Read(read) => {
                if read.oid == self.target {
                    state.attempt = Attempt::Recovered;
                }
                Ok(CandidateRead::Read(read))
            }
            StagedRead::Deferred(size) => {
                state.attempt = resume;
                state.waiting = Some(Box::new(window::WaitingObject::new(size)));
                Ok(CandidateRead::Alternate(matched))
            }
        }
    }
}

impl<'a> Recovery<'a> {
    fn new(
        source: &'a WorktreeSource,
        validation: &WorktreeValidation<'_>,
        mode: RecoveryMode,
        checks: &'a [WorktreeCheck<'a>],
        preview: Option<&'a HashMap<Oid, ObjectVerification>>,
        published: &'a RecoveryHistory,
        rejected: &'a HashSet<Oid>,
    ) -> Self {
        Self {
            source,
            presence: validation.cache.presence(),
            writer: mode.writer(validation.cache),
            checks,
            preview,
            published,
            rejected,
            objects: OnceLock::new(),
            window: StagingWindow::new(validation.staging_limit),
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

    fn claim(&self, target: &Oid) -> std::sync::MutexGuard<'_, Stage> {
        self.object(target)
            .stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A busy claim can defer a proven copy. Unproven siblings always
    /// check their own bytes, even after another source wins.
    fn verify(
        &self,
        path: &GatPath,
        file: &RegularFile,
        target: Oid,
        known: FileMatch,
        policy: &ProofPolicy,
    ) -> Result<CandidateRead> {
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
            return proven
                .map_or_else(|| file.hash(), Ok)
                .map(CandidateRead::Read);
        }
        let object = self.object(&target);

        // A proven sibling only needs its stat. If the selected source is
        // unreadable, the next sibling can take its place. An unproven file
        // must always validate its own bytes, even after another copy wins.
        let candidate = RecoveryCandidate {
            source: self.source,
            path,
            file,
            writer: self.writer.as_ref(),
            target,
            window: object.shared.then_some(&self.window),
        };
        let stage = &object.stage;
        if let Some(proof) = proven {
            let Ok(mut state) = stage.try_lock() else {
                return Ok(CandidateRead::Alternate(None));
            };
            if state.attempt == Attempt::Recovered {
                return Ok(CandidateRead::Read(proof));
            }
            return match candidate.recover(&mut state) {
                Err(WorktreeMutationError::Cache(error)) if error.is_unreadable_source() => {
                    Ok(CandidateRead::Read(proof))
                }
                result => result,
            };
        }
        // An older version is unlikely to supply the desired bytes. Leave
        // the speculative write to another copy unless this digest matches.
        if let Ok(mut state) = stage.try_lock() {
            if state.waiting.is_some() {
                return Ok(CandidateRead::Alternate(None));
            }
            if !matches!(known, FileMatch::Previous) && state.attempt == Attempt::Untried {
                return candidate.recover(&mut state);
            }
        }
        let read = candidate.hash()?;
        if read.oid != target {
            return Ok(CandidateRead::Read(read));
        }
        let mut state = stage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        candidate.after_hash(&mut state, read)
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
        let prior = FileIdentity {
            oid: Oid::from_bytes(*blake3::hash(b"old").as_bytes()),
            proof: crate::file_state::observe_regular_file_no_follow(&file),
        };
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
                    cache.memoized_size(&object.oid),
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
            let mut other = WorktreeValidation::unscoped(&next);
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
        let rows = entries.each_ref().map(|entry| FileIdentity {
            oid: entry.oid,
            proof: Some(proof),
        });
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
    #[cfg(unix)]
    fn new_siblings_share_an_existing_directory_only_while_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir(root.join("dir")).unwrap();
        let entries = ["dir/first", "dir/second", "dir/third"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes(*blake3::hash(b"data").as_bytes()),
        });
        let checks = entries
            .each_ref()
            .map(|entry| WorktreeCheck::Desired { entry, prior: None });
        let siblings = SiblingChecks::new(&checks, &ProofPolicy::default());
        let inspect = |i: usize| siblings.inspect(root, &entries[i].path, checks[i], || false);
        assert!(matches!(inspect(0), Ok(File::Absent)));

        // A link installed since then shows which siblings walk the parents.
        let external = tempfile::tempdir().unwrap();
        std::fs::write(external.path().join("third"), b"outside").unwrap();
        std::fs::remove_dir(root.join("dir")).unwrap();
        std::os::unix::fs::symlink(external.path(), root.join("dir")).unwrap();
        assert!(matches!(inspect(1), Ok(File::Absent)));
        assert!(matches!(
            inspect(2),
            Err(WorktreeMutationError::Path(
                WorktreePathError::SymlinkAncestor { .. }
            ))
        ));
    }

    fn materialized_siblings(root: &Path) -> ([Entry; 2], [FileIdentity; 2]) {
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        let entries = ["a/b/first", "a/b/second"].map(|name| Entry {
            path: GatPath::parse_canonical(name).unwrap(),
            oid: Oid::from_bytes(*blake3::hash(b"data").as_bytes()),
        });
        let rows = entries.each_ref().map(|entry| {
            let full = root.join(entry.path.as_str());
            std::fs::write(&full, b"data").unwrap();
            FileIdentity {
                oid: entry.oid,
                proof: crate::file_state::observe_regular_file_no_follow(&full),
            }
        });
        (entries, rows)
    }

    #[test]
    fn add_shares_parent_evidence_for_unchanged_files_without_reading_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (entries, rows) = materialized_siblings(root);
        let cache = CacheClient::open(root.join("objects"));
        cache.writer().ingest(&b"data"[..]).unwrap();
        let siblings = SiblingChecks::for_add(entries.iter().map(|entry| &entry.path));
        let objects = cache.prepare_reuse(entries.iter().map(|entry| (entry.oid, Some(entry.oid))));
        for (entry, prior) in entries.iter().zip(rows) {
            let _guard =
                crate::file_state::read_test_hooks::install(root.join(entry.path.as_str()), |_| {
                    panic!("a stat hit must not read the file")
                });
            assert!(matches!(
                check_regular_file(&siblings, root, entry, Some(prior), &objects, || false),
                Ok(FileReuse::Match(proof, CacheReuse::Existing)) if Some(proof) == prior.proof
            ));
        }
        assert_eq!(
            siblings.parents["a/b/"].get(),
            Some(&SharedParent::Directory)
        );
    }

    #[cfg(unix)]
    #[test]
    fn add_rechecks_a_replaced_parent_before_hashing_a_pending_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (entries, rows) = materialized_siblings(root);
        let cache = CacheClient::open(root.join("objects"));
        let siblings = SiblingChecks::for_add(entries.iter().map(|entry| &entry.path));
        let objects = cache.prepare_reuse(entries.iter().map(|entry| (entry.oid, Some(entry.oid))));
        let check = |i: usize, prior| {
            check_regular_file(&siblings, root, &entries[i], prior, &objects, || false)
        };
        // The first worker is responsible for republishing the missing object.
        assert!(matches!(check(0, Some(rows[0])), Ok(FileReuse::Ingest)));
        // The very same leaf still matches its stat through the new link.
        std::fs::rename(root.join("a/b"), root.join("saved")).unwrap();
        std::os::unix::fs::symlink(root.join("saved"), root.join("a/b")).unwrap();
        assert_eq!(
            crate::file_state::observe_regular_file_no_follow(&root.join("a/b/second")),
            rows[1].proof
        );
        for prior in [Some(rows[1]), None] {
            assert!(matches!(
                check(1, prior),
                Err(WorktreeMutationError::Path(
                    WorktreePathError::SymlinkAncestor { .. }
                ))
            ));
        }
    }

    #[test]
    fn materialized_siblings_share_a_directory_check_for_stat_matches_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (entries, rows) = materialized_siblings(root);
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
