//! The parts of an archive that are not packed data.
//!
//! An archive has a header of 16 bytes, the packed blocks, the packed index, and a footer of 40
//! bytes. All numbers have the lowest byte first.
//!
//! | Header | |
//! |---|---|
//! | 8 bytes | `MAGIC` |
//! | 2 bytes | the version of the format |
//! | 6 bytes | 0 |
//!
//! | Footer | |
//! |---|---|
//! | 8 bytes | where the packed index starts |
//! | 8 bytes | the size of the packed index |
//! | 8 bytes | the size of the index |
//! | 8 bytes | the checksum of the index |
//! | 1 byte | how the index is packed |
//! | 3 bytes | 0 |
//! | 4 bytes | the lower half of the checksum of the header and the footer up to here |
//!
//! The data of all files, one after the other, is cut into blocks. Each block is packed on its
//! own. The index says how, and lists the entries. As it comes last, an archive can be written
//! from the start to the end without going back.

use crate::codec::Method;
use crate::entry::{Entry, EntryKind};
use crate::error::{EARLY_END, Error, Result, corrupt};
use crate::filter::Filter;
use crate::hash::hash;
use std::time::{Duration, SystemTime};

/// Like in PNG files, this notices programs that change line ends or cut off the highest bit.
const MAGIC: [u8; 8] = [0xF4, b'T', b'A', b'F', b'\r', b'\n', 0x1A, b'\n'];

/// The version of the format that this library writes. Until the first stable release, it only
/// reads this one.
pub(crate) const VERSION: u16 = 1;

pub(crate) const HEADER: usize = 16;
pub(crate) const FOOTER: usize = 40;

/// The largest possible block. Distances and positions are stored in 32 bits in many places.
pub(crate) const MAX_BLOCK: u64 = 1 << 30;
/// About how much memory an entry needs.
const ENTRY_MEMORY: u64 = 256;

pub(crate) fn header() -> [u8; HEADER] {
    let mut h = [0; HEADER];
    h[..8].copy_from_slice(&MAGIC);
    h[8..10].copy_from_slice(&VERSION.to_le_bytes());
    h
}

pub(crate) fn check_header(h: &[u8]) -> Result<()> {
    if h.len() < HEADER || h[..8] != MAGIC {
        return Err(Error::NotAnArchive);
    }
    match u16::from_le_bytes([h[8], h[9]]) {
        VERSION => Ok(()),
        v => Err(Error::Version(v)),
    }
}

/// Where the index is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Footer {
    pub(crate) start: u64,
    pub(crate) packed: u64,
    pub(crate) size: u64,
    pub(crate) hash: u64,
    pub(crate) method: Method,
}

fn footer_check(header: &[u8; HEADER], footer: &[u8; FOOTER]) -> [u8; 4] {
    let all = [&header[..], &footer[..FOOTER - 4]].concat();
    (hash(&all) as u32).to_le_bytes()
}

impl Footer {
    pub(crate) fn to_bytes(self) -> [u8; FOOTER] {
        let mut f = [0; FOOTER];
        let numbers = [self.start, self.packed, self.size, self.hash];
        for (to, n) in f.as_chunks_mut::<8>().0.iter_mut().zip(numbers) {
            *to = n.to_le_bytes();
        }
        f[32] = self.method as u8;
        let check = footer_check(&header(), &f);
        f[FOOTER - 4..].copy_from_slice(&check);
        f
    }

    pub(crate) fn from_bytes(header: &[u8; HEADER], f: &[u8; FOOTER]) -> Result<Self> {
        if f[FOOTER - 4..] != footer_check(header, f) {
            return corrupt("its end is missing or damaged");
        }
        let n = |i| u64::from_le_bytes(f.as_chunks::<8>().0[i]);
        Ok(Footer {
            start: n(0),
            packed: n(1),
            size: n(2),
            hash: n(3),
            method: Method::from_number(f[32])?,
        })
    }
}

/// Some data of a block that a filter was used on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Part {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) filter: Filter,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    pub(crate) method: Method,
    pub(crate) packed: u64,
    pub(crate) size: u64,
    /// The checksum of the unpacked data.
    pub(crate) hash: u64,
    pub(crate) parts: Vec<Part>,
}

/// Numbers are stored with seven bits in each byte, from the lowest ones on. The highest bit of
/// a byte says whether there are more.
fn put(out: &mut Vec<u8>, mut n: u64) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Numbers with a sign alternate between positive and negative ones.
fn put_signed(out: &mut Vec<u8>, n: i64) {
    put(out, (n << 1 ^ n >> 63) as u64);
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn bytes(&mut self, n: u64) -> Result<&'a [u8]> {
        let n = usize::try_from(n).map_err(|_| EARLY_END)?;
        let (a, b) = self.0.split_at_checked(n).ok_or(EARLY_END)?;
        self.0 = b;
        Ok(a)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }

    fn number(&mut self) -> Result<u64> {
        let mut n = 0;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            n |= ((b & 0x7F) as u64) << shift;
            if b < 0x80 {
                return Ok(n);
            }
        }
        corrupt("a number is too large")
    }

    fn signed(&mut self) -> Result<i64> {
        let n = self.number()?;
        Ok((n >> 1) as i64 ^ -((n & 1) as i64))
    }

    fn text(&mut self, n: u64) -> Result<String> {
        match std::str::from_utf8(self.bytes(n)?) {
            Ok(s) => Ok(s.into()),
            Err(_) => corrupt("a name is not valid text"),
        }
    }

    /// How many items follow, which have at least one byte each.
    fn count(&mut self) -> Result<usize> {
        let n = self.number()?;
        if n > self.0.len() as u64 {
            return Err(EARLY_END);
        }
        Ok(n as usize)
    }
}

const KIND: u8 = 3;
const HAS_TIME: u8 = 4;
const HAS_MODE: u8 = 8;

/// The time in seconds from the start of 1970, rounded down, and the rest in nanoseconds.
fn split_time(t: SystemTime) -> (i64, u32) {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        Err(e) => {
            let d = e.duration();
            match d.subsec_nanos() {
                0 => (-(d.as_secs() as i64), 0),
                n => (-(d.as_secs() as i64) - 1, 1_000_000_000 - n),
            }
        }
    }
}

fn join_time(seconds: i64, nanos: u32) -> Option<SystemTime> {
    let whole = Duration::from_secs(seconds.unsigned_abs());
    let t = if seconds < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(whole)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(whole)
    };
    t?.checked_add(Duration::from_nanos(nanos as u64))
}

/// The index, before it is packed. Values of the same kind are next to each other, because that
/// makes it smaller.
pub(crate) fn write(blocks: &[Block], entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::new();
    put(&mut out, blocks.len() as u64);
    for b in blocks {
        out.push(b.method as u8);
        put(&mut out, b.packed);
        put(&mut out, b.size);
        out.extend_from_slice(&b.hash.to_le_bytes());
        put(&mut out, b.parts.len() as u64);
        let mut last = 0;
        for p in &b.parts {
            let (kind, n) = p.filter.number();
            out.extend_from_slice(&[kind, n]);
            put(&mut out, (p.start - last) as u64);
            put(&mut out, (p.end - p.start) as u64);
            last = p.end;
        }
    }
    put(&mut out, entries.len() as u64);
    for e in entries {
        let has = |yes, flag| if yes { flag } else { 0 };
        out.push(
            e.kind as u8 | has(e.modified.is_some(), HAS_TIME) | has(e.mode.is_some(), HAS_MODE),
        );
    }
    for e in entries {
        put(&mut out, e.path.len() as u64);
    }
    for e in entries {
        out.extend_from_slice(e.path.as_bytes());
    }
    for e in entries.iter().filter(|e| e.is_file()) {
        put(&mut out, e.size);
    }
    for target in entries.iter().filter_map(|e| e.link_target.as_ref()) {
        put(&mut out, target.len() as u64);
        out.extend_from_slice(target.as_bytes());
    }
    for mode in entries.iter().filter_map(|e| e.mode) {
        put(&mut out, mode as u64);
    }
    let times = || entries.iter().filter_map(|e| e.modified).map(split_time);
    let mut last = 0;
    for (seconds, _) in times() {
        put_signed(&mut out, seconds.wrapping_sub(last));
        last = seconds;
    }
    for (_, nanos) in times() {
        out.extend_from_slice(&nanos.to_le_bytes());
    }
    out
}

/// The opposite of `write`.
pub(crate) fn read(data: &[u8], max_memory: u64) -> Result<(Vec<Block>, Vec<Entry>)> {
    let mut input = Input(data);
    let mut blocks = Vec::new();
    for _ in 0..input.count()? {
        let method = Method::from_number(input.byte()?)?;
        let packed = input.number()?;
        let size = input.number()?;
        if size > MAX_BLOCK || size == 0 || packed > size {
            return corrupt("a block has a wrong size");
        }
        let mut hash = [0; 8];
        hash.copy_from_slice(input.bytes(8)?);
        let mut parts = Vec::new();
        let mut last = 0u64;
        for _ in 0..input.count()? {
            let filter = Filter::from_number(input.byte()?, input.byte()?)?;
            let start = last.saturating_add(input.number()?);
            last = start.saturating_add(input.number()?);
            if last > size {
                return corrupt("a filter goes past the end of its block");
            }
            parts.push(Part {
                start: start as usize,
                end: last as usize,
                filter,
            });
        }
        blocks.push(Block {
            method,
            packed,
            size,
            hash: u64::from_le_bytes(hash),
            parts,
        });
    }

    let count = input.count()?;
    if count as u64 > max_memory / ENTRY_MEMORY {
        return Err(Error::LimitExceeded("the archive has too many entries"));
    }
    let flags = input.bytes(count as u64)?;
    let mut lengths = Vec::with_capacity(count);
    for _ in 0..count {
        lengths.push(input.number()?);
    }
    let mut entries = Vec::with_capacity(count);
    for (flags, length) in flags.iter().zip(lengths) {
        let kind = match flags & KIND {
            0 => EntryKind::File,
            1 => EntryKind::Directory,
            2 => EntryKind::Symlink,
            _ => return corrupt("unknown kind of entry"),
        };
        if flags & !(KIND | HAS_TIME | HAS_MODE) != 0 {
            return corrupt("unknown details of an entry");
        }
        entries.push(Entry::new(input.text(length)?, kind));
    }
    for e in entries.iter_mut().filter(|e| e.is_file()) {
        e.size = input.number()?;
    }
    for e in entries.iter_mut().filter(|e| e.kind == EntryKind::Symlink) {
        let length = input.number()?;
        e.link_target = Some(input.text(length)?);
    }
    let with = |flag| move |(_, f): &(&mut Entry, &u8)| *f & flag != 0;
    for (e, _) in entries.iter_mut().zip(flags).filter(with(HAS_MODE)) {
        e.mode = Some(input.number()? as u32 & 0o7777);
    }
    let mut seconds = Vec::new();
    let mut last = 0i64;
    for _ in flags.iter().filter(|f| *f & HAS_TIME != 0) {
        last = last.wrapping_add(input.signed()?);
        seconds.push(last);
    }
    let times = entries.iter_mut().zip(flags).filter(with(HAS_TIME));
    for ((e, _), seconds) in times.zip(seconds) {
        let mut nanos = [0; 4];
        nanos.copy_from_slice(input.bytes(4)?);
        e.modified = join_time(seconds, u32::from_le_bytes(nanos).min(999_999_999));
    }
    if !input.0.is_empty() {
        return corrupt("unknown data in the index");
    }
    Ok((blocks, entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example() -> (Vec<Block>, Vec<Entry>) {
        let block = Block {
            method: Method::Fast,
            packed: 300,
            size: 70_000,
            hash: 0x0123_4567_89AB_CDEF,
            parts: vec![Part {
                start: 5,
                end: 900,
                filter: Filter::Delta(4),
            }],
        };
        let mut file = Entry::new("Whiplash/a".into(), EntryKind::File);
        file.size = 70_000;
        file.mode = Some(0o644);
        file.modified = join_time(-3, 5);
        let mut link = Entry::new("Whiplash/b".into(), EntryKind::Symlink);
        link.link_target = Some("a".into());
        link.modified = join_time(i64::MAX / 4, 0);
        let folder = Entry::new("Whiplash".into(), EntryKind::Directory);
        (vec![block], vec![folder, file, link])
    }

    #[test]
    fn times() {
        for (s, n) in [(0, 0), (-1, 999_999_999), (-1, 0), (5, 1)] {
            assert_eq!(join_time(s, n).map(split_time), Some((s, n)));
        }
    }

    #[test]
    fn round_trips() {
        let (blocks, entries) = example();
        let data = write(&blocks, &entries);
        assert_eq!(read(&data, 1 << 20).unwrap(), (blocks, entries));
        assert!(matches!(read(&data, 512), Err(Error::LimitExceeded(_))));
    }

    #[test]
    fn damage_never_panics() {
        let (blocks, entries) = example();
        let good = write(&blocks, &entries);
        for i in 0..good.len() {
            assert!(read(&good[..i], 1 << 20).is_err());
            for b in 0..=255 {
                let mut bad = good.clone();
                bad[i] = b;
                let _ = read(&bad, 1 << 20);
            }
        }
    }
}
