use crate::ownership::{OwnershipError, assert_root_owned};
use gat_core::globs::{GatGlobPattern, GlobBound, GlobError};
use gat_core::lexical_path::{GatPath, GatSubpath, LexicalPathError};
use gat_core::pathspec::Pathspec;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, with_progress,
};
use gat_engine::{
    DesiredScope, MountOwnership, PathPolicyError, Repository, RepositoryMutationError,
    WorktreePathError, WorktreeRemoveError, remove_and_prune, validate_mutation_paths,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveRequest {
    /// Resolved arguments: a tracked path or subtree, or a wildcard when
    /// nothing is tracked at that literal path.
    pub paths: Vec<Pathspec>,
    pub cached: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoveOutcome {
    pub paths: Vec<GatPath>,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoveError {
    #[error(transparent)]
    MountOwned(#[from] OwnershipError),
    #[error(transparent)]
    Path(#[from] WorktreePathError),
    #[error(transparent)]
    Lexical(#[from] LexicalPathError),
    #[error(transparent)]
    Glob(#[from] GlobError),
    #[error(transparent)]
    Acquisition(Box<gat_engine::RepoSnapshotError>),
    #[error(transparent)]
    PathPolicy(#[from] PathPolicyError),
    #[error(transparent)]
    RepositoryMutation(#[from] Box<RepositoryMutationError>),
    #[error("working-tree cleanup failed after publishing removals")]
    Cleanup(#[source] Box<WorktreeRemoveError>),
    #[error("materialized ownership cleanup failed after publishing removals")]
    ForgetMaterialized {
        cached: bool,
        #[source]
        source: Box<RepositoryMutationError>,
    },
    #[error("exclude regeneration failed after publishing removals")]
    SyncExcludes(#[source] Box<RepositoryMutationError>),
}

impl From<gat_engine::RepoSnapshotError> for RemoveError {
    fn from(error: gat_engine::RepoSnapshotError) -> Self {
        Self::Acquisition(Box::new(error))
    }
}

impl From<RepositoryMutationError> for RemoveError {
    fn from(error: RepositoryMutationError) -> Self {
        Self::RepositoryMutation(Box::new(error))
    }
}

type Result<T> = std::result::Result<T, RemoveError>;

pub fn remove(
    repo: &Repository,
    request: RemoveRequest,
    progress: &dyn ProgressReporter,
) -> Result<RemoveOutcome> {
    repo.with_desired_mutation(progress, |cfg, mut desired| {
        let policy = MountOwnership::new(&cfg.mounts)?;
        let plan = with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::ResolvingSelection),
            |task| -> Result<RemovalPlan> {
                task.set_activity(ProgressActivity::ClassifyingSelectors);
                let mut selectors = Vec::with_capacity(request.paths.len());
                for spec in &request.paths {
                    let path = match spec.path() {
                        GatSubpath::Root => {
                            selectors.push(RemoveSelector::Root);
                            continue;
                        }
                        GatSubpath::Path(path) => path,
                    };
                    // A tracked literal wins over the pattern it also spells.
                    let glob = if spec.has_wildcard()
                        && !desired.desired_any_subtree(path).map_err(Box::new)?
                    {
                        spec.wildcard()?
                    } else {
                        None
                    };
                    let selector = if let Some(glob) = glob {
                        RemoveSelector::Glob(glob)
                    } else {
                        assert_root_owned(&policy, path)?;
                        RemoveSelector::Prefix(path.clone())
                    };
                    selectors.push(selector);
                }

                task.set_activity(ProgressActivity::ScanningDesiredState);
                let mut removed_by_arg = vec![Vec::new(); selectors.len()];
                let mut first_owned_match: Option<(usize, OwnershipError)> = None;
                let scopes = selectors
                    .iter()
                    .map(RemoveSelector::desired_scope)
                    .collect::<Vec<_>>();
                desired
                    .resolve_removals(scopes, |path| {
                        // Rows arrive in path order, but errors use selector
                        // order first. Only earlier selectors can replace it.
                        let end = first_owned_match
                            .as_ref()
                            .map_or(selectors.len(), |(first, _)| *first);
                        let Some(index) = selectors[..end]
                            .iter()
                            .position(|selector| selector.matches(path))
                        else {
                            return false;
                        };
                        if let Err(error) = assert_root_owned(&policy, path) {
                            first_owned_match = Some((index, error));
                            return false;
                        }
                        removed_by_arg[index].push(path.clone());
                        true
                    })
                    .map_err(Box::new)?;
                if let Some((_, error)) = first_owned_match {
                    return Err(error.into());
                }
                let plan = RemovalPlan::new(selectors, removed_by_arg);
                if !request.cached {
                    validate_deletion_paths(repo, &plan.paths)?;
                }
                Ok(plan)
            },
        )?;

        if plan.paths.is_empty() {
            return Ok(RemoveOutcome { paths: Vec::new() });
        }
        let removed = &plan.paths;
        with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::ApplyingChanges),
            |_| -> Result<()> {
                let (exact, prefixes) = plan.publication();
                desired
                    .publish_removals(exact, prefixes)
                    .map_err(Box::new)?;
                if !request.cached {
                    remove_and_prune(repo, removed)
                        .map_err(|source| RemoveError::Cleanup(Box::new(source)))?;
                }
                desired.forget_materialized(removed).map_err(|source| {
                    RemoveError::ForgetMaterialized {
                        cached: request.cached,
                        source: Box::new(source),
                    }
                })?;
                desired
                    .sync_excludes()
                    .map_err(|source| RemoveError::SyncExcludes(Box::new(source)))?;
                Ok(())
            },
        )?;
        Ok(RemoveOutcome { paths: plan.paths })
    })
}

fn validate_deletion_paths(repo: &Repository, entries: &[GatPath]) -> Result<()> {
    validate_mutation_paths(repo, entries).map_err(Into::into)
}

struct RemovalPlan {
    /// Every removed path, grouped by selector in argument order.
    paths: Vec<GatPath>,
    /// Paths of selectors not published as `prefixes`; only collected when
    /// `prefixes` is non-empty.
    exact: Vec<GatPath>,
    prefixes: Vec<GatPath>,
}

impl RemovalPlan {
    fn new(selectors: Vec<RemoveSelector>, selected: Vec<Vec<GatPath>>) -> Self {
        let is_prefix_removal = |selector: &RemoveSelector, paths: &[GatPath]| {
            matches!(selector, RemoveSelector::Prefix(_)) && paths.len() > 1
        };
        let has_prefix_removal = selectors
            .iter()
            .zip(&selected)
            .any(|(selector, paths)| is_prefix_removal(selector, paths));
        let mut plan = Self {
            paths: Vec::new(),
            exact: Vec::new(),
            prefixes: Vec::new(),
        };
        for (selector, paths) in selectors.into_iter().zip(selected) {
            if paths.is_empty() {
                continue;
            }
            match selector {
                RemoveSelector::Prefix(prefix) if paths.len() > 1 => {
                    plan.prefixes.push(prefix);
                }
                _ if has_prefix_removal => plan.exact.extend(paths.iter().cloned()),
                _ => {}
            }
            if plan.paths.is_empty() {
                plan.paths = paths;
            } else {
                plan.paths.extend(paths);
            }
        }
        plan
    }

    /// Exact paths and subtree prefixes that publish this removal.
    fn publication(&self) -> (&[GatPath], &[GatPath]) {
        if self.prefixes.is_empty() {
            (&self.paths, &[])
        } else {
            (&self.exact, &self.prefixes)
        }
    }
}

enum RemoveSelector {
    Prefix(GatPath),
    Root,
    Glob(GatGlobPattern),
}

impl RemoveSelector {
    fn matches(&self, path: &GatPath) -> bool {
        match self {
            Self::Root => true,
            Self::Prefix(prefix) => path.is_or_under(prefix),
            Self::Glob(pattern) => pattern.matches(path.as_str()),
        }
    }

    fn desired_scope(&self) -> DesiredScope {
        match self {
            Self::Root => DesiredScope::Any,
            Self::Prefix(path) => DesiredScope::Subtree(path.clone()),
            Self::Glob(pattern) => match pattern.bound() {
                GlobBound::Any => DesiredScope::Any,
                GlobBound::Prefix(prefix) => DesiredScope::Prefix(prefix.to_string()),
                GlobBound::Exact(path) => DesiredScope::Exact(
                    GatPath::parse_canonical(path).expect("normalized exact glob bound"),
                ),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletion_validation_preserves_input_order() {
        let temp = tempfile::tempdir().unwrap();
        // Native drive prefixes fail before filesystem I/O; elsewhere a
        // symlinked ancestor is the portable way to make a path invalid.
        #[cfg(windows)]
        let invalid = ["Z:/child/leaf", "A:/child/leaf"];
        #[cfg(not(windows))]
        let invalid = {
            let outside = tempfile::tempdir().unwrap();
            for link in ["a", "z"] {
                std::os::unix::fs::symlink(outside.path(), temp.path().join(link)).unwrap();
            }
            ["z/child/leaf", "a/child/leaf"]
        };
        let repo = gat_engine::Invocation::from_pairs([] as [(&str, &str); 0])
            .unwrap()
            .repository_at(temp.path().to_path_buf());
        assert!(validate_deletion_paths(&repo, &[]).is_ok());
        for count in [16, 8192] {
            let mut paths = (0..count)
                .map(|i| GatPath::normalize(format!("file-{i}")).unwrap())
                .collect::<Vec<_>>();
            assert!(validate_deletion_paths(&repo, &paths).is_ok());
            for [first, second] in [invalid, [invalid[1], invalid[0]]] {
                paths[count / 2 + 1] = GatPath::parse_canonical(first).unwrap();
                paths[count - 1] = GatPath::parse_canonical(second).unwrap();
                let error = validate_deletion_paths(&repo, &paths).unwrap_err();
                #[cfg(windows)]
                assert!(matches!(
                    error,
                    RemoveError::Path(WorktreePathError::NotMaterializable { path })
                        if path == first
                ));
                #[cfg(not(windows))]
                assert!(matches!(
                    error,
                    RemoveError::Path(WorktreePathError::SymlinkAncestor { path, .. })
                        if path == first
                ));
            }
        }
    }
}
