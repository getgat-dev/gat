//! Explicit process-wide execution-resource bootstrap.
//!
//! The CLI owns one Tokio runtime and Rayon global pool for the lifetime of
//! one invocation. Operation-scoped limits remain below this boundary:
//! `RemoteExecutor` controls remote jobs and physical requests, while this
//! module only owns process-wide worker capacity.

use crate::cli::Command;
use gat_engine::LOCAL_TRANSFER_CONCURRENCY;
use std::num::NonZeroUsize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessResourcePolicy {
    cpu: NonZeroUsize,
    tokio_worker: NonZeroUsize,
    tokio_blocking: NonZeroUsize,
}

impl ProcessResourcePolicy {
    fn for_command(command: &Command, parallelism: Option<NonZeroUsize>) -> Self {
        let cpu_threads = parallelism.unwrap_or_else(|| NonZeroUsize::new(1).unwrap());
        let cpu = match command {
            // Committed comparisons work in batches of Git objects. Small
            // changes often need only two blobs. Larger comparisons spend
            // most of their time inflating, decoding and validating them.
            Command::Diff { rev2: Some(_), .. } => cpu_threads,
            // Allow worktree operations to overlap synchronous file I/O.
            _ => NonZeroUsize::new(cpu_threads.get().saturating_mul(4)).unwrap(),
        };
        Self {
            cpu,
            tokio_worker: NonZeroUsize::new(cpu_threads.get().min(2)).unwrap(),
            tokio_blocking: LOCAL_TRANSFER_CONCURRENCY,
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
/// rendering complete. Rayon is initialized before the runtime because its
/// global pool can only be configured once per process.
pub fn initialize(command: &Command) -> Result<tokio::runtime::Runtime, ProcessResourcesError> {
    let policy =
        ProcessResourcePolicy::for_command(command, std::thread::available_parallelism().ok());
    rayon::ThreadPoolBuilder::new()
        .num_threads(policy.cpu.get())
        .build_global()
        .map_err(ProcessResourcesError::Rayon)?;

    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(policy.tokio_worker.get())
        .max_blocking_threads(policy.tokio_blocking.get())
        .enable_all()
        .build()
        .map_err(ProcessResourcesError::Tokio)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(rev2: Option<&str>) -> Command {
        Command::Diff {
            rev1: Some("main".into()),
            rev2: rev2.map(String::from),
            selection: crate::cli::RepositorySelectionArgs::default(),
        }
    }

    #[test]
    fn committed_comparisons_use_one_worker_per_cpu() {
        let command = diff(Some("HEAD"));
        let policy = ProcessResourcePolicy::for_command(&command, NonZeroUsize::new(7));
        assert_eq!(policy.cpu.get(), 7);
        assert_eq!(
            ProcessResourcePolicy::for_command(&command, None).cpu.get(),
            1
        );
    }

    #[test]
    fn policy_uses_minimal_workers_when_parallelism_detection_fails() {
        let policy = ProcessResourcePolicy::for_command(&diff(None), None);
        assert_eq!(policy.cpu.get(), 4);
        assert_eq!(policy.tokio_worker.get(), 1);
        assert_eq!(
            policy.tokio_blocking.get(),
            LOCAL_TRANSFER_CONCURRENCY.get()
        );
    }

    #[test]
    fn policy_bounds_async_workers_independently_of_cpu_workers() {
        let policy = ProcessResourcePolicy::for_command(&diff(None), NonZeroUsize::new(7));
        assert_eq!(policy.cpu.get(), 28);
        assert_eq!(policy.tokio_worker.get(), 2);
        assert_eq!(
            policy.tokio_blocking.get(),
            LOCAL_TRANSFER_CONCURRENCY.get()
        );
    }
}
