//! Finds earlier data that is the same as what follows a position.

use super::{common_length, prefetch, read_u32};

/// How hard to look for matches.
#[derive(Clone, Copy)]
pub(crate) struct Effort {
    /// How many places to look at.
    pub(crate) depth: u32,
    /// Matches of this length are taken without looking for better ones.
    pub(crate) nice: usize,
}

/// Binary trees with all earlier positions, one for each hash of four bytes. They are sorted by
/// the data at the positions, and later positions are further up. So the way down to the place of
/// the current position goes past the longest matches.
pub(crate) struct Finder<'a> {
    data: &'a [u8],
    effort: Effort,
    pos: usize,
    /// The last positions with each hash of two and three bytes, and the roots of the trees.
    /// Positions are stored with 1 added, and 0 means that there is none.
    heads2: Vec<u32>,
    heads3: Vec<u32>,
    roots: Vec<u32>,
    root_bits: u32,
    /// For each position, the subtrees with smaller and larger data.
    children: Vec<[u32; 2]>,
}

const BITS3: u32 = 16;
/// How many positions ahead to load the roots of trees.
const AHEAD: usize = 8;

impl<'a> Finder<'a> {
    pub(crate) fn new(data: &'a [u8], effort: Effort) -> Self {
        let root_bits = (data.len().max(1 << 10).ilog2()).min(24);
        Finder {
            data,
            effort,
            pos: 0,
            heads2: vec![0; 1 << 16],
            heads3: vec![0; 1 << BITS3],
            roots: vec![0; 1 << root_bits],
            root_bits,
            children: vec![[0; 2]; data.len()],
        }
    }

    #[inline(always)]
    fn root_hash(&self, v: u32) -> usize {
        (v.wrapping_mul(0x9E37_79B1) >> (32 - self.root_bits)) as usize
    }

    /// Goes to the next position. Puts the matches at the current one into `found`, as their
    /// lengths and distances. Longer ones come later, and none is longer than `nice`.
    pub(crate) fn find(&mut self, found: &mut Vec<(u32, u32)>) {
        found.clear();
        self.step(Some(found));
    }

    pub(crate) fn skip(&mut self, n: usize) {
        for _ in 0..n {
            self.step(None);
        }
    }

    #[inline(always)]
    fn step(&mut self, mut found: Option<&mut Vec<(u32, u32)>>) {
        let data = self.data;
        let pos = self.pos;
        self.pos += 1;
        let limit = self.effort.nice.min(data.len() - pos);
        if limit < 4 {
            return;
        }
        let v = read_u32(data, pos);
        let now = pos as u32 + 1;
        let h3 = ((v << 8).wrapping_mul(0x9E37_79B1) >> (32 - BITS3)) as usize;
        let h4 = self.root_hash(v);
        let near = [
            std::mem::replace(&mut self.heads2[v as usize & 0xFFFF], now),
            std::mem::replace(&mut self.heads3[h3], now),
        ];
        let mut next = std::mem::replace(&mut self.roots[h4], now) as usize;
        // What the next positions will need.
        if limit >= AHEAD + 4 {
            let soon = self.root_hash(read_u32(data, pos + AHEAD));
            prefetch(&self.roots, soon);
            let soon = self.roots[self.root_hash(read_u32(data, pos + AHEAD / 2))] as usize;
            prefetch(&self.children, soon.wrapping_sub(1));
            prefetch(data, soon.wrapping_sub(1));
        }
        let mut longest = 1;
        if let Some(found) = &mut found {
            for head in near {
                if head > 0 && read_u32(data, head as usize - 1) & 0xFFFF == v & 0xFFFF {
                    let n = common_length(data, head as usize - 1, pos, pos + limit);
                    if n > longest {
                        longest = n;
                        found.push((n as u32, now - head));
                    }
                }
            }
        }
        // Where the next position with smaller and with larger data goes, as a position and a
        // side, and how much of the data all positions there have in common with this one.
        let mut open = [(pos, 0), (pos, 1)];
        let mut common = [0; 2];
        for _ in 0..self.effort.depth {
            if next == 0 {
                break;
            }
            let at = next - 1;
            let n = common[0].min(common[1]);
            let n = n + common_length(data, at + n, pos + n, pos + limit);
            if n > longest {
                longest = n;
                if let Some(found) = &mut found {
                    found.push((n as u32, (pos - at) as u32));
                }
            }
            let children = self.children[at];
            if n == limit {
                // The new position takes the place of this one.
                for (o, c) in open.into_iter().zip(children) {
                    self.children[o.0][o.1] = c;
                }
                return;
            }
            let side = (data[at + n] > data[pos + n]) as usize;
            let o = open[side];
            self.children[o.0][o.1] = next as u32;
            open[side] = (at, 1 - side);
            common[side] = n;
            next = children[1 - side] as usize;
            prefetch(&self.children, next.wrapping_sub(1));
        }
        for o in open {
            self.children[o.0][o.1] = 0;
        }
    }
}
