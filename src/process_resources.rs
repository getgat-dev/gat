//! Explicit process-wide execution-resource bootstrap.
//!
//! The CLI owns one Tokio runtime and Rayon global pool for the lifetime of
//! one invocation. Operation-scoped limits remain below this boundary:
//! `RemoteExecutor` controls remote jobs and physical requests, while this
//! module only owns process-wide worker capacity.

use crate::cli::Command;
use gat_engine::LOCAL_TRANSFER_CONCURRENCY;
use std::num::NonZeroUsize;
use std::time::Duration;

/// How long exit waits for blocking work whose task was already dropped. A
/// cancelled operation can leave a DNS lookup or file copy running that no
/// signal can stop.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// The parallel work a command does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Workload {
    /// No parallel work. Git starts one merge driver per conflicting shard, so
    /// these stay cheap.
    Light,
    /// Parallel iterators that the calling thread runs synchronously.
    LockReader,
    /// File I/O only for paths whose tracked content changed, so starting more
    /// workers would usually cost more than it saves.
    TrustedState,
    /// Parallel file I/O.
    WorktreeIo,
}

impl Workload {
    const fn of(command: &Command) -> Self {
        match command {
            Command::Init { .. }
            | Command::Remote { .. }
            | Command::Selection { .. }
            | Command::Config { .. }
            | Command::Route { .. }
            | Command::MergeDriver { .. } => Self::Light,
            Command::Diff { .. } | Command::LsFiles { .. } | Command::Mount { .. } => {
                Self::LockReader
            }
            Command::Sync {
                trust_state: true,
                rematerialize: false,
                ..
            } => Self::TrustedState,
            Command::Add { .. }
            | Command::Rm { .. }
            | Command::Mv { .. }
            | Command::Status { .. }
            | Command::Push { .. }
            | Command::Fetch { .. }
            | Command::Pull { .. }
            | Command::Gc { .. }
            | Command::Sync { .. }
            | Command::System { .. }
            | Command::Hook { .. } => Self::WorktreeIo,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessResourcePolicy {
    cpu: usize,
    use_current_thread: bool,
    tokio_worker: usize,
}

impl ProcessResourcePolicy {
    fn new(workload: Workload, parallelism: Option<NonZeroUsize>) -> Self {
        let cpus = parallelism.map_or(1, NonZeroUsize::get);
        match workload {
            // The caller only waits for the pool, so one worker makes progress.
            Workload::Light => Self {
                cpu: 1,
                use_current_thread: false,
                tokio_worker: 1,
            },
            Workload::LockReader => Self {
                cpu: cpus,
                // Leave a dedicated worker available even on a single CPU.
                use_current_thread: cpus > 1,
                // Only handles signals.
                tokio_worker: 1,
            },
            Workload::TrustedState => Self {
                cpu: cpus,
                use_current_thread: false,
                tokio_worker: cpus.min(2),
            },
            Workload::WorktreeIo => Self {
                // Allow worktree operations to overlap synchronous file I/O.
                cpu: cpus.saturating_mul(4),
                use_current_thread: false,
                tokio_worker: cpus.min(2),
            },
        }
    }
}

/// Technical failure while creating process-wide execution resources.
#[derive(Debug, thiserror::Error)]
pub enum ProcessResourcesError {
    #[error("could not initialize the process CPU pool")]
    Rayon(#[source] rayon::ThreadPoolBuildError),
    #[error("could not initialize the process task runtime")]
    Tokio(#[source] std::io::Error),
}

/// Initializes Gat's process-wide Rayon pool and Tokio runtime.
///
/// The returned runtime must remain alive until all command work and output
/// rendering complete; pass it to [`shutdown`] then. Rayon is initialized
/// before the runtime because its global pool can only be configured once per
/// process.
pub fn initialize(command: &Command) -> Result<tokio::runtime::Runtime, ProcessResourcesError> {
    let policy = ProcessResourcePolicy::new(
        Workload::of(command),
        std::thread::available_parallelism().ok(),
    );
    let mut pool = rayon::ThreadPoolBuilder::new().num_threads(policy.cpu);
    if policy.use_current_thread {
        pool = pool.use_current_thread();
    }
    pool.build_global().map_err(ProcessResourcesError::Rayon)?;

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(policy.tokio_worker)
        .max_blocking_threads(LOCAL_TRANSFER_CONCURRENCY.get())
        .enable_all()
        .build()
        .map_err(ProcessResourcesError::Tokio)
}

/// Stops the runtime without waiting indefinitely for detached blocking work,
/// as dropping it would.
pub fn shutdown(runtime: tokio::runtime::Runtime) {
    runtime.shutdown_timeout(SHUTDOWN_GRACE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;
    use std::sync::mpsc;

    #[test]
    fn every_command_starts_only_the_workers_it_uses() {
        use Workload::{Light, LockReader, TrustedState, WorktreeIo};
        for (args, expected) in [
            ("init", Light),
            ("remote list", Light),
            ("selection list", Light),
            ("config cache.location", Light),
            ("route list", Light),
            ("merge-driver O A B", Light),
            ("diff", LockReader),
            ("diff main HEAD", LockReader),
            ("ls-files", LockReader),
            ("mount update data", LockReader),
            ("sync --trust-state", TrustedState),
            ("sync --trust-state --rematerialize", WorktreeIo),
            ("sync", WorktreeIo),
            ("add a", WorktreeIo),
            ("rm a", WorktreeIo),
            ("mv a b", WorktreeIo),
            ("status", WorktreeIo),
            ("push", WorktreeIo),
            ("fetch", WorktreeIo),
            ("pull", WorktreeIo),
            ("gc", WorktreeIo),
            ("system inspect", WorktreeIo),
            ("hook post-merge", WorktreeIo),
        ] {
            let cli = Cli::try_parse_from(std::iter::once("gat").chain(args.split(' '))).unwrap();
            assert_eq!(Workload::of(&cli.command), expected, "{args}");
        }
    }

    #[test]
    fn policy_scales_workers_with_the_workload() {
        for (workload, cpus, expected) in [
            (Workload::Light, Some(7), (1, false, 1)),
            (Workload::Light, None, (1, false, 1)),
            (Workload::LockReader, Some(7), (7, true, 1)),
            (Workload::LockReader, None, (1, false, 1)),
            (Workload::TrustedState, Some(4), (4, false, 2)),
            (Workload::WorktreeIo, Some(7), (28, false, 2)),
            (Workload::WorktreeIo, None, (4, false, 1)),
        ] {
            let policy = ProcessResourcePolicy::new(workload, cpus.and_then(NonZeroUsize::new));
            assert_eq!(
                (policy.cpu, policy.use_current_thread, policy.tokio_worker),
                expected,
                "{workload:?} {cpus:?}"
            );
        }
    }

    #[test]
    fn shutdown_does_not_wait_for_parked_blocking_work() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (release, parked) = mpsc::channel::<()>();
        let (started, running) = mpsc::channel();
        runtime.spawn_blocking(move || {
            started.send(()).unwrap();
            let _ = parked.recv();
        });
        running.recv().unwrap();
        let (stopped, done) = mpsc::channel();
        std::thread::spawn(move || {
            shutdown(runtime);
            stopped.send(()).unwrap();
        });
        done.recv_timeout(SHUTDOWN_GRACE * 10)
            .expect("shutdown must not wait for the parked task");
        drop(release);
    }
}
