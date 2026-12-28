//! Notices when files have the same data.
//!
//! Most files are the only ones of their size, and need nothing of this. For the others, the
//! checksum of the format is not enough: it is short, and it is easy to make two files that have
//! the same one. BLAKE2b with 256 bits makes sure that it is really the same data.

use blake2::digest::consts::U32;
use blake2::{Blake2b, Digest};
use std::io::{self, Read, Seek, SeekFrom};

pub(crate) type Sum = [u8; 32];

#[derive(Default)]
pub(crate) struct Summer(Blake2b<U32>);

impl Summer {
    pub(crate) fn add(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub(crate) fn finish(self) -> Sum {
        self.0.finalize().into()
    }
}

pub(crate) fn sum(data: &[u8]) -> Sum {
    let mut s = Summer::default();
    s.add(data);
    s.finish()
}

/// The sum of everything that can be read.
pub(crate) fn sum_all(mut from: impl Read) -> io::Result<Sum> {
    let mut s = Summer::default();
    let mut buf = vec![0; 1 << 18];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(s.finish()),
            Ok(n) => s.add(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// The sum of a few places of a file. If this is different, nothing else has to be read to know
/// that files are not the same.
pub(crate) fn sum_places(mut file: impl Read + Seek, size: u64) -> io::Result<Sum> {
    const PLACE: usize = 1 << 12;
    let mut s = Summer::default();
    let mut buf = [0; PLACE];
    let last = size.saturating_sub(PLACE as u64);
    for start in [0, last / 2, last] {
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)?;
        s.add(&buf);
    }
    Ok(s.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn sums() {
        let data: Vec<u8> = (0..1_000_000u32)
            .map(|i| (i.wrapping_mul(i) >> 7) as u8)
            .collect();
        assert_eq!(sum_all(&data[..]).unwrap(), sum(&data));
        let places = |d: &[u8]| sum_places(Cursor::new(d), d.len() as u64).unwrap();
        for i in [0, 500_000, 999_999] {
            let mut other = data.clone();
            other[i] ^= 1;
            assert_ne!(sum(&other), sum(&data));
            assert_ne!(places(&other), places(&data));
        }
        assert!(sum_places(Cursor::new(&data[..100]), 100).is_err());
    }
}
