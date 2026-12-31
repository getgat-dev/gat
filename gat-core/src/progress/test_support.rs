//! A progress reporter that records what commands report, for assertions.

use super::{
    ActivityBackend, ProgressActivity, ProgressOperation, ProgressReporter, ProgressSpec,
    ProgressTask, ProgressUnit,
};
use std::sync::{Arc, Mutex, MutexGuard};

/// Everything reported to one progress task.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedTask {
    pub operation: ProgressOperation,
    pub unit: Option<ProgressUnit>,
    pub total: Option<u64>,
    pub position: u64,
    pub activities: Vec<ProgressActivity>,
    /// The item position at which each of `activities` was reported.
    pub activity_positions: Vec<u64>,
    pub finished: bool,
}

#[derive(Default)]
struct Recording {
    tasks: Vec<RecordedTask>,
    max_active_tasks: usize,
}

impl Recording {
    fn active_tasks(&self) -> usize {
        self.tasks.iter().filter(|task| !task.finished).count()
    }
}

/// Records every task it begins. Clones share one recording.
#[derive(Clone, Default)]
pub struct RecordingProgress {
    recording: Arc<Mutex<Recording>>,
}

impl RecordingProgress {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn recording(&self) -> MutexGuard<'_, Recording> {
        self.recording.lock().expect("progress recording lock")
    }

    /// Every task so far, in the order they began.
    #[must_use]
    pub fn tasks(&self) -> Vec<RecordedTask> {
        self.recording().tasks.clone()
    }

    #[must_use]
    pub fn operations(&self) -> Vec<ProgressOperation> {
        self.recording()
            .tasks
            .iter()
            .map(|task| task.operation)
            .collect()
    }

    #[must_use]
    pub fn count_of(&self, operation: ProgressOperation) -> usize {
        self.recording()
            .tasks
            .iter()
            .filter(|task| task.operation == operation)
            .count()
    }

    /// The single task that reported `operation`.
    ///
    /// # Panics
    /// Panics unless exactly one task did.
    #[must_use]
    pub fn only(&self, operation: ProgressOperation) -> RecordedTask {
        let mut tasks = self.tasks();
        tasks.retain(|task| task.operation == operation);
        assert_eq!(tasks.len(), 1, "expected exactly one {operation:?} task");
        tasks.remove(0)
    }

    /// The most tasks that were unfinished at the same time.
    #[must_use]
    pub fn max_active_tasks(&self) -> usize {
        self.recording().max_active_tasks
    }

    #[must_use]
    pub fn active_tasks(&self) -> usize {
        self.recording().active_tasks()
    }
}

impl ProgressReporter for RecordingProgress {
    fn begin(&self, spec: ProgressSpec) -> ProgressTask {
        let mut recording = self.recording();
        let index = recording.tasks.len();
        recording.tasks.push(RecordedTask {
            operation: spec.operation(),
            unit: spec.unit(),
            total: spec.total(),
            position: 0,
            activities: Vec::new(),
            activity_positions: Vec::new(),
            finished: false,
        });
        recording.max_active_tasks = recording.max_active_tasks.max(recording.active_tasks());
        drop(recording);
        ProgressTask::from_backend(Arc::new(RecordingBackend {
            progress: self.clone(),
            index,
        }))
    }
}

struct RecordingBackend {
    progress: RecordingProgress,
    index: usize,
}

impl RecordingBackend {
    fn update(&self, update: impl FnOnce(&mut RecordedTask)) {
        update(&mut self.progress.recording().tasks[self.index]);
    }
}

impl ActivityBackend for RecordingBackend {
    fn inc(&self, delta: u64) {
        self.update(|task| {
            debug_assert!(
                task.unit.is_some(),
                "progress positions require a declared unit"
            );
            task.position += delta;
        });
    }

    fn set_activity(&self, activity: &ProgressActivity) {
        self.update(|task| {
            task.activities.push(activity.clone());
            task.activity_positions.push(task.position);
        });
    }

    fn finish(&self) {
        self.update(|task| task.finished = true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_overlapping_tasks_and_the_position_of_each_activity() {
        let progress = RecordingProgress::new();
        let first = progress.begin(ProgressSpec::items(
            ProgressOperation::Adding,
            ProgressUnit::Files,
            Some(3),
        ));
        let second = progress.begin(ProgressSpec::indeterminate(ProgressOperation::LoadingState));
        first.set_activity(ProgressActivity::WalkingDirectory);
        first.inc(2);
        first.set_activity(ProgressActivity::Working);
        assert_eq!(progress.active_tasks(), 2);
        drop(second);
        drop(first);
        drop(progress.begin(ProgressSpec::indeterminate(ProgressOperation::Deleting)));

        assert_eq!(
            progress.only(ProgressOperation::Adding),
            RecordedTask {
                operation: ProgressOperation::Adding,
                unit: Some(ProgressUnit::Files),
                total: Some(3),
                position: 2,
                activities: vec![
                    ProgressActivity::WalkingDirectory,
                    ProgressActivity::Working
                ],
                activity_positions: vec![0, 2],
                finished: true,
            }
        );
        assert_eq!(progress.max_active_tasks(), 2);
        assert_eq!(progress.active_tasks(), 0);
        assert_eq!(progress.count_of(ProgressOperation::Pushing), 0);
    }
}
