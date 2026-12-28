//! Times, permissions and attributes of files on a disk.
//!
//! What another system does not have is left out: Windows has no permissions as in Unix, and the
//! other systems do not use the attributes and the creation time of Windows.

use crate::entry::Entry;
use crate::error::Result;
use crate::writer::FileOptions;
use std::fs::{self, File, FileTimes, Metadata, OpenOptions};
use std::io;
use std::path::Path;

#[cfg(windows)]
mod windows {
    pub(super) const READ_ONLY: u32 = 1;
    pub(super) const HIDDEN: u32 = 2;
    /// The permission to change times and attributes.
    pub(super) const WRITE_ATTRIBUTES: u32 = 0x100;
    /// Without this, Windows does not open folders.
    pub(super) const FOLDERS_TOO: u32 = 0x0200_0000;
    pub(super) const DELETE_ON_CLOSE: u32 = 0x0400_0000;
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

/// Makes a file. This fails if something is there, even if it is a link.
pub(crate) fn new_file(path: &Path, _entry: &Entry) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    if _entry.hidden {
        // There is no safe function that hides a file later.
        std::os::windows::fs::OpenOptionsExt::attributes(&mut options, windows::HIDDEN);
    }
    options.open(path)
}

fn set_times(file: &File, entry: &Entry) {
    let mut times = FileTimes::new();
    if let Some(t) = entry.modified {
        times = times.set_modified(t);
    }
    #[cfg(windows)]
    if let Some(t) = entry.created {
        times = std::os::windows::fs::FileTimesExt::set_created(times, t);
    }
    // Some file systems cannot have every time, which is no reason to stop.
    let _ = file.set_times(times);
}

/// Sets the details of a file from `new_file`, when all of its data was written.
pub(crate) fn set(file: &File, entry: &Entry) -> Result<()> {
    set_times(file, entry);
    #[cfg(unix)]
    if let Some(mode) = entry.mode {
        use std::os::unix::fs::PermissionsExt;
        // Without the bits that would run a program as another user.
        file.set_permissions(fs::Permissions::from_mode(mode & 0o777))?;
    }
    #[cfg(windows)]
    if entry.read_only {
        // This has the other attributes too, so they stay.
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(true);
        // As with times, not all file systems have this.
        let _ = file.set_permissions(permissions);
    }
    Ok(())
}

/// Sets the details of a folder, when everything in it was written.
#[cfg(not(windows))]
pub(crate) fn set_folder(path: &Path, entry: &Entry) -> Result<()> {
    // Not all systems can open a folder.
    match File::open(path) {
        Ok(f) => set(&f, entry),
        Err(_) => Ok(()),
    }
}

/// Sets the details of a folder, when everything in it was written.
#[cfg(windows)]
pub(crate) fn set_folder(path: &Path, entry: &Entry) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    // Whoever may not change the details still gets the files. This changes the time, so it has to
    // be first.
    let attributes = (entry.hidden || entry.read_only).then(|| folder_attributes(path, entry));
    let mut options = OpenOptions::new();
    options
        .access_mode(windows::WRITE_ATTRIBUTES)
        .custom_flags(windows::FOLDERS_TOO);
    if let Ok(f) = options.open(path) {
        set_times(&f, entry);
    }
    if let Some(Ok(attributes)) = attributes {
        let _ = fs::set_permissions(path, attributes);
    }
    Ok(())
}

/// The standard library can only hide something when it makes a file. But it can give a folder all
/// attributes of a file, so this makes a hidden one for a moment.
#[cfg(windows)]
fn folder_attributes(path: &Path, entry: &Entry) -> io::Result<fs::Permissions> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut permissions = if entry.hidden {
        let mut options = OpenOptions::new();
        options
            .write(true)
            .create_new(true)
            .attributes(windows::HIDDEN)
            .custom_flags(windows::DELETE_ON_CLOSE);
        let name = format!(".taf-attributes-{}", std::process::id());
        options.open(path.join(name))?.metadata()?.permissions()
    } else {
        fs::metadata(path)?.permissions()
    };
    permissions.set_readonly(entry.read_only);
    Ok(permissions)
}

/// Removes a file or link. On Windows, this is not always possible if it is read-only.
pub(crate) fn remove_file(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let m = fs::symlink_metadata(path)?;
        let mut permissions = m.permissions();
        if !m.is_symlink() && permissions.readonly() {
            // The lint is about Unix.
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            fs::set_permissions(path, permissions)?;
        }
    }
    fs::remove_file(path)
}
