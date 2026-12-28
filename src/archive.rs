use crate::codec::{self, Method};
use crate::crypt::{self, Cipher, LOCK, Password, TAG, Use};
use crate::entry::Entry;
use crate::error::{Error, Result, corrupt};
use crate::hash::hash;
use crate::helpers::{Helpers, Running};
use crate::index::{self, Block, FOOTER, Footer, HEADER, Packing};
use crate::recovery;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

trait ReadSeek: Read + Seek + Send {}
impl<T: Read + Seek + Send> ReadSeek for T {}

/// Limits for unpacking, which protect against archives that were made to use up all memory or
/// all space on the disk.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// How much one pass over an archive may unpack in total, in bytes. This includes data that
    /// has to be unpacked only to get to what is behind it, and each copy of a file. There is no
    /// such limit by default.
    pub max_size: Option<u64>,
    /// How many times larger than the archive the unpacked data may be. This only counts from
    /// [`free_size`](Self::free_size) on. The default is 2000.
    pub max_ratio: Option<u64>,
    /// How much can always be unpacked, whatever the ratio is. The default is 1 GiB.
    pub free_size: u64,
    /// How much memory may be used. The default is 4 GiB. With more memory, more blocks can be
    /// unpacked at the same time.
    pub max_memory: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_size: None,
            max_ratio: Some(2000),
            free_size: 1 << 30,
            max_memory: 1 << 32,
        }
    }
}

impl Limits {
    /// Does not limit how much is unpacked, but still how much memory is used. This is for
    /// archives that are your own.
    pub fn trusted() -> Self {
        Limits {
            max_size: None,
            max_ratio: None,
            ..Limits::default()
        }
    }

    fn budget(&self, packed: u64) -> u64 {
        let by_ratio = match self.max_ratio {
            Some(r) => packed.saturating_mul(r).max(self.free_size),
            None => u64::MAX,
        };
        by_ratio.min(self.max_size.unwrap_or(u64::MAX))
    }
}

/// How many blocks can wait until they are needed, and how much data, if more would be unpacked than
/// there are processors.
const MAX_WAITING: usize = 64;
const MAX_WAITING_SIZE: u64 = 1 << 26;

/// A block, and where it is.
struct Place {
    block: Block,
    packed_start: u64,
    /// Where its data starts in the data of all files.
    start: u64,
}

struct Shared {
    file: Mutex<Box<dyn ReadSeek>>,
    len: u64,
    /// The size of the archive without its recovery data.
    own_len: u64,
    limits: Limits,
    threads: usize,
    /// The processors that blocks do not use.
    helpers: Helpers,
    cipher: Option<Cipher>,
    blocks: Vec<Place>,
    entries: Vec<Entry>,
    /// Where the data of each entry starts in the data of all files.
    starts: Vec<u64>,
}

impl Shared {
    fn file(&self) -> MutexGuard<'_, Box<dyn ReadSeek>> {
        // If another thread panicked while it had the file, only its position may be wrong.
        self.file.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// An archive that can be read.
///
/// Only its list of entries is in memory, so it can be of any size. To read a single file, only
/// the blocks that it is in have to be unpacked.
pub struct Archive {
    shared: Arc<Shared>,
}

/// Reads `n` bytes. Memory is only used for bytes that are there.
fn read_vec(from: &mut dyn ReadSeek, start: u64, n: u64) -> Result<Vec<u8>> {
    from.seek(SeekFrom::Start(start))?;
    let mut v = Vec::new();
    from.take(n).read_to_end(&mut v)?;
    if v.len() as u64 == n {
        Ok(v)
    } else {
        Err(crate::error::EARLY_END)
    }
}

/// Gives an error if the archive is too new, and not if only its version is damaged. Everything
/// else is checked later.
fn check_version(reader: &mut dyn ReadSeek, len: u64) -> Result<()> {
    let head = read_vec(reader, 0, len.min((HEADER + LOCK) as u64))?;
    let Err(e @ Error::Version(_)) = index::check_header(&head) else {
        return Ok(());
    };
    // Recovery data of a later version may look different, so errors in it mean nothing here.
    let recovery = recovery::at_end(reader).ok().flatten();
    if recovery
        .as_ref()
        .is_some_and(|r| !r.has_head(&head[..HEADER]))
    {
        return corrupt("its start is damaged");
    }
    let end = recovery.map_or(len, |r| r.archive_len());
    if let Some(start) = end.checked_sub(FOOTER as u64) {
        let footer = read_vec(reader, start, FOOTER as u64)?;
        if let Some(footer) = footer.first_chunk()
            && index::has_damaged_version(&head, footer)
        {
            return corrupt("its start is damaged");
        }
    }
    Err(e)
}

fn unpack(
    method: Method,
    packed: Vec<u8>,
    size: u64,
    block: Option<&Block>,
    sum: u64,
    helpers: &Helpers,
) -> Result<Vec<u8>> {
    let mut data = codec::unpack(method, packed, size as usize, helpers)?;
    for p in block.map(|b| &b.parts[..]).unwrap_or_default() {
        p.filter.undo(&mut data[p.start..p.end]);
    }
    if hash(&data) != sum {
        return Err(Error::Checksum);
    }
    Ok(data)
}

impl Archive {
    /// Opens an archive in a file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, Limits::default())
    }

    /// Opens an archive in a file, with other limits than the default ones.
    pub fn open_with(path: impl AsRef<Path>, limits: Limits) -> Result<Self> {
        Self::from_reader(File::open(path)?, limits)
    }

    /// Opens an archive that may be encrypted. If it is not, the password is not used, and
    /// [`is_encrypted`](Self::is_encrypted) returns false.
    ///
    /// The other functions give [`Error::PasswordNeeded`] for encrypted archives.
    ///
    /// ```no_run
    /// # fn main() -> taf_tracer::Result<()> {
    /// use taf_tracer::{Archive, Limits, Password};
    ///
    /// let password = Password::from("a long sentence that only I know");
    /// let archive = Archive::open_with_password("album.taf", &password, Limits::default())?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn open_with_password(
        path: impl AsRef<Path>,
        password: &Password,
        limits: Limits,
    ) -> Result<Self> {
        Self::from_reader_with_password(File::open(path)?, password, limits)
    }

    /// Opens an archive from anything that can be read, such as an [`io::Cursor`]. The archive
    /// must be all there is, wherever the position of the reader is.
    pub fn from_reader(reader: impl Read + Seek + Send + 'static, limits: Limits) -> Result<Self> {
        Self::new(reader, None, limits)
    }

    /// Like [`from_reader`](Self::from_reader), but for an archive that may be encrypted.
    pub fn from_reader_with_password(
        reader: impl Read + Seek + Send + 'static,
        password: &Password,
        limits: Limits,
    ) -> Result<Self> {
        Self::new(reader, Some(password), limits)
    }

    fn new(
        mut reader: impl Read + Seek + Send + 'static,
        password: Option<&Password>,
        limits: Limits,
    ) -> Result<Self> {
        let file_len = reader.seek(SeekFrom::End(0))?;
        // This comes first, because only the start of an archive is the same in all versions.
        check_version(&mut reader, file_len)?;
        let recovery = recovery::at_end(&mut reader)?;
        let len = recovery.as_ref().map_or(file_len, |r| r.archive_len());
        let header = read_vec(&mut reader, 0, len.min(HEADER as u64))?;
        if recovery.is_some_and(|r| !r.has_head(&header)) {
            return corrupt("its start is damaged");
        }
        let is_encrypted = index::check_header(&header)?;
        let head_len = (HEADER + if is_encrypted { LOCK } else { 0 }) as u64;
        let end = len
            .checked_sub(FOOTER as u64)
            .filter(|e| *e >= head_len)
            .ok_or(crate::error::EARLY_END)?;
        let head = read_vec(&mut reader, 0, head_len)?;
        let footer = read_vec(&mut reader, end, FOOTER as u64)?;
        let footer = footer.first_chunk().ok_or(crate::error::EARLY_END)?;
        let footer = Footer::from_bytes(&head, is_encrypted, footer)?;
        if footer.start.checked_add(footer.packed) != Some(end) {
            return corrupt("the index is not where it should be");
        }
        // This comes after the checksum of the footer, so that damage does not look like a wrong
        // password.
        let mut cipher = None;
        if is_encrypted {
            let password = password.ok_or(Error::PasswordNeeded)?;
            let (header, lock) = head.split_at(HEADER);
            let lock = lock.first_chunk().ok_or(crate::error::EARLY_END)?;
            cipher = Some(crypt::unlock(header, lock, password, limits.max_memory)?);
        }
        let mut packed = read_vec(&mut reader, footer.start, footer.packed)?;
        let packing = match (&cipher, footer.packing) {
            (None, Some(p)) => p,
            (Some(c), _) => {
                c.open(Use::Index, &mut packed)?;
                let start = packed.first_chunk().ok_or(crate::error::EARLY_END)?;
                let packing = Packing::from_bytes(start)?;
                packed.drain(..Packing::BYTES);
                packing
            }
            (None, None) => return corrupt("the index is missing"),
        };
        if packing.size > limits.max_memory.min(limits.budget(len)).min(1 << 31) {
            return Err(Error::LimitExceeded("the index is too large"));
        }
        let data = unpack(
            packing.method,
            packed,
            packing.size,
            None,
            packing.hash,
            &Helpers::default(),
        )?;
        let (blocks, entries) = index::read(&data, limits.max_memory)?;

        let tag = if is_encrypted { TAG as u64 } else { 0 };
        let mut packed_start = head_len;
        let mut start = 0u64;
        let blocks: Vec<_> = blocks
            .into_iter()
            .map(|block| {
                let place = Place {
                    packed_start,
                    start,
                    block,
                };
                packed_start = packed_start
                    .saturating_add(place.block.packed)
                    .saturating_add(tag);
                start = start.saturating_add(place.block.size);
                place
            })
            .collect();
        if packed_start != footer.start {
            return corrupt("the blocks have the wrong sizes");
        }
        let mut total = 0u64;
        let mut last = 0;
        let starts = entries
            .iter()
            .map(|e| {
                if !e.is_copy {
                    last = total;
                    total = total.saturating_add(e.size);
                }
                last
            })
            .collect();
        if total != start {
            return corrupt("the files do not have the same size as the blocks");
        }
        let threads = thread::available_parallelism().map_or(1, |n| n.get());
        Ok(Archive {
            shared: Arc::new(Shared {
                helpers: Helpers::new(threads),
                file: Mutex::new(Box::new(reader)),
                len: file_len,
                own_len: len,
                limits,
                cipher,
                threads,
                blocks,
                entries,
                starts,
            }),
        })
    }

    /// Sets how many blocks are unpacked at the same time, if there is enough memory. The default
    /// is the number of processors. This does nothing while a [`Walk`] is in use.
    pub fn set_threads(&mut self, threads: usize) {
        if let Some(s) = Arc::get_mut(&mut self.shared) {
            s.threads = threads.max(1);
            s.helpers = Helpers::new(s.threads);
        }
    }

    /// All entries, in the order that they have in the archive.
    pub fn entries(&self) -> &[Entry] {
        &self.shared.entries
    }

    /// Whether the archive has a password.
    pub fn is_encrypted(&self) -> bool {
        self.shared.cipher.is_some()
    }

    /// Whether the archive has recovery data. [`Recovery`](crate::Recovery) checks and uses it.
    pub fn has_recovery(&self) -> bool {
        self.recovery_size() > 0
    }

    /// How much of [`packed_size`](Self::packed_size) is recovery data.
    pub fn recovery_size(&self) -> u64 {
        self.shared.len - self.shared.own_len
    }

    /// The size of the archive itself, in bytes. This includes its recovery data.
    pub fn packed_size(&self) -> u64 {
        self.shared.len
    }

    /// Goes over all entries and their data. This is the fastest way to read more than one entry.
    pub fn walk(&self) -> Walk {
        Walk {
            budget: self.shared.limits.budget(self.shared.own_len),
            shared: self.shared.clone(),
            next: 0,
            pos: 0,
            end: 0,
            current: None,
            is_free: false,
            ahead: VecDeque::new(),
            is_single: false,
            running: Arc::default(),
        }
    }

    /// Reads the data of the entry with this number, counted from 0.
    ///
    /// Only the blocks with this entry are unpacked. Several threads can do this at the same time,
    /// which is the fastest way to read some files out of many.
    pub fn read_entry(&self, index: usize) -> Result<Walk> {
        if index >= self.shared.entries.len() {
            return Err(Error::InvalidInput(format!(
                "the archive has no entry {index}"
            )));
        }
        let mut walk = self.walk();
        walk.next = index;
        walk.next_entry();
        walk.is_single = true;
        Ok(walk)
    }
}

type Data = Result<Vec<u8>>;

/// A block that was read, and only has to be unpacked. This can happen in any thread.
type Job = Box<dyn FnOnce() -> Data + Send>;

/// Goes over the entries of an archive. This implements [`Read`] for the data of the current
/// entry. Data that is not read is skipped, and if possible not even unpacked.
///
/// All data was checked with its checksum before it comes out of here.
///
/// ```no_run
/// # fn main() -> taf_tracer::Result<()> {
/// let archive = taf_tracer::Archive::open("album.taf")?;
/// let mut walk = archive.walk();
/// while let Some(entry) = walk.next_entry() {
///     if entry.path.ends_with(".txt") {
///         std::io::copy(&mut walk, &mut std::io::stdout())?;
///     }
/// }
/// # Ok(())
/// # }
/// ```
pub struct Walk {
    shared: Arc<Shared>,
    /// The number of the next entry.
    next: usize,
    /// The part of the data of all files that belongs to the current entry, and was not read.
    pos: u64,
    end: u64,
    current: Option<(usize, Vec<u8>)>,
    /// Whether the current entry is a copy that uses a block which was unpacked for the entry
    /// before it. Without a limit on this, a small archive could have endless copies.
    is_free: bool,
    /// Blocks that are being unpacked because they will be needed soon.
    ahead: VecDeque<(usize, JoinHandle<Data>)>,
    running: Arc<Running>,
    /// Whether the current entry is most likely the only one that is needed.
    is_single: bool,
    /// How much may still be unpacked.
    budget: u64,
}

impl Walk {
    /// Goes to the next entry, whether or not the data of the current one was read. Returns None
    /// after the last one.
    pub fn next_entry(&mut self) -> Option<&Entry> {
        let e = self.shared.entries.get(self.next);
        self.pos = self.end;
        self.is_single = false;
        if let Some(e) = e {
            self.pos = self.shared.starts[self.next];
            self.end = self.pos + e.size;
            self.is_free = e.is_copy;
            self.next += 1;
        }
        e
    }

    /// Whether the entry after the current one is a copy of it.
    pub(crate) fn has_copy(&self) -> bool {
        self.shared
            .entries
            .get(self.next)
            .is_some_and(|e| e.is_copy)
    }

    /// Counts data that is used once more without unpacking it again.
    pub(crate) fn use_again(&mut self, size: u64) -> Result<()> {
        self.budget = self
            .budget
            .checked_sub(size)
            .ok_or(Error::LimitExceeded("the archive unpacks to too much data"))?;
        Ok(())
    }

    /// The current entry.
    pub fn entry(&self) -> Option<&Entry> {
        self.shared.entries.get(self.next.checked_sub(1)?)
    }

    /// Reads a block. The result unpacks it, when fewer than `width` others are running.
    fn read_block(&mut self, index: usize, width: usize) -> Result<Job> {
        self.use_again(self.shared.blocks[index].block.size)?;
        let place = &self.shared.blocks[index];
        let tag = if self.shared.cipher.is_some() { TAG } else { 0 };
        let mut packed = read_vec(
            &mut *self.shared.file(),
            place.packed_start,
            place.block.packed + tag as u64,
        )?;
        let shared = self.shared.clone();
        let running = self.running.clone();
        Ok(Box::new(move || {
            let _run = Running::wait_to_start(&running, width);
            let _processor = shared.helpers.take_always();
            let b = &shared.blocks[index].block;
            if let Some(c) = &shared.cipher {
                c.open(Use::Block(index as u64), &mut packed)?;
            }
            unpack(b.method, packed, b.size, Some(b), b.hash, &shared.helpers)
        }))
    }

    /// Starts to unpack a block in another thread.
    fn start(&mut self, index: usize, width: usize) -> Result<()> {
        let job = self.read_block(index, width)?;
        self.ahead
            .push_back((index, thread::Builder::new().spawn(job)?));
        Ok(())
    }

    /// How many blocks like this one to unpack at the same time.
    fn width(&self, index: usize) -> usize {
        let b = &self.shared.blocks[index].block;
        let memory = b.size + b.packed + b.method.unpack_memory(b.size);
        let most = self.shared.limits.max_memory / memory;
        self.shared
            .threads
            .min(usize::try_from(most).unwrap_or(usize::MAX))
    }

    /// Makes a block the current one.
    fn load(&mut self, index: usize) -> Result<()> {
        let place = &self.shared.blocks[index];
        let width = self.width(index);
        if width == 0 {
            return Err(Error::LimitExceeded("the archive needs too much memory"));
        }
        // If the last block was needed too, then most likely all of them are. Otherwise only
        // unpack what the current entry needs for sure.
        let goes_on = !self.is_single
            && match &self.current {
                Some((last, _)) => last + 1 == index,
                None => index == 0 && self.next == 1,
            };
        // One block that takes long must not keep the others from being unpacked, so there can be
        // more of them if they are small and there is enough memory.
        let may_wait = |last: usize, size: u64| {
            width == self.shared.threads && last < index + MAX_WAITING && size <= MAX_WAITING_SIZE
        };
        let mut size = place.block.size;
        let mut last = index;
        while last + 1 < self.shared.blocks.len()
            && (last + 1 < index + width
                || may_wait(last + 1, size + self.shared.blocks[last + 1].block.size))
            && (goes_on || self.shared.blocks[last + 1].start < self.end)
        {
            last += 1;
            size += self.shared.blocks[last].block.size;
        }
        debug_assert!(place.start <= self.pos);
        self.current = None;
        while self.ahead.front().is_some_and(|(i, _)| *i != index) {
            self.ahead.pop_front();
        }
        // Starting a thread takes longer than unpacking a small block.
        if last == index && self.ahead.is_empty() {
            let data = self.read_block(index, width)?()?;
            self.current = Some((index, data));
            return Ok(());
        }
        let first = self.ahead.back().map_or(index, |(i, _)| i + 1);
        for i in first..=last {
            match self.start(i, width) {
                Ok(()) => {}
                Err(e) if i == index => return Err(e),
                // This will be reported if the block is really needed.
                Err(_) => break,
            }
        }
        let Some((_, job)) = self.ahead.pop_front() else {
            return corrupt("a block is missing");
        };
        let data = job
            .join()
            .unwrap_or_else(|p| std::panic::resume_unwind(p))?;
        self.current = Some((index, data));
        Ok(())
    }

    /// The rest of the current entry, as far as it is in one block. It is empty at the end.
    fn available(&mut self) -> Result<&[u8]> {
        if self.pos == self.end {
            return Ok(&[]);
        }
        let blocks = &self.shared.blocks;
        let is_in = |i: usize| {
            let b = &blocks[i];
            (b.start..b.start + b.block.size).contains(&self.pos)
        };
        if !self.current.as_ref().is_some_and(|(i, _)| is_in(*i)) {
            let index = blocks.partition_point(|b| b.start <= self.pos) - 1;
            self.load(index)?;
            self.is_free = false;
        }
        if self.is_free {
            self.use_again(self.end - self.pos)?;
            self.is_free = false;
        }
        let Some((index, data)) = &self.current else {
            return Ok(&[]);
        };
        let start = self.shared.blocks[*index].start;
        let end = (self.end - start).min(data.len() as u64) as usize;
        Ok(&data[(self.pos - start) as usize..end])
    }
}

impl Read for Walk {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let data = self.available()?;
        let n = data.len().min(out.len());
        out[..n].copy_from_slice(&data[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}
