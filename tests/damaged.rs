//! Damaged archives give errors, and never a panic or wrong data.

mod common;

use common::*;
use std::io::{Cursor, Read};
use taf_tracer::*;

fn files() -> [Vec<u8>; 4] {
    [text(20_000), program(20_000), vec![0; 5000], noise(500)]
}

fn pack(profile: Profile) -> Vec<u8> {
    let options = WriteOptions::default().profile(profile);
    let mut w = ArchiveWriter::new(Vec::new(), &options).unwrap();
    for (i, data) in files().iter().enumerate() {
        w.add_file(&i.to_string(), &FileOptions::default(), &data[..])
            .unwrap();
    }
    w.finish().unwrap()
}

/// Reads everything. Returns whether there was no error.
fn is_fine(data: Vec<u8>, files: &[Vec<u8>]) -> bool {
    let Ok(archive) = Archive::from_reader(Cursor::new(data), Limits::default()) else {
        return false;
    };
    let mut fine = true;
    let mut walk = archive.walk();
    for file in files {
        walk.next_entry().unwrap();
        let mut out = Vec::new();
        match walk.read_to_end(&mut out) {
            Ok(_) => assert!(out == *file),
            Err(_) => fine = false,
        }
    }
    fine
}

#[test]
fn changed_bytes() {
    let files = files();
    for profile in PROFILES.into_iter().chain([Profile::Game]) {
        let good = pack(profile);
        assert!(is_fine(good.clone(), &files));
        let mut r = Random(1);
        let mut unnoticed = 0;
        // The slowest profile gets fewer rounds.
        let rounds = if profile == Profile::Smallest {
            20
        } else {
            400
        };
        for i in 0..rounds {
            let mut bad = good.clone();
            // The start of the packed data has most of what can go wrong.
            let end = if i % 2 == 0 { bad.len() } else { 400 };
            for _ in 0..1 + r.below(3) {
                let at = r.below(end);
                bad[at] ^= 1 + r.below(255) as u8;
            }
            if bad == good {
                continue;
            }
            // A few bits of the packed data do not matter, such as those after the last code in
            // a byte. `is_fine` has checked that the unpacked data is right then.
            unnoticed += is_fine(bad, &files) as usize;
        }
        assert!(unnoticed <= rounds / 50, "{profile:?}: {unnoticed}");
    }
}

#[test]
fn changed_pictures() {
    let (names, files): (Vec<_>, Vec<_>) = pictures().into_iter().unzip();
    let mut w = ArchiveWriter::new(Vec::new(), &WriteOptions::default()).unwrap();
    for (name, data) in names.iter().zip(&files) {
        w.add_file(name, &FileOptions::default(), &data[..])
            .unwrap();
    }
    let good = w.finish().unwrap();
    assert!(is_fine(good.clone(), &files));
    let mut r = Random(4);
    let mut unnoticed = 0;
    for i in 0..600 {
        let mut bad = good.clone();
        // The start of the first picture has its sizes and codes.
        let end = if i % 2 == 0 { bad.len() } else { 700 };
        for _ in 0..1 + r.below(3) {
            bad[16 + r.below(end - 16)] = r.next() as u8;
        }
        // Lepton has a few bytes that say nothing about the picture, such as its own version.
        unnoticed += is_fine(bad, &files) as usize;
    }
    assert!(unnoticed <= 30, "{unnoticed}");
}

#[test]
fn cut_off() {
    let files = files();
    for profile in [Profile::Fast, Profile::Normal] {
        let good = pack(profile);
        for n in (0..good.len())
            .step_by(37)
            .chain(good.len() - 60..good.len())
        {
            assert!(!is_fine(good[..n].to_vec(), &files), "{n}");
        }
        let mut longer = good.clone();
        longer.push(0);
        assert!(!is_fine(longer, &files));
    }
}

#[test]
fn other_blocks_can_still_be_read() {
    let options = WriteOptions::default().block_size(1 << 16);
    let mut w = ArchiveWriter::new(Vec::new(), &options).unwrap();
    let data: Vec<_> = (0..6).map(|i| noise((1 << 16) - i)).collect();
    for (i, data) in data.iter().enumerate() {
        w.add_file(&i.to_string(), &FileOptions::default(), &data[..])
            .unwrap();
    }
    let mut packed = w.finish().unwrap();
    packed[(1 << 16) * 5 / 2] ^= 1;
    let archive = Archive::from_reader(Cursor::new(packed), Limits::default()).unwrap();
    let mut walk = archive.walk();
    for (i, data) in data.iter().enumerate() {
        walk.next_entry();
        let mut out = Vec::new();
        let result = walk.read_to_end(&mut out);
        match i {
            2 => assert!(result.is_err()),
            // A little of this one is in the same block, or not.
            3 => {}
            _ => assert!(result.is_ok() && out == *data, "{i}"),
        }
    }
}

#[test]
fn wrong_files() {
    let open = |d: &[u8]| Archive::from_reader(Cursor::new(d.to_vec()), Limits::default());
    for d in [&b""[..], b"PK\x03\x04", &[0; 100]] {
        assert!(matches!(open(d), Err(Error::NotAnArchive)));
    }
}

/// The archives of `tests/data`, without and with a password and recovery data.
fn examples() -> Vec<Vec<u8>> {
    let data = data_folder();
    ["fast.taf", "encrypted.taf", "recovery.taf"]
        .iter()
        .flat_map(|name| ["", "version3", "older"].map(|f| data.join(f).join(name)))
        .map(|path| std::fs::read(path).unwrap())
        .collect()
}

fn error(data: &[u8], password: Option<&str>) -> Error {
    let reader = Cursor::new(data.to_vec());
    let limits = Limits::default();
    match password {
        Some(p) => Archive::from_reader_with_password(reader, &p.into(), limits),
        None => Archive::from_reader(reader, limits),
    }
    .err()
    .unwrap()
}

#[test]
fn too_new() {
    // Only the start of a later version is known. The rest can be anything, or missing.
    let start = |version: u16| {
        let mut d = examples()[0][..16].to_vec();
        d[8..10].copy_from_slice(&version.to_le_bytes());
        d
    };
    for version in [NEWEST_FORMAT + 1, 256, u16::MAX] {
        for rest in [0, 10, 40, 100, 5000] {
            let mut data = start(version);
            data[10..].fill(7);
            data.extend(noise(rest));
            for password in [None, Some("two words")] {
                let e = error(&data, password);
                assert!(matches!(e, Error::Version(v) if v == version), "{e}");
                assert!(e.is_too_new());
                assert!(e.to_string().contains("too new"), "{e}");
                // It stays the same when it goes through an error of the system.
                assert!(Error::from(std::io::Error::from(e)).is_too_new());
            }
        }
    }
    assert!(!error(b"PK", None).is_too_new());
}

/// A damaged version must not look like an archive that is too new, because an update of the
/// program would not help.
#[test]
fn damaged_version() {
    for good in examples() {
        for (at, bit) in (8..10).flat_map(|at| (0..8).map(move |bit| (at, bit))) {
            let mut bad = good.clone();
            bad[at] ^= 1 << bit;
            let e = error(&bad, Some("two words"));
            assert!(matches!(e, Error::Corrupt(_)), "{at} {bit}: {e}");
        }
    }
}

#[test]
fn limits() {
    let options = WriteOptions::default().profile(Profile::Normal);
    let mut w = ArchiveWriter::new(Vec::new(), &options).unwrap();
    let zeros = std::io::repeat(0).take(50_000_000);
    w.add_file("zeros", &FileOptions::default(), zeros).unwrap();
    let packed = w.finish().unwrap();
    assert!(packed.len() < 1000);
    let read = |limits: Limits| {
        let archive = Archive::from_reader(Cursor::new(packed.clone()), limits)?;
        std::io::copy(&mut archive.read_entry(0)?, &mut std::io::sink()).map_err(Error::from)
    };
    assert_eq!(read(Limits::default()).unwrap(), 50_000_000);
    let mut strict = Limits::default();
    strict.free_size = 1 << 20;
    assert!(matches!(read(strict), Err(Error::LimitExceeded(_))));
    let mut strict = Limits::default();
    strict.max_size = Some(49_999_999);
    assert!(matches!(read(strict), Err(Error::LimitExceeded(_))));
    let mut strict = Limits::default();
    strict.max_memory = 1 << 20;
    assert!(matches!(read(strict), Err(Error::LimitExceeded(_))));
}
