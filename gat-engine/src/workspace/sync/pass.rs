//! The handoff between local reconciliation and optional transfers.
//! Ordinary sync applies ready changes immediately. Rematerialization
//! prepares cache objects first so cancellation during transfer leaves the
//! original worktree intact. Disproved stat metadata is discarded even if
//! the applying pass never runs.

use super::{
    FileCredits, PathDisposition, PlanSink, PlanTarget, Result, SyncAction, SyncOptions,
    SyncOutcome, SyncProgress, Unresolved, execute, plan, set_phase,
};
use crate::Operation;
use gat_core::progress::{ProgressActivity, ProgressHandle};
use gat_io::{RecoveryMode, StateMutation};

/// Which unresolved objects the caller will try to transfer before
/// finishing this sync. Recovery and retries are independent of the UI.
#[derive(Clone, Copy, Debug, Default)]
pub struct SyncTransfers {
    /// Download missing objects.
    pub fetch: bool,
    /// Replace corrupt objects.
    pub repair: bool,
}

/// The completed work and the exact continuation for this selection.
#[must_use]
pub struct SyncPass<'a> {
    options: SyncOptions,
    progress: SyncProgress<'a>,
    first: SyncOutcome,
    next: Continuation,
    fetch_credits: Option<FileCredits>,
}

enum Continuation {
    Done,
    Retry,
    Rematerialize { credited: FileCredits },
}

impl<'a> SyncPass<'a> {
    /// Resolve local content before deciding what to fetch or repair.
    ///
    /// # Errors
    /// Returns the completed changes with any failure during reconciliation.
    pub fn begin(
        operation: &mut Operation<'_>,
        options: SyncOptions,
        transfers: SyncTransfers,
        files: &'a ProgressHandle,
    ) -> Result<Self> {
        let progress = SyncProgress::new(files, transfers);
        let prepare = !options.dry_run
            && options.policy.rematerialize()
            && (transfers.fetch || transfers.repair);
        let (first, next, fetch_credits) = if prepare {
            let (outcome, credited) = prepare_cache(operation, &options, files)?;
            (outcome, Continuation::Rematerialize { credited }, None)
        } else {
            let (outcome, credited) = super::sync_local(operation, &options, Some(progress))?;
            let retry = !options.dry_run
                && ((transfers.fetch && !outcome.missing.is_empty())
                    || (transfers.repair && !outcome.corrupted.is_empty()));
            let next = if retry {
                Continuation::Retry
            } else {
                Continuation::Done
            };
            (outcome, next, credited)
        };
        Ok(Self {
            options,
            progress,
            first,
            next,
            fetch_credits,
        })
    }

    /// Cache needs and work confirmed before transfers, or a read-only preview.
    #[must_use]
    pub const fn outcome(&self) -> &SyncOutcome {
        &self.first
    }

    /// Hand off the missing objects and the downloader that counts their
    /// paths. A stopped fetch can still have hits and successful downloads.
    ///
    /// # Errors
    /// Propagates routing and download errors after recording partial progress.
    pub fn fetch_with<T, E>(
        &mut self,
        operation: &mut Operation<'_>,
        fetch: impl FnOnce(
            crate::Downloader<'_>,
            &crate::TransferFiles<'_>,
        ) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let progress = self.progress.files.counts_only();
        let credited = |index| {
            self.fetch_credits
                .as_ref()
                .is_some_and(|c| c.contains(index))
        };
        let files = crate::TransferFiles::with_credits(&self.first.missing, &progress, credited);
        let downloader = operation.downloader(progress.clone()).for_files(&files);
        let result = fetch(downloader, &files);
        self.fetch_credits = (result.is_err() && progress.is_enabled()).then(|| {
            files
                .credits()
                .enumerate()
                .map(|(i, finished)| finished || credited(i))
                .collect()
        });
        result
    }

    /// Complete the same selection after any attempted transfers, including
    /// partial failures. Revalidate the desired revision before mutations.
    ///
    /// # Errors
    /// Returns the work completed across both passes on reconciliation failure.
    pub fn finish(mut self, operation: &mut Operation<'_>) -> Result<SyncOutcome> {
        let outcome = match self.next {
            Continuation::Done => return Ok(self.first),
            Continuation::Retry => super::follow_up::sync_unresolved(
                operation,
                &self.options,
                self.first,
                Some(super::follow_up::RetryProgress {
                    files: self.progress.files,
                    fetch: self.fetch_credits.as_ref(),
                }),
            ),
            Continuation::Rematerialize { credited } => {
                if let Some(credits) = self.fetch_credits {
                    let mut credits = credits.iter();
                    self.first
                        .missing
                        .retain(|_| credits.next().unwrap_or(false));
                }
                let progress = self.progress.after_transfers(&self.first, &credited);
                super::apply_sync(
                    operation,
                    &self.options,
                    Some(progress),
                    self.first.recovered,
                )
                .map(|(outcome, _)| outcome)
            }
        }?;
        self.progress.files.set_activity(ProgressActivity::Working);
        Ok(outcome)
    }
}

/// Collect only transfer needs. Neither working-tree actions nor mutation
/// guards survive this pass. A later source may resolve an earlier miss.
struct Preparation<'a> {
    progress: Option<&'a ProgressHandle>,
    outcome: SyncOutcome,
    credited: FileCredits,
    // Each warm path has two steps. Count alternate paths at validation
    // and leave the rest for checkout so both passes advance the same total.
    defer_warm: bool,
}

impl PlanSink for Preparation<'_> {
    fn recovery_mode(&self) -> RecoveryMode {
        RecoveryMode::PrepareCheckout
    }

    fn recovery_progress(&self) -> Option<&ProgressHandle> {
        self.progress
    }

    fn prepared(&mut self, credited: bool, status: gat_io::ObjectVerification) {
        let Some(progress) = self.progress else {
            return;
        };
        // Workers count their publications directly. A transfer or the
        // applying pass will account for each unavailable object.
        let mut counted = credited;
        if !credited && status == gat_io::ObjectVerification::Valid {
            counted = !self.defer_warm;
            self.defer_warm = counted;
            if counted {
                progress.inc(1);
            }
        }
        self.credited.record(counted);
    }

    fn recovered(&mut self, count: usize) {
        self.outcome.recovered += count;
    }

    fn apply(&mut self, action: SyncAction) -> Result<PathDisposition> {
        match action {
            SyncAction::Unresolved(
                need @ (Unresolved::MissingObject { .. } | Unresolved::Corrupted { .. }),
            ) => Ok(execute::record_unresolved(&mut self.outcome, need)),
            _ => Ok(PathDisposition::Complete),
        }
    }

    fn unchanged(&mut self, _: Option<StateMutation>) -> Result<()> {
        Ok(())
    }
}

fn prepare_cache(
    operation: &mut Operation<'_>,
    opts: &SyncOptions,
    progress: &ProgressHandle,
) -> Result<(SyncOutcome, FileCredits)> {
    let mut guard = operation.mutate()?;
    let store = super::open_revalidated_store(&guard, Some(progress))?;
    let (repo, snapshot, session) = guard.operation_mut().split_for_sync();
    let window = session.limits().sync.merge_window;
    let mut sink = Preparation {
        progress: progress.is_enabled().then_some(progress),
        outcome: SyncOutcome::default(),
        credited: FileCredits::default(),
        defer_warm: false,
    };
    set_phase(Some(progress), ProgressActivity::ValidatingWorkingTree);
    let result = session
        .cache_session_mut()
        .sync_scoped_cache(snapshot.cache_root(), |cache| {
            plan::plan_into_sink(
                repo,
                cache,
                plan::DesiredSource::Store(&plan::Checkout::new(
                    &store,
                    &opts.selection,
                    opts.policy.validation(),
                )),
                &opts.selection,
                opts.policy,
                window,
                &mut PlanTarget {
                    force: opts.force,
                    sink: &mut sink,
                    progress: None,
                },
            )
        });
    let resolved = match result {
        Ok(resolved) => resolved,
        Err(error) => return Err(error.after(sink.outcome)),
    };
    if !resolved.is_empty() {
        sink.outcome
            .missing
            .retain(|(_, oid)| !resolved.contains(oid));
    }
    Ok((sink.outcome, sink.credited))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::ExecutionLimits;
    use crate::workspace::sync::test_fixtures::{edit_preserving_stat, set_strategy, track};
    use crate::workspace::sync::{ReconciliationPolicy, sync, sync_with_limits, test_operation};

    #[test]
    fn recovering_a_changed_target_checks_the_previous_checkout_before_replacement() {
        for (source, destination) in [("a", "z"), ("z", "a")] {
            for (window, rematerialize) in [(1, false), (2, false), (1, true), (2, true)] {
                let tmp = crate::test_harness::git_repo();
                let repo = crate::test_harness::repository(tmp.path());
                set_strategy(&repo, "copy");
                track(&repo, source, b"one");
                track(&repo, destination, b"old");
                sync(&repo, &SyncOptions::default()).unwrap();

                let updated = track(&repo, destination, b"one");
                let cache = repo.resolved_cache_root().unwrap();
                cache.make_object_writable_for_test(&updated.oid).unwrap();
                std::fs::remove_file(cache.object_path_for_test(&updated.oid)).unwrap();
                let path = tmp.path().join(destination);
                edit_preserving_stat(&path, b"new");
                let limits = ExecutionLimits::for_test(8, 8, window, 8, 4);
                for dry_run in [true, false] {
                    let options = SyncOptions {
                        dry_run,
                        policy: ReconciliationPolicy::Validate { rematerialize },
                        ..SyncOptions::default()
                    };
                    let outcome = sync_with_limits(&repo, &options, limits).unwrap();
                    assert_eq!(outcome.conflicts, std::slice::from_ref(&updated.path));
                    // A normal warm sync has no remaining demand for the
                    // missing object once the replacement is a conflict.
                    assert_eq!(outcome.recovered, usize::from(rematerialize));
                    assert_eq!(std::fs::read(&path).unwrap(), b"new");
                }
            }
        }
    }

    #[test]
    fn preparation_retires_an_old_stat_even_when_the_file_already_matches_the_new_target() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_strategy(&repo, "copy");
        let old = track(&repo, "file", b"old");
        sync(&repo, &SyncOptions::default()).unwrap();

        let new = track(&repo, "file", b"new");
        let cache = repo.resolved_cache_root().unwrap();
        cache.make_object_writable_for_test(&new.oid).unwrap();
        std::fs::remove_file(cache.object_path_for_test(&new.oid)).unwrap();
        let file = tmp.path().join("file");
        edit_preserving_stat(&file, b"new");
        {
            let mut operation = test_operation(&repo, crate::session::Session::for_test());
            let files = ProgressHandle::default();
            let pass = SyncPass::begin(
                &mut operation,
                SyncOptions {
                    policy: ReconciliationPolicy::Validate {
                        rematerialize: true,
                    },
                    ..SyncOptions::default()
                },
                SyncTransfers {
                    fetch: true,
                    repair: false,
                },
                &files,
            )
            .unwrap();
            assert_eq!(pass.outcome().recovered, 1);
            // Stop before checkout can replace the old materialized row.
        }
        track(&repo, "file", b"old");
        assert_eq!(
            sync(&repo, &SyncOptions::default()).unwrap().conflicts,
            [old.path]
        );
        assert_eq!(std::fs::read(file).unwrap(), b"new");
    }

    #[test]
    fn a_failed_read_keeps_unverified_copies_protected_on_retry() {
        // An ordinary checkout also replaces files when the lock changed.
        // In each case a successful publication precedes a failed read.
        for (blocked, window, rematerialize) in [("z", 2, true), ("b", 1, true), ("b", 1, false)] {
            let tmp = crate::test_harness::git_repo();
            let repo = crate::test_harness::repository(tmp.path());
            set_strategy(&repo, "copy");
            let source = track(&repo, "a", b"shared");
            let previous = if rematerialize { b"shared" } else { b"before" };
            let edited = track(&repo, "z", previous);
            sync(&repo, &SyncOptions::default()).unwrap();
            if !rematerialize {
                track(&repo, "z", b"shared");
            }
            if blocked == "b" {
                track(&repo, blocked, b"other");
                std::fs::write(tmp.path().join(blocked), b"other").unwrap();
            }
            let cache = repo.resolved_cache_root().unwrap();
            std::fs::remove_dir_all(cache.display_path()).unwrap();
            let path = tmp.path().join("z");
            edit_preserving_stat(&path, b"edited");
            let options = SyncOptions {
                policy: ReconciliationPolicy::Validate { rematerialize },
                ..SyncOptions::default()
            };
            // Lose access after the stat, either to the sibling itself or
            // to an unrelated file before the sibling reaches a worker.
            let unavailable = tmp.path().join(blocked);
            let hook = gat_io::cache_race_test_hooks::install(unavailable.clone(), |file| {
                std::fs::rename(file, file.with_extension("aside")).unwrap();
            });
            let limits = ExecutionLimits::for_test(8, 8, window, 8, 4);
            let error = sync_with_limits(&repo, &options, limits).unwrap_err();
            drop(hook);
            std::fs::rename(unavailable.with_extension("aside"), &unavailable).unwrap();
            assert_eq!(error.completed().unwrap().recovered, 1);
            assert!(cache.presence().contains(&source.oid));
            let selected = SyncOptions {
                selection: gat_core::selection::Selection::from_scope_patterns(
                    gat_core::lexical_path::GatSubpath::Path(source.path),
                    vec![],
                    vec![],
                ),
                ..SyncOptions::default()
            };
            assert!(sync(&repo, &selected).unwrap().is_clean());
            let preview = SyncOptions {
                dry_run: true,
                ..SyncOptions::default()
            };
            assert_eq!(
                sync(&repo, &preview).unwrap().conflicts,
                std::slice::from_ref(&edited.path)
            );
            let retry = sync(&repo, &options).unwrap();
            assert_eq!(retry.conflicts, std::slice::from_ref(&edited.path));
            let _guard = gat_io::cache_race_test_hooks::install(tmp.path().join("a"), |_| {
                panic!("a recorded conflict must not force another full checkout read");
            });
            let warm = sync(&repo, &SyncOptions::default()).unwrap();
            assert_eq!(warm.conflicts, [edited.path]);
            assert_eq!(std::fs::read(path).unwrap(), b"edited");
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_published_link_can_precede_its_ledger_write_in_every_pass() {
        use crate::workspace::sync::test_fixtures::untrack;

        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_strategy(&repo, "symlink");
        track(&repo, "data/item", b"before");
        sync(&repo, &SyncOptions::default()).unwrap();
        let parent = tmp.path().join("data");
        std::fs::remove_dir_all(&parent).unwrap();
        untrack(&repo, "data");
        let desired = track(&repo, "data", b"after");
        let cache = repo.resolved_cache_root().unwrap();
        let target = cache.object_path_for_test(&desired.oid);
        std::os::unix::fs::symlink(&target, &parent).unwrap();

        let mut options = SyncOptions {
            dry_run: true,
            ..SyncOptions::default()
        };
        let preview = sync(&repo, &options).unwrap();
        assert!(preview.is_clean());
        assert_eq!(preview.removed, 1);

        options.dry_run = false;
        options.policy = ReconciliationPolicy::Validate {
            rematerialize: true,
        };
        let mut operation = test_operation(&repo, crate::session::Session::for_test());
        let files = ProgressHandle::default();
        let pass = SyncPass::begin(
            &mut operation,
            options,
            SyncTransfers {
                fetch: true,
                repair: false,
            },
            &files,
        )
        .unwrap();
        let result = pass.finish(&mut operation).unwrap();
        assert!(result.is_clean());
        assert_eq!(result.removed, 1);
        assert_eq!(std::fs::read_link(parent).unwrap(), target);
    }

    #[test]
    fn preview_checks_an_older_checkout_just_like_the_applying_window() {
        for bytes in [b"one", b"new"] {
            let tmp = crate::test_harness::git_repo();
            let repo = crate::test_harness::repository(tmp.path());
            set_strategy(&repo, "copy");
            let source = track(&repo, "a", b"one");
            track(&repo, "z", b"old");
            sync(&repo, &SyncOptions::default()).unwrap();
            track(&repo, "z", b"one");
            let first = tmp.path().join("a");
            let last = tmp.path().join("z");
            std::fs::remove_file(&first).unwrap();
            edit_preserving_stat(&last, bytes);
            let cache = repo.resolved_cache_root().unwrap();
            cache.make_object_writable_for_test(&source.oid).unwrap();
            let object = cache.object_path_for_test(&source.oid);
            std::fs::remove_file(&object).unwrap();
            let limits = ExecutionLimits::for_test(8, 8, 1, 8, 4);
            let run = |dry_run| {
                sync_with_limits(
                    &repo,
                    &SyncOptions {
                        dry_run,
                        ..SyncOptions::default()
                    },
                    limits,
                )
                .unwrap()
            };
            let preview = run(true);
            assert!(!first.exists() && !object.exists());
            let applied = run(false);
            assert_eq!(preview.conflicts, applied.conflicts);
            assert_eq!(preview.missing, applied.missing);
            assert_eq!(preview.recovered, applied.recovered);
            if bytes == b"one" {
                assert!(applied.is_clean());
                assert_eq!(std::fs::read(&first).unwrap(), bytes);
            } else {
                assert_eq!(applied.conflicts, ["z"]);
                assert_eq!(applied.missing.len(), 1);
            }
            assert_eq!(std::fs::read(last).unwrap(), bytes);
        }
    }

    #[test]
    fn previewing_a_missing_destination_does_not_authorize_replacing_a_later_copy() {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_strategy(&repo, "copy");
        track(&repo, "a", b"shared");
        track(&repo, "b", b"shared");
        let edited = track(&repo, "z", b"shared");
        sync(&repo, &SyncOptions::default()).unwrap();

        // The preview looks ahead from missing a to good b. By the time
        // z reaches validation the simulated cache already has the object.
        std::fs::remove_file(tmp.path().join("a")).unwrap();
        edit_preserving_stat(&tmp.path().join("z"), b"edited");
        let cache = repo.resolved_cache_root().unwrap();
        cache.make_object_writable_for_test(&edited.oid).unwrap();
        let object = cache.object_path_for_test(&edited.oid);
        std::fs::remove_file(&object).unwrap();
        let limits = ExecutionLimits::for_test(8, 8, 1, 8, 4);
        for dry_run in [true, false] {
            let options = SyncOptions {
                dry_run,
                policy: ReconciliationPolicy::Validate {
                    rematerialize: true,
                },
                ..SyncOptions::default()
            };
            let outcome = sync_with_limits(&repo, &options, limits).unwrap();
            assert_eq!(outcome.conflicts, std::slice::from_ref(&edited.path));
            assert_eq!(outcome.recovered, 1);
            assert_eq!(object.exists(), !dry_run);
            assert_eq!(std::fs::read(tmp.path().join("z")).unwrap(), b"edited");
        }
    }

    #[test]
    fn a_verified_mismatch_survives_transfer_and_subsequent_syncs() {
        for (fetch, finish) in [(false, true), (true, true), (true, false)] {
            for edited in ["a", "z"] {
                for window in [1, 2] {
                    check_disproved_stat(fetch, finish, edited, window);
                }
            }
        }
    }

    fn check_disproved_stat(fetch: bool, finish: bool, name: &str, window: usize) {
        let tmp = crate::test_harness::git_repo();
        let repo = crate::test_harness::repository(tmp.path());
        set_strategy(&repo, "copy");
        let edited = track(&repo, name, b"shared");
        track(&repo, if name == "a" { "z" } else { "a" }, b"shared");
        sync(&repo, &SyncOptions::default()).unwrap();

        // Simulate a write within one timestamp tick. Once staging has
        // detected it, the old stat must not override that observation.
        let path = tmp.path().join(name);
        edit_preserving_stat(&path, b"edited");
        let cache = repo.resolved_cache_root().unwrap();
        cache.make_object_writable_for_test(&edited.oid).unwrap();
        std::fs::remove_dir_all(cache.display_path()).unwrap();

        // Fix source order. The good copy can win in this or an earlier window.
        let limits = ExecutionLimits::for_test(8, 8, window, 8, 4);
        let worker = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let opts = SyncOptions {
            policy: ReconciliationPolicy::Validate {
                rematerialize: true,
            },
            ..SyncOptions::default()
        };
        let ledger = || {
            gat_io::StateStore::open(repo.layout())
                .unwrap()
                .materialized_rows_for([&edited.path])
                .unwrap()
                .pop()
                .unwrap()
        };
        let original = ledger();
        let preview = worker.install(|| {
            sync_with_limits(
                &repo,
                &SyncOptions {
                    dry_run: true,
                    ..opts.clone()
                },
                limits,
            )
            .unwrap()
        });
        assert_eq!(preview.conflicts, std::slice::from_ref(&edited.path));
        assert_eq!(ledger(), original);

        worker.install(|| {
            let mut operation = test_operation(&repo, crate::session::Session::with_limits(limits));
            let files = ProgressHandle::default();
            let pass = SyncPass::begin(
                &mut operation,
                opts.clone(),
                SyncTransfers {
                    fetch,
                    repair: false,
                },
                &files,
            )
            .unwrap();
            assert!(pass.outcome().missing.is_empty());
            assert_eq!(pass.outcome().recovered, 1);
            if finish {
                let outcome = pass.finish(&mut operation).unwrap();
                assert_eq!(outcome.conflicts, std::slice::from_ref(&edited.path));
                assert_eq!(outcome.rematerialized, 1);
            }
        });
        assert_eq!(ledger().oid(), edited.oid);
        assert_ne!(ledger(), original);
        let retry = sync(&repo, &opts).unwrap();
        assert_eq!(retry.conflicts, [edited.path]);
        assert_eq!(retry.rematerialized, 1);
        assert_eq!(std::fs::read(path).unwrap(), b"edited");
    }
}
