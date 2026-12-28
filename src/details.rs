//! Reads times, permissions and attributes of files on a disk.
//!
//! What another system does not have is left out: Windows has no permissions as in Unix, and the
//! other systems do not use the attributes and the creation time of Windows.

use crate::writer::FileOptions;
use std::fs::Metadata;

#[cfg(windows)]
mod windows {
    pub(super) const READ_ONLY: u32 = 1;
    pub(super) const HIDDEN: u32 = 2;
}

/// The details to store for a file or folder.
#[cfg(windows)]
pub(crate) fn read(m: &Metadata) -> FileOptions {
    let attributes = std::os::windows::fs::MetadataExt::file_attributes(m);
    FileOptions {
        modified: m.modified().ok(),
        created: m.created().ok(),
        mode: None,
        hidden: attributes & windows::HIDDEN != 0,
        read_only: attributes & windows::READ_ONLY != 0,
    }
}

/// The details to store for a file or folder.
#[cfg(not(windows))]
pub(crate) fn read(m: &Metadata) -> FileOptions {
    #[cfg(unix)]
    let mode = Some(std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o7777);
    #[cfg(not(unix))]
    let mode = None;
    FileOptions {
        modified: m.modified().ok(),
        mode,
        ..FileOptions::default()
    }
}
