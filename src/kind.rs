//! Finds out what kind of data a file has, by how it starts.

/// How to put a file into blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Together with other files, so that they can use what they have in common.
    Mixed,
    /// A JPEG picture, which gets a block of its own.
    Jpeg,
    /// A picture or video that is packed so well that nothing can make it smaller. It gets blocks
    /// of its own too, so that nothing else has to be unpacked to read it.
    Packed,
}

impl Kind {
    /// Files that are smaller than this are always `Mixed`. This is also how much of a file there
    /// must be to find out its kind.
    pub(crate) const SMALLEST: usize = 1 << 13;

    pub(crate) fn of(start: &[u8]) -> Self {
        if start.len() < Self::SMALLEST {
            Kind::Mixed
        } else if start.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Kind::Jpeg
        } else if is_packed(start) {
            Kind::Packed
        } else {
            Kind::Mixed
        }
    }
}

/// `start` has at least 12 bytes.
fn is_packed(start: &[u8]) -> bool {
    let kind = &start[8..12];
    match &start[4..8] {
        // AVIF, HEIC and MP4. QuickTime is not here, because it can have data that is not packed.
        b"ftyp" => matches!(
            kind,
            b"avif"
                | b"avis"
                | b"mif1"
                | b"msf1"
                | b"heic"
                | b"heix"
                | b"isom"
                | b"iso2"
                | b"iso4"
                | b"iso5"
                | b"iso6"
                | b"avc1"
                | b"mp41"
                | b"mp42"
                | b"M4A "
                | b"M4V "
        ),
        // JPEG XL, which has two ways to start.
        b"JXL " => start.starts_with(&[0, 0, 0, 12]) && kind == b"\r\n\x87\n",
        _ => start.starts_with(&[0xFF, 0x0A]) || start.starts_with(b"RIFF") && kind == b"WEBP",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        let of = |start: &[u8]| {
            let mut data = start.to_vec();
            data.resize(Kind::SMALLEST, 0);
            assert_eq!(Kind::of(&data[1..]), Kind::Mixed);
            Kind::of(&data)
        };
        assert_eq!(of(b"\xFF\xD8\xFF\xE0\0\x10JFIF"), Kind::Jpeg);
        for start in [
            &b"\0\0\0\x20ftypavif"[..],
            b"\0\0\0\x18ftypmp42",
            b"RIFF\0\x01\0\0WEBPVP8 ",
            b"\0\0\0\x0CJXL \r\n\x87\n",
            b"\xFF\x0A\0",
        ] {
            assert_eq!(of(start), Kind::Packed, "{start:?}");
        }
        for start in [
            &b"RIFF\0\x01\0\0WAVEfmt "[..],
            b"\0\0\0\x14ftypqt  ",
            b"\x89PNG\r\n\x1A\n",
            b"\xFF\xFB\x90",
            b"",
        ] {
            assert_eq!(of(start), Kind::Mixed, "{start:?}");
        }
    }
}
