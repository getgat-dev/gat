//! Single mutation gate.
//!
//! [`MutationGuard`] is the one proof that a worktree/materialized-state
//! mutation is allowed to proceed: it can only be constructed by
//! [`super::operation::Operation::mutate`], which asks the engine
//! repository service to acquire mutation access and revalidate the
//! operation's captured
//! [`crate::repository_state::DesiredRevision`] against the repository's
//! current canonical desired state *before* returning one. A caller cannot
//! assemble a `MutationGuard` from an unrelated repo/snapshot/session
//! combination, nor manufacture one without revalidating under lock first.
//!
//! The guard borrows the exact `Operation` whose revision was validated, so
//! it can only ever refer to that operation. Its two lifetimes stay separate
//! because the operation's `&Repository` (`'repo`) outlives the guard's
//! mutable borrow (`'op`); collapsing them would over-restrict callers.
//!
//! # Consistency contract
//!
//! - Config is snapshot-isolated per operation and plays no role in this
//!   check: a concurrent config edit never causes `Operation::mutate` to
//!   reject.
//! - Desired revision is revalidated under `RepoLock`, after any unlocked
//!   selection/remote-I/O phase, before worktree/materialized mutation.
//! - A desired-state change landing after that unlocked phase and before
//!   this gate is reached is rejected deterministically, before any
//!   worktree/materialized mutation occurs.
//! - Canonical desired-state writes (`gat add`/`rm`/`mv`, mount publish) and
//!   any operation-owned materialized-mirror reshape both serialize through
//!   the same `RepoLock` this gate uses, so nothing can race a
//!   `MutationGuard`'s already-revalidated view of desired state.

use super::operation::Operation;
use crate::repository::RepositoryMutationAccess;

/// A short-lived proof of exclusive, revision-validated mutation access to
/// one [`Operation`]'s repository. Held only for the duration of the
/// mutating reconciliation call that requested it (`sync_from_snapshot`'s
/// mutating branch) -- never stashed somewhere longer-lived, since that
/// would hold repository mutation authority across unrelated work.
pub(crate) struct MutationGuard<'op, 'repo> {
    operation: &'op mut Operation<'repo>,
    _access: RepositoryMutationAccess,
}

impl<'op, 'repo> MutationGuard<'op, 'repo> {
    /// Pairs a validated operation with its mutation access. Only
    /// `Operation::mutate` calls this, after revalidating under lock; the
    /// access token cannot be obtained without that revalidation.
    pub(crate) const fn new(
        operation: &'op mut Operation<'repo>,
        access: RepositoryMutationAccess,
    ) -> Self {
        Self {
            operation,
            _access: access,
        }
    }

    /// Read-only access to the validated operation.
    pub(crate) const fn operation(&self) -> &Operation<'repo> {
        self.operation
    }

    /// Mutable access to the validated operation for reconciliation.
    pub(crate) const fn operation_mut(&mut self) -> &mut Operation<'repo> {
        self.operation
    }

    /// Compares `actual`, the identity the desired-index refresh just
    /// materialized, against this guard's lock-revalidated
    /// [`crate::repository_state::DesiredRevision`].
    ///
    /// `Operation::mutate` proves only that `gat.lock` matched when the lock
    /// was acquired, not what the later refresh materialized; a writer that
    /// bypasses `RepoLock` could make them diverge. Reconciliation calls this
    /// after its refresh so it never mutates toward an unvalidated view.
    ///
    /// # Errors
    /// Returns [`crate::repository_state::StaleDesiredRevisionError`] when
    /// the identities differ.
    pub(crate) fn require_desired_identity(
        &self,
        actual: gat_core::lock::CanonicalDesiredIdentity,
    ) -> Result<(), crate::repository_state::StaleDesiredRevisionError> {
        let expected = self.operation.desired_revision().identity();
        if actual == expected {
            Ok(())
        } else {
            Err(crate::repository_state::StaleDesiredRevisionError)
        }
    }
}
