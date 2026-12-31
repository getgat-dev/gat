//! Counts of removable artifacts, worded the same in reports and in the
//! diagnostics of a cleanup that failed partway.

use crate::presentation::UserLine;

pub(crate) fn transaction_directories(count: usize) -> UserLine {
    UserLine::counted(
        count,
        "disposable transaction directory",
        "disposable transaction directories",
    )
}

pub(crate) fn state_sidecars(count: usize) -> UserLine {
    UserLine::counted(
        count,
        "obsolete state sidecar file",
        "obsolete state sidecar files",
    )
}

pub(crate) fn temporary_objects(count: usize) -> UserLine {
    UserLine::counted(count, "temporary object", "temporary objects")
}

pub(crate) fn cached_objects(count: usize) -> UserLine {
    UserLine::counted(count, "cached object", "cached objects")
}
