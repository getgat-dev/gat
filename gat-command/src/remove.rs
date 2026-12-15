use crate::ownership::{OwnershipError, assert_root_owned};
use gat_core::globs::{GatGlobPattern, GlobBound, GlobError};
use gat_core::lexical_path::{GatPath, GatSubpath, LexicalPathError};
use gat_core::pathspec::Pathspec;
use gat_core::progress::{
    ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec, ProgressUnit,
    with_progress,
};
use gat_core::selection::DesiredScope;
use gat_engine::{
    MountOwnership, PathPolicyError, Repository, RepositoryMutationError, WorktreePathError,
    WorktreeRemoveError, remove_and_prune, validate_mutation_paths,
};
use std::collections::HashMap;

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
    /// True if working files were left untouched by request.
    pub cached: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum RemoveError {
    /// An argument selects no tracked file. Nothing was removed.
    #[error("`{path}` matches no tracked files")]
    NoMatch { path: GatSubpath },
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
                let matcher = RemovalMatcher::new(&selectors);
                let mut removed_by_arg = vec![Vec::new(); selectors.len()];
                let mut first_owned_match: Option<(usize, OwnershipError)> = None;
                let scopes = selectors.iter().map(RemoveSelector::desired_scope);
                desired
                    .resolve_removals(scopes, |path| {
                        // Rows arrive in path order, but errors use selector
                        // order first. Only earlier selectors can replace it.
                        let end = first_owned_match
                            .as_ref()
                            .map_or(selectors.len(), |(first, _)| *first);
                        let Some(index) = matcher.first_match(path, end) else {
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
                for (index, selector) in selectors.iter().enumerate() {
                    // Overlapping arguments credit each path to the first, so
                    // an argument without paths may still have matched some.
                    let matched = !removed_by_arg[index].is_empty()
                        || match selector {
                            RemoveSelector::Prefix(path) => {
                                desired.desired_any_subtree(path).map_err(Box::new)?
                            }
                            RemoveSelector::Root | RemoveSelector::Glob(_) => removed_by_arg
                                .iter()
                                .flatten()
                                .any(|path| selector.matches(path)),
                        };
                    if !matched {
                        return Err(RemoveError::NoMatch {
                            path: request.paths[index].path().clone(),
                        });
                    }
                }
                let plan = RemovalPlan::new(selectors, removed_by_arg);
                if !request.cached {
                    validate_deletion_paths(repo, &plan.paths)?;
                }
                Ok(plan)
            },
        )?;

        let removed = &plan.paths;
        let published = with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::ApplyingChanges),
            |_| {
                let (exact, prefixes) = plan.publication();
                desired.publish_removals(exact, prefixes).map_err(Box::new)
            },
        )?;
        if !request.cached {
            with_progress(
                progress,
                ProgressSpec::items(
                    ProgressOperation::Deleting,
                    ProgressUnit::Files,
                    Some(removed.len() as u64),
                ),
                |task| remove_and_prune(repo, removed, &task.handle()),
            )
            .map_err(|source| RemoveError::Cleanup(Box::new(source)))?;
        }
        with_progress(
            progress,
            ProgressSpec::indeterminate(ProgressOperation::ApplyingChanges),
            |_| -> Result<()> {
                desired.forget_materialized(removed).map_err(|source| {
                    RemoveError::ForgetMaterialized {
                        cached: request.cached,
                        source: Box::new(source),
                    }
                })?;
                desired
                    .reconcile_gitignore(published, &[])
                    .map_err(Box::new)?;
                Ok(())
            },
        )?;
        Ok(RemoveOutcome {
            paths: plan.paths,
            cached: request.cached,
        })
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

/// Keep argument order even when a path matches several ancestor directories,
/// a wildcard and the root. Small requests need no index allocation.
enum RemovalMatcher<'a> {
    Linear(&'a [RemoveSelector]),
    Indexed {
        prefixes: HashMap<&'a str, usize>,
        remaining: Vec<(usize, &'a RemoveSelector)>,
    },
}

impl<'a> RemovalMatcher<'a> {
    fn new(selectors: &'a [RemoveSelector]) -> Self {
        if selectors.len() <= 8 {
            return Self::Linear(selectors);
        }
        let mut prefixes = HashMap::new();
        let mut remaining = Vec::new();
        for (index, selector) in selectors.iter().enumerate() {
            match selector {
                RemoveSelector::Prefix(path) => {
                    prefixes.entry(path.as_str()).or_insert(index);
                }
                RemoveSelector::Glob(_) => remaining.push((index, selector)),
                RemoveSelector::Root => {
                    remaining.push((index, selector));
                    break;
                }
            }
        }
        Self::Indexed {
            prefixes,
            remaining,
        }
    }

    fn first_match(&self, path: &GatPath, end: usize) -> Option<usize> {
        match self {
            Self::Linear(selectors) => selectors[..end]
                .iter()
                .position(|selector| selector.matches(path)),
            Self::Indexed {
                prefixes,
                remaining,
            } => {
                let mut best = end;
                if !prefixes.is_empty() {
                    for ancestor in path.ancestors() {
                        if let Some(&index) = prefixes.get(ancestor.as_str()) {
                            best = best.min(index);
                        }
                    }
                }
                for &(index, selector) in remaining {
                    if index >= best {
                        break;
                    }
                    if selector.matches(path) {
                        return Some(index);
                    }
                }
                (best < end).then_some(best)
            }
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

    fn desired_scope(&self) -> DesiredScope<'_> {
        match self {
            Self::Root => DesiredScope::Any,
            Self::Prefix(path) => DesiredScope::Subtree(path),
            Self::Glob(pattern) => match pattern.bound() {
                GlobBound::Any => DesiredScope::Any,
                GlobBound::Prefix(prefix) => DesiredScope::Prefix(prefix),
                GlobBound::Exact(path) => DesiredScope::Exact(path),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_removals_agree_with_argument_order_at_every_error_cutoff() {
        let prefix = |text| RemoveSelector::Prefix(GatPath::parse_canonical(text).unwrap());
        let glob = |text| RemoveSelector::Glob(GatGlobPattern::parse(text).unwrap());
        let mut selectors = [
            prefix("a/b"),
            glob("**/*.bin"),
            prefix("a"),
            prefix("a/b"),
            prefix("a/b/c"),
            prefix("ab"),
            glob("z/*"),
            prefix("z/file"),
            prefix("other"),
            RemoveSelector::Root,
            prefix("last"),
        ];
        for _ in 0..selectors.len() {
            let matcher = RemovalMatcher::new(&selectors);
            for text in [
                "a/b",
                "a/b/c",
                "a/b/x.bin",
                "a.bin",
                "ab/c",
                "abc",
                "z/file",
                "last",
            ] {
                let path = GatPath::parse_canonical(text).unwrap();
                for end in 0..=selectors.len() {
                    let expected = selectors[..end].iter().position(|s| s.matches(&path));
                    assert_eq!(
                        matcher.first_match(&path, end),
                        expected,
                        "{text}, end={end}"
                    );
                }
            }
            selectors.rotate_left(1);
        }
    }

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
