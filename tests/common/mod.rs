//! Data to pack, and folders to unpack to.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use taf_tracer::Profile;

pub const PROFILES: [Profile; 6] = [
    Profile::Stored,
    Profile::Fastest,
    Profile::Fast,
    Profile::Normal,
    Profile::Small,
    Profile::Smallest,
];

/// Simple random numbers, which are the same each time.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(0x5851_F42D_4C95_7F2D)
            .wrapping_add(0x1405_7B7E_F767_814F);
        let x = self.0;
        (x ^ x >> 32).wrapping_mul(0x9E37_79B1_85EB_CA87) >> 16
    }

    pub fn below(&mut self, n: usize) -> usize {
        self.next() as usize % n
    }
}

/// Something like text, with words that come again and again.
pub fn text(size: usize) -> Vec<u8> {
    const WORDS: [&str; 12] = [
        "Whiplash",
        "Moonforge",
        "Calypso",
        "the",
        "a",
        "remaster",
        "of",
        "track",
        "and",
        "side",
        "session",
        "loud",
    ];
    let mut r = Random(size as u64);
    let mut out = Vec::new();
    while out.len() < size {
        out.extend_from_slice(WORDS[r.below(12) * r.below(12) / 11].as_bytes());
        match r.below(12) {
            0 => out.extend_from_slice(b".\n"),
            1 => out.extend_from_slice(format!(" {}", r.below(3000)).as_bytes()),
            _ => out.push(b' '),
        }
    }
    out.truncate(size);
    out
}

pub fn noise(size: usize) -> Vec<u8> {
    let mut r = Random(size as u64 + 1);
    (0..size).map(|_| r.next() as u8).collect()
}

/// Something like a program for x86, with calls to a few functions.
pub fn program(size: usize) -> Vec<u8> {
    let mut r = Random(size as u64 + 2);
    let mut out = b"\x7FELF\x02\x01\x01\0\0\0\0\0\0\0\0\0\x03\0\x3E\0".to_vec();
    while out.len() < size {
        out.extend_from_slice(&[0x48, 0x89, 0x40 | r.below(8) as u8, r.below(4) as u8 * 8]);
        if r.below(3) == 0 {
            let target = r.below(50) as i32 * 1000;
            out.push(0xE8);
            out.extend_from_slice(&(target - out.len() as i32 - 4).to_le_bytes());
        }
    }
    out.truncate(size);
    out
}

/// A sound file with two channels of 16 bits.
pub fn sound(size: usize) -> Vec<u8> {
    let mut out = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0".to_vec();
    out.extend_from_slice(&44_100u32.to_le_bytes());
    out.extend_from_slice(&176_400u32.to_le_bytes());
    out.extend_from_slice(&[4, 0, 16, 0]);
    let mut r = Random(3);
    let mut t = 0.0f64;
    while out.len() < size {
        t += 0.02;
        for x in [t.sin(), (t * 1.5).sin()] {
            let v = (x * 9000.0) as i16 + r.below(16) as i16;
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    out.truncate(size);
    out
}

/// The folder `tests/data`.
pub fn data_folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data")
}

/// The names and data of some small JPEG pictures.
pub fn pictures() -> Vec<(String, Vec<u8>)> {
    ["color.jpg", "progressive.jpg", "gray.jpg"]
        .map(|name| {
            let data = fs::read(data_folder().join("pictures").join(name)).unwrap();
            (name.to_owned(), data)
        })
        .into()
}

/// A folder for a test, which is deleted at the end.
pub struct Folder(PathBuf);

impl Folder {
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("taf-tracer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Folder(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
