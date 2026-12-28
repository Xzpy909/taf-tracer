use std::fmt;

/// Why something was left out of an archive, or of the folder that it is unpacked to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SkipReason {
    /// The name could lead out of the folder, or is not possible on this system.
    UnsafePath,
    /// The link points out of the folder.
    UnsafeLink,
    /// Another entry of the archive has this name, apart from upper and lower case, and this system
    /// does not tell them apart.
    NameTaken,
    /// The system does not allow making links here.
    LinkRefused,
    /// The name, or the target of a link, is not valid Unicode text.
    InvalidName,
    /// It is a device or something else that is not a file, a folder or a link.
    NotAFile,
    /// It could not be opened, for example because it belongs to someone else.
    Unreadable,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SkipReason::UnsafePath => "the path is not safe",
            SkipReason::UnsafeLink => "the link points out of the folder",
            SkipReason::NameTaken => "another entry has this name, apart from upper and lower case",
            SkipReason::LinkRefused => "the system does not allow links here",
            SkipReason::InvalidName => "the name is not valid text",
            SkipReason::NotAFile => "it is not a file, a folder or a link",
            SkipReason::Unreadable => "it cannot be opened",
        })
    }
}
