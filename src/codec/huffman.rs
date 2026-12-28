//! Packs symbols of up to 8 bits with Huffman codes, in four streams that can be unpacked at the
//! same time.

use super::bits::{BitReader, BitWriter, REFILLED};
use crate::error::{EARLY_END, Result, corrupt};

/// Longer codes would need tables that do not fit into the first cache of the processor.
const MAX_LEN: u32 = 11;
const STREAMS: usize = 4;

const RAW: u8 = 0;
const SAME: u8 = 1;
const PACKED: u8 = 2;

/// The lengths of the best codes that are no longer than `MAX_LEN`.
fn code_lengths(counts: &[u32; 256]) -> [u8; 256] {
    let mut lengths = [0; 256];
    let mut leaves: Vec<(u32, u8)> = (0..=255)
        .map(|s| (counts[s as usize], s))
        .filter(|l| l.0 > 0)
        .collect();
    if leaves.len() < 2 {
        for l in leaves {
            lengths[l.1 as usize] = 1;
        }
        return lengths;
    }
    leaves.sort_unstable();
    // The package-merge algorithm. Each round pairs what the previous one gave, and merges it with
    // the leaves again. What is in the first 2n - 2 items of the last round has the right lengths.
    let mut rounds: Vec<Vec<(u64, Option<u8>)>> = Vec::new();
    for _ in 0..MAX_LEN {
        let pairs: Vec<u64> = match rounds.last() {
            Some(r) => r
                .as_chunks::<2>()
                .0
                .iter()
                .map(|p| p[0].0 + p[1].0)
                .collect(),
            None => Vec::new(),
        };
        let mut merged = Vec::with_capacity(pairs.len() + leaves.len());
        let mut pairs = pairs.into_iter().peekable();
        for &(count, symbol) in &leaves {
            while let Some(p) = pairs.next_if(|p| *p < count as u64) {
                merged.push((p, None));
            }
            merged.push((count as u64, Some(symbol)));
        }
        merged.extend(pairs.map(|p| (p, None)));
        rounds.push(merged);
    }
    let mut n = 2 * leaves.len() - 2;
    for round in rounds.iter().rev() {
        let mut pairs = 0;
        for item in &round[..n] {
            match item.1 {
                Some(s) => lengths[s as usize] += 1,
                None => pairs += 1,
            }
        }
        n = 2 * pairs;
    }
    lengths
}

/// The code of each symbol, with its first bit in the lowest bit. Returns None if the lengths
/// make no complete set of codes.
fn codes(lengths: &[u8; 256]) -> Option<[u16; 256]> {
    let mut counts = [0u32; MAX_LEN as usize + 1];
    for &l in lengths {
        *counts.get_mut(l as usize)? += 1;
    }
    counts[0] = 0;
    let mut next = [0u32; MAX_LEN as usize + 1];
    let mut code = 0;
    for l in 1..=MAX_LEN as usize {
        code = (code + counts[l - 1]) << 1;
        next[l] = code;
    }
    if next[MAX_LEN as usize] + counts[MAX_LEN as usize] != 1 << MAX_LEN {
        return None;
    }
    let mut codes = [0; 256];
    for (code, &l) in codes.iter_mut().zip(lengths) {
        if l > 0 {
            *code = (next[l as usize] as u16).reverse_bits() >> (16 - l);
            next[l as usize] += 1;
        }
    }
    Some(codes)
}

/// Appends the symbols to `out`. Whoever unpacks them has to know how many there are.
pub(crate) fn pack(symbols: &[u8], out: &mut Vec<u8>) {
    let Some(&first) = symbols.first() else {
        return;
    };
    let mut counts = [0; 256];
    for &s in symbols {
        counts[s as usize] += 1;
    }
    if counts[first as usize] as usize == symbols.len() {
        out.extend_from_slice(&[SAME, first]);
        return;
    }
    let lengths = code_lengths(&counts);
    let last = lengths.iter().rposition(|l| *l > 0).unwrap_or(0);
    let bits: u64 = (0..256).map(|s| counts[s] as u64 * lengths[s] as u64).sum();
    let packed = bits.div_ceil(8) as usize + last / 2 + 16;
    let codes = codes(&lengths).filter(|_| packed + symbols.len() / 64 < symbols.len());
    let Some(codes) = codes else {
        out.push(RAW);
        out.extend_from_slice(symbols);
        return;
    };
    out.extend_from_slice(&[PACKED, last as u8]);
    for pair in lengths[..=last].chunks(2) {
        out.push(pair[0] | pair.get(1).unwrap_or(&0) << 4);
    }
    let mut streams = Vec::new();
    for part in symbols.chunks(symbols.len().div_ceil(STREAMS)) {
        let mut bits = BitWriter::default();
        bits.out.reserve(part.len());
        for &s in part {
            bits.put(codes[s as usize] as u64, lengths[s as usize] as u32);
        }
        streams.push(bits.finish());
    }
    streams.resize(STREAMS, Vec::new());
    for s in &streams {
        out.extend_from_slice(&(s.len() as u32).to_le_bytes()[..3]);
    }
    for s in &streams {
        out.extend_from_slice(s);
    }
}

fn split<'a>(data: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (a, b) = data.split_at_checked(n).ok_or(EARLY_END)?;
    *data = b;
    Ok(a)
}

/// Fills `out` with symbols from the start of `data`, and moves `data` behind them.
pub(crate) fn unpack(data: &mut &[u8], out: &mut [u8]) -> Result<()> {
    if out.is_empty() {
        return Ok(());
    }
    match split(data, 1)?[0] {
        RAW => out.copy_from_slice(split(data, out.len())?),
        SAME => out.fill(split(data, 1)?[0]),
        PACKED => {
            let count = split(data, 1)?[0] as usize + 1;
            let mut lengths = [0; 256];
            for (pair, b) in lengths[..count.next_multiple_of(2)]
                .chunks_mut(2)
                .zip(split(data, count.div_ceil(2))?)
            {
                pair[0] = b & 15;
                pair[1] = b >> 4;
            }
            let Some(codes) = codes(&lengths) else {
                return corrupt("wrong Huffman codes");
            };
            let mut table = [0u16; 1 << MAX_LEN];
            for s in 0..256 {
                let l = lengths[s] as usize;
                if l > 0 {
                    for t in table[codes[s] as usize..].iter_mut().step_by(1 << l) {
                        *t = (s << 8 | l) as u16;
                    }
                }
            }
            let mut sizes = [0; STREAMS];
            for s in &mut sizes {
                let b = split(data, 3)?;
                *s = u32::from_le_bytes([b[0], b[1], b[2], 0]) as usize;
            }
            let mut streams = [&[][..]; STREAMS];
            for (s, n) in streams.iter_mut().zip(sizes) {
                *s = split(data, n)?;
            }
            unpack_streams(&table, streams, out);
        }
        _ => return corrupt("unknown kind of symbols"),
    }
    Ok(())
}

#[inline(always)]
fn symbol(table: &[u16; 1 << MAX_LEN], bits: &mut BitReader) -> u8 {
    let t = table[bits.peek() as usize & ((1 << MAX_LEN) - 1)];
    bits.skip((t & 0xFF) as u32);
    (t >> 8) as u8
}

fn unpack_streams(table: &[u16; 1 << MAX_LEN], streams: [&[u8]; STREAMS], out: &mut [u8]) {
    const STEP: usize = (REFILLED / MAX_LEN) as usize;
    let mut parts = out.chunks_mut(out.len().div_ceil(STREAMS));
    let mut parts: [&mut [u8]; STREAMS] = std::array::from_fn(|_| parts.next().unwrap_or_default());
    let mut readers = streams.map(BitReader::new);
    let shortest = parts.iter().map(|p| p.len()).min().unwrap_or(0) / STEP * STEP;
    {
        let [a, b, c, d] = &mut parts;
        let [ra, rb, rc, rd] = &mut readers;
        let ab = a[..shortest]
            .as_chunks_mut::<STEP>()
            .0
            .iter_mut()
            .zip(b[..shortest].as_chunks_mut::<STEP>().0);
        let cd = c[..shortest]
            .as_chunks_mut::<STEP>()
            .0
            .iter_mut()
            .zip(d[..shortest].as_chunks_mut::<STEP>().0);
        for ((a, b), (c, d)) in ab.zip(cd) {
            ra.refill();
            rb.refill();
            rc.refill();
            rd.refill();
            for i in 0..STEP {
                a[i] = symbol(table, ra);
                b[i] = symbol(table, rb);
                c[i] = symbol(table, rc);
                d[i] = symbol(table, rd);
            }
        }
    }
    for (part, r) in parts.iter_mut().zip(&mut readers) {
        for s in &mut part[shortest..] {
            r.refill();
            *s = symbol(table, r);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let mut x = 1u32;
        for n in [0, 1, 2, 3, 5, 100, 1000, 70_001] {
            for spread in [0, 1, 3, 20] {
                let symbols: Vec<u8> = (0..n)
                    .map(|_| {
                        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        // Small symbols are much more frequent, so that some codes get long.
                        ((x >> 8).leading_zeros() * spread / 2) as u8
                    })
                    .collect();
                let mut packed = Vec::new();
                pack(&symbols, &mut packed);
                assert!(packed.len() <= symbols.len() + 1);
                let mut out = vec![0; symbols.len()];
                let mut rest = &packed[..];
                unpack(&mut rest, &mut out).unwrap();
                assert!(rest.is_empty() && out == symbols);
            }
        }
    }
}
