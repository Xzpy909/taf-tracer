//! Finds earlier data that is the same as what follows a position.

use super::rows::Rows;
use super::trees::TreeFinder;
use super::window::Window;
use crate::helpers::{Helper, Helpers};
use std::sync::{Arc, Mutex};
use std::thread::{self, Scope, ScopedJoinHandle};

/// How hard to look for matches.
#[derive(Clone, Copy)]
pub(crate) struct Effort {
    pub(crate) search: Search,
    /// Matches of this length are taken without looking for better ones.
    pub(crate) nice: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Search {
    Rows,
    /// How many places to look at.
    Trees(u32),
}

enum Method<'a> {
    Rows(Box<Rows<'a>>),
    Trees(TreeFinder<'a>),
}

/// A search, and memory for its next results.
struct Work<'a> {
    method: Method<'a>,
    window: Window,
}

impl Work<'_> {
    fn has_more(&self) -> bool {
        match &self.method {
            Method::Rows(m) => m.has_more(),
            Method::Trees(m) => m.has_more(),
        }
    }

    fn fill(&mut self, helpers: &Helpers) {
        match &mut self.method {
            Method::Rows(m) => m.fill(&mut self.window),
            Method::Trees(m) => m.fill(&mut self.window, helpers),
        }
    }
}

enum Next<'s, 'a> {
    /// The next results are not there yet.
    Waiting(Box<Work<'a>>),
    /// This thread finds them.
    Running(ScopedJoinHandle<'s, Box<Work<'a>>>),
}

/// Finds the matches at one position after the other. If a processor is free, another thread
/// already looks for the next ones in the meantime. The matches are always the same.
pub(crate) struct Finder<'s, 'e, 'a> {
    scope: &'s Scope<'s, 'e>,
    helpers: &'a Helpers,
    window: Window,
    /// This is only None while it changes.
    next: Option<Next<'s, 'a>>,
}

impl<'s, 'e, 'a: 's> Finder<'s, 'e, 'a> {
    pub(crate) fn new(
        data: &'a [u8],
        effort: Effort,
        scope: &'s Scope<'s, 'e>,
        helpers: &'a Helpers,
    ) -> Self {
        let method = match effort.search {
            Search::Rows => Method::Rows(Box::new(Rows::new(data, effort.nice))),
            Search::Trees(depth) => Method::Trees(TreeFinder::new(data, depth, effort.nice)),
        };
        let window = Window::new();
        Finder {
            scope,
            helpers,
            window: Window::new(),
            next: Some(Next::Waiting(Box::new(Work { method, window }))),
        }
    }

    /// Puts the matches at a position into `out`, as their lengths and distances. Longer ones
    /// come later, and none is longer than `nice`. The positions of later calls must be higher.
    #[inline(always)]
    pub(crate) fn find(&mut self, pos: usize, out: &mut Vec<(u32, u32)>) {
        while pos >= self.window.end() {
            self.next_window();
        }
        self.window.get(pos, out);
    }

    #[cold]
    fn next_window(&mut self) {
        let mut work = match self.next.take().expect("it is always put back") {
            Next::Waiting(mut work) => {
                work.fill(self.helpers);
                work
            }
            Next::Running(thread) => thread
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p)),
        };
        std::mem::swap(&mut self.window, &mut work.window);
        let processor = if work.has_more() {
            self.helpers.take()
        } else {
            None
        };
        self.next = Some(match processor {
            Some(p) => self.start(work, p),
            None => Next::Waiting(work),
        });
    }

    fn start(&self, work: Box<Work<'a>>, processor: Helper) -> Next<'s, 'a> {
        let helpers = self.helpers;
        // If there cannot be more threads, it is still in here.
        let place = Arc::new(Mutex::new(Some(work)));
        let take = |place: &Mutex<Option<Box<Work<'a>>>>| {
            let work = place.lock().unwrap_or_else(|e| e.into_inner()).take();
            work.expect("only one of them takes it")
        };
        let for_thread = place.clone();
        let job = move || {
            let _processor = processor;
            let mut work = take(&for_thread);
            work.fill(helpers);
            work
        };
        match thread::Builder::new().spawn_scoped(self.scope, job) {
            Ok(thread) => Next::Running(thread),
            Err(_) => Next::Waiting(take(&place)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers that come again after different distances, and long runs of the same.
    fn sample(size: usize) -> Vec<u8> {
        let mut x = 1u32;
        let mut out: Vec<u8> = Vec::new();
        while out.len() < size {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let n = (x >> 8) as usize % 300;
            match x >> 28 {
                0 => out.resize(out.len() + n * 9, x as u8),
                1..12 if out.len() > 1000 => {
                    let from = (x >> 4) as usize % (out.len() - n);
                    out.extend_from_within(from..from + n);
                }
                _ => out.extend_from_slice(&x.to_le_bytes()),
            }
        }
        out.truncate(size);
        out
    }

    fn all_matches(data: &[u8], search: Search, processors: usize) -> Vec<Vec<(u32, u32)>> {
        let effort = Effort { search, nice: 60 };
        let helpers = Helpers::new(processors);
        thread::scope(|scope| {
            let mut finder = Finder::new(data, effort, scope, &helpers);
            let mut found = Vec::new();
            (0..data.len())
                .map(|pos| {
                    finder.find(pos, &mut found);
                    found.clone()
                })
                .collect()
        })
    }

    #[test]
    fn matches_are_right() {
        for size in [0, 1, 3, 4, 7, 8, 9, 40, 70_000, 400_000] {
            let data = sample(size);
            for search in [Search::Rows, Search::Trees(20)] {
                let found = all_matches(&data, search, 0);
                for (pos, found) in found.iter().enumerate() {
                    let mut last = 1;
                    for &(n, d) in found {
                        let (n, d) = (n as usize, d as usize);
                        assert!(n > last && n <= 60 && d > 0 && d <= pos);
                        assert!(data[pos..pos + n] == data[pos - d..pos - d + n]);
                        last = n;
                    }
                }
                let count = found.iter().filter(|f| !f.is_empty()).count();
                assert!(count >= size.saturating_sub(100) / 2, "{count} of {size}");
                for processors in [1, 5] {
                    assert!(found == all_matches(&data, search, processors));
                }
            }
        }
    }
}
