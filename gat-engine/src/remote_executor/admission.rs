//! Atomic object-slot and payload reservations. No partial leases are retained.

use crate::limits::RemoteConcurrency;
use crate::remote_catalog::RemoteId;
use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

pub(super) const GLOBAL_BYTES: usize = 256 * 1024 * 1024;
pub(super) const REMOTE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Default)]
struct Usage {
    jobs: usize,
    bytes: usize,
}

#[derive(Clone, Copy)]
struct Waiter {
    ticket: u64,
    bytes: usize,
}

#[derive(Default)]
struct State {
    total: Usage,
    remotes: HashMap<RemoteId, Usage>,
    waiting: HashMap<RemoteId, Waiter>,
    eligible: BTreeSet<u64>,
    next_ticket: u64,
}

impl State {
    fn has_remote_room(&self, remote: RemoteId, bytes: usize, limits: RemoteConcurrency) -> bool {
        self.remotes.get(&remote).is_none_or(|usage| {
            usage.jobs < limits.per_remote.get() && usage.bytes + bytes <= REMOTE_BYTES
        })
    }

    fn update_eligibility(&mut self, remote: RemoteId, limits: RemoteConcurrency) {
        let Some(waiter) = self.waiting.get(&remote) else {
            return;
        };
        if self.has_remote_room(remote, waiter.bytes, limits) {
            self.eligible.insert(waiter.ticket);
        } else {
            self.eligible.remove(&waiter.ticket);
        }
    }

    fn is_next_waiter(
        &mut self,
        remote: RemoteId,
        bytes: usize,
        limits: RemoteConcurrency,
    ) -> bool {
        let next_ticket = self.next_ticket;
        let (ticket, cost_changed) = match self.waiting.entry(remote) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                // An error frontier can replace this remote's pending head.
                let waiter = entry.get_mut();
                let changed = waiter.bytes != bytes;
                waiter.bytes = bytes;
                (waiter.ticket, changed)
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Waiter {
                    ticket: next_ticket,
                    bytes,
                });
                self.next_ticket += 1;
                (next_ticket, true)
            }
        };
        // Changing one remote's queue head or lease count changes only its own
        // eligibility. Keep locally blocked waiters' tickets so they resume
        // their original place as soon as their own capacity is available.
        if cost_changed {
            self.update_eligibility(remote, limits);
        }
        self.eligible.first() == Some(&ticket)
    }

    fn remove_waiter(&mut self, remote: RemoteId) -> bool {
        let Some(waiter) = self.waiting.remove(&remote) else {
            return false;
        };
        self.eligible.remove(&waiter.ticket);
        if self.waiting.is_empty() {
            self.next_ticket = 0;
        }
        true
    }
}

pub(super) struct Admission {
    limits: RemoteConcurrency,
    state: Mutex<State>,
    changed: Notify,
}

pub(crate) struct TransferLease {
    admission: Arc<Admission>,
    remote: RemoteId,
    bytes: usize,
}

impl Drop for TransferLease {
    fn drop(&mut self) {
        let mut state = self.admission.state.lock().unwrap();
        state.total.jobs -= 1;
        state.total.bytes -= self.bytes;
        let remote = state.remotes.get_mut(&self.remote).unwrap();
        remote.jobs -= 1;
        remote.bytes -= self.bytes;
        if remote.jobs == 0 {
            state.remotes.remove(&self.remote);
        }
        state.update_eligibility(self.remote, self.admission.limits);
        drop(state);
        self.admission.changed.notify_waiters();
    }
}

impl Admission {
    pub(super) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    pub(super) fn forget_waiter(&self, remote: RemoteId) {
        let mut state = self.state.lock().unwrap();
        let removed = state.remove_waiter(remote);
        drop(state);
        if removed {
            self.changed.notify_waiters();
        }
    }

    pub(super) fn try_acquire(
        self: &Arc<Self>,
        remote: RemoteId,
        bytes: usize,
    ) -> Option<TransferLease> {
        assert!(
            bytes <= REMOTE_BYTES,
            "prepared transfer must fit per-remote capacity"
        );
        let mut state = self.state.lock().unwrap();
        let global_room = state.total.jobs < self.limits.global.get()
            && state.total.bytes + bytes <= GLOBAL_BYTES;
        let uncontended = state.waiting.is_empty()
            && global_room
            && state.has_remote_room(remote, bytes, self.limits);
        if !uncontended {
            // The oldest locally eligible waiter owns the next global
            // opportunity while its full payload reservation cannot yet fit.
            if !state.is_next_waiter(remote, bytes, self.limits) || !global_room {
                return None;
            }
            state.remove_waiter(remote);
        }
        state.total.jobs += 1;
        state.total.bytes += bytes;
        let usage = state.remotes.entry(remote).or_default();
        usage.jobs += 1;
        usage.bytes += bytes;
        drop(state);
        if !uncontended {
            self.changed.notify_waiters();
        }
        Some(TransferLease {
            admission: Arc::clone(self),
            remote,
            bytes,
        })
    }

    pub(super) fn new(limits: RemoteConcurrency) -> Arc<Self> {
        Arc::new(Self {
            limits,
            state: Mutex::new(State::default()),
            changed: Notify::new(),
        })
    }

    #[cfg(test)]
    pub(super) async fn acquire(self: &Arc<Self>, remote: RemoteId, bytes: usize) -> TransferLease {
        struct Waiting {
            admission: Arc<Admission>,
            remote: RemoteId,
        }
        impl Drop for Waiting {
            fn drop(&mut self) {
                self.admission.forget_waiter(self.remote);
            }
        }
        let _waiting = Waiting {
            admission: Arc::clone(self),
            remote,
        };
        loop {
            let changed = self.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if let Some(lease) = self.try_acquire(remote, bytes) {
                return lease;
            }
            changed.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;

    #[test]
    fn forgetting_an_absent_waiter_does_not_wake_coordinators() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a", "b"]);
        let admission = Admission::new(RemoteConcurrency {
            global: NonZeroUsize::new(1).unwrap(),
            per_remote: NonZeroUsize::new(1).unwrap(),
        });
        let _held = admission.try_acquire(handles[0].id(), 1).unwrap();
        assert!(admission.try_acquire(handles[1].id(), 1).is_none());
        runtime.block_on(async {
            let changed = admission.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            admission.forget_waiter(handles[0].id());
            assert!(futures::poll!(&mut changed).is_pending());
            admission.forget_waiter(handles[1].id());
            assert!(futures::poll!(&mut changed).is_ready());
        });
    }

    #[test]
    fn last_lease_removes_idle_accounting_without_losing_a_waiter() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a"]);
        let id = handles[0].id();
        let admission = Admission::new(RemoteConcurrency {
            global: NonZeroUsize::new(2).unwrap(),
            per_remote: NonZeroUsize::new(2).unwrap(),
        });
        let first = admission.try_acquire(id, 1).unwrap();
        let second = admission.try_acquire(id, 1).unwrap();
        assert!(admission.try_acquire(id, 1).is_none());
        drop(first);
        assert_eq!(admission.state.lock().unwrap().remotes[&id].jobs, 1);
        drop(second);
        {
            let state = admission.state.lock().unwrap();
            assert!(state.remotes.is_empty());
            assert_eq!(state.total.jobs, 0);
            assert_eq!(state.total.bytes, 0);
            assert_eq!(state.waiting[&id].bytes, 1);
            assert_eq!(state.eligible.first(), Some(&state.waiting[&id].ticket));
        }
        let resumed = admission.try_acquire(id, 1).unwrap();
        assert!(admission.state.lock().unwrap().waiting.is_empty());
        drop(resumed);
        assert!(admission.state.lock().unwrap().remotes.is_empty());
    }

    #[test]
    fn reservations_bound_bytes_and_preserve_large_job_opportunity() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a", "b", "c"]);
        let [a, b, c] = [handles[0].id(), handles[1].id(), handles[2].id()];
        let admission = Admission::new(RemoteConcurrency {
            global: NonZeroUsize::new(256).unwrap(),
            per_remote: NonZeroUsize::new(128).unwrap(),
        });
        let first = admission.try_acquire(a, REMOTE_BYTES).unwrap();
        let second = admission.try_acquire(b, REMOTE_BYTES).unwrap();
        assert!(admission.try_acquire(c, REMOTE_BYTES).is_none());
        drop(first);
        assert!(
            admission.try_acquire(a, 1).is_none(),
            "a newcomer cannot overtake the queued large reservation"
        );
        let third = admission.try_acquire(c, REMOTE_BYTES).unwrap();
        drop(second);
        drop(third);
        let tiny = admission.try_acquire(a, 1).unwrap();
        assert_eq!(admission.state.lock().unwrap().total.bytes, 1);
        drop(tiny);
        assert_eq!(admission.state.lock().unwrap().total.bytes, 0);
    }

    #[test]
    fn newly_eligible_waiter_keeps_its_place_ahead_of_newer_waiters() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a", "b", "c"]);
        let [a, b, c] = [handles[0].id(), handles[1].id(), handles[2].id()];
        let admission = Admission::new(RemoteConcurrency {
            global: NonZeroUsize::new(8).unwrap(),
            per_remote: NonZeroUsize::new(2).unwrap(),
        });
        let a_lease = admission.try_acquire(a, REMOTE_BYTES).unwrap();
        let b_lease = admission.try_acquire(b, REMOTE_BYTES).unwrap();
        assert!(admission.try_acquire(a, REMOTE_BYTES).is_none());
        assert!(admission.try_acquire(c, REMOTE_BYTES).is_none());

        // Replacing the oldest queue head can make it eligible without a
        // release on that remote. The new head still needs global byte room.
        assert!(admission.try_acquire(a, 0).is_some());
        // Restore the original wait order for a lease-release transition.
        admission.forget_waiter(c);
        assert!(admission.try_acquire(a, REMOTE_BYTES).is_none());
        assert!(admission.try_acquire(c, REMOTE_BYTES).is_none());

        drop(a_lease);
        assert!(admission.try_acquire(c, REMOTE_BYTES).is_none());
        let next_a = admission.try_acquire(a, REMOTE_BYTES).unwrap();
        drop(b_lease);
        assert!(admission.try_acquire(c, REMOTE_BYTES).is_some());
        drop(next_a);
    }

    #[test]
    fn saturated_remote_never_reserves_global_capacity() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (_dir, handles) = crate::remote_session::test_support::open_handles(&["a", "b"]);
        let admission = Admission::new(RemoteConcurrency {
            global: NonZeroUsize::new(2).unwrap(),
            per_remote: NonZeroUsize::new(1).unwrap(),
        });
        let _a = admission.try_acquire(handles[0].id(), 1).unwrap();
        assert!(admission.try_acquire(handles[0].id(), 1).is_none());
        assert!(admission.try_acquire(handles[1].id(), 1).is_some());
    }
}
