//! Finds the longest matches, with a binary tree for each hash.
//!
//! Nearly all of the time goes into waiting for the memory. So this searches for many positions at
//! once, and while the data for one of them is on its way, it goes on with the others. The result
//! is the same as for one after the other.

use super::window::{LISTS, List, Window};
use super::{common_length, prefetch, read_u32, read_u64};
use crate::helpers::Helpers;
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};

const BITS3: u32 = 16;
/// Positions are divided into groups by their hash. Different groups never use the same trees, so
/// they can be searched in any order, and by different threads. Each has its own list for what it
/// finds.
const GROUPS: usize = LISTS;
/// How many groups a thread searches at the same time.
const LANES: usize = 12;

/// A position to search for.
#[derive(Clone, Copy)]
struct Job {
    pos: u32,
    /// The number of its tree.
    root: u32,
    /// The last positions with the same two and three bytes, and 1.
    near: [u32; 2],
}

/// Binary trees with all earlier positions, one for each hash of four bytes. They are sorted by
/// the data at the positions, and later positions are further up. So the way down to the place of
/// the current position goes past the longest matches.
///
/// The numbers are atomic because several threads use them, but never the same ones at once.
struct Trees<'a> {
    data: &'a [u8],
    /// How many places to look at for each position.
    depth: u32,
    /// No match is longer than this.
    nice: usize,
    /// The roots of the trees. Positions are stored with 1 added, and 0 means that there is none.
    roots: Vec<AtomicU32>,
    /// Two for each position: the subtrees with smaller and with larger data.
    children: Vec<AtomicU32>,
}

pub(crate) struct TreeFinder<'a> {
    trees: Trees<'a>,
    root_bits: u32,
    /// The last positions with each hash of two and three bytes, and 1.
    heads2: Vec<u32>,
    heads3: Vec<u32>,
    /// The positions of each group.
    groups: Vec<Vec<Job>>,
    /// Where the next window starts.
    next: usize,
}

fn zeros(n: usize) -> Vec<AtomicU32> {
    (0..n).map(|_| AtomicU32::new(0)).collect()
}

impl<'a> TreeFinder<'a> {
    pub(crate) fn new(data: &'a [u8], depth: u32, nice: usize) -> Self {
        let root_bits = (data.len().max(1 << 10).ilog2()).min(24);
        TreeFinder {
            trees: Trees {
                data,
                depth,
                nice,
                roots: zeros(1 << root_bits),
                children: zeros(2 * data.len()),
            },
            root_bits,
            heads2: vec![0; 1 << 16],
            heads3: vec![0; 1 << BITS3],
            groups: vec![Vec::new(); GROUPS],
            next: 0,
        }
    }

    pub(crate) fn has_more(&self) -> bool {
        self.next < self.trees.data.len()
    }

    /// Finds the matches at all positions of the next window.
    pub(crate) fn fill(&mut self, window: &mut Window, helpers: &Helpers) {
        let data = self.trees.data;
        let start = self.next;
        self.next = window.clear(start, data.len());
        for g in &mut self.groups {
            g.clear();
        }
        // The last three positions have no four bytes.
        for pos in start..self.next.min(data.len().saturating_sub(3)) {
            let v = read_u32(data, pos);
            let now = pos as u32 + 1;
            let h3 = ((v << 8).wrapping_mul(0x9E37_79B1) >> (32 - BITS3)) as usize;
            let root = v.wrapping_mul(0x9E37_79B1) >> (32 - self.root_bits);
            self.groups[root as usize % GROUPS].push(Job {
                pos: pos as u32,
                root,
                near: [
                    std::mem::replace(&mut self.heads2[v as usize & 0xFFFF], now),
                    std::mem::replace(&mut self.heads3[h3], now),
                ],
            });
        }
        let next = AtomicUsize::new(0);
        let window = &*window;
        helpers.run(|| self.trees.search(&self.groups, window, &next));
    }
}

/// A search for one position after the other, for all of a group.
struct Lane<'w> {
    state: State,
    number: usize,
    jobs: std::slice::Iter<'w, Job>,
    found: MutexGuard<'w, List>,
}

#[derive(Default)]
struct State {
    pos: u32,
    limit: u32,
    /// The next position in the tree to look at, and 1.
    next: u32,
    /// How many places may still be looked at.
    depth: u32,
    longest: u32,
    /// Where in `children` the next position with smaller and with larger data goes, and how much
    /// of the data all positions there have in common with this one.
    open: [u32; 2],
    common: [u32; 2],
}

impl Trees<'_> {
    /// Searches for the positions of groups until there are none left.
    fn search(&self, groups: &[Vec<Job>], window: &Window, next_group: &AtomicUsize) {
        let mut lanes: Vec<Lane> = Vec::with_capacity(LANES);
        let mut are_more = true;
        loop {
            while are_more && lanes.len() < LANES {
                let number = next_group.fetch_add(1, Relaxed);
                let Some(jobs) = groups.get(number) else {
                    are_more = false;
                    break;
                };
                let mut lane = Lane {
                    state: State::default(),
                    number,
                    jobs: jobs.iter(),
                    found: window.list(number),
                };
                if self.start(&mut lane, window) {
                    lanes.push(lane);
                }
            }
            if lanes.is_empty() {
                return;
            }
            let mut i = 0;
            while i < lanes.len() {
                if self.step(&mut lanes[i]) || self.start(&mut lanes[i], window) {
                    i += 1;
                } else {
                    lanes.swap_remove(i);
                }
            }
        }
    }

    /// Starts with the next position of a group. Returns false if there is none.
    #[inline(always)]
    fn start(&self, lane: &mut Lane, window: &Window) -> bool {
        let data = self.data;
        let Some(job) = lane.jobs.next() else {
            return false;
        };
        if let Some(soon) = lane.jobs.as_slice().get(1) {
            prefetch(&self.roots, soon.root as usize);
        }
        let pos = job.pos as usize;
        let now = job.pos + 1;
        let limit = self.nice.min(data.len() - pos);
        window.begin(pos, lane.number, &mut lane.found);
        let v = read_u32(data, pos);
        let mut longest = 1;
        for head in job.near {
            if head > 0 && read_u32(data, head as usize - 1) & 0xFFFF == v & 0xFFFF {
                let n = common_length(data, head as usize - 1, pos, pos + limit);
                if n > longest {
                    longest = n;
                    lane.found.add(n as u32, now - head);
                }
            }
        }
        let root = &self.roots[job.root as usize];
        let next = root.load(Relaxed);
        root.store(now, Relaxed);
        self.prefetch(next, 0);
        lane.state = State {
            pos: job.pos,
            limit: limit as u32,
            next,
            depth: self.depth,
            longest: longest as u32,
            open: [2 * job.pos, 2 * job.pos + 1],
            common: [0; 2],
        };
        true
    }

    #[inline(always)]
    fn prefetch(&self, next: u32, n: u32) {
        let at = (next as usize).wrapping_sub(1);
        prefetch(&self.children, at.wrapping_mul(2));
        prefetch(self.data, at.wrapping_add(n as usize));
    }

    /// Looks at one place. Returns false when the search is over.
    #[inline(always)]
    fn step(&self, lane: &mut Lane) -> bool {
        let data = self.data;
        let s = &mut lane.state;
        let mut rest = [0; 2];
        if s.next > 0 && s.depth > 0 {
            s.depth -= 1;
            let at = s.next - 1;
            let mut n = s.common[0].min(s.common[1]);
            let is_larger;
            loop {
                let (a, b) = ((at + n) as usize, (s.pos + n) as usize);
                if b + 8 > data.len() {
                    // This is only at the end of the data.
                    n += common_length(data, a, b, (s.pos + s.limit) as usize) as u32;
                    is_larger = n < s.limit && data[(at + n) as usize] > data[(s.pos + n) as usize];
                    break;
                }
                let (a, b) = (read_u64(data, a), read_u64(data, b));
                if a != b {
                    n += (a ^ b).trailing_zeros() / 8;
                    is_larger = a.swap_bytes() > b.swap_bytes();
                    break;
                }
                n += 8;
                if n >= s.limit {
                    is_larger = false;
                    break;
                }
            }
            let n = n.min(s.limit);
            if n > s.longest {
                s.longest = n;
                lane.found.add(n, s.pos - at);
            }
            let children = &self.children[2 * at as usize..][..2];
            if n < s.limit {
                let side = is_larger as usize;
                self.children[s.open[side] as usize].store(s.next, Relaxed);
                s.open[side] = 2 * at + 1 - side as u32;
                s.common[side] = n;
                s.next = children[1 - side].load(Relaxed);
                self.prefetch(s.next, s.common[0].min(s.common[1]));
                return true;
            }
            // The new position takes the place of this one.
            rest = [children[0].load(Relaxed), children[1].load(Relaxed)];
        }
        for (o, r) in s.open.into_iter().zip(rest) {
            self.children[o as usize].store(r, Relaxed);
        }
        false
    }
}
