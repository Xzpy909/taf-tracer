//! What was found for the positions that come next.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard};

/// The most positions in a window.
const SIZE: usize = 1 << 16;
/// Matches are in this many lists, so that several threads can add some at the same time.
pub(crate) const LISTS: usize = 64;
const AT_BITS: u32 = u32::BITS - LISTS.ilog2();
const NOTHING: u32 = u32::MAX;

/// The matches of some of the positions, as lengths and distances. Longer ones come later. Before
/// those of each position, there is an item with how many there are.
#[derive(Default)]
pub(crate) struct List {
    items: Vec<(u32, u32)>,
    /// Where those of the current position start.
    first: usize,
}

impl List {
    #[inline(always)]
    pub(crate) fn add(&mut self, length: u32, distance: u32) {
        self.items.push((length, distance));
        self.items[self.first].0 += 1;
    }
}

/// The matches at all positions of a part of the data.
pub(crate) struct Window {
    start: usize,
    end: usize,
    lists: Vec<Mutex<List>>,
    /// The list of each position, and where its matches are in there.
    places: Vec<AtomicU32>,
}

impl Window {
    pub(crate) fn new() -> Self {
        Window {
            start: 0,
            end: 0,
            lists: (0..LISTS).map(|_| Mutex::default()).collect(),
            places: (0..SIZE).map(|_| AtomicU32::new(NOTHING)).collect(),
        }
    }

    /// Starts again at a position, without any matches. Returns where the window ends, which is
    /// at `len` or earlier.
    pub(crate) fn clear(&mut self, start: usize, len: usize) -> usize {
        self.start = start;
        self.end = len.min(start + SIZE);
        for list in &mut self.lists {
            let list = list.get_mut().unwrap_or_else(|e| e.into_inner());
            list.items.clear();
        }
        self.places.fill_with(|| AtomicU32::new(NOTHING));
        self.end
    }

    pub(crate) fn end(&self) -> usize {
        self.end
    }

    pub(crate) fn list(&self, number: usize) -> MutexGuard<'_, List> {
        self.lists[number].lock().unwrap_or_else(|e| e.into_inner())
    }

    /// From now on, what is added to the list with this number is for the position.
    #[inline(always)]
    pub(crate) fn begin(&self, pos: usize, number: usize, list: &mut List) {
        list.first = list.items.len();
        list.items.push((0, 0));
        let place = (number << AT_BITS | list.first) as u32;
        self.places[pos - self.start].store(place, Relaxed);
    }

    /// Puts the matches at a position into `out`.
    #[inline(always)]
    pub(crate) fn get(&mut self, pos: usize, out: &mut Vec<(u32, u32)>) {
        out.clear();
        let place = *self.places[pos - self.start].get_mut();
        if place != NOTHING {
            let list = &mut self.lists[(place >> AT_BITS) as usize];
            let list = list.get_mut().unwrap_or_else(|e| e.into_inner());
            let items = &list.items[(place & ((1 << AT_BITS) - 1)) as usize..];
            // This is faster than copying all at once, as there are only a few.
            for item in &items[1..][..items[0].0 as usize] {
                out.push(*item);
            }
        }
    }
}
