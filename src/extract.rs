//! Unpacks archives to a folder, without ever writing outside of it.
//!
//! Two things could lead out of the folder: names such as `../x`, and links. Names are checked
//! part by part. Links of the archive are only made at the very end, so that no file can be
//! written through them, and no other links are followed either.

use crate::archive::{Archive, Walk};
use crate::details;
use crate::entry::{Entry, EntryKind};
use crate::error::{Error, Result};
use crate::parallel;
use crate::skip::SkipReason;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Files up to this size are written several at a time. Making a file can take longer than
/// writing its data, above all on Windows.
const SMALL: u64 = 1 << 20;
/// How many files, and how much data, to hold back for that.
const MAX_PENDING: usize = 512;
const MAX_PENDING_SIZE: usize = 1 << 25;

/// Settings for [`Archive::extract`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExtractOptions {
    /// Whether to replace files that were in the folder before. Otherwise they are an error.
    pub overwrite: bool,
}

impl ExtractOptions {
    /// Sets [`overwrite`](Self::overwrite).
    pub fn overwrite(mut self, yes: bool) -> Self {
        self.overwrite = yes;
        self
    }
}

/// What [`Archive::extract`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use = "entries that were skipped are only reported here"]
#[non_exhaustive]
pub struct ExtractReport {
    /// How many files were written.
    pub files: u64,
    /// How large they are together, in bytes.
    pub bytes: u64,
    /// The paths of entries that were left out, as the archive has them.
    pub skipped: Vec<(String, SkipReason)>,
}

impl Archive {
    /// Unpacks everything to a folder, which is made if it does not exist.
    ///
    /// Nothing is written outside of the folder. Entries that would do that are left out, and
    /// listed in the report. After an error, the files that were complete before it stay.
    ///
    /// If a file is damaged, this stops there. To get what comes after it, use
    /// [`extract_if`](Self::extract_if) or [`walk`](Self::walk).
    pub fn extract(
        &self,
        folder: impl AsRef<Path>,
        options: &ExtractOptions,
    ) -> Result<ExtractReport> {
        self.extract_if(folder, options, |_| true)
    }

    /// Unpacks the entries for which `wanted` returns true, like [`extract`](Self::extract).
    pub fn extract_if(
        &self,
        folder: impl AsRef<Path>,
        options: &ExtractOptions,
        mut wanted: impl FnMut(&Entry) -> bool,
    ) -> Result<ExtractReport> {
        let folder = folder.as_ref();
        fs::create_dir_all(folder)?;
        let mut x = Extractor::new(folder, options);
        let mut walk = self.walk();
        while let Some(entry) = walk.next_entry() {
            if !entry.is_copy {
                x.last_data = None;
            }
            if wanted(entry) {
                let entry = entry.clone();
                x.entry(&entry, &mut walk)?;
            }
        }
        x.finish()
    }
}

struct Extractor {
    folder: PathBuf,
    overwrite: bool,
    report: ExtractReport,
    /// Folders that are there for sure, and are not links.
    folders: HashSet<Vec<String>>,
    /// What was written so far. Later entries with the same path replace it.
    written: HashSet<Vec<String>>,
    /// The first spelling of each path that is there now, by its `folded` form.
    spellings: HashMap<Vec<String>, Vec<String>>,
    /// Makes a link. Tests replace it, as not every system can refuse to.
    symlink: fn(&str, &Path) -> io::Result<()>,
    /// Links to make at the end.
    links: HashMap<Vec<String>, Entry>,
    /// Folders whose details can only be set when nothing more is written to them.
    folder_details: Vec<(PathBuf, Entry)>,
    /// Small files that were not written yet.
    pending: Vec<(PathBuf, Entry, Arc<Vec<u8>>)>,
    pending_size: usize,
    /// The data of the last file that was written, if a copy of it comes next.
    last_data: Option<LastData>,
}

/// Data that is needed again, so that it does not have to be unpacked again.
enum LastData {
    Small(Arc<Vec<u8>>),
    /// The file that it was written to.
    Large(File),
}

/// Splits a path from an archive into its parts. Returns None if it could lead out of the folder.
fn parts(path: &str, windows: bool) -> Option<Vec<String>> {
    let mut parts = Vec::new();
    // As in other programs, paths from the root are taken as if they started in the folder.
    for part in path.split('/').filter(|p| !matches!(*p, "" | ".")) {
        if part == ".." || part.contains('\0') || (windows && !is_windows_name(part)) {
            return None;
        }
        parts.push(part.to_owned());
    }
    Some(parts)
}

/// Paths that can be the same on Windows and macOS have the same result here. Some others do too,
/// so this only says what to look at more closely.
fn folded(parts: &[String]) -> Vec<String> {
    let fold = |c: char| c.to_uppercase().flat_map(char::to_lowercase);
    parts
        .iter()
        .map(|p| p.chars().flat_map(fold).collect())
        .collect()
}

fn is_windows_name(name: &str) -> bool {
    const RESERVED: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_uppercase();
    let is_numbered = ["COM", "LPT"].iter().any(|d| {
        stem.strip_prefix(d)
            .is_some_and(|n| n.chars().count() == 1 && n.contains(|c: char| c.is_numeric()))
    });
    !name.contains(|c: char| c < ' ' || "<>:\"|?*\\".contains(c))
        && !name.ends_with(['.', ' '])
        && !RESERVED.contains(&stem.as_str())
        && !is_numbered
}

/// Whether a link in a folder of this depth stays inside the main folder.
///
/// `..` may only come at the start. The folder of the link has no links in its path, so this goes
/// up through real folders. After that, the path only goes down. It may go through other links of
/// the archive, for which the same is true. But `a/..` could lead anywhere if `a` is a link.
fn is_safe_target(target: &str, depth: usize, windows: bool) -> bool {
    if target.is_empty() || target.starts_with('/') {
        return false;
    }
    let mut up = 0;
    let mut goes_down = false;
    for part in target.split('/').filter(|p| !matches!(*p, "" | ".")) {
        if part == ".." {
            up += 1;
            if goes_down || up > depth {
                return false;
            }
        } else {
            goes_down = true;
            if part.contains('\0') || (windows && !is_windows_name(part)) {
                return false;
            }
        }
    }
    true
}

#[cfg(unix)]
fn symlink(target: &str, link: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(windows)]
fn symlink(target: &str, link: &Path) -> io::Result<()> {
    let target = target.replace('/', "\\");
    // Windows has to know what the target is.
    if link.parent().is_some_and(|p| p.join(&target).is_dir()) {
        std::os::windows::fs::symlink_dir(target, link)
    } else {
        std::os::windows::fs::symlink_file(target, link)
    }
}

#[cfg(not(any(unix, windows)))]
fn symlink(_: &str, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

fn already_exists(path: &Path) -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{} already exists", path.display()),
    ))
}

/// What is at a path.
enum Place {
    Free(PathBuf),
    /// Something that may be replaced.
    Replace(PathBuf),
    /// Another entry of this archive, which must stay.
    Taken,
}

impl Extractor {
    fn new(folder: &Path, options: &ExtractOptions) -> Self {
        Extractor {
            folder: folder.to_owned(),
            overwrite: options.overwrite,
            report: ExtractReport::default(),
            folders: HashSet::new(),
            written: HashSet::new(),
            spellings: HashMap::new(),
            symlink,
            links: HashMap::new(),
            folder_details: Vec::new(),
            pending: Vec::new(),
            pending_size: 0,
            last_data: None,
        }
    }

    fn skip(&mut self, entry: &Entry, reason: SkipReason) {
        self.report.skipped.push((entry.path.clone(), reason));
    }

    fn path(&self, parts: &[String]) -> PathBuf {
        let mut path = self.folder.clone();
        path.extend(parts);
        path
    }

    /// Whether another entry was written to the same place, because the system does not tell upper
    /// and lower case apart. The file system decides that, and on Windows even each folder.
    fn is_taken(&self, parts: &[String]) -> Result<bool> {
        let Some(other) = self.spellings.get(&folded(parts)) else {
            return Ok(false);
        };
        // Below the first difference, both are in the same place if they are there.
        let Some(n) = parts.iter().zip(other).position(|(a, b)| a != b) else {
            return Ok(false);
        };
        // If these are two different things, the folder has both names.
        let (mut has_this, mut has_other) = (false, false);
        for item in fs::read_dir(self.path(&parts[..n]))? {
            let name = item?.file_name();
            has_this |= name == parts[n].as_str();
            has_other |= name == other[n].as_str();
        }
        Ok(!(has_this && has_other))
    }

    fn remember(&mut self, parts: &[String]) {
        self.spellings
            .entry(folded(parts))
            .or_insert_with(|| parts.to_vec());
    }

    /// Makes a folder and those above it. Returns why that is not possible, if it is not safe or
    /// another entry is in the way.
    fn make_folder(&mut self, parts: &[String]) -> Result<Option<SkipReason>> {
        for n in 1..=parts.len() {
            if self.folders.contains(&parts[..n]) {
                continue;
            }
            // A file with this name in another spelling may not be on the disk yet.
            if self.spellings.contains_key(&folded(&parts[..n])) {
                self.write_pending()?;
            }
            let path = self.path(&parts[..n]);
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {}
                Ok(m) if m.is_symlink() => return Ok(Some(SkipReason::UnsafePath)),
                Ok(_) if self.is_taken(&parts[..n])? => return Ok(Some(SkipReason::NameTaken)),
                Ok(_) => return Err(already_exists(&path)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&path)?,
                Err(e) => return Err(e.into()),
            }
            self.folders.insert(parts[..n].to_vec());
            self.remember(&parts[..n]);
        }
        Ok(None)
    }

    /// Looks at what is at a path where something will be written.
    fn look(&mut self, parts: &[String]) -> Result<Place> {
        if self.spellings.contains_key(&folded(parts)) {
            self.write_pending()?;
        }
        let path = self.path(parts);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Place::Free(path)),
            Err(e) => Err(e.into()),
            Ok(_) if !self.written.contains(parts) && self.is_taken(parts)? => Ok(Place::Taken),
            Ok(m) if !m.is_dir() && (self.overwrite || self.written.contains(parts)) => {
                Ok(Place::Replace(path))
            }
            Ok(_) => Err(already_exists(&path)),
        }
    }

    fn entry(&mut self, entry: &Entry, walk: &mut Walk) -> Result<()> {
        let Some(parts) = parts(&entry.path, cfg!(windows)) else {
            self.skip(entry, SkipReason::UnsafePath);
            return Ok(());
        };
        let Some((_, parents)) = parts.split_last() else {
            // This is the folder itself.
            if !entry.is_dir() {
                self.skip(entry, SkipReason::UnsafePath);
            }
            return Ok(());
        };
        let problem = match entry.kind {
            EntryKind::Directory => self.make_folder(&parts)?,
            _ => self.make_folder(parents)?,
        };
        if let Some(reason) = problem {
            self.skip(entry, reason);
            return Ok(());
        }
        match entry.kind {
            EntryKind::Directory => self.folder_details.push((self.path(&parts), entry.clone())),
            EntryKind::File => {
                self.links.remove(&parts);
                self.file(entry, parts, walk)?;
            }
            EntryKind::Symlink => {
                self.links.insert(parts, entry.clone());
            }
        }
        Ok(())
    }

    fn file(&mut self, entry: &Entry, parts: Vec<String>, walk: &mut Walk) -> Result<()> {
        let path = match self.look(&parts)? {
            Place::Free(path) => path,
            Place::Replace(path) => {
                details::remove_file(&path)?;
                path
            }
            Place::Taken => {
                self.skip(entry, SkipReason::NameTaken);
                return Ok(());
            }
        };
        let last_data = self.last_data.take();
        if last_data.is_some() {
            walk.use_again(entry.size)?;
        }
        if entry.size <= SMALL {
            let data = match last_data {
                Some(LastData::Small(data)) => data,
                _ => {
                    let mut data = Vec::with_capacity(entry.size as usize);
                    walk.for_each(|d| {
                        data.extend_from_slice(d);
                        Ok(())
                    })?;
                    self.pending_size += data.len();
                    Arc::new(data)
                }
            };
            if walk.has_copy() {
                self.last_data = Some(LastData::Small(data.clone()));
            }
            self.pending.push((path, entry.clone(), data));
            if self.pending.len() >= MAX_PENDING || self.pending_size >= MAX_PENDING_SIZE {
                self.write_pending()?;
            }
        } else {
            let file = write_file(&path, entry, |file| match last_data {
                Some(LastData::Large(from)) => copy_file(from, entry.size, file),
                _ => walk.for_each(|d| Ok(file.write_all(d)?)),
            })?;
            if walk.has_copy() {
                self.last_data = Some(LastData::Large(file));
            }
        }
        self.report.files += 1;
        self.report.bytes += entry.size;
        self.remember(&parts);
        self.written.insert(parts);
        Ok(())
    }

    fn write_pending(&mut self) -> Result<()> {
        self.pending_size = 0;
        let files = std::mem::take(&mut self.pending);
        parallel::map(&files, |(path, entry, data)| {
            write_file(path, entry, |file| Ok(file.write_all(data)?)).map(drop)
        })
        .into_iter()
        .collect()
    }

    fn finish(mut self) -> Result<ExtractReport> {
        self.write_pending()?;
        // Always in the same order, in case only one of two links can be made.
        let mut links: Vec<_> = std::mem::take(&mut self.links).into_iter().collect();
        links.sort_by(|a, b| a.0.cmp(&b.0));
        for (parts, entry) in links {
            self.link(parts, &entry)?;
        }
        // Folders inside of others come later, and have to be done first.
        self.folder_details.sort_by(|a, b| b.0.cmp(&a.0));
        for (path, entry) in &self.folder_details {
            details::set_folder(path, entry)?;
        }
        Ok(self.report)
    }

    fn link(&mut self, parts: Vec<String>, entry: &Entry) -> Result<()> {
        let target = entry.link_target.as_deref().unwrap_or_default();
        // A folder can be there by now, because other entries are in it.
        if self.folders.contains(&parts) {
            self.skip(entry, SkipReason::UnsafePath);
            return Ok(());
        }
        if let Some(reason) = self.make_folder(&parts[..parts.len() - 1])? {
            self.skip(entry, reason);
            return Ok(());
        }
        if !is_safe_target(target, parts.len() - 1, cfg!(windows)) {
            self.skip(entry, SkipReason::UnsafeLink);
            return Ok(());
        }
        // Windows only lets some users make links, and some file systems have none. That is no
        // reason to lose the rest, or a file that the link should replace. So that one goes last.
        let made = match self.look(&parts)? {
            Place::Free(path) => (self.symlink)(target, &path).is_ok(),
            Place::Replace(path) => {
                let mut new = path.clone().into_os_string();
                new.push(".link");
                let new = PathBuf::from(new);
                let made = (self.symlink)(target, &new).is_ok();
                if made {
                    details::remove_file(&path)?;
                    fs::rename(&new, &path)?;
                }
                made
            }
            Place::Taken => {
                self.skip(entry, SkipReason::NameTaken);
                return Ok(());
            }
        };
        if !made {
            self.skip(entry, SkipReason::LinkRefused);
            return Ok(());
        }
        self.remember(&parts);
        self.written.insert(parts);
        Ok(())
    }
}

/// Makes a file with the data that `write` writes to it.
fn write_file(
    path: &Path,
    entry: &Entry,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<File> {
    let mut file = details::new_file(path, entry)?;
    match write(&mut file).and_then(|()| details::set(&file, entry)) {
        Ok(()) => Ok(file),
        Err(e) => {
            // Do not leave a file that looks as if it was complete.
            drop(file);
            let _ = fs::remove_file(path);
            Err(e)
        }
    }
}

/// Copies a file of this size that was just written.
fn copy_file(mut from: File, size: u64, to: &mut File) -> Result<()> {
    from.rewind()?;
    let mut from = BufReader::with_capacity(1 << 20, from).take(size);
    if io::copy(&mut from, to)? != size {
        return Err(Error::Io(io::Error::other(
            "a file was changed while it was unpacked",
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let ok = |p, w| parts(p, w).map(|p| p.join("|"));
        assert_eq!(ok("a/./b//c", false).as_deref(), Some("a|b|c"));
        assert_eq!(ok("/etc/x", false).as_deref(), Some("etc|x"));
        for p in ["..", "a/../../b", "a/..", "a\0b"] {
            assert_eq!(ok(p, false), None);
        }
        for p in [
            "C:/x", "a\\..\\b", "x:stream", "nul", "Con.txt", "a. ", "COM1", "lpt².x",
        ] {
            assert!(ok(p, false).is_some());
            assert_eq!(ok(p, true), None, "{p}");
        }
        assert!(ok("Moonforge/com.txt", true).is_some());
    }

    #[test]
    fn targets() {
        for (t, depth, safe) in [
            ("b", 0, true),
            ("../b", 1, true),
            ("../b", 0, false),
            ("../../b", 1, false),
            (".././b/c", 1, true),
            ("a/../b", 5, false),
            ("/b", 3, false),
            ("", 0, false),
        ] {
            assert_eq!(is_safe_target(t, depth, false), safe, "{t}");
        }
        assert!(!is_safe_target("C:\\x", 3, true));
    }

    /// An archive that the writer would never make.
    fn craft(entries: Vec<Entry>, data: &[u8]) -> Archive {
        use crate::codec::Method;
        use crate::hash::hash;
        use crate::index::{self, Block, Footer, Packing};
        let mut out = index::header(false).to_vec();
        out.extend_from_slice(data);
        let block = Block {
            method: Method::Stored,
            packed: data.len() as u64,
            size: data.len() as u64,
            hash: hash(data),
            parts: Vec::new(),
        };
        let blocks = if data.is_empty() { vec![] } else { vec![block] };
        let index = index::write(&blocks, &entries);
        let footer = Footer {
            start: out.len() as u64,
            packed: index.len() as u64,
            packing: Some(Packing {
                size: index.len() as u64,
                hash: hash(&index),
                method: Method::Stored,
            }),
        };
        out.extend_from_slice(&index);
        out.extend_from_slice(&footer.to_bytes(&index::header(false)));
        Archive::from_reader(io::Cursor::new(out), crate::Limits::default()).unwrap()
    }

    fn file(path: &str, size: u64) -> Entry {
        let mut e = Entry::new(path.into(), EntryKind::File);
        e.size = size;
        e
    }

    fn link(path: &str, target: &str) -> Entry {
        let mut e = Entry::new(path.into(), EntryKind::Symlink);
        e.link_target = Some(target.into());
        e
    }

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("taf-tracer-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(path.join("out")).unwrap();
            fs::write(path.join("secret"), "untouched").unwrap();
            Folder(path)
        }

        /// Checks that nothing changed outside of `out`.
        fn check(&self) {
            assert_eq!(fs::read_dir(&self.0).unwrap().count(), 2);
            assert_eq!(fs::read(self.0.join("secret")).unwrap(), b"untouched");
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn stays_in_the_folder() {
        let folder = Folder::new("stays");
        let entries = vec![
            file("../secret", 1),
            file("a/../../secret", 1),
            file("/good", 1),
            file("..", 1),
            link("up", ".."),
            // Through the link, this would be outside.
            file("up/secret", 1),
            link("far", "/etc"),
            link("inside", "good"),
        ];
        let archive = craft(entries, b"12345");
        let options = ExtractOptions::default().overwrite(true);
        let report = archive.extract(folder.0.join("out"), &options).unwrap();
        folder.check();
        assert_eq!(fs::read(folder.0.join("out/good")).unwrap(), b"3");
        assert_eq!(fs::read(folder.0.join("out/up/secret")).unwrap(), b"5");
        let skipped: HashSet<_> = report.skipped.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            skipped,
            HashSet::from(["../secret", "a/../../secret", "..", "up", "far"])
        );
    }

    #[cfg(unix)]
    #[test]
    fn does_not_follow_links_that_were_there() {
        let folder = Folder::new("links");
        std::os::unix::fs::symlink("..", folder.0.join("out/up")).unwrap();
        std::os::unix::fs::symlink("../secret", folder.0.join("out/x")).unwrap();
        let archive = craft(vec![file("up/secret", 1), file("x", 1)], b"12");
        let options = ExtractOptions::default().overwrite(true);
        let report = archive.extract(folder.0.join("out"), &options).unwrap();
        folder.check();
        assert_eq!(report.skipped.len(), 1);
        // The link itself was replaced.
        assert_eq!(fs::read(folder.0.join("out/x")).unwrap(), b"2");
    }

    #[test]
    fn same_path_twice() {
        let folder = Folder::new("twice");
        let archive = craft(vec![file("a", 1), file("a", 2)], b"123");
        let _ = archive
            .extract(folder.0.join("out"), &ExtractOptions::default())
            .unwrap();
        assert_eq!(fs::read(folder.0.join("out/a")).unwrap(), b"23");
        // A file cannot be a folder too.
        let archive = craft(vec![file("b", 1), file("b/c", 1)], b"12");
        assert!(
            archive
                .extract(folder.0.join("out"), &ExtractOptions::default())
                .is_err()
        );
        folder.check();
    }

    /// Whether the folder for tests tells upper and lower case apart, as on Linux.
    fn has_case(folder: &Folder) -> bool {
        !folder.0.join("SECRET").exists()
    }

    #[test]
    fn names_that_differ_in_case() {
        let entries = || {
            vec![
                file("Readme", 1),
                file("README", 1),
                file("Sub/x", 1),
                file("sub/X", 1),
                file("readme/y", 1),
                link("sub/x", "z"),
                link("ReadMe", "Sub"),
            ]
        };
        for overwrite in [false, true] {
            let folder = Folder::new(&format!("case-{overwrite}"));
            let out = folder.0.join("out");
            let options = ExtractOptions::default().overwrite(overwrite);
            let report = craft(entries(), b"12345").extract(&out, &options).unwrap();
            folder.check();
            assert_eq!(fs::read(out.join("Readme")).unwrap(), b"1");
            assert_eq!(fs::read(out.join("Sub/x")).unwrap(), b"3");
            if has_case(&folder) {
                assert_eq!(report.files, 5);
                assert_eq!(fs::read(out.join("README")).unwrap(), b"2");
                continue;
            }
            assert_eq!(report.files, 2);
            let skipped: Vec<_> = report.skipped.iter().map(|(p, _)| p.as_str()).collect();
            assert_eq!(skipped, ["README", "sub/X", "readme/y", "ReadMe", "sub/x"]);
            assert!(report.skipped.iter().all(|s| s.1 == SkipReason::NameTaken));
        }
    }

    /// A file from before, not from the archive, is replaced if that is wanted, in any spelling.
    #[test]
    fn other_case_from_before() {
        let folder = Folder::new("before");
        let out = folder.0.join("out");
        fs::write(out.join("NOTES"), "mine").unwrap();
        let archive = craft(vec![file("notes", 1)], b"1");
        let options = ExtractOptions::default();
        assert_eq!(archive.extract(&out, &options).is_ok(), has_case(&folder));
        let report = archive.extract(&out, &options.overwrite(true)).unwrap();
        assert_eq!((report.files, report.skipped.len()), (1, 0));
        assert_eq!(fs::read(out.join("notes")).unwrap(), b"1");
    }

    #[test]
    fn links_that_are_refused() {
        let folder = Folder::new("refused");
        let out = folder.0.join("out");
        fs::write(out.join("old"), "mine").unwrap();
        let mut x = Extractor::new(&out, &ExtractOptions::default().overwrite(true));
        x.symlink = |_, _| Err(io::ErrorKind::PermissionDenied.into());
        let archive = craft(vec![link("a", "b"), link("old", "b"), file("b", 1)], b"1");
        let mut walk = archive.walk();
        while let Some(entry) = walk.next_entry() {
            let entry = entry.clone();
            x.entry(&entry, &mut walk).unwrap();
        }
        let report = x.finish().unwrap();
        folder.check();
        let refused = |p: &str| (p.to_owned(), SkipReason::LinkRefused);
        assert_eq!(report.skipped, [refused("a"), refused("old")]);
        assert_eq!(fs::read(out.join("b")).unwrap(), b"1");
        assert_eq!(fs::read(out.join("old")).unwrap(), b"mine");
        assert_eq!(fs::read_dir(&out).unwrap().count(), 2);
    }
}
