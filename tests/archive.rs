//! Archives come out as they went in.

mod common;

use common::*;
use std::fs;
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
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
    for (profile, size) in [
        (Profile::Fastest, 100_000),
        (Profile::Game, 1 << 18),
        (Profile::Normal, 100_000),
        // With fewer blocks than threads, the others help.
        (Profile::Normal, 1 << 24),
        (Profile::Small, 1 << 24),
    ] {
        let options = WriteOptions::default().profile(profile).block_size(size);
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

/// Counts how much is read.
struct Counted(Cursor<Vec<u8>>, Arc<AtomicUsize>);

impl Read for Counted {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.0.read(out)?;
        self.1.fetch_add(n, Relaxed);
        Ok(n)
    }
}

impl Seek for Counted {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

#[test]
fn single_entries_read_nothing_else() {
    // Each of them has two blocks, and cannot be packed.
    let files: Vec<_> = (0..9)
        .map(|i| (i.to_string(), noise(300_000 + i)))
        .collect();
    let options = WriteOptions::default().profile(Profile::Game);
    let count = Arc::new(AtomicUsize::new(0));
    let data = Counted(Cursor::new(pack(&files, &options)), count.clone());
    let archive = Archive::from_reader(data, Limits::default()).unwrap();
    for (i, (_, data)) in files.iter().enumerate() {
        count.store(0, Relaxed);
        let mut out = Vec::new();
        let mut walk = archive.read_entry(i).unwrap();
        walk.read_to_end(&mut out).unwrap();
        assert!(out == *data);
        assert_eq!(count.load(Relaxed), data.len());
        // It can still go on from there.
        if let Some((_, next)) = files.get(i + 1) {
            walk.next_entry().unwrap();
            out.clear();
            walk.read_to_end(&mut out).unwrap();
            assert!(out == *next);
        }
    }
}

#[test]
fn game_profile() {
    let mut files = samples();
    for (name, data) in odd_pictures() {
        files.push((format!("pictures/{name}"), data));
    }
    let options = WriteOptions::default().profile(Profile::Game);
    for options in [
        options.clone(),
        options.clone().block_size(1 << 16),
        options.clone().password("a b"),
    ] {
        let packed = Cursor::new(pack(&files, &options));
        let limits = Limits::default();
        let archive = Archive::from_reader_with_password(packed, &"a b".into(), limits).unwrap();
        check(&archive, &files);
        std::thread::scope(|s| {
            for start in 0..4 {
                let (archive, files) = (&archive, &files);
                s.spawn(move || {
                    for (i, (name, data)) in files.iter().enumerate().skip(start).step_by(3) {
                        let mut out = Vec::new();
                        let mut entry = archive.read_entry(i).unwrap();
                        entry.read_to_end(&mut out).unwrap();
                        assert!(out == *data, "{name}");
                    }
                });
            }
        });
    }
}

/// Single blocks are unpacked in the thread of the caller, which may not have much room.
#[test]
fn small_stack() {
    let mut files = pictures();
    files.push(("notes.txt".to_owned(), text(20_000)));
    files.push(("player".to_owned(), program(20_000)));
    for profile in PROFILES {
        let archive = open(pack(&files, &WriteOptions::default().profile(profile)));
        let count = files.len();
        let read = move || {
            for i in 0..count {
                io::copy(&mut archive.read_entry(i).unwrap(), &mut io::sink()).unwrap();
            }
        };
        let thread = std::thread::Builder::new().stack_size(1 << 18);
        thread.spawn(read).unwrap().join().unwrap();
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

/// Two files that are the same, large and small, and others that only look like it.
fn copies() -> Vec<(&'static str, Vec<u8>)> {
    let large = noise(3_000_000);
    // The same size, and the same in most places.
    let mut other = large.clone();
    other[1_000_000] ^= 1;
    let small = noise(5000);
    let mut close = small.clone();
    close[4000] ^= 1;
    vec![
        ("a/large.bin", large.clone()),
        ("a/notes.txt", small.clone()),
        ("a/empty", Vec::new()),
        ("b/large.bin", other),
        ("b/notes.txt", close),
        ("b/empty", Vec::new()),
        // Other kinds of files, so that these are not next to each other at first.
        ("c/copy.xyz", large.clone()),
        ("c/again.abc", large),
        ("c/copy.md", small),
    ]
}

#[test]
fn copies_are_stored_once() {
    let folder = Folder::new("copies");
    let from = folder.path().join("from");
    let files = copies();
    for (name, data) in &files {
        fs::create_dir_all(from.join(name).parent().unwrap()).unwrap();
        fs::write(from.join(name), data).unwrap();
    }
    let total: u64 = files.iter().map(|f| f.1.len() as u64).sum();
    let trees = ["a", "b", "c"].map(|n| (from.join(n), n.to_owned()));
    for (n, options) in [
        WriteOptions::default().profile(Profile::Stored),
        WriteOptions::default().profile(Profile::Normal),
        WriteOptions::default()
            .profile(Profile::Fastest)
            .block_size(1 << 16)
            .password("Whiplash"),
    ]
    .iter()
    .enumerate()
    {
        let mut w = ArchiveWriter::new(Vec::new(), options).unwrap();
        let report = w.add_trees_if(&trees, |_| true).unwrap();
        assert_eq!((report.files, report.copies), (9, 3));
        assert_eq!(report.bytes, total);
        let packed = w.finish().unwrap();
        assert!(packed.len() < 6_100_000, "{}", packed.len());

        // The files are exactly as large as what may be unpacked.
        let mut limits = Limits::default();
        limits.max_size = Some(total);
        let open = |limits: &Limits| {
            let data = Cursor::new(packed.clone());
            Archive::from_reader_with_password(data, &"Whiplash".into(), limits.clone()).unwrap()
        };
        let archive = open(&limits);
        let to = folder.path().join(format!("to{n}"));
        let report = archive.extract(&to, &ExtractOptions::default()).unwrap();
        assert_eq!((report.files, report.bytes), (9, total));
        for (name, data) in &files {
            assert!(fs::read(to.join(name)).unwrap() == *data, "{name}");
        }
        // Copies count too, or they could fill a disk.
        limits.max_size = Some(total - 1);
        let to = folder.path().join(format!("limit{n}"));
        let result = open(&limits).extract(to, &ExtractOptions::default());
        assert!(matches!(result, Err(Error::LimitExceeded(_))));

        // Each one on its own, without the others.
        let archive = open(&Limits::default());
        let copies = archive.entries().iter().filter(|e| e.is_copy).count();
        assert_eq!(copies, 3);
        let mut walk = archive.walk();
        for (i, e) in archive.entries().iter().enumerate() {
            walk.next_entry();
            let Some((name, data)) = files.iter().find(|f| f.0 == e.path) else {
                assert!(e.is_dir());
                continue;
            };
            assert_eq!(e.size, data.len() as u64);
            let mut out = Vec::new();
            walk.read_to_end(&mut out).unwrap();
            assert!(out == *data, "{name}");
            out.clear();
            let mut one = archive.read_entry(i).unwrap();
            one.read_to_end(&mut out).unwrap();
            assert!(out == *data, "{name}");
            let to = folder.path().join(format!("one{n}-{i}"));
            let options = ExtractOptions::default();
            let report = archive.extract_if(&to, &options, |e| e.path == *name);
            assert_eq!(report.unwrap().files, 1);
            assert!(fs::read(to.join(name)).unwrap() == *data, "{name}");
        }
    }
}

/// Details from Windows are in the archive on every system, and do no harm on others.
#[test]
fn windows_details() {
    let created = SystemTime::UNIX_EPOCH + Duration::new(1_000_000_000, 123_456_700);
    let modified = created - Duration::from_secs(1000);
    let all = FileOptions::default()
        .modified(modified)
        .created(created)
        .hidden(true)
        .read_only(true);
    let mut w = ArchiveWriter::new(Vec::new(), &WriteOptions::default()).unwrap();
    w.add_directory("Calypso", &all).unwrap();
    w.add_file("Calypso/a", &all, &b"one"[..]).unwrap();
    w.add_file("Calypso/b", &FileOptions::default(), &b"two"[..])
        .unwrap();
    let archive = open(w.finish().unwrap());
    let details: Vec<_> = archive
        .entries()
        .iter()
        .map(|e| (e.created, e.hidden, e.read_only))
        .collect();
    let (yes, no) = ((Some(created), true, true), (None, false, false));
    assert_eq!(details, [yes, yes, no]);

    let folder = Folder::new("windows-details");
    let _ = archive
        .extract(folder.path(), &ExtractOptions::default())
        .unwrap();
    // Also when files are replaced that are read-only.
    let options = ExtractOptions::default().overwrite(true);
    let _ = archive.extract(folder.path(), &options).unwrap();
    assert_eq!(fs::read(folder.path().join("Calypso/a")).unwrap(), b"one");
    let details = |name: &str| fs::metadata(folder.path().join(name)).unwrap();
    assert_eq!(details("Calypso/a").modified().unwrap(), modified);
    assert_eq!(details("Calypso").modified().unwrap(), modified);
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        for (name, expected) in [("Calypso", 3), ("Calypso/a", 3), ("Calypso/b", 0)] {
            let m = details(name);
            assert_eq!(m.file_attributes() & 3, expected, "{name}");
            assert_eq!(m.created().unwrap() == created, expected == 3, "{name}");
        }
        // Nothing is left of what this needed on the way.
        assert_eq!(
            fs::read_dir(folder.path().join("Calypso")).unwrap().count(),
            2
        );
        // They are read from the disk too.
        let mut w = ArchiveWriter::new(Vec::new(), &WriteOptions::default()).unwrap();
        let _ = w
            .add_tree(folder.path().join("Calypso"), "Calypso")
            .unwrap();
        for e in open(w.finish().unwrap()).entries() {
            let expected = !e.path.ends_with('b');
            assert_eq!((e.hidden, e.read_only), (expected, expected));
            assert_eq!(e.created == Some(created), expected);
        }
        // Otherwise the folder cannot be deleted.
        for name in ["Calypso", "Calypso/a"] {
            let mut p = details(name).permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            p.set_readonly(false);
            fs::set_permissions(folder.path().join(name), p).unwrap();
        }
    }
}

/// Where the archives for the next tests are, from this version of the format and the one before.
/// Only new ones can be written.
fn data_files(name: &str) -> [std::path::PathBuf; 3] {
    ["", "version3", "older"].map(|folder| data_folder().join(folder).join(name))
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
        let name = format!("{profile:?}.taf").to_lowercase();
        let paths = data_files(&name);
        if std::env::var_os("TAF_WRITE_DATA").is_some() {
            fs::write(
                &paths[0],
                pack(&files, &WriteOptions::default().profile(profile)),
            )
            .unwrap();
        }
        for path in paths {
            check(&Archive::open(&path).unwrap(), &files);
        }
    }
}

/// The same for copies and details of files.
#[test]
fn details_format_stays_the_same() {
    let [path, version3, _] = data_files("details.taf");
    let time = SystemTime::UNIX_EPOCH + Duration::new(1_000_000_000, 700);
    let options = FileOptions::default().modified(time).created(time);
    if std::env::var_os("TAF_WRITE_DATA").is_some() {
        let folder = Folder::new("data");
        let mut w = ArchiveWriter::create(&path, &WriteOptions::default()).unwrap();
        w.add_directory("Calypso", &options.clone().hidden(true))
            .unwrap();
        w.add_file("Calypso/a", &options.read_only(true), &b"one"[..])
            .unwrap();
        for name in ["x", "y"] {
            fs::write(folder.path().join(name), text(5000)).unwrap();
        }
        let _ = w.add_tree(folder.path(), "").unwrap();
        w.finish().unwrap();
    }
    for path in [path, version3] {
        let archive = Archive::open(path).unwrap();
        let [dir, a, x, y] = archive.entries() else {
            panic!("there should be four entries");
        };
        assert_eq!(
            (dir.hidden, dir.read_only, dir.created),
            (true, false, Some(time))
        );
        assert_eq!(
            (a.hidden, a.read_only, a.created),
            (false, true, Some(time))
        );
        assert_eq!(
            (x.is_copy, x.created, y.is_copy, y.size),
            (false, None, true, 5000)
        );
        let mut out = Vec::new();
        archive
            .read_entry(3)
            .unwrap()
            .read_to_end(&mut out)
            .unwrap();
        assert!(out == text(5000));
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
    let paths = data_files("encrypted.taf");
    if std::env::var_os("TAF_WRITE_DATA").is_some() {
        let options = WriteOptions::default().password(password.clone());
        fs::write(&paths[0], pack(&files, &options)).unwrap();
    }
    for path in paths {
        let archive = Archive::open_with_password(&path, &password, Limits::default()).unwrap();
        assert!(archive.is_encrypted());
        check(&archive, &files);
        assert!(matches!(Archive::open(&path), Err(Error::PasswordNeeded)));
    }
}

/// The same for recovery data. The archive must also stay what it was before.
#[test]
fn recovery_format_stays_the_same() {
    let files = [("notes.txt".to_owned(), text(90_000))];
    let paths = data_files("recovery.taf");
    let options = WriteOptions::default().profile(Profile::Fast);
    if std::env::var_os("TAF_WRITE_DATA").is_some() {
        let mut file = std::io::Cursor::new(pack(&files, &options));
        Recovery::default().percent(20).add(&mut file).unwrap();
        fs::write(&paths[0], file.into_inner()).unwrap();
    }
    for path in paths {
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
}

/// The same for pictures. If this fails, `lepton_jpeg` has changed, see `src/codec/jpeg.rs`.
#[test]
fn jpeg_format_stays_the_same() {
    let files = pictures();
    let [path, ..] = data_files("jpeg.taf");
    if std::env::var_os("TAF_WRITE_DATA").is_some() {
        fs::write(&path, pack(&files, &WriteOptions::default())).unwrap();
    }
    check(&Archive::open(&path).unwrap(), &files);
}

/// Pictures, and files that start like one but are damaged or something else.
fn odd_pictures() -> Vec<(String, Vec<u8>)> {
    let mut all = pictures();
    let color = all[0].1.clone();
    let mut add = |name: &str, data: Vec<u8>| all.push((name.to_owned(), data));
    add("notes.txt", text(3000));
    add("more behind it.jpg", [&color[..], &noise(5000)].concat());
    add("two.jpg", [&color[..], &color].concat());
    add("cut off.jpg", color[..color.len() * 2 / 3].to_vec());
    let mut hole = color.clone();
    hole[color.len() / 2..][..300].fill(0);
    add("hole.jpg", hole);
    add("start.jpg", color[..10].to_vec());
    add("not one.jpg", [&color[..3], &noise(20_000)].concat());
    add(
        "page.avif",
        [b"\0\0\0\x20ftypavif", &noise(30_000)[..]].concat(),
    );
    // Only the start says that nothing makes this smaller, but it must come back anyway.
    add(
        "text.webp",
        [b"RIFF\0\0\0\0WEBP", &text(200_000)[..]].concat(),
    );
    add("song.wav", sound(100_000));
    all
}

#[test]
fn pictures_come_back() {
    let files = odd_pictures();
    for profile in PROFILES {
        let options = WriteOptions::default().profile(profile);
        for options in [options.clone(), options.clone().block_size(1 << 16)] {
            let packed = pack(&files, &options);
            let kept = pack(&files, &options.clone().keep_jpeg(true));
            check(&open(kept.clone()), &files);
            match profile {
                Profile::Stored | Profile::Fastest | Profile::Fast => assert!(packed == kept),
                // Some of these files have the same parts, which only `kept` can use.
                _ => assert!(packed != kept, "{profile:?}"),
            }
            assert!(packed == pack(&files, &options.clone().threads(1)));
            assert!(packed == pack(&files, &options.clone().threads(7)));
            check(&open(packed), &files);
        }
    }
}

#[test]
fn pictures_get_smaller() {
    for (name, data) in pictures() {
        let packed = pack(&[(name.clone(), data.clone())], &WriteOptions::default());
        assert!(
            packed.len() < data.len() * 9 / 10,
            "{name}: {}",
            packed.len()
        );
    }
}

/// How the data arrives must not matter.
#[test]
fn pictures_in_pieces() {
    let files = odd_pictures();
    let options = WriteOptions::default().block_size(1 << 16);
    let packed = pack(&files, &options);
    for piece in [1, 1000, 8192, 100_000] {
        let mut w = ArchiveWriter::new(Vec::new(), &options).unwrap();
        for (name, data) in &files {
            w.start_file(name, &FileOptions::default()).unwrap();
            for d in data.chunks(piece) {
                w.write_all(d).unwrap();
            }
        }
        assert!(w.finish().unwrap() == packed, "{piece}");
    }
}

#[test]
fn pictures_with_password_and_copies() {
    let folder = Folder::new("pictures");
    let files = pictures();
    for (name, data) in &files {
        fs::write(folder.path().join(name), data).unwrap();
        fs::write(folder.path().join(format!("again {name}")), data).unwrap();
    }
    let password = Password::from("two words");
    let options = WriteOptions::default().password(password.clone());
    let mut w = ArchiveWriter::new(Vec::new(), &options).unwrap();
    assert_eq!(w.add_tree(folder.path(), "").unwrap().copies, 3);
    let packed = Cursor::new(w.finish().unwrap());
    let archive = Archive::from_reader_with_password(packed, &password, Limits::default()).unwrap();
    let mut walk = archive.walk();
    while let Some(e) = walk.next_entry() {
        let name = e.path.trim_start_matches("again ").to_owned();
        let mut out = Vec::new();
        walk.read_to_end(&mut out).unwrap();
        assert!(files.iter().any(|f| f.0 == name && f.1 == out), "{name}");
    }
}

/// Something that starts like a picture, but is too large to be packed as one.
#[test]
fn huge_picture() {
    let start = &pictures()[0].1[..100];
    let options = WriteOptions::default();
    for size in [(1 << 26) - 1, 1 << 26, (1 << 26) + 70_000] {
        let mut data = start.to_vec();
        data.resize(size, 0);
        let files = [
            ("before".to_owned(), text(5000)),
            ("huge.jpg".to_owned(), data),
            ("after".to_owned(), text(6000)),
        ];
        check(&open(pack(&files, &options)), &files);
    }
}
