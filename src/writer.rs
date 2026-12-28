use crate::codec::{self, Effort, MAX_JPEG};
use crate::crypt::{self, Cipher, Cost, LOCK, Password, Use};
use crate::entry::{Entry, EntryKind};
use crate::error::{Error, Result};
use crate::filter::{Filter, Section};
use crate::hash::hash;
use crate::helpers::{Helpers, Running};
use crate::index::{self, Block, Footer, HEADER, MAX_BLOCK, Packing, Part};
use crate::kind::Kind;
use std::collections::{HashSet, VecDeque};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::SystemTime;

/// How much time to spend on making an archive smaller.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Profile {
    /// Do not pack the data at all. This is best for files that are packed already, such as
    /// videos.
    Stored,
    /// As fast as possible. This is for moving many files from one place to another, where one
    /// packed file is faster than all of them.
    Fastest,
    /// Fast, but smaller than `Fastest`, and just as fast to unpack.
    Fast,
    /// For games and other programs that read single files all the time. It packs like `Fast`,
    /// but each file on its own and in small blocks, so that nothing else has to be unpacked to
    /// read it. [`Archive::read_entry`](crate::Archive::read_entry) does that.
    Game,
    /// Good for most files.
    #[default]
    Normal,
    /// Smaller than `Normal`, for more time and memory. It is as fast to unpack.
    Small,
    /// As small as possible, with experimental methods. It is very slow, and just as slow to
    /// unpack.
    Smallest,
}

impl Profile {
    fn effort(self) -> Effort {
        match self {
            Profile::Stored => Effort::Stored,
            Profile::Fastest => Effort::FASTEST,
            Profile::Fast | Profile::Game => Effort::FAST,
            Profile::Normal => Effort::NORMAL,
            Profile::Small => Effort::SMALL,
            Profile::Smallest => Effort::Mix,
        }
    }

    fn block_size(self) -> u64 {
        match self {
            Profile::Stored | Profile::Fastest => 1 << 22,
            Profile::Fast => 1 << 23,
            Profile::Game => 1 << 18,
            Profile::Normal => 1 << 24,
            Profile::Small | Profile::Smallest => 1 << 26,
        }
    }
}

/// Settings for an [`ArchiveWriter`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct WriteOptions {
    /// How to pack the data.
    pub profile: Profile,
    /// How many processors to use. The default is all of them. The archive is the same with any
    /// number.
    pub threads: Option<usize>,
    /// How much data to pack together. The default depends on the profile, from 4 MiB to 64 MiB,
    /// or 256 KiB for [`Game`](Profile::Game).
    ///
    /// Larger blocks make the archive smaller, but use more memory, and it takes longer to read
    /// a single file.
    pub block_size: Option<u64>,
    /// How much memory to use, if one block does not need more. This can mean that fewer blocks
    /// are packed at the same time. The default is 4 GiB.
    pub max_memory: Option<u64>,
    /// Packs JPEG pictures like all other files. Otherwise, all profiles from
    /// [`Normal`](Profile::Normal) on make them about a fifth smaller, in a way that brings back
    /// exactly the same file. Pictures from 64 MiB on are always packed like other files.
    pub keep_jpeg: bool,
    /// Encrypts the archive, if there is a password. This includes the names of the files, but
    /// not the size of the archive.
    ///
    /// Without the password, nobody can open the archive, and there is no way around that.
    /// Making it takes a moment, and 256 MiB of memory whatever `max_memory` is.
    pub password: Option<Password>,
}

impl WriteOptions {
    /// Sets [`profile`](Self::profile).
    pub fn profile(mut self, profile: Profile) -> Self {
        self.profile = profile;
        self
    }

    /// Sets [`keep_jpeg`](Self::keep_jpeg).
    pub fn keep_jpeg(mut self, yes: bool) -> Self {
        self.keep_jpeg = yes;
        self
    }

    /// Sets [`threads`](Self::threads).
    pub fn threads(mut self, threads: usize) -> Self {
        self.threads = Some(threads);
        self
    }

    /// Sets [`block_size`](Self::block_size).
    pub fn block_size(mut self, size: u64) -> Self {
        self.block_size = Some(size);
        self
    }

    /// Sets [`max_memory`](Self::max_memory).
    pub fn max_memory(mut self, size: u64) -> Self {
        self.max_memory = Some(size);
        self
    }

    /// Sets [`password`](Self::password).
    pub fn password(mut self, password: impl Into<Password>) -> Self {
        self.password = Some(password.into());
        self
    }
}

/// Details of an entry of an [`ArchiveWriter`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileOptions {
    /// When the file was modified.
    pub modified: Option<SystemTime>,
    /// When the file was made.
    pub created: Option<SystemTime>,
    /// The permissions as in Unix, with the bits `0o7777`.
    pub mode: Option<u32>,
    /// Whether Windows should hide it.
    pub hidden: bool,
    /// Whether Windows should protect it from changes.
    pub read_only: bool,
}

impl FileOptions {
    /// Sets [`modified`](Self::modified).
    pub fn modified(mut self, time: SystemTime) -> Self {
        self.modified = Some(time);
        self
    }

    /// Sets [`created`](Self::created).
    pub fn created(mut self, time: SystemTime) -> Self {
        self.created = Some(time);
        self
    }

    /// Sets [`mode`](Self::mode).
    pub fn mode(mut self, mode: u32) -> Self {
        self.mode = Some(mode);
        self
    }

    /// Sets [`hidden`](Self::hidden).
    pub fn hidden(mut self, yes: bool) -> Self {
        self.hidden = yes;
        self
    }

    /// Sets [`read_only`](Self::read_only).
    pub fn read_only(mut self, yes: bool) -> Self {
        self.read_only = yes;
        self
    }
}

/// A block, and its data as it will be in the archive.
type Packed = Result<(Block, Vec<u8>)>;

/// Writes an archive.
///
/// ```no_run
/// use std::io::Write;
/// use taf_tracer::{ArchiveWriter, FileOptions, Profile, WriteOptions};
///
/// # fn main() -> taf_tracer::Result<()> {
/// let options = WriteOptions::default().profile(Profile::Small);
/// let mut archive = ArchiveWriter::create("album.taf", &options)?;
/// let details = FileOptions::default();
/// archive.add_file("Moonforge/notes.txt", &details, &b"Remaster this one"[..])?;
///
/// // Or piece by piece:
/// archive.start_file("Moonforge/log.txt", &details)?;
/// writeln!(archive, "started")?;
/// writeln!(archive, "done")?;
///
/// // Or everything in a folder:
/// archive.add_tree("Calypso", "Calypso")?;
///
/// archive.finish()?;
/// # Ok(())
/// # }
/// ```
///
/// Files are packed together with those before them, except with [`Profile::Game`]. So the archive
/// is smaller if similar files are next to each other. [`add_tree`](Self::add_tree) sorts them by
/// itself. It also stores files with the same data only once, however far they are from each other.
///
/// Without [`finish`](Self::finish), the archive has no list of its entries, and cannot be read.
pub struct ArchiveWriter<W: Write> {
    out: W,
    profile: Profile,
    block_size: usize,
    threads: usize,
    /// Data that is not in a full block yet.
    data: Vec<u8>,
    parts: Vec<Part>,
    /// Where the data of the current file starts in `data`.
    file_start: usize,
    /// How much of the current file is in earlier blocks, and its filters if there is any.
    file_pos: u64,
    file_filters: Option<Vec<Section>>,
    is_in_file: bool,
    /// The kind of the current file, when it is known.
    kind: Option<Kind>,
    keep_jpeg: bool,
    /// The processors that blocks do not use.
    helpers: Helpers,
    /// Blocks that are being packed or wait to be written, in their order, with their sizes.
    jobs: VecDeque<(usize, JoinHandle<Packed>)>,
    running: Arc<Running>,
    blocks: Vec<Block>,
    /// How many blocks there are, with those that are still being packed.
    block_count: u64,
    cipher: Option<Arc<Cipher>>,
    /// The header, and the lock if there is a password.
    head: Vec<u8>,
    entries: Vec<Entry>,
    /// The numbers of entries that are copies, and of the files with their data.
    copies: Vec<(usize, usize)>,
    paths: HashSet<String>,
    /// How much was written.
    pos: u64,
    /// Whether an error left something incomplete behind.
    is_broken: bool,
}

impl ArchiveWriter<File> {
    /// Makes a file for the archive. If there is a file with this name, it is replaced.
    pub fn create(path: impl AsRef<Path>, options: &WriteOptions) -> Result<Self> {
        Self::new(File::create(path)?, options)
    }
}

impl<W: Write> ArchiveWriter<W> {
    /// Writes an archive to `out`. This never goes back, so `out` can also be a connection to
    /// another program or computer.
    pub fn new(out: W, options: &WriteOptions) -> Result<Self> {
        Self::with_cost(out, options, Cost::DEFAULT)
    }

    pub(crate) fn with_cost(mut out: W, options: &WriteOptions, cost: Cost) -> Result<Self> {
        let block_size = options.block_size.unwrap_or(options.profile.block_size());
        if !(1 << 16..=MAX_BLOCK).contains(&block_size) {
            return Err(Error::InvalidInput(
                "the size of a block must be from 64 KiB to 1 GiB".into(),
            ));
        }
        let memory = options.profile.effort().memory(block_size);
        let most = options.max_memory.unwrap_or(1 << 32) / memory;
        let threads = options
            .threads
            .unwrap_or_else(|| thread::available_parallelism().map_or(1, |n| n.get()));
        let mut head = Vec::with_capacity(HEADER + LOCK);
        head.extend_from_slice(&index::header(options.password.is_some()));
        let mut cipher = None;
        if let Some(password) = &options.password {
            let (lock, c) = crypt::lock(&head, password, cost)?;
            head.extend_from_slice(&lock);
            cipher = Some(Arc::new(c));
        }
        out.write_all(&head)?;
        Ok(ArchiveWriter {
            out,
            profile: options.profile,
            block_size: block_size as usize,
            threads: threads.min(most as usize).max(1),
            helpers: Helpers::new(threads),
            data: Vec::new(),
            parts: Vec::new(),
            file_start: 0,
            file_pos: 0,
            file_filters: None,
            is_in_file: false,
            kind: None,
            keep_jpeg: options.keep_jpeg,
            jobs: VecDeque::new(),
            running: Arc::default(),
            blocks: Vec::new(),
            entries: Vec::new(),
            copies: Vec::new(),
            paths: HashSet::new(),
            pos: head.len() as u64,
            block_count: 0,
            cipher,
            head,
            is_broken: false,
        })
    }

    /// Adds a file with all data that `data` gives. Returns the size of the data.
    pub fn add_file(&mut self, path: &str, options: &FileOptions, data: impl Read) -> Result<u64> {
        self.add_file_with(path, options, data, |_| {})
    }

    /// Adds a file, and also gives all of its data to `see`.
    pub(crate) fn add_file_with(
        &mut self,
        path: &str,
        options: &FileOptions,
        mut data: impl Read,
        mut see: impl FnMut(&[u8]),
    ) -> Result<u64> {
        self.start_file(path, options)?;
        let mut buf = vec![0; 1 << 17];
        let mut size = 0;
        loop {
            match data.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    see(&buf[..n]);
                    self.write_data(&buf[..n])?;
                    size += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    // A part of the file must not look as if it was all of it.
                    self.is_broken = true;
                    return Err(e.into());
                }
            }
        }
        self.end_file()?;
        Ok(size)
    }

    /// Starts a file. Its data is what is written to this `ArchiveWriter` until the next entry.
    pub fn start_file(&mut self, path: &str, options: &FileOptions) -> Result<()> {
        self.begin(path, EntryKind::File, options)?;
        self.file_start = self.data.len();
        self.is_in_file = true;
        // The other profiles are too fast for this to be worth it.
        self.kind = match self.profile {
            Profile::Stored | Profile::Fastest | Profile::Fast | Profile::Game => Some(Kind::Mixed),
            Profile::Normal | Profile::Small | Profile::Smallest => None,
        };
        Ok(())
    }

    /// The number of the entry that was added last.
    pub(crate) fn last_entry(&self) -> usize {
        self.entries.len() - 1
    }

    /// Adds a file with exactly the data of the file with this number, which is not a copy itself.
    pub(crate) fn add_copy(
        &mut self,
        path: &str,
        options: &FileOptions,
        original: usize,
    ) -> Result<u64> {
        self.begin(path, EntryKind::File, options)?;
        let copy = self.last_entry();
        self.entries[copy].is_copy = true;
        let size = self.entries[original].size;
        self.entries[copy].size = size;
        self.copies.push((copy, original));
        Ok(size)
    }

    /// Adds a folder. This is only necessary for folders that are empty, or to keep their details.
    pub fn add_directory(&mut self, path: &str, options: &FileOptions) -> Result<()> {
        let path = path.strip_suffix('/').unwrap_or(path);
        self.begin(path, EntryKind::Directory, options)
    }

    /// Adds a link. The target is relative to the folder of the link.
    pub fn add_symlink(&mut self, path: &str, target: &str, options: &FileOptions) -> Result<()> {
        self.begin(path, EntryKind::Symlink, options)?;
        if let Some(e) = self.entries.last_mut() {
            e.link_target = Some(target.to_owned());
        }
        Ok(())
    }

    fn check(&self) -> Result<()> {
        if self.is_broken {
            return Err(Error::InvalidInput(
                "the archive is not complete after an earlier error".into(),
            ));
        }
        Ok(())
    }

    fn begin(&mut self, path: &str, kind: EntryKind, options: &FileOptions) -> Result<()> {
        self.check()?;
        let is_valid =
            !path.contains('\0') && path.split('/').all(|p| !matches!(p, "" | "." | ".."));
        if !is_valid {
            return Err(Error::InvalidInput(format!(
                "{path:?} is not a possible path in an archive"
            )));
        }
        // A file and a folder cannot have the same name either.
        if !self.paths.insert(path.to_owned()) {
            return Err(Error::InvalidInput(format!(
                "{path:?} is in the archive already"
            )));
        }
        self.end_file()?;
        let mut entry = Entry::new(path.to_owned(), kind);
        entry.modified = options.modified;
        entry.created = options.created;
        entry.mode = options.mode.map(|m| m & 0o7777);
        entry.hidden = options.hidden;
        entry.read_only = options.read_only;
        self.entries.push(entry);
        Ok(())
    }

    pub(crate) fn write_data(&mut self, mut data: &[u8]) -> Result<()> {
        self.check()?;
        let Some(entry) = self.entries.last_mut().filter(|_| self.is_in_file) else {
            return Err(Error::InvalidInput("there is no file to write to".into()));
        };
        entry.size += data.len() as u64;
        // Until everything went well, this is not a complete archive.
        self.is_broken = true;
        while !data.is_empty() {
            let end = match self.kind {
                None => self.file_start + Kind::SMALLEST,
                Some(Kind::Jpeg) => MAX_JPEG,
                Some(Kind::Mixed | Kind::Packed) => self.block_size,
            };
            let n = data.len().min(end - self.data.len());
            self.data.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.data.len() < end {
                continue;
            }
            match self.kind {
                None => self.find_kind()?,
                // It is too large after all.
                Some(Kind::Jpeg) => self.kind = Some(Kind::Mixed),
                Some(Kind::Mixed | Kind::Packed) => {}
            }
            self.end_full_blocks()?;
        }
        self.is_broken = false;
        Ok(())
    }

    /// Finds out the kind of the current file, of which there is enough in `data`.
    fn find_kind(&mut self) -> Result<()> {
        let mut kind = Kind::of(&self.data[self.file_start..]);
        if kind == Kind::Jpeg && self.keep_jpeg {
            kind = Kind::Mixed;
        }
        if kind != Kind::Mixed {
            // The files before it get a block without it.
            let file = self.data.split_off(self.file_start);
            self.is_in_file = false;
            self.end_block()?;
            self.is_in_file = true;
            self.data = file;
        }
        self.kind = Some(kind);
        Ok(())
    }

    /// Packs all blocks that have their full size. Until the kind of a file is known, and in
    /// pictures, there can be more data than that.
    fn end_full_blocks(&mut self) -> Result<()> {
        while self.kind != Some(Kind::Jpeg) && self.data.len() >= self.block_size {
            let rest = self.data.split_off(self.block_size);
            self.end_block()?;
            self.data = rest;
        }
        Ok(())
    }

    /// Notes which filter to use for the part of the current file that is in this block.
    fn end_part(&mut self) {
        let part = &self.data[self.file_start..];
        let is_alone = matches!(self.kind, Some(Kind::Jpeg | Kind::Packed));
        if part.is_empty() || is_alone || matches!(self.profile, Profile::Stored | Profile::Fastest)
        {
            return;
        }
        let filters = self
            .file_filters
            .get_or_insert_with(|| Filter::choose(part));
        for (range, filter) in filters {
            // From positions in the file to positions in the block.
            let to_block = |pos: u64| pos.saturating_sub(self.file_pos).min(part.len() as u64);
            let (start, end) = (to_block(range.start), to_block(range.end));
            if start < end {
                self.parts.push(Part {
                    start: self.file_start + start as usize,
                    end: self.file_start + end as usize,
                    filter: *filter,
                });
            }
        }
        self.file_pos += part.len() as u64;
    }

    fn end_file(&mut self) -> Result<()> {
        if self.is_in_file {
            let is_broken = std::mem::replace(&mut self.is_broken, true);
            match self.kind {
                // This is a small file.
                None => {
                    self.kind = Some(Kind::Mixed);
                    self.end_full_blocks()?;
                    self.end_part();
                }
                Some(Kind::Mixed) if self.profile == Profile::Game => self.end_block()?,
                Some(Kind::Mixed) => self.end_part(),
                Some(Kind::Jpeg | Kind::Packed) => self.end_block()?,
            }
            self.is_broken = is_broken;
            self.file_filters = None;
            self.file_pos = 0;
            self.is_in_file = false;
        }
        Ok(())
    }

    /// Starts to pack the block in another thread.
    fn end_block(&mut self) -> Result<()> {
        if self.data.is_empty() {
            return Ok(());
        }
        if self.is_in_file {
            self.end_part();
        }
        self.file_start = 0;
        let mut data = std::mem::take(&mut self.data);
        let parts = std::mem::take(&mut self.parts);
        let effort = self.profile.effort();
        let kind = self.kind.filter(|_| self.is_in_file);
        let usual = self.block_size;
        self.wait_for_room(data.len())?;
        // No other block may ever get the same number, or the encryption would not be safe.
        let number = self.block_count;
        self.block_count += 1;
        let cipher = self.cipher.clone();
        let helpers = self.helpers.clone();
        let job_size = data.len();
        let run = Running::start(&self.running);
        let job = move || {
            let _run = run;
            let _processor = helpers.take_always();
            let size = data.len() as u64;
            let hash = hash(&data);
            for p in &parts {
                p.filter.apply(&mut data[p.start..p.end]);
            }
            let (method, mut packed) = match kind {
                Some(Kind::Jpeg) => codec::pack_jpeg(data, effort, usual, &helpers),
                Some(Kind::Packed) => codec::pack(data, Effort::Stored, &helpers),
                Some(Kind::Mixed) | None => codec::pack(data, effort, &helpers),
            };
            let block = Block {
                method,
                packed: packed.len() as u64,
                size,
                hash,
                parts,
            };
            if let Some(c) = cipher {
                c.seal(Use::Block(number), &mut packed)?;
            }
            Ok((block, packed))
        };
        let job = thread::Builder::new().spawn(job)?;
        self.jobs.push_back((job_size, job));
        Ok(())
    }

    /// Waits until another block with this size can be packed.
    ///
    /// Blocks have to be written in their order, but one that takes long must not keep the others
    /// from being packed. So more than `threads` of them can wait, if they are small.
    fn wait_for_room(&mut self, size: usize) -> Result<()> {
        loop {
            while self.jobs.front().is_some_and(|(_, job)| job.is_finished()) {
                self.write_block()?;
            }
            let waiting: usize = self.jobs.iter().map(|(size, _)| size).sum();
            if self.jobs.len() >= self.threads && waiting + size > self.threads * self.block_size {
                self.write_block()?;
            } else {
                self.running.wait_until_below(self.threads);
                return Ok(());
            }
        }
    }

    /// Writes the next packed block when it is done.
    fn write_block(&mut self) -> Result<()> {
        if let Some((_, job)) = self.jobs.pop_front() {
            let (block, packed) = job
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p))?;
            self.out.write_all(&packed)?;
            self.pos += packed.len() as u64;
            self.blocks.push(block);
        }
        Ok(())
    }

    /// Puts each copy after the file with its data. The other entries keep their order.
    fn move_copies(&mut self) {
        if self.copies.is_empty() {
            return;
        }
        let mut places: Vec<usize> = (0..self.entries.len()).collect();
        for (copy, original) in &self.copies {
            places[*copy] = *original;
        }
        let entries = std::mem::take(&mut self.entries);
        let mut placed: Vec<_> = places.into_iter().zip(entries).collect();
        // The file was added before its copies, so it stays the first of them.
        placed.sort_by_key(|(place, _)| *place);
        self.entries = placed.into_iter().map(|(_, e)| e).collect();
    }

    /// Writes the rest of the data and the list of entries, and returns the writer.
    pub fn finish(mut self) -> Result<W> {
        self.check()?;
        self.end_file()?;
        self.end_block()?;
        while !self.jobs.is_empty() {
            self.write_block()?;
        }
        self.move_copies();
        let index = index::write(&self.blocks, &self.entries);
        let (size, hash) = (index.len() as u64, hash(&index));
        let processor = self.helpers.take_always();
        let (method, mut packed) = codec::pack(index, Effort::NORMAL, &self.helpers);
        drop(processor);
        let packing = Packing { size, hash, method };
        if let Some(c) = &self.cipher {
            packed = [&packing.to_bytes()[..], &packed].concat();
            c.seal(Use::Index, &mut packed)?;
        }
        let footer = Footer {
            start: self.pos,
            packed: packed.len() as u64,
            packing: self.cipher.is_none().then_some(packing),
        };
        self.out.write_all(&packed)?;
        self.out.write_all(&footer.to_bytes(&self.head))?;
        self.out.flush()?;
        Ok(self.out)
    }
}

/// Writes data of the file that was started last.
impl<W: Write> Write for ArchiveWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.write_data(data)?;
        Ok(data.len())
    }

    /// Does nothing, as the data can only be packed well when there is enough of it.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
