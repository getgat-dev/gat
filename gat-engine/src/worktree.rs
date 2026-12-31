//! Repository-bound worktree operations. The I/O layer owns physical access;
//! its semantic results and opaque move receipt need no second representation.

use crate::{Confirmed, Repository};
use gat_core::lexical_path::GatPath;

pub use gat_io::{
    FileRemoval, MovePathError as MoveError, PendingMove, RemovePathError as RemoveError,
    RestoreMoveDestinationError, RollbackMoveError as RollbackError,
    WorktreeEntryKind as EntryKind, WorktreePathError,
};

/// Checks that `path` may be created, replaced, or removed inside the
/// working tree.
///
/// # Errors
///
/// Fails when `path` is reserved, cannot be materialized on this host,
/// or crosses a symlinked ancestor.
pub fn validate_mutation_path(repo: &Repository, path: &GatPath) -> Result<(), WorktreePathError> {
    repo.worktree_client().validate_mutation(path)
}

/// Validates every path as [`validate_mutation_path`] does, checking shared
/// parents once.
///
/// # Errors
///
/// Returns the first failure in input order.
pub fn validate_mutation_paths(
    repo: &Repository,
    paths: &[GatPath],
) -> Result<(), WorktreePathError> {
    repo.worktree_client().validate_mutations(paths)
}

/// Rejects reserved root names and Git metadata at any depth, including case variants.
///
/// # Errors
///
/// Fails when `path` names repository infrastructure.
pub fn reject_infrastructure_path(path: &GatPath) -> Result<(), WorktreePathError> {
    gat_io::WorktreeClient::reject_infrastructure(path)
}

/// Moves `src` to `dst`, returning a receipt that commits or rolls back the
/// move. Only `replace` authorizes displacing a file already at `dst`.
///
/// # Errors
///
/// Fails when either path is invalid, `dst` is a directory or an existing file
/// it may not replace, or the rename fails.
pub fn move_path(
    _confirmed: &Confirmed,
    repo: &Repository,
    src: &GatPath,
    dst: &GatPath,
    replace: bool,
) -> Result<PendingMove, MoveError> {
    repo.worktree_client().move_path(src, dst, replace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_harness::{repository, test_repo};

    fn gp(path: &str) -> GatPath {
        GatPath::parse_canonical(path).unwrap()
    }

    fn confirmed(repo: &Repository) -> Confirmed {
        let config = repo.load_config_layers().unwrap().into_pinned().unwrap();
        config.confirm::<Box<dyn std::error::Error>>(repo).unwrap()
    }

    #[test]
    fn inspection_returns_semantic_kind_without_exposing_a_physical_path() {
        let tmp = test_repo();
        let repo = repository(tmp.path());
        std::fs::write(tmp.path().join("file.bin"), b"payload").unwrap();

        let config = repo.load_config_layers().unwrap().into_pinned().unwrap();
        let desired = crate::AddPreparation::open(&repo, &config, false).unwrap();
        assert_eq!(
            desired.inspect_add_path(&gp("file.bin")).unwrap(),
            EntryKind::File
        );
        assert_eq!(
            desired.inspect_add_path(&gp("missing.bin")).unwrap(),
            EntryKind::Missing
        );
    }

    #[test]
    fn move_and_remove_delegate_through_repository_relative_paths() {
        let tmp = test_repo();
        let repo = repository(tmp.path());
        std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();

        move_path(
            &confirmed(&repo),
            &repo,
            &gp("a.bin"),
            &gp("nested/b.bin"),
            false,
        )
        .unwrap()
        .commit();
        assert!(!tmp.path().join("a.bin").exists());
        assert_eq!(
            std::fs::read(tmp.path().join("nested/b.bin")).unwrap(),
            b"payload"
        );

        repo.worktree_client()
            .remove_and_prune(
                &repo.resolved_cache_root().unwrap().deferred_client(),
                &[FileRemoval::unchecked(gp("nested/b.bin"))],
                &gat_core::progress::ProgressHandle::default(),
            )
            .unwrap();
        assert!(!tmp.path().join("nested").exists());
    }

    #[test]
    fn rollback_failure_preserves_engine_error_classification() {
        let tmp = test_repo();
        let repo = repository(tmp.path());

        std::fs::write(tmp.path().join("a.bin"), b"payload").unwrap();
        let pending = move_path(
            &confirmed(&repo),
            &repo,
            &gp("a.bin"),
            &gp("moved.bin"),
            false,
        )
        .unwrap();
        std::fs::remove_file(tmp.path().join("moved.bin")).unwrap();
        let error = pending.rollback().unwrap_err();

        assert!(matches!(
            error,
            RollbackError::Rename { source, .. }
                if source.kind() == std::io::ErrorKind::NotFound
        ));
    }
}
