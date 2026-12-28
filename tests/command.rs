//! The command `taf` with passwords and recovery data.

mod common;

use common::*;
use std::fs;
use std::process::{Command, Output};

fn run(folder: &Folder, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_taf"))
        .current_dir(folder.path())
        .args(args)
        .output()
        .unwrap()
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

#[test]
fn password_files() {
    let folder = Folder::new("command");
    let path = |name: &str| folder.path().join(name);
    let taf = |args: &[&str]| run(&folder, args);
    fs::create_dir(path("Moonforge")).unwrap();
    fs::write(path("Moonforge/notes.txt"), "Remaster this one").unwrap();
    // The same password, as different editors save it.
    fs::write(path("p1"), "two words").unwrap();
    fs::write(path("p2"), "\u{FEFF}two words\r\n").unwrap();
    fs::write(path("wrong"), "two  words").unwrap();
    fs::write(path("empty"), "\n").unwrap();
    fs::write(path("lines"), "two\nwords\n").unwrap();

    for bad in ["empty", "lines", "missing"] {
        let out = taf(&["create", "--password-file", bad, "a.taf", "Moonforge"]);
        assert_eq!(out.status.code(), Some(2), "{bad}");
        assert!(!path("a.taf").exists() && !path("a.taf.part").exists());
    }
    let out = taf(&["create", "--password-file", "p1", "a.taf", "Moonforge"]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    let out = taf(&["list", "--password-file", "p2", "a.taf"]);
    assert!(text(&out.stdout).contains("Moonforge/notes.txt"));
    assert!(text(&out.stdout).contains("encrypted"));
    let out = taf(&["test", "--password-file", "wrong", "a.taf"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("the password is wrong"));
    let out = taf(&["extract", "--password-file", "p2", "a.taf", "-o", "to"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let notes = fs::read(path("to/Moonforge/notes.txt")).unwrap();
    assert_eq!(notes, b"Remaster this one");

    // A password for an archive that has none is worth a note, but does no harm.
    assert!(taf(&["create", "b.taf", "Moonforge"]).status.success());
    let out = taf(&["test", "--password-file", "p1", "b.taf"]);
    assert!(out.status.success());
    assert!(text(&out.stderr).contains("not encrypted"));
}

#[test]
fn versions() {
    let folder = Folder::new("versions");
    let taf = |args: &[&str]| run(&folder, args);
    for args in [["version"], ["--version"], ["-V"]] {
        let out = taf(&args);
        assert!(out.status.success());
        let expected = format!(
            "taf {}, for archives up to version {} of the format\n",
            env!("CARGO_PKG_VERSION"),
            taf_tracer::NEWEST_FORMAT
        );
        assert_eq!(text(&out.stdout), expected);
    }
    let mut archive = b"\xF4TAF\r\n\x1A\n".to_vec();
    archive.extend_from_slice(&[99, 0, 0, 0, 0, 0, 0, 0]);
    fs::write(folder.path().join("new.taf"), archive).unwrap();
    let out = taf(&["list", "new.taf"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("version 99 of the format, which is too new"));
}

#[test]
fn recovery() {
    let folder = Folder::new("recovery");
    let path = |name: &str| folder.path().join(name);
    let taf = |args: &[&str]| run(&folder, args);
    let ok = |args: &[&str]| {
        let out = taf(args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    };
    let fails = |args: &[&str], code| {
        let out = taf(args);
        assert_eq!(out.status.code(), Some(code), "{args:?}");
        text(&out.stdout) + &text(&out.stderr)
    };
    let damage = |from: &str, to: &str, start: usize, size: usize| {
        let mut data = fs::read(path(from)).unwrap();
        data[start..start + size].iter_mut().for_each(|b| *b ^= 1);
        fs::write(path(to), data).unwrap();
    };
    fs::create_dir(path("Calypso")).unwrap();
    fs::write(path("Calypso/a"), noise(300_000)).unwrap();
    fs::write(path("Calypso/b"), noise(200_000)).unwrap();
    fs::write(path("p"), "two words").unwrap();

    for bad in ["0", "101", "-5", "some"] {
        fails(&["create", "-r", bad, "a.taf", "Calypso"], 2);
    }
    ok(&[
        "create",
        "-r",
        "10%",
        "--password-file",
        "p",
        "a.taf",
        "Calypso",
    ]);
    assert!(ok(&["list", "--password-file", "p", "a.taf"]).contains("with recovery data"));
    assert!(ok(&["test", "--password-file", "p", "a.taf"]).contains("recovery data is fine"));
    assert!(ok(&["repair", "a.taf", "-o", "b.taf"]).contains("nothing is damaged"));
    assert!(!path("b.taf").exists());

    // Without the start, not even the password works. Repairing does not need it.
    damage("a.taf", "bad.taf", 0, 30_000);
    let message = fails(&["test", "--password-file", "p", "bad.taf"], 2);
    assert!(message.contains("can repair everything"), "{message}");
    let before = fs::read(path("bad.taf")).unwrap();
    fails(&["repair", "bad.taf"], 2);
    fails(&["repair", "-f", "bad.taf", "-o", "bad.taf"], 2);
    assert!(ok(&["repair", "bad.taf", "-o", "b.taf"]).contains("repaired everything"));
    assert!(fs::read(path("b.taf")).unwrap() == fs::read(path("a.taf")).unwrap());
    assert!(fs::read(path("bad.taf")).unwrap() == before);
    fails(&["repair", "bad.taf", "-o", "b.taf"], 2);
    ok(&["repair", "-f", "bad.taf", "-o", "b.taf"]);

    // Too much damage, but only in one of the files, and at the start.
    ok(&["create", "-b", "1", "c.taf", "Calypso/a", "Calypso/b"]);
    let old = fs::read(path("c.taf")).unwrap();
    assert!(ok(&["protect", "c.taf"]).contains("added"));
    assert!(fs::read(path("c.taf")).unwrap().starts_with(&old));
    damage("c.taf", "bad.taf", 0, 100_000);
    let message = fails(&["repair", "bad.taf", "-o", "d.taf"], 1);
    assert!(message.contains("too many"), "{message}");
    assert!(ok(&["list", "d.taf"]).contains("Calypso/b"));

    // Other recovery data replaces what is there. An archive that is damaged stays as it is.
    ok(&["protect", "-r", "50", "c.taf"]);
    let size = fs::metadata(path("c.taf")).unwrap().len() as usize;
    assert!((old.len() * 3 / 2..old.len() * 8 / 5).contains(&size));
    damage("c.taf", "bad.taf", 1000, 1);
    let before = fs::read(path("bad.taf")).unwrap();
    fails(&["protect", "bad.taf"], 2);
    assert!(fs::read(path("bad.taf")).unwrap() == before && !path("bad.taf.part").exists());

    // An archive without recovery data.
    fs::write(path("old.taf"), &old).unwrap();
    assert!(!ok(&["test", "old.taf"]).contains("recovery"));
    let message = fails(&["repair", "old.taf", "-o", "e.taf"], 2);
    assert!(message.contains("no recovery data"), "{message}");
    assert!(!path("e.taf").exists());
}

#[test]
fn copies() {
    let folder = Folder::new("command-copies");
    let path = |name: &str| folder.path().join(name);
    let taf = |args: &[&str]| run(&folder, args);
    for name in ["Calypso", "Moonforge"] {
        fs::create_dir(path(name)).unwrap();
        fs::write(path(name).join("video"), noise(2_000_000)).unwrap();
        fs::write(path(name).join("own"), noise(name.len() * 1000)).unwrap();
    }
    // They are noticed even if they come from different folders of the command.
    let out = taf(&["create", "-b", "1", "a.taf", "Calypso", "Moonforge"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stdout).contains("1 of them"),
        "{}",
        text(&out.stdout)
    );
    assert!(fs::metadata(path("a.taf")).unwrap().len() < 2_100_000);
    assert!(text(&taf(&["test", "a.taf"]).stdout).contains("4 files are fine, 0 are"));

    // Damage in data that two files use is damage to both.
    let mut data = fs::read(path("a.taf")).unwrap();
    data[1_500_000] ^= 1;
    fs::write(path("bad.taf"), data).unwrap();
    let out = taf(&["test", "bad.taf"]);
    assert_eq!(out.status.code(), Some(1));
    let errors = text(&out.stderr);
    assert!(errors.contains("Calypso/video: "), "{errors}");
    assert!(errors.contains("Moonforge/video: "), "{errors}");

    // The data of a file that is not wanted is still there for its copy.
    let out = taf(&["extract", "a.taf", "Moonforge/video", "-o", "to"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(fs::read(path("to/Moonforge/video")).unwrap() == noise(2_000_000));
    assert!(!path("to/Calypso").exists());
}
