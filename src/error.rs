use crate::index::NEWEST_FORMAT;
use std::{fmt, io};

/// The result of an operation on an archive.
pub type Result<T> = std::result::Result<T, Error>;

/// What can go wrong with an archive.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// Reading or writing failed in the operating system.
    Io(io::Error),
    /// The file is not a TAF archive.
    NotAnArchive,
    /// The archive has this version of the format, which this version of the library cannot read.
    /// [`is_too_new`](Self::is_too_new) says whether a newer version of the library is needed.
    Version(u16),
    /// The archive is damaged. The text says what is wrong with it.
    Corrupt(&'static str),
    /// The data was unpacked, but its checksum is not the one stored in the archive.
    Checksum,
    /// The archive is encrypted, and no password was given.
    PasswordNeeded,
    /// The password is not the one of the archive.
    WrongPassword,
    /// The archive has no recovery data, or nothing is left of it.
    NoRecoveryData,
    /// Unpacking would exceed one of the [`Limits`](crate::Limits).
    LimitExceeded(&'static str),
    /// The caller asked for something impossible, such as an entry with an invalid name.
    InvalidInput(String),
}

impl Error {
    /// Whether the archive has a newer version of the format than
    /// [`NEWEST_FORMAT`](crate::NEWEST_FORMAT), so that only a newer version of the library can
    /// read it.
    ///
    /// Opening an archive finds this out before anything else, so it needs no password.
    pub fn is_too_new(&self) -> bool {
        matches!(self, Error::Version(v) if *v > NEWEST_FORMAT)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => e.fmt(f),
            Error::NotAnArchive => f.write_str("not a TAF archive"),
            Error::Version(v) if *v > NEWEST_FORMAT => write!(
                f,
                "the archive has version {v} of the format, which is too new for this program \
                 (it reads versions up to {NEWEST_FORMAT})"
            ),
            Error::Version(v) => write!(
                f,
                "the archive has version {v} of the format, from before the first stable release, \
                 which can no longer be read"
            ),
            Error::Corrupt(what) => write!(f, "the archive is damaged: {what}"),
            Error::Checksum => f.write_str("the archive is damaged: wrong checksum"),
            Error::PasswordNeeded => f.write_str("the archive needs a password"),
            Error::WrongPassword => f.write_str("the password is wrong"),
            Error::NoRecoveryData => {
                f.write_str("the archive has no recovery data, or nothing is left of it")
            }
            Error::LimitExceeded(what) => write!(f, "limit exceeded: {what}"),
            Error::InvalidInput(what) => f.write_str(what),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// Unwraps errors of this library that went through [`std::io::Read`].
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        match e.downcast::<Error>() {
            Ok(e) => e,
            Err(e) => Error::Io(e),
        }
    }
}

impl From<Error> for io::Error {
    fn from(e: Error) -> Self {
        match e {
            Error::Io(e) => e,
            e => io::Error::new(io::ErrorKind::InvalidData, e),
        }
    }
}

pub(crate) const EARLY_END: Error = Error::Corrupt("it ends too early");

pub(crate) fn corrupt<T>(what: &'static str) -> Result<T> {
    Err(Error::Corrupt(what))
}
