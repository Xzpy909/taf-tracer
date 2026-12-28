//! Processors that have nothing else to do, and can help with a block.

use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::thread;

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

    /// Runs `work` in this thread, and at the same time on each processor that is free.
    pub(crate) fn run(&self, work: impl Fn() + Sync) {
        // Those that are done early must not be started again.
        let free: Vec<Helper> = std::iter::from_fn(|| self.take()).collect();
        if free.is_empty() {
            return work();
        }
        thread::scope(|s| {
            let work = &work;
            for helper in free {
                let job = move || {
                    let _helper = helper;
                    work();
                };
                // If there cannot be more threads, the others do the work.
                let _ = thread::Builder::new().spawn_scoped(s, job);
            }
            work();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helpers_come_back() {
        let helpers = Helpers::new(3);
        for _ in 0..2 {
            let count = AtomicIsize::new(0);
            helpers.run(|| {
                count.fetch_add(1, Relaxed);
            });
            assert_eq!(count.into_inner(), 4);
        }
        let used = [(); 4].map(|_| helpers.take_always());
        assert!(helpers.take().is_none());
        drop(used);
        assert!(helpers.take().is_some());
    }
}
