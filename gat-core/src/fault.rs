//! One-shot, thread-local crash-injection points (test builds only).
//!
//! Mount transaction and replay tests use these to fail at the boundary
//! between a durable filesystem publish (a `gat.lock` shard or flat file) and
//! the `SQLite` desired-state commit containing it, without undoing the
//! already-durable filesystem write -- faithfully modeling a process that died
//! there.
//!
//! The armed label is thread-local because the test runner executes tests
//! concurrently on separate threads: a process-global flag could let one test
//! arm a fault that an unrelated test hits (or silently disarms).

use std::cell::RefCell;

/// The injected failure [`hit`] raises at an armed boundary. It carries only
/// the boundary label and stands in for no real failure mode.
#[derive(Debug, thiserror::Error)]
#[error("injected fault at `{label}`")]
pub struct InjectedFault {
    label: String,
}

thread_local! {
    static ARMED: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Fails once if `label` is armed on this thread, disarming it so recovery
/// that re-runs the same boundary proceeds; otherwise a no-op.
///
/// # Errors
///
/// Returns [`InjectedFault`] when `label` is the armed label.
pub fn hit(label: &str) -> Result<(), InjectedFault> {
    ARMED.with(|armed| {
        let mut armed = armed.borrow_mut();
        if armed.as_deref() == Some(label) {
            *armed = None;
            return Err(InjectedFault {
                label: label.to_string(),
            });
        }
        Ok(())
    })
}

/// Disarms this thread's injection point when dropped, including during a
/// panic. Without it, a failed assertion could leave a label armed on a
/// reused test-runner thread, where an unrelated later test would trip it.
#[must_use]
pub struct ArmedGuard(());

impl Drop for ArmedGuard {
    fn drop(&mut self) {
        ARMED.with(|armed| *armed.borrow_mut() = None);
    }
}

/// Arms `label` on this thread until the returned guard drops: the next
/// [`hit`] with this label fails once.
pub fn armed(label: &str) -> ArmedGuard {
    ARMED.with(|armed| *armed.borrow_mut() = Some(label.to_string()));
    ArmedGuard(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn armed_label_fails_once_then_disarms() {
        let _guard = armed("boundary");
        assert!(hit("other").is_ok());
        assert!(hit("boundary").is_err());
        assert!(hit("boundary").is_ok());
    }

    #[test]
    fn dropping_the_guard_disarms() {
        drop(armed("boundary"));
        assert!(hit("boundary").is_ok());
    }
}
