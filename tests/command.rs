//! The command `taf` with passwords.

mod common;

use common::*;
use std::fs;
use std::process::{Command, Output};

#[test]
fn password_files() {
    let folder = Folder::new("command");
    let path = |name: &str| folder.path().join(name);
    let taf = |args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_taf"))
            .current_dir(folder.path())
            .args(args)
            .output()
            .unwrap()
    };
    let text = |out: &[u8]| String::from_utf8_lossy(out).into_owned();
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
