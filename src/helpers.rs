//! Processors that have nothing else to do, and can help with a block.

use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

/// Counts how many threads may still be started. What helpers do never depends on how many there
/// are, so an archive is the same on all computers.
#[derive(Clone, Default)]
pub(crate) struct Helpers(Arc<AtomicIsize>);

/// A processor that is in use until this is dropped.
pub(crate) struct Helper(Arc<AtomicIsize>);

impl Drop for Helper {
    fn drop(&mut self) {
        self.0.fetch_add(1, Relaxed);
    }
}

impl Helpers {
    pub(crate) fn new(count: usize) -> Self {
        Helpers(Arc::new(AtomicIsize::new(count as isize)))
    }

    /// A processor for work that cannot wait, even if none is free.
    pub(crate) fn take_always(&self) -> Helper {
        self.0.fetch_sub(1, Relaxed);
        Helper(self.0.clone())
    }

    /// A processor, if one is free.
    pub(crate) fn take(&self) -> Option<Helper> {
        // If there was none, dropping this gives it back.
        let before = self.0.fetch_sub(1, Relaxed);
        let helper = Helper(self.0.clone());
        (before > 0).then_some(helper)
    }

    /// Whether there is more work that cannot wait than there are processors.
    pub(crate) fn are_short(&self) -> bool {
        self.0.load(Relaxed) < 0
    }
}

/// Counts the blocks that are being packed or unpacked right now.
#[derive(Default)]
pub(crate) struct Running {
    count: Mutex<usize>,
    one_is_done: Condvar,
}

/// A block that is being worked on until this is dropped.
pub(crate) struct Run(Arc<Running>);

impl Running {
    fn count(&self) -> MutexGuard<'_, usize> {
        // Nothing can panic while it has this.
        self.count.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn start(running: &Arc<Self>) -> Run {
        *running.count() += 1;
        Run(running.clone())
    }

    /// Waits until there are fewer blocks than `most`.
    pub(crate) fn wait_until_below(&self, most: usize) {
        drop(self.wait(most));
    }

    /// Starts when there are fewer blocks than `most`.
    pub(crate) fn wait_to_start(running: &Arc<Self>, most: usize) -> Run {
        *running.wait(most) += 1;
        Run(running.clone())
    }

    fn wait(&self, most: usize) -> MutexGuard<'_, usize> {
        let mut count = self.count();
        while *count >= most {
            let waited = self.one_is_done.wait(count);
            count = waited.unwrap_or_else(|e| e.into_inner());
        }
        count
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        *self.0.count() -= 1;
        self.0.one_is_done.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_come_back() {
        let helpers = Helpers::new(3);
        let used = [(); 4].map(|_| helpers.take_always());
        assert!(helpers.are_short() && helpers.take().is_none());
        drop(used);
        assert!(!helpers.are_short() && helpers.take().is_some());
    }
}
