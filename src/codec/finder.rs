//! Finds earlier data that is the same as what follows a position.

use super::rows::Rows;
use super::trees::{Groups, Heads, Trees};
use super::window::Window;
use std::ops::Range;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// How hard to look for matches.
#[derive(Clone, Copy)]
pub(crate) struct Effort {
    pub(crate) method: Method,
    /// Matches of this length are taken without looking for better ones.
    pub(crate) nice: usize,
}

#[derive(Clone, Copy)]
pub(crate) enum Method {
    Rows,
    /// How many places to look at.
    Trees(u32),
}

/// The search in one part of the data.
pub(crate) struct Search {
    window: Window,
    /// What is left to do. There is nothing in here if it is done already.
    groups: Groups,
    next_group: AtomicUsize,
}

impl Search {
    /// Whether another thread could help.
    pub(crate) fn has_more(&self) -> bool {
        self.next_group.load(Relaxed) < self.groups.len()
    }
}

/// Finds matches in one part after the other. The matches at a position are never longer than
/// `nice`.
pub(crate) enum Finder<'a> {
    Rows(Mutex<Box<Rows<'a>>>),
    /// With memory that can be used again.
    Trees(Trees<'a>, Mutex<(Heads, Groups)>),
}

impl<'a> Finder<'a> {
    pub(crate) fn new(data: &'a [u8], effort: Effort) -> Self {
        match effort.method {
            Method::Rows => Finder::Rows(Mutex::new(Box::new(Rows::new(data, effort.nice)))),
            Method::Trees(depth) => Finder::Trees(
                Trees::new(data, depth, effort.nice),
                Mutex::new((Heads::new(), Groups::new())),
            ),
        }
    }

    /// Starts to search in a part. The search in the part before it must be finished.
    pub(crate) fn prepare(&self, range: Range<usize>, mut window: Window) -> Search {
        window.clear(range.clone());
        let mut groups = Groups::new();
        match self {
            Finder::Rows(rows) => {
                let mut rows = rows.lock().unwrap_or_else(|e| e.into_inner());
                rows.fill(range, &window);
            }
            Finder::Trees(trees, rest) => {
                let (heads, old) = &mut *rest.lock().unwrap_or_else(|e| e.into_inner());
                groups = std::mem::take(old);
                trees.divide(range, heads, &mut groups);
            }
        }
        Search {
            window,
            groups,
            next_group: AtomicUsize::new(0),
        }
    }

    /// Does a share of the work. Several threads can do this at the same time.
    pub(crate) fn search(&self, search: &Search) {
        if let Finder::Trees(trees, _) = self {
            trees.search(&search.groups, &search.window, &search.next_group);
        }
    }

    /// Returns the matches, after all threads are done.
    pub(crate) fn finish(&self, search: Search) -> Window {
        if let Finder::Trees(_, rest) = self {
            rest.lock().unwrap_or_else(|e| e.into_inner()).1 = search.groups;
        }
        search.window
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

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

    fn all_matches(data: &[u8], method: Method, threads: usize) -> Vec<Vec<(u32, u32)>> {
        let finder = Finder::new(data, Effort { method, nice: 60 });
        let mut window = Window::new();
        let mut all = Vec::new();
        for start in (0..data.len()).step_by(50_000) {
            let end = data.len().min(start + 50_000);
            let search = finder.prepare(start..end, window);
            thread::scope(|s| {
                for _ in 0..threads {
                    s.spawn(|| finder.search(&search));
                }
            });
            assert!(!search.has_more());
            window = finder.finish(search);
            for pos in start..end {
                let mut found = Vec::new();
                window.get(pos, &mut found);
                all.push(found);
            }
        }
        all
    }

    #[test]
    fn matches_are_right() {
        for size in [0, 1, 3, 4, 7, 8, 9, 40, 70_000, 400_000] {
            let data = sample(size);
            for method in [Method::Rows, Method::Trees(20)] {
                let found = all_matches(&data, method, 1);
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
                assert!(found == all_matches(&data, method, 5));
            }
        }
    }
}
