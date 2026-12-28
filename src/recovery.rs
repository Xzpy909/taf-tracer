//! Recovery data, which can repair a damaged archive.
//!
//! It comes after the end of a complete archive, which stays exactly as it was. So it can be added
//! at any time. It only knows the bytes of the archive, whether they are encrypted or not, so
//! repairing does not need the password, and nothing here says more about the files than the
//! encrypted archive does.
//!
//! | | |
//! |---|---|
//! | 184 bytes | the description |
//! | 8 bytes for each piece | the table with the checksums of all pieces |
//! | | the recovery pieces |
//! | 8 bytes for each piece | the table again |
//! | 184 bytes | the description again |
//!
//! | Description | |
//! |---|---|
//! | 8 bytes | `MAGIC` |
//! | 8 bytes | the size of the archive without the recovery data |
//! | 4 bytes | the size of a piece |
//! | 4 bytes | the number of groups |
//! | 4 bytes | the number of recovery pieces for each group |
//! | 4 bytes | 0 |
//! | 8 bytes | the checksum of the table |
//! | 96 bytes | the first bytes of the archive, which are 0 where it is shorter |
//! | 40 bytes | the last bytes of the archive |
//! | 8 bytes | the checksum of the description up to here |
//!
//! The archive is cut into pieces of the same size. The last one is filled up with zeros. Pieces
//! next to each other form a group, and all groups have the same number of pieces, except that the
//! first ones can have one more. Each group gets its own recovery pieces from a Reed-Solomon code.
//! With `k` pieces in the group, any `k` of its pieces and recovery pieces are enough to get
//! everything back. For this, the code has to know which ones are damaged, and the checksums say
//! that.
//!
//! A checksum that is damaged itself does no harm if the other table still has it. The table has
//! the pieces of the archive first, and then the recovery pieces, both in their order.
//!
//! The start and the end of the archive are in the description too, because nothing can be read
//! without them. That can still help when there is too much damage for everything else.

use crate::codec::zeros;
use crate::crypt::LOCK;
use crate::error::{Error, Result, corrupt};
use crate::hash::hash;
use crate::index::{FOOTER, HEADER};
use crate::parallel;
use reed_solomon_simd::{ReedSolomonDecoder, ReedSolomonEncoder};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::thread;

/// The last digit is the version of the recovery data.
const MAGIC: [u8; 8] = [0xF4, b'T', b'A', b'F', b'R', b'E', b'C', b'1'];
const HEAD: usize = HEADER + LOCK;
const DESCRIPTION: usize = 48 + HEAD + FOOTER;
/// The size of a checksum.
const SUM: usize = 8;

const SMALL_PIECE: usize = 1 << 12;
const LARGE_PIECE: usize = 1 << 16;
/// Archives up to this size have small pieces.
const SMALL_ARCHIVE: u64 = 1 << 26;
/// The Reed-Solomon code needs memory for a power of two of pieces. This keeps that, and a group,
/// at 1 GiB.
const MAX_GROUP: usize = 1 << 14;
/// Each piece is cut into this many columns, which the code can work on independently.
const COLUMNS: usize = 16;
/// More would need too much memory.
const MAX_THREADS: usize = 8;

/// Makes and uses recovery data, which can repair an archive after some of it was damaged, for
/// example by a disk that is getting old.
///
/// Recovery data is a part of the archive file. It does not replace a second copy on another disk,
/// because it cannot help when the file is gone.
///
/// ```no_run
/// use std::fs::{File, OpenOptions};
/// use taf_tracer::Recovery;
///
/// # fn main() -> taf_tracer::Result<()> {
/// let recovery = Recovery::default().percent(10);
/// let mut archive = OpenOptions::new().read(true).write(true).open("album.taf")?;
/// recovery.add(&mut archive)?;
///
/// // Years later:
/// let mut archive = File::open("album.taf")?;
/// if !recovery.check(&mut archive)?.is_fine() {
///     let mut repaired = File::create_new("repaired.taf")?;
///     let report = recovery.repair(&mut archive, &mut repaired)?;
///     println!("everything is back: {}", report.is_repairable());
/// }
/// # Ok(())
/// # }
/// ```
///
/// This needs 1 to 1.5 GiB of memory for large archives.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Recovery {
    /// How large new recovery data is, in percent of the archive. It can be from 1 to 100, and the
    /// default is 5.
    ///
    /// This is also about how much damage can be repaired. Large archives are protected in groups
    /// of up to 1 GiB, and this applies to each of them.
    pub percent: u32,
    /// How many processors to use. The default is all of them, up to 8.
    pub threads: Option<usize>,
}

impl Default for Recovery {
    fn default() -> Self {
        Recovery {
            percent: 5,
            threads: None,
        }
    }
}

/// What [`Recovery`] found out about an archive.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RecoveryReport {
    /// How large the pieces are that the archive is checked and repaired in.
    pub piece_size: u64,
    /// How many pieces there are, with those of the recovery data.
    pub pieces: u64,
    /// How many of them are damaged or missing.
    pub damaged: u64,
    /// How many of the damaged ones cannot be repaired, because there are too many in their group.
    pub lost: u64,
    /// Whether there is damage outside of the pieces, such as in their checksums, or bytes that do
    /// not belong there. This can always be repaired.
    pub other_damage: bool,
}

impl RecoveryReport {
    /// Whether nothing is damaged, neither in the archive nor in its recovery data.
    pub fn is_fine(&self) -> bool {
        self.damaged == 0 && !self.other_damage
    }

    /// Whether everything that is damaged can be repaired. This is also true if nothing is.
    pub fn is_repairable(&self) -> bool {
        self.lost == 0
    }
}

/// How many recovery pieces a group of this size gets.
fn recovery_pieces(group: usize, percent: u32) -> usize {
    // Even in a tiny archive, damage can be where two pieces meet.
    (group * percent as usize).div_ceil(100).max(2)
}

/// Whether the code works for this, with at most `MAX_GROUP` pieces in its memory.
fn is_possible(group: usize, recovery: usize) -> bool {
    group > 0 && recovery > 0 && group.saturating_add(recovery.next_power_of_two()) <= MAX_GROUP
}

/// Where everything is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    /// The size of the archive without the recovery data.
    len: u64,
    piece: usize,
    groups: u64,
    /// The recovery pieces of each group.
    recovery: usize,
}

impl Layout {
    fn new(len: u64, percent: u32) -> Self {
        let piece = if len <= SMALL_ARCHIVE {
            SMALL_PIECE
        } else {
            LARGE_PIECE
        };
        let largest = (1..MAX_GROUP)
            .rev()
            .find(|g| is_possible(*g, recovery_pieces(*g, percent)))
            .unwrap_or(1);
        Self::with_group(len, percent, piece, largest)
    }

    fn with_group(len: u64, percent: u32, piece: usize, largest: usize) -> Self {
        let pieces = len.div_ceil(piece as u64);
        let groups = pieces.div_ceil(largest as u64);
        Layout {
            len,
            piece,
            groups,
            recovery: recovery_pieces(pieces.div_ceil(groups) as usize, percent),
        }
    }

    /// Whether this can be right, and is small enough that no size in it overflows.
    fn is_valid(&self) -> bool {
        let pieces = self.pieces();
        let largest = pieces.div_ceil(self.groups.max(1));
        self.len >= (HEADER + FOOTER) as u64
            && self.len <= 1 << 50
            && (1..=pieces).contains(&self.groups)
            && largest <= MAX_GROUP as u64
            && is_possible(largest as usize, self.recovery)
            && self.recovery as u64 <= largest.max(2)
    }

    fn pieces(&self) -> u64 {
        self.len.div_ceil(self.piece as u64)
    }

    fn all_pieces(&self) -> u64 {
        self.pieces() + self.groups * self.recovery as u64
    }

    fn table_size(&self) -> u64 {
        self.all_pieces() * SUM as u64
    }

    /// Where the two tables are.
    fn tables(&self) -> [u64; 2] {
        let first = self.len + DESCRIPTION as u64;
        [first, self.second_description() - self.table_size()]
    }

    fn second_description(&self) -> u64 {
        self.piece_start(self.all_pieces()) + self.table_size()
    }

    fn total(&self) -> u64 {
        self.second_description() + DESCRIPTION as u64
    }

    /// Where a piece is, with the number that it has in the table.
    fn piece_start(&self, number: u64) -> u64 {
        match number.checked_sub(self.pieces()) {
            None => number * self.piece as u64,
            Some(n) => self.tables_end() + n * self.piece as u64,
        }
    }

    /// The end of the first table.
    fn tables_end(&self) -> u64 {
        self.len + DESCRIPTION as u64 + self.table_size()
    }

    /// The number of the first piece of a group, and how many it has.
    fn group(&self, group: u64) -> (u64, usize) {
        let (size, more) = (self.pieces() / self.groups, self.pieces() % self.groups);
        let first = group * size + group.min(more);
        (first, (size + (group < more) as u64) as usize)
    }

    fn first_recovery(&self, group: u64) -> u64 {
        self.pieces() + group * self.recovery as u64
    }

    /// How many bytes of a piece are in the file. The rest is zeros.
    fn stored(&self, number: u64) -> usize {
        if number < self.pieces() {
            (self.len - self.piece_start(number)).min(self.piece as u64) as usize
        } else {
            self.piece
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Description {
    layout: Layout,
    table_hash: u64,
    head: [u8; HEAD],
    footer: [u8; FOOTER],
}

impl Description {
    fn to_bytes(&self) -> [u8; DESCRIPTION] {
        let l = &self.layout;
        let mut d = Vec::with_capacity(DESCRIPTION);
        d.extend_from_slice(&MAGIC);
        d.extend_from_slice(&l.len.to_le_bytes());
        for n in [l.piece as u32, l.groups as u32, l.recovery as u32, 0] {
            d.extend_from_slice(&n.to_le_bytes());
        }
        d.extend_from_slice(&self.table_hash.to_le_bytes());
        d.extend_from_slice(&self.head);
        d.extend_from_slice(&self.footer);
        d.extend_from_slice(&hash(&d).to_le_bytes());
        let mut out = [0; DESCRIPTION];
        out.copy_from_slice(&d);
        out
    }

    fn from_bytes(d: &[u8]) -> Option<Self> {
        let d: &[u8; DESCRIPTION] = d.first_chunk()?;
        let (data, sum) = d.split_at(DESCRIPTION - SUM);
        if data[..8] != MAGIC || *sum != hash(data).to_le_bytes() {
            return None;
        }
        let long = |at: usize| Some(u64::from_le_bytes(*data[at..].first_chunk()?));
        let short = |at: usize| Some(u32::from_le_bytes(*data[at..].first_chunk()?));
        let piece = short(16)? as usize;
        if !matches!(piece, SMALL_PIECE | LARGE_PIECE) || short(28)? != 0 {
            return None;
        }
        let layout = Layout {
            len: long(8)?,
            piece,
            groups: short(20)? as u64,
            recovery: short(24)? as usize,
        };
        layout.is_valid().then_some(Description {
            layout,
            table_hash: long(32)?,
            head: *data[40..].first_chunk()?,
            footer: *data[40 + HEAD..].first_chunk()?,
        })
    }

    /// The size of the archive without the recovery data.
    pub(crate) fn archive_len(&self) -> u64 {
        self.layout.len
    }

    /// Whether this is the start of the archive.
    pub(crate) fn has_head(&self, head: &[u8]) -> bool {
        self.head.starts_with(head)
    }
}

/// Looks for recovery data that ends where the file does, and has nothing missing.
pub(crate) fn at_end(file: &mut (impl Read + Seek + ?Sized)) -> Result<Option<Description>> {
    let len = file.seek(SeekFrom::End(0))?;
    let Some(start) = len.checked_sub(DESCRIPTION as u64) else {
        return Ok(None);
    };
    file.seek(SeekFrom::Start(start))?;
    let mut d = [0; DESCRIPTION];
    file.read_exact(&mut d)?;
    match Description::from_bytes(&d) {
        Some(d) if d.layout.total() != len => corrupt("some of it is missing, or does not belong"),
        d => Ok(d),
    }
}

/// Reads what can be read, and leaves zeros where the disk gives an error or the file has no data.
/// `start` can be before the file.
fn read_some(file: &mut (impl Read + Seek), start: i64, buf: &mut [u8]) {
    /// A disk usually cannot read whole sectors, which are not larger than this.
    const STEP: usize = 1 << 12;
    buf.fill(0);
    let before = usize::try_from(start.saturating_neg()).unwrap_or(0);
    let Some(buf) = buf.get_mut(before..) else {
        return;
    };
    let start = start.max(0) as u64;
    let mut read = |from: usize, buf: &mut [u8]| -> io::Result<()> {
        file.seek(SeekFrom::Start(start + from as u64))?;
        let mut done = 0;
        while done < buf.len() {
            match file.read(&mut buf[done..]) {
                Ok(0) => break,
                Ok(n) => done += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    };
    // Most of the time, all of this works. If not, find out what does.
    for (i, large) in buf.chunks_mut(STEP << 8).enumerate() {
        let at = i * (STEP << 8);
        if read(at, large).is_err() {
            for (i, small) in large.chunks_mut(STEP).enumerate() {
                if read(at + i * STEP, small).is_err() {
                    small.fill(0);
                }
            }
        }
    }
}

/// A damaged file, and what is known about it.
struct Damaged<'a, R> {
    file: &'a mut R,
    description: Description,
    /// Bytes that were added or are missing somewhere move what comes later. This is how far. The
    /// first one is always 0.
    shifts: Vec<i64>,
    /// All tables that were found.
    tables: Vec<Vec<u8>>,
    other_damage: bool,
}

/// A group, with the recovery pieces after the others.
struct Group {
    data: Vec<u8>,
    is_good: Vec<bool>,
}

impl<'a, R: Read + Seek> Damaged<'a, R> {
    fn find(file: &'a mut R) -> Result<Self> {
        let len = file.seek(SeekFrom::End(0))?;
        let mut head = [0; HEAD];
        read_some(file, 0, &mut head);
        let mut found = Vec::new();
        // This is much faster than searching the file, so try it first.
        let mut d = [0; DESCRIPTION];
        read_some(file, len as i64 - DESCRIPTION as i64, &mut d);
        if let Some(last) = Description::from_bytes(&d).filter(|l| l.layout.total() == len) {
            read_some(file, last.layout.len as i64, &mut d);
            if Description::from_bytes(&d).as_ref() == Some(&last) {
                found = vec![
                    (last.layout.len, last.clone()),
                    (len - d.len() as u64, last),
                ];
            }
        }
        if found.is_empty() {
            found = Self::search(file, len);
        }
        // An archive can contain other archives, which may have recovery data too. Theirs starts
        // with other bytes, and is not in the right place.
        let is_own = |(at, d): &(u64, Description)| {
            let same = head.iter().zip(&d.head).filter(|(a, b)| a == b).count();
            let in_place = *at == d.layout.len || *at == d.layout.second_description();
            // What says that the archive was far larger than what is left of it is of no use, and
            // could need a lot of memory.
            (in_place || same > HEAD / 2) && d.layout.len / 4 <= len
        };
        let Some((_, description)) = found.iter().rfind(|f| is_own(f)).cloned() else {
            return Err(Error::NoRecoveryData);
        };

        let layout = description.layout;
        let mut shifts = vec![0];
        let mut in_place = 0;
        for (at, _) in found.iter().filter(|(_, d)| *d == description) {
            // Which of the two it is does not matter much. One of these is right.
            for expected in [layout.len, layout.second_description()] {
                let shift = *at as i64 - expected as i64;
                in_place += (shift == 0) as usize;
                if !shifts.contains(&shift) && shifts.len() < 8 {
                    shifts.push(shift);
                }
            }
        }
        let mut tables = Vec::new();
        let mut good_tables = 0;
        for shift in &shifts {
            for start in layout.tables() {
                let mut t = zeros(layout.table_size() as usize)?;
                read_some(file, start as i64 + shift, &mut t);
                let is_good = hash(&t) == description.table_hash;
                good_tables += (*shift == 0 && is_good) as usize;
                // One that is right as a whole is all that is needed.
                if is_good {
                    tables.insert(0, t);
                } else {
                    tables.push(t);
                }
            }
        }
        Ok(Damaged {
            other_damage: in_place < 2 || good_tables < 2 || len != layout.total(),
            file,
            description,
            shifts,
            tables,
        })
    }

    /// Finds all descriptions in the file, wherever they are.
    fn search(file: &mut R, len: u64) -> Vec<(u64, Description)> {
        const STEP: usize = 1 << 20;
        let mut found = Vec::new();
        let mut buf = vec![0; STEP + DESCRIPTION];
        for start in (0..len).step_by(STEP) {
            read_some(file, start as i64, &mut buf);
            let mut at = 0;
            while let Some(n) = buf[at..STEP].iter().position(|b| *b == MAGIC[0]) {
                at += n;
                if let Some(d) = Description::from_bytes(&buf[at..]) {
                    found.push((start + at as u64, d));
                }
                at += 1;
            }
        }
        found
    }

    fn is_right(&self, number: u64, piece: &[u8]) -> bool {
        let at = number as usize * SUM;
        let sum = hash(piece).to_le_bytes();
        self.tables.iter().any(|t| t[at..at + SUM] == sum)
    }

    fn read_group(&mut self, group: u64) -> Result<Group> {
        let layout = self.description.layout;
        let (first, count) = layout.group(group);
        let first_recovery = layout.first_recovery(group);
        let mut data = zeros((count + layout.recovery) * layout.piece)?;
        let (own, recovery) = data.split_at_mut(count * layout.piece);
        let start = layout.piece_start(first);
        // The end of the last piece is not in the archive.
        let stored = (layout.len - start).min(own.len() as u64) as usize;
        read_some(self.file, start as i64, &mut own[..stored]);
        let start = layout.piece_start(first_recovery);
        read_some(self.file, start as i64, recovery);

        let mut is_good = Vec::with_capacity(count + layout.recovery);
        let numbers = (first..first + count as u64).chain(first_recovery..);
        for (piece, number) in data.chunks_mut(layout.piece).zip(numbers) {
            let mut good = self.is_right(number, piece);
            for i in 1..self.shifts.len() {
                if good {
                    break;
                }
                let mut other = vec![0; layout.piece];
                let start = layout.piece_start(number) as i64 + self.shifts[i];
                read_some(self.file, start, &mut other[..layout.stored(number)]);
                if self.is_right(number, &other) {
                    piece.copy_from_slice(&other);
                    good = true;
                    self.other_damage = true;
                }
            }
            is_good.push(good);
        }
        Ok(Group { data, is_good })
    }
}

fn code_error(e: reed_solomon_simd::Error) -> Error {
    // The layout was checked, so this should not happen.
    Error::InvalidInput(format!("the recovery data does not work: {e}"))
}

/// Calls `f` with the range that each column has in a piece.
fn columns<T: Send>(
    threads: usize,
    piece: usize,
    f: impl Fn(std::ops::Range<usize>) -> Result<T> + Sync,
) -> Result<Vec<(usize, T)>> {
    let size = piece / COLUMNS;
    let starts: Vec<usize> = (0..piece).step_by(size).collect();
    parallel::map_with(threads, &starts, |s| Ok((*s, f(*s..*s + size)?)))
        .into_iter()
        .collect()
}

/// Makes the recovery pieces of a group. They come after its other pieces in `data`.
fn encode(threads: usize, layout: &Layout, data: &mut [u8]) -> Result<()> {
    let (own, recovery) = data.split_at_mut(data.len() - layout.recovery * layout.piece);
    let count = own.len() / layout.piece;
    let done = columns(threads, layout.piece, |column| {
        let mut code =
            ReedSolomonEncoder::new(count, layout.recovery, column.len()).map_err(code_error)?;
        for p in own.chunks(layout.piece) {
            code.add_original_shard(&p[column.clone()])
                .map_err(code_error)?;
        }
        let result = code.encode().map_err(code_error)?;
        Ok(result.recovery_iter().collect::<Vec<_>>().concat())
    })?;
    for (start, data) in done {
        let size = layout.piece / COLUMNS;
        for (p, part) in recovery
            .chunks_mut(layout.piece)
            .zip(data.chunks_exact(size))
        {
            p[start..start + size].copy_from_slice(part);
        }
    }
    Ok(())
}

/// Repairs all pieces of a group. There must be enough good ones.
fn repair_group(threads: usize, layout: &Layout, group: &mut Group) -> Result<()> {
    let count = group.is_good.len() - layout.recovery;
    let good = |range: std::ops::Range<usize>| group.is_good[range].iter().all(|g| *g);
    let (own_is_good, recovery_is_good) = (good(0..count), good(count..group.is_good.len()));
    if !own_is_good {
        let done = columns(threads, layout.piece, |column| {
            let mut code = ReedSolomonDecoder::new(count, layout.recovery, column.len())
                .map_err(code_error)?;
            let pieces = group.data.chunks(layout.piece).zip(&group.is_good);
            for (i, (p, _)) in pieces.enumerate().filter(|(_, (_, good))| **good) {
                let part = &p[column.clone()];
                match i.checked_sub(count) {
                    None => code.add_original_shard(i, part),
                    Some(i) => code.add_recovery_shard(i, part),
                }
                .map_err(code_error)?;
            }
            let result = code.decode().map_err(code_error)?;
            let parts = result.restored_original_iter();
            Ok(parts.map(|(i, p)| (i, p.to_vec())).collect::<Vec<_>>())
        })?;
        for (start, parts) in done {
            for (i, part) in parts {
                let at = i * layout.piece + start;
                group.data[at..at + part.len()].copy_from_slice(&part);
            }
        }
    }
    if !recovery_is_good {
        encode(threads, layout, &mut group.data)?;
    }
    Ok(())
}

fn write_at(out: &mut (impl Write + Seek), start: u64, data: &[u8]) -> Result<()> {
    out.seek(SeekFrom::Start(start))?;
    out.write_all(data)?;
    Ok(())
}

/// Writes the pieces of a group to where they belong.
fn write_group(
    out: &mut (impl Write + Seek),
    layout: &Layout,
    group: u64,
    data: &[u8],
) -> Result<()> {
    let (first, count) = layout.group(group);
    let (own, recovery) = data.split_at(count * layout.piece);
    let start = layout.piece_start(first);
    let stored = (layout.len - start).min(own.len() as u64) as usize;
    write_at(out, start, &own[..stored])?;
    let start = layout.piece_start(layout.first_recovery(group));
    write_at(out, start, recovery)
}

/// Puts the checksums of a group into the table.
fn sum_group(layout: &Layout, group: u64, data: &[u8], table: &mut [u8]) {
    let (first, count) = layout.group(group);
    let numbers = (first..first + count as u64).chain(layout.first_recovery(group)..);
    for (piece, number) in data.chunks(layout.piece).zip(numbers) {
        let at = number as usize * SUM;
        table[at..at + SUM].copy_from_slice(&hash(piece).to_le_bytes());
    }
}

fn write_tables(
    out: &mut (impl Write + Seek),
    description: &Description,
    table: &[u8],
) -> Result<()> {
    let layout = &description.layout;
    let bytes = description.to_bytes();
    write_at(out, layout.len, &bytes)?;
    for start in layout.tables() {
        write_at(out, start, table)?;
    }
    write_at(out, layout.second_description(), &bytes)?;
    out.flush()?;
    Ok(())
}

impl Recovery {
    /// Sets [`percent`](Self::percent).
    pub fn percent(mut self, percent: u32) -> Self {
        self.percent = percent;
        self
    }

    /// Sets [`threads`](Self::threads).
    pub fn threads(mut self, threads: usize) -> Self {
        self.threads = Some(threads);
        self
    }

    fn thread_count(&self) -> usize {
        self.threads
            .unwrap_or_else(|| thread::available_parallelism().map_or(1, |n| n.get()))
            .clamp(1, MAX_THREADS)
    }

    /// Adds recovery data to the end of a complete archive.
    ///
    /// This does not look for damage that the archive has already, and such damage can not be
    /// repaired later. After an error, what was written so far has to be cut off again.
    pub fn add(&self, archive: &mut (impl Read + Write + Seek)) -> Result<()> {
        let len = self.check_new(archive)?;
        self.add_with(archive, Layout::new(len, self.percent))
    }

    /// Returns the size of the archive.
    fn check_new(&self, archive: &mut (impl Read + Seek)) -> Result<u64> {
        if !(1..=100).contains(&self.percent) {
            return Err(Error::InvalidInput(
                "the size of the recovery data must be from 1 to 100 percent".into(),
            ));
        }
        if at_end(archive)?.is_some() {
            return Err(Error::InvalidInput(
                "the archive has recovery data already".into(),
            ));
        }
        let len = archive.seek(SeekFrom::End(0))?;
        archive.seek(SeekFrom::Start(0))?;
        let mut header = Vec::new();
        archive.take(HEADER as u64).read_to_end(&mut header)?;
        crate::index::check_header(&header)?;
        if len < (HEADER + FOOTER) as u64 {
            return Err(crate::error::EARLY_END);
        }
        Ok(len)
    }

    fn add_with(&self, archive: &mut (impl Read + Write + Seek), layout: Layout) -> Result<()> {
        if !layout.is_valid() {
            return Err(Error::LimitExceeded("the archive is too large"));
        }
        let mut head = [0; HEAD];
        let mut footer = [0; FOOTER];
        let in_archive = HEAD.min(layout.len as usize);
        archive.seek(SeekFrom::Start(0))?;
        archive.read_exact(&mut head[..in_archive])?;
        archive.seek(SeekFrom::Start(layout.len - FOOTER as u64))?;
        archive.read_exact(&mut footer)?;

        let mut table = zeros(layout.table_size() as usize)?;
        for g in 0..layout.groups {
            let (first, count) = layout.group(g);
            let mut data = zeros((count + layout.recovery) * layout.piece)?;
            let start = layout.piece_start(first);
            let stored = (layout.len - start).min((count * layout.piece) as u64) as usize;
            archive.seek(SeekFrom::Start(start))?;
            archive.read_exact(&mut data[..stored])?;
            encode(self.thread_count(), &layout, &mut data)?;
            sum_group(&layout, g, &data, &mut table);
            let start = layout.piece_start(layout.first_recovery(g));
            write_at(archive, start, &data[count * layout.piece..])?;
        }
        let description = Description {
            layout,
            table_hash: hash(&table),
            head,
            footer,
        };
        write_tables(archive, &description, &table)
    }

    /// Looks for damage. This does not need the password of an encrypted archive.
    ///
    /// It gives [`Error::NoRecoveryData`] if there is no recovery data, or nothing is left of it.
    pub fn check(&self, archive: &mut (impl Read + Seek)) -> Result<RecoveryReport> {
        self.run(archive, None::<&mut io::Cursor<Vec<u8>>>)
    }

    /// Writes a repaired copy of an archive to `out`, which should be empty. This does not need
    /// the password of an encrypted archive.
    ///
    /// If everything could be repaired, the copy is exactly what the archive was before the damage,
    /// with its recovery data. If not, which the report says, it has everything that could be
    /// repaired, and maybe some of the files in it can be read again.
    pub fn repair(
        &self,
        archive: &mut (impl Read + Seek),
        out: &mut (impl Write + Seek),
    ) -> Result<RecoveryReport> {
        self.run(archive, Some(out))
    }

    fn run(
        &self,
        archive: &mut (impl Read + Seek),
        mut out: Option<&mut (impl Write + Seek)>,
    ) -> Result<RecoveryReport> {
        let mut damaged = Damaged::find(archive)?;
        let layout = damaged.description.layout;
        let mut report = RecoveryReport {
            piece_size: layout.piece as u64,
            pieces: layout.all_pieces(),
            damaged: 0,
            lost: 0,
            other_damage: false,
        };
        // For what cannot be repaired, the old checksums stay, so that it does not look right.
        let mut table = damaged.tables[0].clone();
        for g in 0..layout.groups {
            let mut group = damaged.read_group(g)?;
            let bad = group.is_good.iter().filter(|g| !**g).count();
            report.damaged += bad as u64;
            let is_lost = bad > layout.recovery;
            if is_lost {
                report.lost += bad as u64;
            }
            if let Some(out) = &mut out {
                if !is_lost {
                    repair_group(self.thread_count(), &layout, &mut group)?;
                    sum_group(&layout, g, &group.data, &mut table);
                }
                write_group(*out, &layout, g, &group.data)?;
            }
        }
        report.other_damage = damaged.other_damage;
        if let Some(out) = out {
            let mut description = damaged.description;
            if report.lost > 0 {
                let in_archive = HEAD.min(layout.len as usize);
                write_at(out, 0, &description.head[..in_archive])?;
                let end = layout.len - FOOTER as u64;
                write_at(out, end, &description.footer)?;
                description.table_hash = hash(&table);
            } else if hash(&table) != description.table_hash {
                return corrupt("repairing it did not work");
            }
            write_tables(out, &description, &table)?;
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const PIECE: usize = SMALL_PIECE;

    fn noise(size: usize, mut seed: u64) -> Vec<u8> {
        let mut next = || {
            seed = seed.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(99);
            (seed >> 56) as u8
        };
        (0..size).map(|_| next()).collect()
    }

    /// Not a real archive, but the recovery data does not look at what is in it. This has groups of
    /// 20 or 19 pieces, with 4 recovery pieces each.
    fn example() -> (Vec<u8>, Layout) {
        let len = 58 * PIECE + 1234;
        let layout = Layout::with_group(len as u64, 20, PIECE, 20);
        assert_eq!((layout.groups, layout.recovery), (3, 4));
        assert_eq!([0, 1, 2].map(|g| layout.group(g).1), [20, 20, 19]);
        let mut file = Cursor::new(noise(len, 5));
        Recovery::default().add_with(&mut file, layout).unwrap();
        let file = file.into_inner();
        assert_eq!(file.len() as u64, layout.total());
        (file, layout)
    }

    fn repair(bad: &[u8]) -> Result<(RecoveryReport, Vec<u8>)> {
        let mut out = Cursor::new(Vec::new());
        let recovery = Recovery::default().threads(2);
        let report = recovery.repair(&mut Cursor::new(bad), &mut out)?;
        assert_eq!(recovery.check(&mut Cursor::new(bad)).unwrap(), report);
        Ok((report, out.into_inner()))
    }

    #[track_caller]
    fn assert_repairs(good: &[u8], bad: &[u8]) -> RecoveryReport {
        let (report, out) = repair(bad).unwrap();
        assert!(report.is_repairable() && !report.is_fine(), "{report:?}");
        assert!(out == good);
        report
    }

    #[test]
    fn layouts() {
        for percent in [1, 5, 33, 50, 51, 100] {
            for len in [56, 4096, 4097, 1 << 26, (1 << 26) + 1, 5 << 30, 1 << 45] {
                let l = Layout::new(len, percent);
                assert!(l.is_valid(), "{l:?}");
                let mut next = 0;
                let mut groups = vec![0, l.groups / 2, l.groups - 1];
                groups.dedup();
                for g in groups {
                    let (first, count) = l.group(g);
                    assert!(first >= next && is_possible(count, l.recovery));
                    next = first + count as u64;
                }
                assert_eq!(next, l.pieces());
                // Tiny archives need more, and the checksums a little.
                if len > 1 << 20 {
                    let size = (l.total() - len) as f64 * 100.0 / len as f64;
                    let percent = percent as f64;
                    assert!((percent..percent * 1.02 + 1.0).contains(&size), "{size}");
                }
            }
        }
    }

    #[test]
    fn nothing_is_damaged() {
        let (good, _) = example();
        let (report, out) = repair(&good).unwrap();
        assert!(report.is_fine() && report.is_repairable());
        assert!(out == good);
    }

    #[test]
    fn every_place_can_be_damaged() {
        let (good, _) = example();
        for at in (0..good.len())
            .step_by(997)
            .chain(good.len() - 190..good.len())
        {
            let mut bad = good.clone();
            bad[at] ^= 1;
            let report = assert_repairs(&good, &bad);
            assert!(report.damaged <= 1);
        }
    }

    #[test]
    fn as_much_as_possible() {
        let (good, layout) = example();
        // Four pieces of the first group, two and two recovery pieces of the second one, and all
        // recovery pieces of the third one.
        let numbers = [0, 7, 8, 19, 20, 39, 63, 66, 67, 68, 69, 70];
        let mut bad = good.clone();
        for n in numbers {
            let start = layout.piece_start(n) as usize;
            bad[start..start + PIECE].fill(0xAA);
        }
        assert_eq!(assert_repairs(&good, &bad).damaged, 12);

        // One more is too much, but only for its group.
        bad[3 * PIECE] ^= 1;
        let (report, out) = repair(&bad).unwrap();
        assert_eq!((report.damaged, report.lost), (13, 5));
        assert!(!report.is_repairable());
        assert!(out[..HEAD] == good[..HEAD]);
        let second = 20 * PIECE;
        assert!(out[second..layout.len as usize] == good[second..layout.len as usize]);
        // What is still damaged is still known.
        let (again, _) = repair(&out).unwrap();
        assert_eq!((again.damaged, again.lost), (5, 5));
    }

    #[test]
    fn a_run_from_the_archive_into_the_recovery_data() {
        let (good, layout) = example();
        let mut bad = good.clone();
        let start = layout.len as usize - 2 * PIECE;
        let end = layout.piece_start(layout.first_recovery(0) + 2) as usize;
        bad[start..end].fill(0);
        assert_repairs(&good, &bad);
    }

    #[test]
    fn cut_off() {
        let (good, layout) = example();
        // All recovery pieces are missing, but not the archive itself.
        let end = layout.piece_start(layout.first_recovery(0)) as usize;
        assert_repairs(&good, &good[..end]);
        assert_repairs(&good, &good[..good.len() - 1]);
        let archive = layout.len as usize;
        for end in [0, 10, archive - PIECE, archive, archive + DESCRIPTION - 1] {
            assert!(matches!(repair(&good[..end]), Err(Error::NoRecoveryData)));
        }
    }

    #[test]
    fn moved() {
        let (good, layout) = example();
        let recovery = layout.piece_start(layout.first_recovery(1)) as usize;
        for at in [3 * PIECE + 5, 30 * PIECE, recovery + 9] {
            let mut longer = good.clone();
            longer.splice(at..at, [7; 13]);
            assert_repairs(&good, &longer);
            let mut shorter = good.clone();
            shorter.drain(at..at + 13);
            assert_repairs(&good, &shorter);
        }
        let mut longer = good.clone();
        longer.extend_from_slice(b"more");
        assert_repairs(&good, &longer);
        // Added in one place and missing in another one.
        let mut both = good.clone();
        both.splice(5 * PIECE..5 * PIECE, [7; 13]);
        both.drain(recovery..recovery + 13);
        assert_repairs(&good, &both);
    }

    #[test]
    fn damaged_checksums() {
        let (good, layout) = example();
        let size = layout.table_size() as usize;
        let half = size / SUM / 2 * SUM;
        // Each table has some that the other one does not have.
        let mut bad = good.clone();
        for (start, from) in layout.tables().into_iter().zip([0, half]) {
            bad[start as usize + from..][..half].fill(0);
        }
        assert_eq!(assert_repairs(&good, &bad).damaged, 0);
        // Those that are missing in both count as damaged pieces.
        let mut bad = good.clone();
        for start in layout.tables() {
            bad[start as usize..][..3 * SUM].fill(1);
        }
        assert_eq!(assert_repairs(&good, &bad).damaged, 3);
    }

    #[test]
    fn an_archive_in_an_archive() {
        let (inner, _) = example();
        let mut outer = noise(5000, 8);
        outer.extend_from_slice(&inner);
        outer.extend_from_slice(&noise(700, 9));
        // Without recovery data of its own, it must not turn into the inner one.
        assert!(matches!(repair(&outer), Err(Error::NoRecoveryData)));
        let mut file = Cursor::new(outer);
        let layout = Layout::new(file.get_ref().len() as u64, 5);
        Recovery::default().add_with(&mut file, layout).unwrap();
        let outer = file.into_inner();
        let mut bad = outer.clone();
        bad[9000] ^= 1;
        assert_repairs(&outer, &bad);
        *bad.last_mut().unwrap() ^= 1;
        assert_repairs(&outer, &bad);
    }

    /// Some of it cannot be read at all, as on a disk with bad sectors.
    #[test]
    fn unreadable() {
        struct Disk(Cursor<Vec<u8>>, std::ops::Range<u64>);
        impl Read for Disk {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let start = self.0.position();
                if start < self.1.end && start + buf.len() as u64 > self.1.start {
                    return Err(io::Error::other("bad sector"));
                }
                self.0.read(buf)
            }
        }
        impl Seek for Disk {
            fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
                self.0.seek(to)
            }
        }
        let (good, _) = example();
        let start = 5 * PIECE as u64;
        let mut disk = Disk(Cursor::new(good.clone()), start..start + 600);
        let mut out = Cursor::new(Vec::new());
        let report = Recovery::default().repair(&mut disk, &mut out).unwrap();
        assert_eq!((report.damaged, report.lost), (1, 0));
        assert!(out.into_inner() == good);
    }

    /// A later version of the format can have the same recovery data. That is no damage.
    #[test]
    fn an_archive_that_is_too_new() {
        let mut archive = crate::index::header(false).to_vec();
        archive[8] = 99;
        archive.extend_from_slice(&noise(30_000, 6));
        let layout = Layout::new(archive.len() as u64, 5);
        let mut file = Cursor::new(archive);
        Recovery::default().add_with(&mut file, layout).unwrap();
        let open = |data: &[u8]| {
            let limits = crate::Limits::default();
            crate::Archive::from_reader(Cursor::new(data.to_vec()), limits)
                .err()
                .unwrap()
        };
        let mut data = file.into_inner();
        assert!(open(&data).is_too_new());
        // Its recovery data says that only the version is damaged.
        data[8] = 98;
        assert!(matches!(open(&data), Error::Corrupt(_)));
    }

    #[test]
    fn descriptions_are_checked() {
        let (good, layout) = example();
        let bytes = &good[layout.len as usize..][..DESCRIPTION];
        let description = Description::from_bytes(bytes).unwrap();
        assert_eq!(description.to_bytes(), bytes);
        for i in 0..DESCRIPTION {
            let mut bad = bytes.to_vec();
            bad[i] ^= 4;
            assert_eq!(Description::from_bytes(&bad), None);
        }
        // With the right checksum, but impossible settings.
        for i in 8..32 {
            for b in [0, 1, 0x7F, 0xFF] {
                let mut bad = bytes.to_vec();
                bad[i] = b;
                let sum = hash(&bad[..DESCRIPTION - SUM]);
                bad[DESCRIPTION - SUM..].copy_from_slice(&sum.to_le_bytes());
                let mut file = good.clone();
                let end = file.len() - DESCRIPTION;
                file[end..].copy_from_slice(&bad);
                file[layout.len as usize..][..DESCRIPTION].copy_from_slice(&bad);
                // Whatever this gives, it must not panic.
                let _ = at_end(&mut Cursor::new(&file));
                let _ = repair(&file);
            }
        }
    }
}
