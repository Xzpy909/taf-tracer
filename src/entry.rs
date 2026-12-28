use std::time::SystemTime;

/// What an [`Entry`] is. The numbers are part of the format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EntryKind {
    /// A file with data.
    File = 0,
    /// A folder.
    Directory = 1,
    /// A link to a path, relative to the folder of the link.
    Symlink = 2,
}

/// A file or something else in an archive, without its data.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Entry {
    /// The path, with `/` between its parts.
    ///
    /// Do not use this for a path on a disk without checking it: a damaged archive, or one from a
    /// stranger, could have `..` in it. [`Archive::extract`](crate::Archive::extract) takes care
    /// of that.
    pub path: String,
    /// What this is.
    pub kind: EntryKind,
    /// The size of the data.
    pub size: u64,
    /// Whether this file has the same data as the entry before it, which is a file too. Then the
    /// archive has this data only once.
    pub is_copy: bool,
    /// When it was modified.
    pub modified: Option<SystemTime>,
    /// When it was made. Only archives from Windows have this.
    pub created: Option<SystemTime>,
    /// Whether Windows hides it.
    pub hidden: bool,
    /// Whether Windows protects it from changes. For Unix, this is in [`mode`](Self::mode).
    pub read_only: bool,
    /// The permissions as in Unix, with the bits `0o7777`.
    pub mode: Option<u32>,
    /// Where a link points to.
    pub link_target: Option<String>,
}

impl Entry {
    pub(crate) fn new(path: String, kind: EntryKind) -> Self {
        Entry {
            path,
            kind,
            size: 0,
            is_copy: false,
            modified: None,
            created: None,
            hidden: false,
            read_only: false,
            mode: None,
            link_target: None,
        }
    }

    /// Whether this is a folder.
    pub fn is_dir(&self) -> bool {
        self.kind == EntryKind::Directory
    }

    /// Whether this is a file.
    pub fn is_file(&self) -> bool {
        self.kind == EntryKind::File
    }
}
