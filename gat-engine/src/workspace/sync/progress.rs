//! Counting each selected file once across the passes of one sync.

use super::{SyncOutcome, SyncTransfers};
use gat_core::lexical_path::GatPath;
use gat_core::oid::Oid;
use gat_core::progress::{ProgressActivity, ProgressHandle};

pub(super) fn set_phase(progress: Option<&ProgressHandle>, activity: ProgressActivity) {
    if let Some(progress) = progress {
        progress.set_activity(activity);
    }
}

/// A path is credited by the phase that finishes it. Only an enabled
/// transfer can take responsibility for an unresolved path.
pub(super) enum PathDisposition {
    Complete,
    Missing,
    Corrupted,
}

/// Compact credits for a stable, ordered sequence of files. A run with
/// no completions needs no backing storage.
#[derive(Default)]
pub(super) struct FileCredits {
    words: Vec<u64>,
    len: usize,
}

impl FileCredits {
    pub(super) fn record(&mut self, counted: bool) {
        if counted {
            let word = self.len / 64;
            self.words.resize(word + 1, 0);
            self.words[word] |= 1 << (self.len % 64);
        }
        self.len += 1;
    }

    pub(super) fn contains(&self, index: usize) -> bool {
        debug_assert!(index < self.len);
        self.words
            .get(index / 64)
            .is_some_and(|word| word & (1 << (index % 64)) != 0)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = bool> {
        (0..self.len).map(|index| self.contains(index))
    }
}

impl FromIterator<bool> for FileCredits {
    fn from_iter<T: IntoIterator<Item = bool>>(iter: T) -> Self {
        let mut credits = Self::default();
        for counted in iter {
            credits.record(counted);
        }
        credits
    }
}

/// One counter for the selection, including transfers between passes.
#[derive(Clone, Copy)]
pub(super) struct SyncProgress<'a> {
    pub(super) files: &'a ProgressHandle,
    pub(super) transfers: SyncTransfers,
    pub(super) transferred: [&'a [(GatPath, Oid)]; 2],
    pub(super) prepared: Option<&'a FileCredits>,
    pub(super) next_desired: usize,
}

impl<'a> SyncProgress<'a> {
    pub(super) const fn new(files: &'a ProgressHandle, transfers: SyncTransfers) -> Self {
        Self {
            files,
            transfers,
            transferred: [&[], &[]],
            prepared: None,
            next_desired: 0,
        }
    }

    pub(super) fn all(files: &'a ProgressHandle) -> Self {
        Self::new(files, SyncTransfers::default())
    }

    /// Rematerialization visits the whole selection after transfer. Merge
    /// its actions with ordered local and transfer credits in a single pass.
    pub(super) fn after_transfers(self, first: &'a SyncOutcome, prepared: &'a FileCredits) -> Self {
        let mut next = Self::all(self.files);
        if self.files.is_enabled() {
            next.prepared = Some(prepared);
            if self.transfers.fetch {
                next.transferred[0] = &first.missing;
            }
            if self.transfers.repair {
                next.transferred[1] = &first.corrupted;
            }
        }
        next
    }

    pub(super) fn already_counted(&mut self, path: &GatPath) -> bool {
        let Some(prepared) = self.prepared else {
            return false;
        };
        let index = self.next_desired;
        self.next_desired += 1;
        prepared.contains(index)
            || self.transferred.iter_mut().any(|paths| {
                while let Some(((candidate, _), rest)) = paths.split_first() {
                    if candidate > path {
                        break;
                    }
                    *paths = rest;
                    if candidate == path {
                        return true;
                    }
                }
                false
            })
    }

    pub(super) fn finish(&self, disposition: PathDisposition) {
        let deferred = match disposition {
            PathDisposition::Complete => false,
            PathDisposition::Missing => self.transfers.fetch,
            PathDisposition::Corrupted => self.transfers.repair,
        };
        if !deferred {
            self.files.inc(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_credits_use_one_bit_per_desired_file_and_skip_empty_tails() {
        let mut credits = FileCredits::default();
        let supplied = [0, 62, 63, 64, 65, 193];
        for index in 0..1024 {
            credits.record(supplied.contains(&index));
        }
        assert_eq!(credits.words.len(), 4);
        for index in 0..1024 {
            assert_eq!(credits.contains(index), supplied.contains(&index));
        }
    }
}
