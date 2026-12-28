//! Finds matches much faster than `trees`, but not always the longest ones.
//!
//! Each hash has a row with the last positions that had it, and all of that is in one line of the
//! cache. Next to each position there is a tag, which comes from data that is not in the hash. So
//! it only looks at positions where the match is very likely longer than what was hashed.

use super::window::Window;
use super::{common_length, prefetch, read_u32, read_u64};

/// How many positions there are in a row.
const ROW: usize = 12;
/// How many positions with the right tag to look at in a row.
const DEPTH: usize = 6;

/// The last positions with the same hash.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Row {
    /// Positions with 1 added, or 0.
    positions: [u32; ROW],
    tags: [u8; ROW],
    /// The place of the last position. Earlier ones follow it.
    last: u32,
}

const NEW_ROW: Row = Row {
    positions: [0; ROW],
    tags: [0; ROW],
    last: 0,
};

impl Row {
    /// Adds a position, and finds out which other ones to look at. These are the last one, and
    /// those with the same tag, from the last one on.
    #[inline(always)]
    fn replace(&mut self, now: u32, tag: u8, out: &mut Candidates) {
        let last = self.last as usize % ROW;
        // One bit for each place with the right tag, which is much faster than a branch for each.
        let mut places = 0;
        for (i, t) in self.tags.iter().enumerate() {
            places |= ((*t == tag) as u32) << i;
        }
        places = (places << ROW | places) >> last & ((1 << ROW) - 1) | 1;
        for _ in 0..DEPTH {
            if places == 0 {
                break;
            }
            let i = (places.trailing_zeros() as usize + last) % ROW;
            places &= places - 1;
            out.add(self.positions[i]);
        }
        let at = (last + ROW - 1) % ROW;
        self.last = at as u32;
        self.positions[at] = now;
        self.tags[at] = tag;
    }
}

/// Positions to look at, with 1 added. They can be 0, which means none.
#[derive(Clone, Copy, Default)]
struct Candidates {
    positions: [u32; 16],
    count: usize,
}

const _: () = assert!(2 + 2 * DEPTH <= 16);

impl Candidates {
    #[inline(always)]
    fn add(&mut self, position: u32) {
        self.positions[self.count % 16] = position;
        self.count += 1;
    }
}

/// How many positions ahead to load the rows, and then to load the data at the candidates.
const FAR: usize = 32;
const NEAR: usize = 16;

const BITS3: u32 = 16;

pub(crate) struct Rows<'a> {
    data: &'a [u8],
    /// No match is longer than this.
    nice: usize,
    row_bits: u32,
    /// The last positions with each hash of two and three bytes, and 1.
    heads2: Vec<u32>,
    heads3: Vec<u32>,
    /// By the hash of four bytes, for most matches, and of eight bytes, for long ones.
    short: Vec<Row>,
    long: Vec<Row>,
    /// The candidates for the next positions.
    waiting: [Candidates; NEAR],
    /// Where the next window starts.
    next: usize,
}

impl<'a> Rows<'a> {
    pub(crate) fn new(data: &'a [u8], nice: usize) -> Self {
        let row_bits = data.len().max(1 << 13).next_power_of_two().ilog2() - 4;
        let mut rows = Rows {
            data,
            nice,
            row_bits,
            heads2: vec![0; 1 << 16],
            heads3: vec![0; 1 << BITS3],
            short: vec![NEW_ROW; 1 << row_bits],
            long: vec![NEW_ROW; 1 << row_bits],
            waiting: [Candidates::default(); NEAR],
            next: 0,
        };
        for pos in 0..NEAR.min(data.len()) {
            rows.insert(pos);
        }
        rows
    }

    pub(crate) fn has_more(&self) -> bool {
        self.next < self.data.len()
    }

    /// The numbers of the rows for a position, and its tags in them.
    #[inline(always)]
    fn rows(&self, pos: usize) -> [(usize, u8); 2] {
        let v = read_u64(self.data, pos);
        let short = (v as u32).wrapping_mul(0x9E37_79B1) >> (32 - self.row_bits);
        let long = v.wrapping_mul(0x9E37_79B1_85EB_CA87) >> (56 - self.row_bits);
        [
            (short as usize, (v >> 32) as u8),
            ((long >> 8) as usize, long as u8),
        ]
    }

    /// Adds a position to all tables, and notes the candidates for it.
    #[inline(always)]
    fn insert(&mut self, pos: usize) {
        let data = self.data;
        let mut c = Candidates::default();
        if pos + 8 <= data.len() {
            let now = pos as u32 + 1;
            let v = read_u32(data, pos);
            let h3 = ((v << 8).wrapping_mul(0x9E37_79B1) >> (32 - BITS3)) as usize;
            c.add(std::mem::replace(
                &mut self.heads2[v as usize & 0xFFFF],
                now,
            ));
            c.add(std::mem::replace(&mut self.heads3[h3], now));
            let [(short, short_tag), (long, long_tag)] = self.rows(pos);
            self.short[short].replace(now, short_tag, &mut c);
            self.long[long].replace(now, long_tag, &mut c);
            for p in &c.positions[2..c.count] {
                prefetch(data, (*p as usize).wrapping_sub(1));
            }
        }
        self.waiting[pos % NEAR] = c;
    }

    /// Finds the matches at all positions of the next window.
    pub(crate) fn fill(&mut self, window: &mut Window) {
        let data = self.data;
        let start = self.next;
        self.next = window.clear(start, data.len());
        let mut list = window.list(0);
        for pos in start..self.next {
            let c = self.waiting[pos % NEAR];
            if pos + FAR + 8 <= data.len() {
                let [(short, _), (long, _)] = self.rows(pos + FAR);
                prefetch(&self.short, short);
                prefetch(&self.long, long);
            }
            if pos + NEAR < data.len() {
                self.insert(pos + NEAR);
            }
            window.begin(pos, 0, &mut list);
            let end = data.len().min(pos + self.nice);
            let mut longest = 1;
            for p in &c.positions[..c.count] {
                let at = (*p as usize).wrapping_sub(1);
                // To be better, it has to be longer, so look at the end first.
                if *p == 0 || pos + longest >= end || data[at + longest] != data[pos + longest] {
                    continue;
                }
                let n = common_length(data, at, pos, end);
                if n > longest {
                    longest = n;
                    list.add(n as u32, (pos - at) as u32);
                }
            }
        }
    }
}
