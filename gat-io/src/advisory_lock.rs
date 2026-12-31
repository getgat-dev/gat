//! Bounded waits for operating-system advisory file locks.
//!
//! The repository lock and the shared cache lease use different lock files and
//! modes but the same wait: poll until the holder finishes or the deadline
//! passes. The operating system releases a lock when its last descriptor
//! closes, so a killed process never leaves one behind.

use std::fs::{File, TryLockError};
use std::io;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LockMode {
    /// Any number of shared holders may coexist.
    Shared,
    /// Excludes every other holder.
    Exclusive,
}

#[derive(Debug)]
pub(crate) enum LockWaitError {
    /// Another holder kept the lock past the deadline.
    TimedOut,
    /// The operating system could not evaluate the lock request.
    Io(io::Error),
}

/// Lock `file`, waiting up to `wait` for a conflicting holder.
pub(crate) fn acquire(file: &File, mode: LockMode, wait: Duration) -> Result<(), LockWaitError> {
    let deadline = Instant::now() + wait;
    loop {
        let attempt = match mode {
            LockMode::Shared => file.try_lock_shared(),
            LockMode::Exclusive => file.try_lock(),
        };
        match attempt {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => {
                return Err(LockWaitError::TimedOut);
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(POLL_INTERVAL),
            Err(TryLockError::Error(source)) => return Err(LockWaitError::Io(source)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(path: &std::path::Path) -> File {
        File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .unwrap()
    }

    #[test]
    fn shared_holders_coexist_and_exclude_an_exclusive_one() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("lock");
        let (first, second, third) = (open(&path), open(&path), open(&path));

        acquire(&first, LockMode::Shared, Duration::ZERO).unwrap();
        acquire(&second, LockMode::Shared, Duration::ZERO).unwrap();
        assert!(matches!(
            acquire(&third, LockMode::Exclusive, Duration::ZERO),
            Err(LockWaitError::TimedOut)
        ));

        first.unlock().unwrap();
        second.unlock().unwrap();
        acquire(&third, LockMode::Exclusive, Duration::ZERO).unwrap();
        assert!(matches!(
            acquire(&first, LockMode::Shared, Duration::ZERO),
            Err(LockWaitError::TimedOut)
        ));
    }
}
