//! Reads and writes the Tracer Archive Format (`.taf`), which stores files and folders in less
//! space.
//!
//! [`ArchiveWriter`] makes an archive. Its [`Profile`] says whether it should be fast or small.
//! [`Archive`] reads one. Both use all processors, and the archive can be larger than the memory.
//!
//! ```no_run
//! use taf_tracer::{Archive, ArchiveWriter, ExtractOptions, Profile, WriteOptions};
//!
//! # fn main() -> taf_tracer::Result<()> {
//! let options = WriteOptions::default().profile(Profile::Fast);
//! let mut archive = ArchiveWriter::create("album.taf", &options)?;
//! let report = archive.add_tree("Moonforge", "Moonforge")?;
//! for (path, reason) in &report.skipped {
//!     eprintln!("skipped {}: {reason}", path.display());
//! }
//! archive.finish()?;
//!
//! let archive = Archive::open("album.taf")?;
//! for entry in archive.entries() {
//!     println!("{} ({} bytes)", entry.path, entry.size);
//! }
//! let report = archive.extract("copy", &ExtractOptions::default())?;
//! for (path, reason) in &report.skipped {
//!     eprintln!("skipped {path}: {reason}");
//! }
//! # Ok(())
//! # }
//! ```
//!
//! [`WriteOptions::password`] encrypts an archive, with the names of its files, and
//! [`Archive::open_with_password`] opens it.
//!
//! [`Recovery`] adds recovery data to an archive, so that it can be repaired if some of it gets
//! damaged later.
//!
//! Archives can come from strangers, so no part of them is trusted: damaged ones give an
//! [`Error`], and [`Limits`] protect against small archives that unpack to enormous files.
//!
//! An archive can also be too new for this version of the library. [`Error::is_too_new`] tells this
//! apart from damage, also for encrypted archives and without their password, so that a program can
//! offer to update itself:
//!
//! ```no_run
//! use taf_tracer::{Archive, Error, NEWEST_FORMAT};
//!
//! match Archive::open("album.taf") {
//!     Err(Error::Version(v)) if v > NEWEST_FORMAT => {
//!         println!("This archive has format {v}, and this program only knows {NEWEST_FORMAT}.");
//!     }
//!     Err(Error::PasswordNeeded) => println!("This archive needs a password."),
//!     Err(e) => println!("{e}"),
//!     Ok(archive) => println!("{} entries", archive.entries().len()),
//! }
//! ```
//!
//! The format can still change. Until the first stable release, do not keep your only copy of
//! something in it.

#![deny(unsafe_code)]

mod archive;
mod codec;
mod crypt;
mod details;
mod entry;
mod error;
mod extract;
mod filter;
mod hash;
mod helpers;
mod index;
mod kind;
mod parallel;
mod recovery;
mod same;
mod tree;
mod writer;

pub use archive::{Archive, Limits, Walk};
pub use crypt::Password;
pub use entry::{Entry, EntryKind};
pub use error::{Error, Result};
pub use extract::ExtractReport;
pub use extract_tracer::{Existing, ExtractHandler, ExtractOptions, SkipReason, Stop};
pub use index::NEWEST_FORMAT;
pub use recovery::{Recovery, RecoveryReport};
pub use tree::TreeReport;
pub use writer::{ArchiveWriter, FileOptions, Profile, WriteOptions};
