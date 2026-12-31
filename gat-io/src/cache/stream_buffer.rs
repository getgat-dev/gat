//! The worker-local buffer shared by local streaming copy and hash loops.

/// Large enough to amortize the cost of local I/O calls.
pub(super) const STREAM_BUFFER_SIZE: usize = 1024 * 1024;

thread_local! {
    // Jobs that run in turn on one worker thread, such as tokio's blocking
    // pool, share an allocation instead of zeroing a new one each.
    static STREAM_BUFFER: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` with a worker-local scratch buffer at least
/// `min(size_hint, STREAM_BUFFER_SIZE)` bytes long (and at least 1 byte,
/// so a zero-size object still gets a usable buffer to detect EOF with).
/// `size_hint` is the object's known size, or `None` when streaming from
/// a source of unknown length (in which case the full
/// [`STREAM_BUFFER_SIZE`] is used).
///
/// The buffer only ever grows to the largest size a worker thread has needed
/// so far. `f` must not run Rayon work, which could enter this function again
/// on the same thread.
pub(super) fn with_stream_buffer<T>(size_hint: Option<u64>, f: impl FnOnce(&mut [u8]) -> T) -> T {
    let wanted = size_hint
        .map_or(STREAM_BUFFER_SIZE, |size| {
            usize::try_from(size)
                .unwrap_or(usize::MAX)
                .min(STREAM_BUFFER_SIZE)
        })
        .max(1);
    STREAM_BUFFER.with(|cell| {
        let mut buf = cell.borrow_mut();
        if buf.len() < wanted {
            // Geometric Vec growth can retain more than the transfer budget
            // when a worker first sees an intermediate-sized object.
            let additional = wanted - buf.len();
            buf.reserve_exact(additional);
            buf.resize(wanted, 0);
        }
        f(&mut buf[..wanted])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_buffer_is_sized_to_the_hint_when_smaller_than_the_cap() {
        with_stream_buffer(Some(4096), |buf| {
            assert_eq!(buf.len(), 4096);
        });
    }

    #[test]
    fn stream_buffer_caps_at_stream_buffer_size_for_a_larger_hint() {
        with_stream_buffer(Some(u64::MAX), |buf| {
            assert_eq!(buf.len(), STREAM_BUFFER_SIZE);
        });
    }

    #[test]
    fn stream_buffer_uses_the_full_cap_with_no_hint() {
        with_stream_buffer(None, |buf| {
            assert_eq!(buf.len(), STREAM_BUFFER_SIZE);
        });
    }

    #[test]
    fn stream_buffer_never_shrinks_below_a_prior_larger_call_on_the_same_thread() {
        with_stream_buffer(Some(STREAM_BUFFER_SIZE as u64), |buf| {
            assert_eq!(buf.len(), STREAM_BUFFER_SIZE);
        });
        // Reusing the worker-local buffer for a small object must not
        // reallocate: the returned slice is still only as long as this
        // call asked for, but the underlying allocation stays put.
        with_stream_buffer(Some(64), |buf| {
            assert_eq!(buf.len(), 64);
        });
        let retained_capacity = STREAM_BUFFER.with(|cell| cell.borrow().capacity());
        assert!(retained_capacity >= STREAM_BUFFER_SIZE);
    }

    #[test]
    fn stream_buffer_gives_at_least_one_byte_for_a_zero_size_hint() {
        with_stream_buffer(Some(0), |buf| {
            assert_eq!(buf.len(), 1);
        });
    }

    #[test]
    fn stream_buffer_reuses_capacity_across_repeated_calls_without_exceeding_the_cap() {
        // Repeated calls with a variety of hints (including ones above the
        // cap and unknown-size `None`) must never grow the underlying
        // allocation past `STREAM_BUFFER_SIZE`, and once the buffer has
        // reached the cap it must be reused verbatim (no further
        // reallocation) for every later call on this thread.
        let hints = [
            Some(1u64),
            Some(4096),
            None,
            Some(STREAM_BUFFER_SIZE as u64 * 8),
            Some(64),
            None,
            Some(STREAM_BUFFER_SIZE as u64),
        ];
        for hint in hints {
            with_stream_buffer(hint, |buf| {
                assert!(buf.len() <= STREAM_BUFFER_SIZE);
            });
            let capacity = STREAM_BUFFER.with(|cell| cell.borrow().capacity());
            assert!(
                capacity <= STREAM_BUFFER_SIZE,
                "retained capacity {capacity} exceeded STREAM_BUFFER_SIZE"
            );
        }
        let final_capacity = STREAM_BUFFER.with(|cell| cell.borrow().capacity());
        assert_eq!(
            final_capacity, STREAM_BUFFER_SIZE,
            "the largest hint seen (a full-cap request) must have grown the buffer to \
             exactly STREAM_BUFFER_SIZE and no later smaller call may shrink it back down"
        );
    }

    #[test]
    fn stream_buffer_growth_from_intermediate_sizes_stays_within_budget() {
        std::thread::spawn(|| {
            let intermediate = STREAM_BUFFER_SIZE * 3 / 4;
            with_stream_buffer(Some(intermediate as u64), |buf| {
                assert_eq!(buf.len(), intermediate);
            });
            let allocation = with_stream_buffer(None, |buf| {
                assert_eq!(buf.len(), STREAM_BUFFER_SIZE);
                buf.as_ptr() as usize
            });
            STREAM_BUFFER.with(|cell| {
                assert_eq!(cell.borrow().capacity(), STREAM_BUFFER_SIZE);
            });
            with_stream_buffer(Some(7), |buf| {
                assert_eq!(buf.as_ptr() as usize, allocation);
            });
        })
        .join()
        .unwrap();
    }
}
