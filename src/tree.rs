//! Adds files and folders from a disk to an archive.

use crate::details;
use crate::error::{Error, Result};
use crate::parallel;
use crate::same::{self, Sum, Summer};
use crate::writer::{ArchiveWriter, FileOptions};
use extract_tracer::SkipReason;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, Write};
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
    /// How many of the files have the same data as another one, and so need almost no space.
    pub copies: u64,
    /// What was left out.
    pub skipped: Vec<(PathBuf, SkipReason)>,
}

struct Found {
    disk: PathBuf,
    name: String,
    options: FileOptions,
    size: u64,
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
        wanted: impl FnMut(&Path) -> bool,
    ) -> Result<TreeReport> {
        self.add_trees_if(&[(disk.as_ref().to_owned(), name.to_owned())], wanted)
    }

    /// Adds several files and folders, each with its path in the archive, like
    /// [`add_tree_if`](Self::add_tree_if).
    ///
    /// This is better than adding them one by one, because it puts similar files of all of them
    /// next to each other, and only finds files with the same data that are added together.
    pub fn add_trees_if(
        &mut self,
        trees: &[(PathBuf, String)],
        mut wanted: impl FnMut(&Path) -> bool,
    ) -> Result<TreeReport> {
        let mut report = TreeReport::default();
        let mut files = Vec::new();
        let mut open: Vec<_> = trees.iter().rev().cloned().collect();
        while let Some((disk, name)) = open.pop() {
            if !wanted(&disk) {
                continue;
            }
            let m = fs::symlink_metadata(&disk).map_err(|e| with_path(e.into(), &disk))?;
            let kind = m.file_type();
            let found = Found {
                options: details::read(&m),
                size: m.len(),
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
        let mut same = Same::new(&files);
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
                    Ok(file) => self
                        .add_large(first, file, &mut same, report)
                        .map_err(|e| with_path(e, &first.disk))?,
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
                let sum = same.sizes.contains(&f.size).then(|| same::sum(&data));
                std::io::Result::Ok((data, sum))
            });
            for (f, data) in group.iter().zip(data) {
                let Ok((data, sum)) = data else {
                    let skipped = (f.disk.clone(), SkipReason::Unreadable);
                    report.skipped.push(skipped);
                    continue;
                };
                report.files += 1;
                report.bytes += data.len() as u64;
                if let Some(original) = sum.and_then(|s| same.files.get(&s)) {
                    self.add_copy(&f.name, &f.options, *original)?;
                    report.copies += 1;
                    continue;
                }
                self.start_file(&f.name, &f.options)?;
                self.write_data(&data)?;
                if let Some(sum) = sum {
                    same.files.insert(sum, self.last_entry());
                }
            }
        }
        Ok(())
    }

    /// Adds a file that is not read into memory.
    fn add_large(
        &mut self,
        found: &Found,
        mut file: File,
        same: &mut Same,
        report: &mut TreeReport,
    ) -> Result<()> {
        report.files += 1;
        let Some(places) = same.places.get(&found.disk) else {
            report.bytes += self.add_file(&found.name, &found.options, file)?;
            return Ok(());
        };
        // Only if one like this was there before, it is worth it to read the file twice.
        if !same.places_seen.insert(*places) {
            if let Some(original) = same.files.get(&same::sum_all(&file)?) {
                report.bytes += self.add_copy(&found.name, &found.options, *original)?;
                report.copies += 1;
                return Ok(());
            }
            file.rewind()?;
        }
        let mut sum = Summer::default();
        report.bytes += self.add_file_with(&found.name, &found.options, file, |d| sum.add(d))?;
        // This is the sum of what is in the archive, even if the file is changing.
        same.files.entry(sum.finish()).or_insert(self.last_entry());
        Ok(())
    }
}

/// What is known about files that could be the same.
struct Same {
    /// The sizes that more than one file has.
    sizes: HashSet<u64>,
    /// For large files that could be the same as another one: a sum of a few places in them.
    places: HashMap<PathBuf, Sum>,
    places_seen: HashSet<Sum>,
    /// The numbers of the entries with this data.
    files: HashMap<Sum, usize>,
}

impl Same {
    fn new(files: &[Found]) -> Self {
        let mut seen = HashSet::new();
        // There is nothing to save for empty files.
        let sizes = files.iter().map(|f| f.size).filter(|s| *s > 0);
        let sizes: HashSet<u64> = sizes.filter(|s| !seen.insert(*s)).collect();
        let is_candidate = |f: &&Found| f.size > SMALL && sizes.contains(&f.size);
        let large: Vec<&Found> = files.iter().filter(is_candidate).collect();
        let places = parallel::map(&large, |f| {
            let places = same::sum_places(File::open(&f.disk)?, f.size)?;
            // The size is a part of it.
            std::io::Result::Ok(same::sum(&[&places[..], &f.size.to_le_bytes()].concat()))
        });
        let mut counts = HashMap::new();
        for sum in places.iter().flatten() {
            *counts.entry(*sum).or_insert(0) += 1;
        }
        // If a file cannot be read, that will be noticed when it is added.
        let places = large
            .iter()
            .zip(places)
            .filter_map(|(f, sum)| Some((f.disk.clone(), sum.ok()?)))
            .filter(|(_, sum)| counts[sum] > 1)
            .collect();
        Same {
            sizes,
            places,
            places_seen: HashSet::new(),
            files: HashMap::new(),
        }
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
