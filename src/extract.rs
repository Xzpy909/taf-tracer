//! Unpacks archives to a folder, without ever writing outside of it.
//!
//! Two things could lead out of the folder: names such as `../x`, and links. Names are checked
//! part by part. Links of the archive are only made at the very end, so that no file can be
//! written through them, and no other links are followed either.

use crate::archive::{Archive, Walk};
use crate::entry::{Entry, EntryKind};
use crate::error::{Error, Result};
use crate::parallel;
use crate::skip::SkipReason;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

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
        let mut x = Extractor {
            folder: folder.to_owned(),
            overwrite: options.overwrite,
            report: ExtractReport::default(),
            folders: HashSet::new(),
            written: HashSet::new(),
            links: HashMap::new(),
            folder_details: Vec::new(),
            pending: Vec::new(),
            pending_size: 0,
        };
        let mut walk = self.walk();
        while let Some(entry) = walk.next_entry() {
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
    /// Links to make at the end.
    links: HashMap<Vec<String>, Entry>,
    /// Folders whose details can only be set when nothing more is written to them.
    folder_details: Vec<(PathBuf, Entry)>,
    /// Small files that were not written yet.
    pending: Vec<(PathBuf, Entry, Vec<u8>)>,
    pending_size: usize,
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

impl Extractor {
    fn skip(&mut self, entry: &Entry, reason: SkipReason) {
        self.report.skipped.push((entry.path.clone(), reason));
    }

    fn path(&self, parts: &[String]) -> PathBuf {
        let mut path = self.folder.clone();
        path.extend(parts);
        path
    }

    /// Makes a folder and those above it. Returns false if one of them is a link.
    fn make_folder(&mut self, parts: &[String]) -> Result<bool> {
        for n in 1..=parts.len() {
            if self.folders.contains(&parts[..n]) {
                continue;
            }
            let path = self.path(&parts[..n]);
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => {}
                Ok(m) if m.is_symlink() => return Ok(false),
                Ok(_) => return Err(already_exists(&path)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&path)?,
                Err(e) => return Err(e.into()),
            }
            self.folders.insert(parts[..n].to_vec());
        }
        Ok(true)
    }

    /// Makes sure that nothing is at a path, if what is there may be replaced.
    fn make_room(&mut self, parts: &[String]) -> Result<PathBuf> {
        if self.written.contains(parts) {
            self.write_pending()?;
        }
        let path = self.path(parts);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(path),
            Err(e) => Err(e.into()),
            Ok(m) if !m.is_dir() && (self.overwrite || self.written.contains(parts)) => {
                fs::remove_file(&path)?;
                Ok(path)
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
        let made = match entry.kind {
            EntryKind::Directory => self.make_folder(&parts)?,
            _ => self.make_folder(parents)?,
        };
        if !made {
            self.skip(entry, SkipReason::UnsafePath);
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
        let path = self.make_room(&parts)?;
        if entry.size <= SMALL {
            let mut data = Vec::with_capacity(entry.size as usize);
            walk.for_each(|d| {
                data.extend_from_slice(d);
                Ok(())
            })?;
            self.pending_size += data.len();
            self.pending.push((path, entry.clone(), data));
            if self.pending.len() >= MAX_PENDING || self.pending_size >= MAX_PENDING_SIZE {
                self.write_pending()?;
            }
        } else {
            write_file(&path, entry, |file| {
                walk.for_each(|d| Ok(file.write_all(d)?))
            })?;
        }
        self.report.files += 1;
        self.report.bytes += entry.size;
        self.written.insert(parts);
        Ok(())
    }

    fn write_pending(&mut self) -> Result<()> {
        self.pending_size = 0;
        let files = std::mem::take(&mut self.pending);
        parallel::map(&files, |(path, entry, data)| {
            write_file(path, entry, |file| Ok(file.write_all(data)?))
        })
        .into_iter()
        .collect()
    }

    fn finish(mut self) -> Result<ExtractReport> {
        self.write_pending()?;
        for (parts, entry) in std::mem::take(&mut self.links) {
            self.link(parts, &entry)?;
        }
        // Folders inside of others come later, and have to be done first.
        self.folder_details.sort_by(|a, b| b.0.cmp(&a.0));
        for (path, entry) in &self.folder_details {
            // Not all systems can open a folder.
            if let Ok(f) = File::open(path) {
                set_details(&f, entry)?;
            }
        }
        Ok(self.report)
    }

    fn link(&mut self, parts: Vec<String>, entry: &Entry) -> Result<()> {
        let target = entry.link_target.as_deref().unwrap_or_default();
        // A folder can be there by now, because other entries are in it.
        if self.folders.contains(&parts) || !self.make_folder(&parts[..parts.len() - 1])? {
            self.skip(entry, SkipReason::UnsafePath);
            return Ok(());
        }
        if !is_safe_target(target, parts.len() - 1, cfg!(windows)) {
            self.skip(entry, SkipReason::UnsafeLink);
            return Ok(());
        }
        let path = self.make_room(&parts)?;
        symlink(target, &path)?;
        self.written.insert(parts);
        Ok(())
    }
}

/// Makes a file with the data that `write` writes to it.
fn write_file(
    path: &Path,
    entry: &Entry,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    // This fails if something is there, even if it is a link.
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let result = write(&mut file).and_then(|()| set_details(&file, entry));
    if result.is_err() {
        // Do not leave a file that looks as if it was complete.
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

/// Sets the time and the permissions.
fn set_details(file: &File, entry: &Entry) -> Result<()> {
    if let Some(t) = entry.modified {
        // Some file systems cannot have every time, which is no reason to stop.
        let _ = file.set_times(FileTimes::new().set_modified(t));
    }
    #[cfg(unix)]
    if let Some(mode) = entry.mode {
        use std::os::unix::fs::PermissionsExt;
        // Without the bits that would run a program as another user.
        file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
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
}
