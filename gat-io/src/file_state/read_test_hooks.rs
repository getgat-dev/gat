//! Fixture-scoped hooks run immediately before reading lock files,
//! working files and cache objects. Tests can count reads or inject a
//! rewrite inside a coherent observation without relying on thread timing.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

type Hook = Arc<Mutex<Box<dyn FnMut(&Path) + Send>>>;

// Reads run on Rayon workers. Key hooks by fixture path so parallel tests
// cannot replace or clear one another's injections.
static BEFORE_READ: LazyLock<Mutex<HashMap<PathBuf, Hook>>> = LazyLock::new(Mutex::default);

/// Owns one fixture's injection, including cleanup during unwinding.
#[must_use]
pub struct HookGuard {
    path: PathBuf,
}

impl Drop for HookGuard {
    fn drop(&mut self) {
        BEFORE_READ.lock().unwrap().remove(&self.path);
    }
}

/// Install a fixture-scoped hook, visible to reads on any worker thread.
///
/// # Panics
/// Panics if the path already has a hook or the registry is poisoned.
pub fn install(path: PathBuf, hook: impl FnMut(&Path) + Send + 'static) -> HookGuard {
    let installed = {
        let mut hooks = BEFORE_READ.lock().unwrap();
        match hooks.entry(path.clone()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(Arc::new(Mutex::new(Box::new(hook))));
                true
            }
            std::collections::hash_map::Entry::Occupied(_) => false,
        }
    };
    assert!(installed, "a fixture may install only one hook per path");
    HookGuard { path }
}

/// # Panics
/// Panics if this fixture's hook or a hook mutex is poisoned.
pub fn fire_before_read(path: &Path) {
    let hook = BEFORE_READ.lock().unwrap().get(path).cloned();
    if let Some(hook) = hook {
        // Do not run user callbacks under the registry lock. A callback
        // panic must not poison another fixture's registration or cleanup.
        hook.lock().unwrap()(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn fixture_guards_are_independent_and_visible_on_workers() {
        let calls = Arc::new(AtomicUsize::new(0));
        let first_calls = calls.clone();
        let first = install(PathBuf::from("first-test-shard"), move |_| {
            first_calls.fetch_add(1, Ordering::SeqCst);
        });
        let second_calls = calls.clone();
        let second = install(PathBuf::from("second-test-shard"), move |_| {
            second_calls.fetch_add(10, Ordering::SeqCst);
        });
        std::thread::spawn(|| {
            fire_before_read(Path::new("first-test-shard"));
            fire_before_read(Path::new("second-test-shard"));
            fire_before_read(Path::new("unregistered-test-shard"));
        })
        .join()
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 11);
        drop(first);
        fire_before_read(Path::new("first-test-shard"));
        fire_before_read(Path::new("second-test-shard"));
        assert_eq!(calls.load(Ordering::SeqCst), 21);
        drop(second);
        fire_before_read(Path::new("second-test-shard"));
        assert_eq!(calls.load(Ordering::SeqCst), 21);
    }
}
