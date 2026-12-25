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
    use_current_thread: bool,
    tokio_worker: NonZeroUsize,
    tokio_blocking: NonZeroUsize,
}

impl ProcessResourcePolicy {
    fn for_command(command: &Command, parallelism: Option<NonZeroUsize>) -> Self {
        let cpu_threads = parallelism.unwrap_or(NonZeroUsize::MIN);
        // These commands run parallel iterators synchronously. The caller
        // can participate, and one Tokio worker can handle signals.
        let synchronous = matches!(
            command,
            Command::Diff { .. } | Command::LsFiles { .. } | Command::Mount { .. }
        );
        let trust_state = matches!(
            command,
            Command::Sync {
                trust_state: true,
                rematerialize: false,
                ..
            }
        );
        let cpu = if synchronous || trust_state {
            cpu_threads
        } else {
            // Allow worktree operations to overlap synchronous file I/O.
            NonZeroUsize::new(cpu_threads.get().saturating_mul(4)).unwrap()
        };
        Self {
            cpu,
            // Leave a dedicated worker available even on a single CPU.
            use_current_thread: synchronous && cpu.get() > 1,
            tokio_worker: if synchronous {
                NonZeroUsize::MIN
            } else {
                NonZeroUsize::new(cpu_threads.get().min(2)).unwrap()
            },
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
    let mut pool = rayon::ThreadPoolBuilder::new().num_threads(policy.cpu.get());
    if policy.use_current_thread {
        pool = pool.use_current_thread();
    }
    pool.build_global().map_err(ProcessResourcesError::Rayon)?;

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
    use crate::cli::Cli;
    use clap::Parser;

    fn policy(args: &str, cpus: Option<NonZeroUsize>) -> ProcessResourcePolicy {
        let cli = Cli::try_parse_from(args.split_whitespace()).unwrap();
        ProcessResourcePolicy::for_command(&cli.command, cpus)
    }

    #[test]
    fn lock_readers_use_one_worker_per_cpu() {
        for args in [
            "gat diff",
            "gat diff main HEAD",
            "gat ls-files",
            "gat mount update data",
        ] {
            let multiple = policy(args, NonZeroUsize::new(7));
            assert_eq!(multiple.cpu.get(), 7, "{args}");
            assert!(multiple.use_current_thread, "{args}");
            assert_eq!(multiple.tokio_worker.get(), 1, "{args}");

            let single = policy(args, None);
            assert_eq!(single.cpu.get(), 1, "{args}");
            assert!(!single.use_current_thread, "{args}");
        }
    }

    #[test]
    fn trusting_state_keeps_transfer_workers_available() {
        let trusted = policy("gat sync --trust-state", NonZeroUsize::new(4));
        assert_eq!(trusted.cpu.get(), 4);
        assert!(!trusted.use_current_thread);
        assert_eq!(trusted.tokio_worker.get(), 2);
    }

    #[test]
    fn rematerializing_files_keeps_io_parallelism_even_with_trust_state() {
        let cpus = NonZeroUsize::new(4);
        assert_eq!(
            policy("gat sync --trust-state --rematerialize", cpus),
            policy("gat sync", cpus)
        );
    }

    #[test]
    fn policy_uses_minimal_workers_when_parallelism_detection_fails() {
        let policy = policy("gat sync", None);
        assert_eq!(policy.cpu.get(), 4);
        assert_eq!(policy.tokio_worker.get(), 1);
        assert_eq!(
            policy.tokio_blocking.get(),
            LOCAL_TRANSFER_CONCURRENCY.get()
        );
    }

    #[test]
    fn policy_bounds_async_workers_independently_of_cpu_workers() {
        let policy = policy("gat sync", NonZeroUsize::new(7));
        assert_eq!(policy.cpu.get(), 28);
        assert_eq!(policy.tokio_worker.get(), 2);
        assert_eq!(
            policy.tokio_blocking.get(),
            LOCAL_TRANSFER_CONCURRENCY.get()
        );
    }
}
