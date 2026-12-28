//! Unpacks archives to a folder. The library extract-tracer does everything on the disk.

use crate::archive::{Archive, Walk};
use crate::entry::{Entry, EntryKind};
use crate::error::{Error, Result};
use extract_tracer::{Details, ExtractHandler, ExtractOptions, Extractor, Item, Kind};
use std::path::Path;

/// What [`Archive::extract`] did.
pub type ExtractReport = extract_tracer::ExtractReport<Error>;

impl Item for Entry {
    fn path(&self) -> &str {
        &self.path
    }

    fn kind(&self) -> Kind {
        match self.kind {
            EntryKind::File => Kind::File,
            EntryKind::Directory => Kind::Directory,
            EntryKind::Symlink => Kind::Symlink,
        }
    }

    fn link_target(&self) -> Option<&str> {
        self.link_target.as_deref()
    }

    fn details(&self) -> Details {
        Details {
            modified: self.modified,
            created: self.created,
            mode: self.mode,
            hidden: self.hidden,
            read_only: self.read_only,
        }
    }
}

impl Archive {
    /// Unpacks everything to a folder, which is made if it does not exist.
    ///
    /// Nothing is written outside of the folder. Entries that would do that are left out, and
    /// listed in the report. After an error, the files that were complete before it stay.
    ///
    /// If a file is damaged, this stops there, unless [`ExtractOptions::keep_going`] is set.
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
        self.extract_with(folder, options, &mut wanted)
    }

    /// Unpacks what `handler` wants, like [`extract`](Self::extract). It also decides what to do
    /// with files that exist, and gets to know how far this is.
    ///
    /// Stopping can take as long as unpacking a block, which is only long for
    /// [`Profile::Smallest`](crate::Profile::Smallest).
    pub fn extract_with(
        &self,
        folder: impl AsRef<Path>,
        options: &ExtractOptions,
        handler: &mut dyn ExtractHandler<Entry>,
    ) -> Result<ExtractReport> {
        let mut x = Extractor::new(folder, options)?;
        let result = extract(self.walk(), &mut x, handler);
        x.finish(result, handler)
    }
}

fn extract(
    mut walk: Walk,
    x: &mut Extractor<Entry, Error>,
    handler: &mut dyn ExtractHandler<Entry>,
) -> Result<()> {
    // Whether the data that `x` has is that of the entry before.
    let mut is_same = false;
    while !x.is_stopped()
        && let Some(entry) = walk.next_entry()
    {
        is_same &= entry.is_copy;
        if !handler.wanted(entry) {
            continue;
        }
        let entry = entry.clone();
        x.keep_data(walk.has_copy());
        if is_same && x.has_data() {
            // It does not have to be unpacked again.
            match walk.use_again(entry.size) {
                Ok(()) => x.entry_again(&entry, handler)?,
                Err(e) => x.fail(&entry, e)?,
            }
        } else {
            x.entry(&entry, &mut walk, handler)?;
            is_same = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::fs;
    use std::io;
    use std::path::PathBuf;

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

    /// The data of a copy must not be that of another file, whatever is left out.
    #[test]
    fn copies_of_what_is_left_out() {
        let copy = |path: &str| {
            let mut e = file(path, 1);
            e.is_copy = true;
            e
        };
        let entries = vec![
            file("a", 1),
            copy("a2"),
            file("b", 1),
            copy("b2"),
            copy("b3"),
        ];
        let archive = craft(entries, b"12");
        for (n, left_out) in [&["b"][..], &["a2", "b"], &["a", "b2"], &["b", "b2"]]
            .into_iter()
            .enumerate()
        {
            let folder = Folder::new(&format!("left-out-{n}"));
            let out = folder.0.join("out");
            let options = ExtractOptions::default();
            let report = archive
                .extract_if(&out, &options, |e| !left_out.contains(&&e.path[..]))
                .unwrap();
            assert_eq!(report.files, 5 - left_out.len() as u64);
            for item in fs::read_dir(&out).unwrap() {
                let path = item.unwrap().path();
                let is_a = path.file_name().unwrap().to_str().unwrap().starts_with('a');
                assert_eq!(fs::read(path).unwrap(), if is_a { b"1" } else { b"2" });
            }
        }
    }
}
