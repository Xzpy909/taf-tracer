//! Archives come out as they went in.

mod common;

use common::*;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::time::{Duration, SystemTime};
use taf_tracer::*;

fn samples() -> Vec<(String, Vec<u8>)> {
    let mut all = vec![
        ("empty".to_owned(), Vec::new()),
        ("one".to_owned(), vec![7]),
        ("zeros".to_owned(), vec![0; 700_000]),
        ("song.wav".to_owned(), sound(100_000)),
        ("noise".to_owned(), noise(150_000)),
        ("Moonforge/player".to_owned(), program(300_000)),
        ("Moonforge/notes.txt".to_owned(), text(400_000)),
    ];
    // The same again, so that there are matches from far away.
    all.push(("copy".to_owned(), all[4].1.clone()));
    for n in 2..40 {
        all.push((format!("small/{n}"), text(n * 3 % 50)));
    }
    all
}

fn pack(files: &[(String, Vec<u8>)], options: &WriteOptions) -> Vec<u8> {
    let mut w = ArchiveWriter::new(Vec::new(), options).unwrap();
    for (name, data) in files {
        let n = w.add_file(name, &FileOptions::default(), &data[..]);
        assert_eq!(n.unwrap(), data.len() as u64);
    }
    w.finish().unwrap()
}

fn open(data: Vec<u8>) -> Archive {
    Archive::from_reader(Cursor::new(data), Limits::default()).unwrap()
}

fn check(archive: &Archive, files: &[(String, Vec<u8>)]) {
    assert_eq!(archive.entries().len(), files.len());
    let mut walk = archive.walk();
    for (name, data) in files {
        let e = walk.next_entry().unwrap();
        assert_eq!((&e.path, e.size), (name, data.len() as u64));
        let mut out = Vec::new();
        walk.read_to_end(&mut out).unwrap();
        assert!(out == *data, "{name}");
    }
    assert!(walk.next_entry().is_none());
}

#[test]
fn all_profiles() {
    let files = samples();
    let total: usize = files.iter().map(|f| f.1.len()).sum();
    let mut last = usize::MAX;
    for profile in PROFILES {
        let options = WriteOptions::default().profile(profile);
        let packed = pack(&files, &options);
        check(&open(packed.clone()), &files);
        assert!(packed.len() < last, "{profile:?} is not smaller");
        assert!(profile == Profile::Stored || packed.len() < total / 2);
        last = packed.len();
        // Files that go over several blocks.
        let packed = pack(&files, &options.block_size(1 << 16));
        check(&open(packed), &files);
    }
}

#[test]
fn threads_do_not_change_the_archive() {
    let files = samples();
    for profile in [Profile::Fastest, Profile::Normal] {
        let options = WriteOptions::default().profile(profile).block_size(100_000);
        let one = pack(&files, &options.clone().threads(1));
        assert!(one == pack(&files, &options.clone().threads(7)));
        assert!(one == pack(&files, &options.max_memory(1)));
        let mut archive = open(one);
        archive.set_threads(1);
        check(&archive, &files);
    }
}

#[test]
fn single_entries() {
    let files = samples();
    let options = WriteOptions::default().profile(Profile::Fast);
    let archive = open(pack(&files, &options.block_size(1 << 16)));
    for (i, (_, data)) in files.iter().enumerate().rev() {
        let mut out = Vec::new();
        archive
            .read_entry(i)
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        assert!(out == *data);
    }
    assert!(archive.read_entry(files.len()).is_err());

    // Every other one, and only the start of some.
    let mut walk = archive.walk();
    for (i, (_, data)) in files.iter().enumerate() {
        walk.next_entry().unwrap();
        if i % 2 == 0 {
            let mut out = vec![0; data.len().min(70_000 * (i % 3))];
            walk.read_exact(&mut out).unwrap();
            assert!(out == data[..out.len()]);
        }
    }
}

#[test]
fn details() {
    let mut w = ArchiveWriter::new(Vec::new(), &WriteOptions::default()).unwrap();
    let old = SystemTime::UNIX_EPOCH - Duration::new(5, 250_000_000);
    let new = SystemTime::UNIX_EPOCH + Duration::new(1 << 33, 999_999_999);
    let options = FileOptions::default();
    w.add_directory("Calypso/", &options.clone().mode(0o750))
        .unwrap();
    w.start_file("Calypso/a", &options.clone().modified(old).mode(0o100_640))
        .unwrap();
    write!(w, "piece ").unwrap();
    write!(w, "by piece").unwrap();
    w.add_symlink("Calypso/b", "a", &options.clone().modified(new))
        .unwrap();
    // The link ended the file.
    assert!(w.write_all(b"x").is_err());
    for bad in [
        "",
        "/a",
        "a//b",
        "../a",
        "a/..",
        "./a",
        "a/",
        "a\0",
        "Calypso",
        "Calypso/a",
    ] {
        assert!(w.start_file(bad, &options).is_err(), "{bad}");
    }
    let archive = open(w.finish().unwrap());
    let [dir, file, link] = archive.entries() else {
        panic!("there should be three entries");
    };
    assert_eq!(
        (dir.path.as_str(), dir.mode, dir.modified),
        ("Calypso", Some(0o750), None)
    );
    assert!(dir.is_dir() && file.is_file());
    assert_eq!(
        (file.mode, file.modified, file.size),
        (Some(0o640), Some(old), 14)
    );
    assert_eq!((link.kind, link.modified), (EntryKind::Symlink, Some(new)));
    assert_eq!(link.link_target.as_deref(), Some("a"));
}

#[test]
fn empty_archive() {
    let archive = open(pack(&[], &WriteOptions::default()));
    assert!(archive.entries().is_empty());
}

#[test]
fn folders() {
    let folder = Folder::new("folders");
    let from = folder.path().join("from");
    fs::create_dir_all(from.join("deep/er")).unwrap();
    fs::create_dir_all(from.join("nothing here")).unwrap();
    let mut files: Vec<_> = (0..300)
        .map(|i| (format!("deep/{i}.txt"), text(i * 7)))
        .collect();
    files.push(("deep/er/large".into(), text(3_000_000)));
    files.push(("Größe".into(), noise(10)));
    for (name, data) in &files {
        fs::write(from.join(name), data).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("er/large", from.join("deep/link")).unwrap();

    let path = folder.path().join("a.taf");
    let mut w = ArchiveWriter::create(&path, &WriteOptions::default()).unwrap();
    let report = w.add_tree_if(&from, "", |p| !p.ends_with("7.txt")).unwrap();
    assert_eq!((report.files, report.skipped.len()), (301, 0));
    w.finish().unwrap();

    let to = folder.path().join("to");
    let archive = Archive::open(&path).unwrap();
    let options = ExtractOptions::default();
    let report = archive.extract(&to, &options).unwrap();
    assert_eq!((report.files, report.skipped.len()), (301, 0));
    for (name, data) in &files {
        if name == "deep/7.txt" {
            assert!(!to.join(name).exists());
            continue;
        }
        assert!(fs::read(to.join(name)).unwrap() == *data, "{name}");
        let time = |f: &std::path::Path| fs::metadata(f.join(name)).unwrap().modified().unwrap();
        assert_eq!(time(&from), time(&to));
    }
    assert!(to.join("nothing here").is_dir());
    let time = |f: &std::path::Path| fs::metadata(f.join("deep")).unwrap().modified().unwrap();
    assert_eq!(time(&from), time(&to));
    #[cfg(unix)]
    assert_eq!(
        fs::read_link(to.join("deep/link")).unwrap().to_str(),
        Some("er/large")
    );

    // Files that are there already are only replaced if that is wanted.
    fs::write(to.join("deep/8.txt"), "mine").unwrap();
    assert!(archive.extract(&to, &options).is_err());
    assert_eq!(fs::read(to.join("deep/8.txt")).unwrap(), b"mine");
    let _ = archive.extract(&to, &options.overwrite(true)).unwrap();
    assert!(fs::read(to.join("deep/8.txt")).unwrap() == text(56));
}

/// If this fails, the format has changed, and archives that exist cannot be read any more. Then
/// it needs a new version number. `TAF_WRITE_DATA=1 cargo test` writes the files again.
#[test]
fn format_stays_the_same() {
    let files = [
        ("notes.txt".to_owned(), text(9000)),
        ("player".to_owned(), program(6000)),
        ("song.wav".to_owned(), sound(4000)),
        ("noise".to_owned(), noise(300)),
    ];
    for profile in PROFILES {
        let name = format!("{profile:?}").to_lowercase();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/data")
            .join(format!("{name}.taf"));
        if std::env::var_os("TAF_WRITE_DATA").is_some() {
            fs::write(
                &path,
                pack(&files, &WriteOptions::default().profile(profile)),
            )
            .unwrap();
        }
        check(&Archive::open(&path).unwrap(), &files);
    }
}

/// The same for archives with a password. These are different each time they are made.
#[test]
fn encrypted_format_stays_the_same() {
    let files = [
        ("notes.txt".to_owned(), text(9000)),
        ("noise".to_owned(), noise(300)),
    ];
    let password = Password::from("Whiplash Größe");
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/encrypted.taf");
    if std::env::var_os("TAF_WRITE_DATA").is_some() {
        let options = WriteOptions::default().password(password.clone());
        fs::write(&path, pack(&files, &options)).unwrap();
    }
    let archive = Archive::open_with_password(&path, &password, Limits::default()).unwrap();
    assert!(archive.is_encrypted());
    check(&archive, &files);
    assert!(matches!(Archive::open(&path), Err(Error::PasswordNeeded)));
}

/// The same for recovery data. The archive must also stay what it was before.
#[test]
fn recovery_format_stays_the_same() {
    let files = [("notes.txt".to_owned(), text(90_000))];
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/recovery.taf");
    let options = WriteOptions::default().profile(Profile::Fast);
    if std::env::var_os("TAF_WRITE_DATA").is_some() {
        let mut file = std::io::Cursor::new(pack(&files, &options));
        Recovery::default().percent(20).add(&mut file).unwrap();
        fs::write(&path, file.into_inner()).unwrap();
    }
    let good = fs::read(&path).unwrap();
    let archive = Archive::open(&path).unwrap();
    assert!(archive.has_recovery() && archive.recovery_size() < good.len() as u64 / 2);
    check(&archive, &files);

    let mut bad = good.clone();
    bad[5000..9000].fill(0);
    let mut out = std::io::Cursor::new(Vec::new());
    let report = Recovery::default()
        .repair(&mut std::io::Cursor::new(bad), &mut out)
        .unwrap();
    assert_eq!((report.damaged, report.lost), (2, 0));
    assert!(out.into_inner() == good);
    // New recovery data is the same too.
    let own = good.len() - archive.recovery_size() as usize;
    let mut file = std::io::Cursor::new(good[..own].to_vec());
    Recovery::default().percent(20).add(&mut file).unwrap();
    assert!(file.into_inner() == good);
}
