//! Reports a Gix clone through Gat's progress protocol.

use gat_core::progress::{ProgressActivity, ProgressHandle};
use gix::odb::pack::index::write::ProgressId;
use gix::progress::{Id, MessageLevel, Step, StepShared, UNKNOWN, Unit};

/// One node of the progress tree Gix builds while it fetches a pack. Only
/// the node that indexes objects as they are received counts. Gix resolves
/// deltas through counters it never reports, so that phase is only named.
pub(super) struct CloneProgress {
    task: ProgressHandle,
    counts_objects: bool,
}

impl CloneProgress {
    pub(super) fn new(task: &ProgressHandle) -> Self {
        Self {
            task: task.clone(),
            counts_objects: false,
        }
    }
}

impl gix::NestedProgress for CloneProgress {
    type SubProgress = Self;

    fn add_child(&mut self, name: impl Into<String>) -> Self {
        self.add_child_with_id(name, UNKNOWN)
    }

    fn add_child_with_id(&mut self, _name: impl Into<String>, id: Id) -> Self {
        if id == Id::from(ProgressId::ResolveObjects) {
            self.task.set_activity(ProgressActivity::ResolvingDeltas);
        }
        Self {
            task: self.task.clone(),
            counts_objects: id == Id::from(ProgressId::IndexObjects),
        }
    }
}

impl gix::Count for CloneProgress {
    fn set(&self, _step: Step) {}

    fn step(&self) -> Step {
        0
    }

    fn inc_by(&self, step: Step) {
        if self.counts_objects {
            self.task.inc(step as u64);
        }
    }

    fn counter(&self) -> StepShared {
        StepShared::default()
    }
}

impl gix::Progress for CloneProgress {
    fn init(&mut self, _max: Option<Step>, _unit: Option<Unit>) {}

    fn set_name(&mut self, _name: String) {}

    fn name(&self) -> Option<String> {
        None
    }

    fn id(&self) -> Id {
        UNKNOWN
    }

    fn message(&self, _level: MessageLevel, _message: String) {}
}
