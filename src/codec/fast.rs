//! The method for speed: matches with earlier data, and Huffman codes.
//!
//! A block is packed in chunks, but matches can go back to the start of the block. The parts of
//! the matches are kept in separate streams, each with its own Huffman codes, because that is
//! faster to unpack than one stream with everything.

use super::bits::{BitReader, BitWriter};
use super::{common_length, copy_match, huffman, prefetch, read_u32, read_u64};
use crate::error::{EARLY_END, Result, corrupt};

const CHUNK: usize = 1 << 17;
const MIN_MATCH: usize = 4;
/// How many bytes copying may write too much.
const SLACK: usize = 16;
/// What the previous distances are at the start.
const FIRST_REPS: [u32; 3] = [1, 4, 8];

const STORED: u8 = 0;
const PACKED: u8 = 1;

/// How hard to look for matches.
#[derive(Clone, Copy)]
pub(crate) struct Effort {
    /// How many places to look at. With 0, only the last place with the same hash is tried.
    pub(crate) depth: u32,
    /// Matches of this length are taken without looking for better ones.
    pub(crate) nice: usize,
}

/// Bytes without a match, and the match after them.
struct Sequence {
    literals: u32,
    /// 0 to 2 for the previous distances, and otherwise the distance and 3.
    offset: u32,
    length: u32,
}

/// Splits a number into a code, and bits that are stored as they are.
#[inline(always)]
fn to_code(v: u32) -> (u8, u32, u32) {
    if v < 16 {
        return (v as u8, 0, 0);
    }
    let bits = v.ilog2() - 1;
    let code = 16 + (bits - 3) * 2 + (v >> bits & 1);
    (code as u8, v & ((1 << bits) - 1), bits)
}

/// The smallest number with each code of `to_code`, and how many bits follow it.
const CODES: [(u32, u32); 64] = {
    let mut t = [(0, 0); 64];
    let mut c = 0;
    while c < 64 {
        t[c] = if c < 16 {
            (c as u32, 0)
        } else {
            let bits = (c as u32 - 16) / 2 + 3;
            ((2 | c as u32 & 1) << bits, bits)
        };
        c += 1;
    }
    t
};

/// Moves the distance that was used to the front. Returns the distance.
#[inline(always)]
fn use_offset(reps: &mut [u32; 3], offset: u32) -> u32 {
    match offset {
        0 => {}
        1 => reps.swap(0, 1),
        2 => *reps = [reps[2], reps[0], reps[1]],
        o => *reps = [o - 3, reps[0], reps[1]],
    }
    reps[0]
}

pub(crate) fn pack(data: &[u8], effort: Effort) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut finder = Finder::new(data, effort);
    let mut sequences = Vec::new();
    let mut literals = Vec::new();
    for start in (0..data.len()).step_by(CHUNK) {
        let end = (start + CHUNK).min(data.len());
        sequences.clear();
        literals.clear();
        // The distances do not go on from the previous chunk, which could have been stored.
        if effort.depth == 0 {
            finder.find_fast(start, end, &mut sequences, &mut literals);
        } else {
            finder.find_lazy(start, end, &mut sequences, &mut literals);
        }
        let at = out.len();
        out.extend_from_slice(&[PACKED, 0, 0, 0]);
        pack_chunk(&sequences, &literals, &mut out);
        let size = out.len() - at - 4;
        if size < end - start {
            out[at + 1..at + 4].copy_from_slice(&(size as u32).to_le_bytes()[..3]);
        } else {
            out.truncate(at);
            out.push(STORED);
            out.extend_from_slice(&data[start..end]);
        }
    }
    out
}

fn pack_chunk(sequences: &[Sequence], literals: &[u8], out: &mut Vec<u8>) {
    for n in [sequences.len(), literals.len()] {
        out.extend_from_slice(&(n as u32).to_le_bytes()[..3]);
    }
    let mut codes = [(); 3].map(|_| Vec::with_capacity(sequences.len()));
    let mut extra = BitWriter::default();
    for s in sequences {
        let (code, bits, n) = to_code(s.literals);
        codes[0].push(code);
        extra.put(bits as u64, n);
        let (code, bits, n) = to_code(s.length - MIN_MATCH as u32);
        codes[1].push(code);
        extra.put(bits as u64, n);
        if s.offset < 3 {
            codes[2].push(s.offset as u8);
        } else {
            let distance = s.offset - 3;
            let n = distance.ilog2();
            codes[2].push(3 + n as u8);
            extra.put((distance - (1 << n)) as u64, n);
        }
    }
    huffman::pack(literals, out);
    for c in &codes {
        huffman::pack(c, out);
    }
    out.extend_from_slice(&extra.finish());
}

pub(crate) fn unpack(mut data: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut out = super::zeros(size + SLACK)?;
    let mut buffers = Buffers::default();
    let mut start = 0;
    while start < size {
        let end = (start + CHUNK).min(size);
        let (&kind, rest) = data.split_first().ok_or(EARLY_END)?;
        data = rest;
        let packed = match kind {
            STORED => end - start,
            PACKED => take_u24(&mut data)?,
            _ => return corrupt("unknown kind of chunk"),
        };
        let (chunk, rest) = data.split_at_checked(packed).ok_or(EARLY_END)?;
        data = rest;
        if kind == STORED {
            out[start..end].copy_from_slice(chunk);
        } else {
            unpack_chunk(chunk, &mut out[..end + SLACK], start, &mut buffers)?;
        }
        start = end;
    }
    if !data.is_empty() {
        return corrupt("data after the end of a block");
    }
    out.truncate(size);
    Ok(out)
}

fn take_u24(data: &mut &[u8]) -> Result<usize> {
    let (b, rest) = data.split_first_chunk::<3>().ok_or(EARLY_END)?;
    *data = rest;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], 0]) as usize)
}

/// Kept from chunk to chunk.
#[derive(Default)]
struct Buffers {
    literals: Vec<u8>,
    codes: [Vec<u8>; 3],
}

/// Unpacks a chunk to `out`, from `start` to `SLACK` bytes before its end.
fn unpack_chunk(mut data: &[u8], out: &mut [u8], start: usize, b: &mut Buffers) -> Result<()> {
    const TOO_LARGE: Result<()> = Err(crate::error::Error::Corrupt("a chunk is too large"));
    let end = out.len() - SLACK;
    let count = take_u24(&mut data)?;
    let literals = take_u24(&mut data)?;
    if literals > end - start || count > (end - start) / MIN_MATCH {
        return TOO_LARGE;
    }
    b.literals.clear();
    b.literals.resize(literals + SLACK, 0);
    huffman::unpack(&mut data, &mut b.literals[..literals])?;
    for c in &mut b.codes {
        c.clear();
        c.resize(count, 0);
        huffman::unpack(&mut data, c)?;
    }
    let mut extra = BitReader::new(data);
    let mut reps = FIRST_REPS;
    let mut pos = start;
    let mut lit = 0;
    let [lits, lens, offs] = &b.codes;
    for ((&l, &m), &o) in lits.iter().zip(lens).zip(offs) {
        extra.refill();
        let (base, bits) = CODES[(l & 63) as usize];
        let run = (base.wrapping_add(extra.take(bits & 31))) as usize;
        let (base, bits) = CODES[(m & 63) as usize];
        let length = (base.wrapping_add(extra.take(bits & 31))) as usize + MIN_MATCH;
        extra.refill();
        let offset = if o < 3 {
            o as u32
        } else {
            let bits = (o - 3) as u32;
            if bits > 30 {
                return corrupt("a distance is too large");
            }
            3 + (1 << bits) + extra.take(bits)
        };
        let distance = use_offset(&mut reps, offset) as usize;

        if run > literals - lit || run + length > end - pos {
            return TOO_LARGE;
        }
        copy_literals(out, pos, &b.literals, lit, run);
        pos += run;
        lit += run;
        if distance > pos {
            return corrupt("a match starts before the data");
        }
        copy_match(out, pos, distance, length);
        pos += length;
    }
    if literals - lit != end - pos {
        return corrupt("a chunk is too small");
    }
    out[pos..end].copy_from_slice(&b.literals[lit..literals]);
    Ok(())
}

/// Copies `n` bytes. It may write up to `SLACK` bytes more, which is much faster for short runs.
#[inline(always)]
fn copy_literals(out: &mut [u8], pos: usize, from: &[u8], at: usize, n: usize) {
    if n <= 16 {
        out[pos..pos + 16].copy_from_slice(&from[at..at + 16]);
    } else {
        out[pos..pos + n].copy_from_slice(&from[at..at + n]);
    }
}

/// The last positions with the same hash, in one line of the cache.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Row {
    /// Positions with 1 added, or 0.
    positions: [u32; ROW],
    /// More bits of the hash, to look only at data that is very likely the same. The last byte is
    /// the place of the last position. Earlier ones follow it.
    tags: [u8; 16],
}

const ROW: usize = 12;
/// How many positions ahead to load the rows.
const AHEAD: usize = 12;

struct Finder<'a> {
    data: &'a [u8],
    effort: Effort,
    hash_bits: u32,
    /// The last position with each hash, and 1. 0 means that there is none.
    heads: Vec<u32>,
    rows: Vec<Row>,
}

impl<'a> Finder<'a> {
    fn new(data: &'a [u8], effort: Effort) -> Self {
        let is_fast = effort.depth == 0;
        let most = if is_fast { 16 } else { 17 };
        let hash_bits = (data.len().max(1 << 10).ilog2() + 1).min(most);
        let row = Row {
            positions: [0; ROW],
            tags: [0; 16],
        };
        Finder {
            data,
            effort,
            hash_bits,
            heads: vec![0; if is_fast { 1 << hash_bits } else { 0 }],
            rows: vec![row; if is_fast { 0 } else { 1 << hash_bits }],
        }
    }

    #[inline(always)]
    fn hash(&self, pos: usize) -> usize {
        // Five bytes, as matches of only four are rarely worth it.
        let v = read_u64(self.data, pos) << 24;
        (v.wrapping_mul(0x9E37_79B1_85EB_CA87) >> (64 - self.hash_bits)) as usize
    }

    /// Looks at one place only, and goes faster through data without matches.
    fn find_fast(
        &mut self,
        start: usize,
        end: usize,
        seqs: &mut Vec<Sequence>,
        lits: &mut Vec<u8>,
    ) {
        let data = self.data;
        let mut reps = FIRST_REPS;
        let mut from = start;
        let mut pos = start;
        let last = end.min(data.len().saturating_sub(8));
        while pos < last {
            let rep = reps[0] as usize;
            let hash = self.hash(pos);
            let old = std::mem::replace(&mut self.heads[hash], pos as u32 + 1) as usize;
            let mut at = pos;
            let (offset, distance);
            if pos + 1 < last
                && rep <= pos
                && read_u32(data, pos + 1) == read_u32(data, pos + 1 - rep)
            {
                at = pos + 1;
                (offset, distance) = (0, rep);
            } else if old > 0 && read_u32(data, old - 1) == read_u32(data, pos) {
                distance = pos - (old - 1);
                offset = distance as u32 + 3;
            } else {
                pos += 1 + ((pos - from) >> 6);
                continue;
            }
            let mut length = common_length(data, at - distance, at, end);
            if length < MIN_MATCH {
                pos += 1;
                continue;
            }
            while at > from && at > distance && data[at - 1] == data[at - 1 - distance] {
                at -= 1;
                length += 1;
            }
            lits.extend_from_slice(&data[from..at]);
            seqs.push(Sequence {
                literals: (at - from) as u32,
                offset,
                length: length as u32,
            });
            use_offset(&mut reps, offset);
            pos = at + length;
            from = pos;
            if pos < last {
                let h = self.hash(pos - 2);
                self.heads[h] = pos as u32 - 1;
            }
        }
        lits.extend_from_slice(&data[from..end]);
    }

    /// The number of the row for a position, and its tag.
    #[inline(always)]
    fn row(&self, pos: usize) -> (usize, u8) {
        let h = (read_u64(self.data, pos) << 24).wrapping_mul(0x9E37_79B1_85EB_CA87);
        let h = h >> (56 - self.hash_bits);
        ((h >> 8) as usize, h as u8)
    }

    #[inline(always)]
    fn insert(&mut self, pos: usize) {
        if pos + AHEAD + 8 <= self.data.len() {
            prefetch(&self.rows, self.row(pos + AHEAD).0);
        }
        let (row, tag) = self.row(pos);
        let row = &mut self.rows[row];
        let at = (row.tags[15] as usize + ROW - 1) % ROW;
        row.tags[15] = at as u8;
        row.positions[at] = pos as u32 + 1;
        row.tags[at] = tag;
    }

    /// The best match at a position, as its length and offset, with about how many bits it saves.
    fn best(&mut self, pos: usize, end: usize, reps: &[u32; 3]) -> (i64, usize, u32) {
        let data = self.data;
        let mut best = (0, 0, 0);
        for (i, &r) in reps.iter().enumerate() {
            let r = r as usize;
            if r <= pos && read_u32(data, pos) == read_u32(data, pos - r) {
                let n = common_length(data, pos - r, pos, end);
                let gain = n as i64 * 6 - 6 - i as i64;
                if n >= MIN_MATCH && gain > best.0 {
                    best = (gain, n, i as u32);
                }
            }
        }
        let (row, tag) = self.row(pos);
        let row = &self.rows[row];
        // One bit for each place with the right tag, which is much faster than a branch for each.
        let mut places = 0;
        for (i, t) in row.tags.iter().enumerate() {
            places |= ((*t == tag) as u32) << i;
        }
        places &= (1 << ROW) - 1;
        places = (places << ROW | places) >> row.tags[15] & ((1 << ROW) - 1);
        for _ in 0..self.effort.depth {
            if places == 0 || best.1 >= self.effort.nice || pos + best.1 >= end {
                break;
            }
            let i = (places.trailing_zeros() as usize + row.tags[15] as usize) % ROW;
            places &= places - 1;
            if row.positions[i] == 0 {
                break;
            }
            let at = row.positions[i] as usize - 1;
            // To be better, it has to be longer, so look at the end first.
            if data[at + best.1] == data[pos + best.1] {
                let n = common_length(data, at, pos, end);
                let gain = n as i64 * 6 - 11 - (pos - at).ilog2() as i64;
                if n >= MIN_MATCH && gain > best.0 {
                    best = (gain, n, (pos - at) as u32 + 3);
                }
            }
        }
        self.insert(pos);
        best
    }

    /// Looks at several places, and also whether it is better to start a match a little later.
    fn find_lazy(
        &mut self,
        start: usize,
        end: usize,
        seqs: &mut Vec<Sequence>,
        lits: &mut Vec<u8>,
    ) {
        let mut reps = FIRST_REPS;
        let mut from = start;
        let mut pos = start;
        let last = end.min(self.data.len().saturating_sub(8));
        while pos < last {
            let mut best = self.best(pos, end, &reps);
            if best.1 == 0 {
                pos += 1 + ((pos - from) >> 8);
                continue;
            }
            let mut at = pos;
            let mut tries = 0;
            while best.1 < self.effort.nice && tries < 2 && pos + 1 < last {
                pos += 1;
                tries += 1;
                let next = self.best(pos, end, &reps);
                // Each byte that is not part of a match costs something.
                if next.0 > best.0 + 4 * (pos - at) as i64 {
                    best = next;
                    at = pos;
                    tries = 0;
                }
            }
            let (_, mut length, offset) = best;
            let distance = if offset < 3 {
                reps[offset as usize] as usize
            } else {
                offset as usize - 3
            };
            let stop = (at + length).min(last);
            while at > from && at > distance && self.data[at - 1] == self.data[at - 1 - distance] {
                at -= 1;
                length += 1;
            }
            lits.extend_from_slice(&self.data[from..at]);
            seqs.push(Sequence {
                literals: (at - from) as u32,
                offset,
                length: length as u32,
            });
            use_offset(&mut reps, offset);
            for p in pos + 1..stop {
                self.insert(p);
            }
            pos = at + length;
            from = pos;
        }
        lits.extend_from_slice(&self.data[from..end]);
    }
}
