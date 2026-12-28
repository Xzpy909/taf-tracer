//! Adds files and folders from a disk to an archive.

use crate::error::{Error, Result};
use crate::parallel;
use crate::skip::SkipReason;
use crate::writer::{ArchiveWriter, FileOptions};
use std::fs::{self, File, Metadata};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Files up to this size are read several at a time. Opening a file can take longer than reading
/// it, above all on Windows.
const SMALL: u64 = 1 << 20;
/// How many files, and how much data, to read at once.
const MAX_GROUP: usize = 512;
const MAX_GROUP_SIZE: u64 = 1 << 25;

/// What [`ArchiveWriter::add_tree`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use = "files that were skipped are only reported here"]
#[non_exhaustive]
pub struct TreeReport {
    /// How many files were added.
    pub files: u64,
    /// How large they are together, in bytes.
    pub bytes: u64,
    /// What was left out.
    pub skipped: Vec<(PathBuf, SkipReason)>,
}

struct Found {
    disk: PathBuf,
    name: String,
    options: FileOptions,
    size: u64,
}

fn options(m: &Metadata) -> FileOptions {
    #[cfg(unix)]
    let mode = Some(std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o7777);
    #[cfg(not(unix))]
    let mode = None;
    FileOptions {
        modified: m.modified().ok(),
        mode,
    }
}

impl<W: Write> ArchiveWriter<W> {
    /// Adds a file, or a folder with everything in it. `disk` is where it is, and `name` its path
    /// in the archive. If `name` is empty, only what is in the folder is added.
    ///
    /// Links are added as links. What cannot be added is left out, and listed in the report.
    pub fn add_tree(&mut self, disk: impl AsRef<Path>, name: &str) -> Result<TreeReport> {
        self.add_tree_if(disk, name, |_| true)
    }

    /// Adds only that for which `wanted` returns true, like [`add_tree`](Self::add_tree). It gets
    /// the path on the disk. If it returns false for a folder, nothing in there is added.
    pub fn add_tree_if(
        &mut self,
        disk: impl AsRef<Path>,
        name: &str,
        mut wanted: impl FnMut(&Path) -> bool,
    ) -> Result<TreeReport> {
        let mut report = TreeReport::default();
        let mut files = Vec::new();
        let mut open = vec![(disk.as_ref().to_owned(), name.to_owned())];
        while let Some((disk, name)) = open.pop() {
            if !wanted(&disk) {
                continue;
            }
            let details = fs::symlink_metadata(&disk)?;
            let kind = details.file_type();
            let found = Found {
                options: options(&details),
                size: details.len(),
                disk,
                name,
            };
            if kind.is_dir() {
                if !found.name.is_empty() {
                    self.add_directory(&found.name, &found.options)?;
                }
                match fs::read_dir(&found.disk) {
                    Ok(items) => {
                        for item in items {
                            let item = item?;
                            match item.file_name().to_str() {
                                Some(n) if found.name.is_empty() => {
                                    open.push((item.path(), n.to_owned()));
                                }
                                Some(n) => {
                                    open.push((item.path(), format!("{}/{n}", found.name)));
                                }
                                None => {
                                    report.skipped.push((item.path(), SkipReason::InvalidName));
                                }
                            }
                        }
                    }
                    Err(_) => report.skipped.push((found.disk, SkipReason::Unreadable)),
                }
            } else if kind.is_symlink() {
                match fs::read_link(&found.disk)?.to_str() {
                    Some(target) => {
                        #[cfg(windows)]
                        let target = &target.replace('\\', "/");
                        self.add_symlink(&found.name, target, &found.options)?;
                    }
                    None => report.skipped.push((found.disk, SkipReason::InvalidName)),
                }
            } else if kind.is_file() {
                files.push(found);
            } else {
                report.skipped.push((found.disk, SkipReason::NotAFile));
            }
        }
        self.add_files(files, &mut report)?;
        Ok(report)
    }

    fn add_files(&mut self, mut files: Vec<Found>, report: &mut TreeReport) -> Result<()> {
        // Files of the same kind have more in common, and those with the same name even more.
        files.sort_by_cached_key(|f| {
            let path = f.name.to_lowercase();
            let name = path.rsplit('/').next().unwrap_or(&path);
            let kind = name.rsplit_once('.').map_or("", |(_, e)| e);
            (kind.to_owned(), name.to_owned(), f.name.clone())
        });
        let mut rest = &files[..];
        while let Some(first) = rest.first() {
            let mut n = 0;
            let mut size = 0;
            while let Some(f) = rest.get(n)
                && f.size <= SMALL
                && n < MAX_GROUP
                && size < MAX_GROUP_SIZE
            {
                size += f.size;
                n += 1;
            }
            if n == 0 {
                match File::open(&first.disk) {
                    Ok(file) => {
                        report.bytes += self
                            .add_file(&first.name, &first.options, file)
                            .map_err(|e| with_path(e, &first.disk))?;
                        report.files += 1;
                    }
                    Err(_) => {
                        let skipped = (first.disk.clone(), SkipReason::Unreadable);
                        report.skipped.push(skipped);
                    }
                }
                rest = &rest[1..];
                continue;
            }
            let (group, others) = rest.split_at(n);
            rest = others;
            let data = parallel::map(group, |f| {
                let mut data = Vec::with_capacity(f.size as usize + 1);
                File::open(&f.disk)?.read_to_end(&mut data)?;
                std::io::Result::Ok(data)
            });
            for (f, data) in group.iter().zip(data) {
                match data {
                    Ok(data) => {
                        self.start_file(&f.name, &f.options)?;
                        self.write_data(&data)?;
                        report.files += 1;
                        report.bytes += data.len() as u64;
                    }
                    Err(_) => {
                        let skipped = (f.disk.clone(), SkipReason::Unreadable);
                        report.skipped.push(skipped);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Says which file could not be read.
fn with_path(e: Error, path: &Path) -> Error {
    match e {
        Error::Io(e) => Error::Io(std::io::Error::new(
            e.kind(),
            format!("{}: {e}", path.display()),
        )),
        e => e,
    }
}
