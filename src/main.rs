//! The command `taf`, which makes and unpacks archives.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;
use taf_tracer::{
    Archive, ArchiveWriter, EntryKind, Error, ExtractOptions, Limits, NEWEST_FORMAT, Password,
    Profile, Recovery, RecoveryReport, TreeReport, WriteOptions,
};

const HELP: &str = "\
Makes and unpacks .taf archives.

taf create [options] <archive> <files and folders...>
taf extract [options] <archive> [paths in the archive...]
taf list <archive>
taf test <archive>
taf protect [options] <archive>
taf repair -o <repaired archive> <archive>
taf version

The first letter of a command is enough, or x for extract.

`protect` adds recovery data to an archive, or replaces the one it has. `repair` uses it to write a
repaired copy of a damaged archive, and does not need the password.

Options for create:
  -p, --profile <name>   How small the archive should be:
                           stored    not packed at all
                           fastest   for moving files quickly
                           fast
                           game      like fast, but reading single files is much faster
                           normal    the default
                           small     more time and memory
                           smallest  experimental, and very slow, also to unpack
  -b, --block <MiB>      How much data to pack together
      --keep-jpeg        Pack JPEG pictures like other files. Otherwise normal, small and smallest
                         make them about a fifth smaller. Both bring back exactly the same files.
  -e, --encrypt          Protect the archive with a password, which this asks for. Without the
                         password, nothing in the archive can be recovered.
  -r, --recovery <percent>
                         Add recovery data of this size, from 1 to 100 % of the archive. It can
                         repair about as much damage. 5 is a good choice.
  -f, --force            Replace the archive if it exists

Options for extract:
  -o, --output <folder>  Where to unpack to. The default is the current folder.
  -f, --force            Replace files that exist

Options for protect:
  -r, --recovery <percent>
                         The size of the recovery data. The default is 5.

Options for repair:
  -o, --output <file>    Where to write the repaired archive
  -f, --force            Replace it if it exists

For all commands:
  -t, --threads <count>  How many processors to use
      --password-file <file>
                         Read the password from a file instead of asking for it, for scripts.
                         With create, this encrypts the archive too.
      --no-limits        For your own archives, if they unpack to more than 2000 times their size
";

type Failure = Box<dyn std::error::Error>;

#[derive(Default)]
struct Args {
    words: Vec<String>,
    profile: Profile,
    block: Option<u64>,
    threads: Option<usize>,
    output: Option<PathBuf>,
    encrypt: bool,
    keep_jpeg: bool,
    recovery: Option<u32>,
    password_file: Option<PathBuf>,
    force: bool,
    no_limits: bool,
}

fn parse(args: impl Iterator<Item = String>) -> Result<Args, Failure> {
    let mut out = Args::default();
    let mut args = args;
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "-p" | "--profile" => {
                out.profile = match value()?.as_str() {
                    "stored" => Profile::Stored,
                    "fastest" => Profile::Fastest,
                    "fast" => Profile::Fast,
                    "game" => Profile::Game,
                    "normal" => Profile::Normal,
                    "small" => Profile::Small,
                    "smallest" => Profile::Smallest,
                    other => return Err(format!("there is no profile {other:?}").into()),
                }
            }
            "-b" | "--block" => out.block = Some(value()?.parse()?),
            "-t" | "--threads" => out.threads = Some(value()?.parse()?),
            "-o" | "--output" => out.output = Some(value()?.into()),
            "-r" | "--recovery" => {
                let percent = value()?;
                let number = percent.strip_suffix('%').unwrap_or(&percent);
                out.recovery = Some(number.parse()?);
            }
            "--keep-jpeg" => out.keep_jpeg = true,
            "-e" | "--encrypt" => out.encrypt = true,
            "--password-file" => out.password_file = Some(value()?.into()),
            "-f" | "--force" => out.force = true,
            "--no-limits" => out.no_limits = true,
            "-V" | "--version" => out.words = vec!["version".into()],
            "-h" | "--help" => out.words = vec!["help".into()],
            "--" => out.words.extend(args.by_ref()),
            a if a.starts_with('-') && a.len() > 1 => {
                return Err(format!("unknown option {a}").into());
            }
            _ => out.words.push(arg),
        }
    }
    Ok(out)
}

fn size(bytes: u64) -> String {
    let mut n = bytes as f64;
    for unit in ["bytes", "KiB", "MiB", "GiB"] {
        if n < 1024.0 {
            return if unit == "bytes" {
                format!("{bytes} bytes")
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024.0;
    }
    format!("{n:.1} TiB")
}

/// How something on the disk is called in the archive.
fn name(path: &Path) -> Result<String, Failure> {
    let parts: Option<Vec<&str>> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(n.to_str()),
            _ => None,
        })
        .collect();
    let parts = parts.ok_or("a name is not valid text")?;
    // `../a/b` becomes `b`, but `a/b` stays.
    let is_below = path
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    Ok(match parts.last() {
        Some(last) if !is_below => last.to_string(),
        _ => parts.join("/"),
    })
}

/// Asks for a password, without showing it.
fn ask(question: &str) -> Result<Password, Failure> {
    let password = rpassword::prompt_password(question).map_err(|e| {
        format!("cannot ask for the password: {e}. --password-file reads it from a file.")
    })?;
    Ok(password.into())
}

/// The password is all of the file, except for the end of the line that most editors add.
fn read_password(path: &Path) -> Result<Password, Failure> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    // Some editors on Windows put this at the start.
    let line = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.contains(['\n', '\r']) {
        return Err(format!("{} has more than one line", path.display()).into());
    }
    Ok(line.into())
}

/// The password for a new archive, if it should have one.
fn new_password(args: &Args) -> Result<Option<Password>, Failure> {
    let password = match &args.password_file {
        Some(path) => read_password(path)?,
        None if args.encrypt => {
            let password = ask("Password for the new archive: ")?;
            if !password.is_empty() && ask("The same again: ")? != password {
                return Err("the passwords are not the same".into());
            }
            password
        }
        None => return Ok(None),
    };
    if password.is_empty() {
        return Err("the password is empty".into());
    }
    Ok(Some(password))
}

fn recovery(args: &Args) -> Result<Recovery, Failure> {
    let mut recovery = Recovery::default();
    recovery.threads = args.threads;
    if let Some(percent) = args.recovery {
        if !(1..=100).contains(&percent) {
            return Err("the size of the recovery data must be from 1 to 100 percent".into());
        }
        recovery.percent = percent;
    }
    Ok(recovery)
}

/// Lets `write` make a file with another name first, so that only a complete one gets this name.
fn write_whole<T>(
    path: &Path,
    write: impl FnOnce(&Path) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let result = write(&part).and_then(|r| {
        std::fs::rename(&part, path)?;
        Ok(r)
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// Makes a file that can also be read.
fn new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(true);
    options.open(path)
}

/// Returns whether everything was added.
fn create(args: &Args, archive: &str, files: &[String]) -> Result<bool, Failure> {
    if files.is_empty() {
        return Err("there is nothing to put into the archive".into());
    }
    let archive = Path::new(archive);
    if !args.force && archive.exists() {
        return Err(format!(
            "{} exists already. Use -f to replace it.",
            archive.display()
        )
        .into());
    }
    let mut options = WriteOptions::default().profile(args.profile);
    let recovery = args.recovery.map(|_| recovery(args)).transpose()?;
    options.password = new_password(args)?;
    options.threads = args.threads;
    options.keep_jpeg = args.keep_jpeg;
    options.block_size = args.block.map(|b| b.saturating_mul(1 << 20));
    let start = Instant::now();
    let report = write_whole(archive, |part| {
        fill(&options, recovery.as_ref(), part, archive, files)
    })?;
    let packed = std::fs::metadata(archive)?.len();
    println!(
        "{} files, {} -> {} ({:.1} %) in {:.1} s",
        report.files,
        size(report.bytes),
        size(packed),
        packed as f64 * 100.0 / report.bytes.max(1) as f64,
        start.elapsed().as_secs_f64()
    );
    match report.copies {
        0 => {}
        1 => println!("1 of them is a copy of another, and stored only once"),
        n => println!("{n} of them are copies of others, and stored only once"),
    }
    Ok(report.skipped.is_empty())
}

fn fill(
    options: &WriteOptions,
    recovery: Option<&Recovery>,
    part: &Path,
    archive: &Path,
    files: &[String],
) -> Result<TreeReport, Failure> {
    let mut writer = ArchiveWriter::new(new_file(part)?, options)?;
    // The archive must not become a part of itself.
    let own = [part, archive].map(|p| p.canonicalize().ok());
    let is_own = |p: &Path| {
        own.iter()
            .flatten()
            .any(|o| o.file_name() == p.file_name() && p.canonicalize().is_ok_and(|p| p == *o))
    };
    let mut trees = Vec::new();
    for file in files {
        trees.push((PathBuf::from(file), name(Path::new(file))?));
    }
    let report = writer.add_trees_if(&trees, |p| !is_own(p))?;
    for (path, reason) in &report.skipped {
        eprintln!("skipped {}: {reason}", path.display());
    }
    let mut file = writer.finish()?;
    if let Some(r) = recovery {
        r.add(&mut file)?;
    }
    Ok(report)
}

/// What to do about an error.
fn hint(e: &Error) -> &'static str {
    match e {
        Error::Corrupt(_) | Error::Checksum => {
            "\nIf the archive has recovery data, `taf repair` may be able to fix this."
        }
        _ => "",
    }
}

fn open(args: &Args, archive: &str) -> Result<Archive, Failure> {
    let limits = if args.no_limits {
        Limits::trusted()
    } else {
        Limits::default()
    };
    let failed = |e: Error| format!("{archive}: {e}{}", hint(&e));
    let with = |p: &Password| Archive::open_with_password(archive, p, limits.clone());
    let mut opened = match &args.password_file {
        Some(path) => with(&read_password(path)?),
        None => match Archive::open_with(archive, limits.clone()) {
            Err(Error::PasswordNeeded) => with(&ask(&format!("Password for {archive}: "))?),
            other => other,
        },
    }
    .map_err(failed)?;
    if args.password_file.is_some() && !opened.is_encrypted() {
        eprintln!("{archive} is not encrypted, so the password was not needed");
    }
    if let Some(n) = args.threads {
        opened.set_threads(n);
    }
    Ok(opened)
}

fn extract(args: &Args, archive: &str, wanted: &[String]) -> Result<bool, Failure> {
    let archive = open(args, archive)?;
    let folder = args.output.clone().unwrap_or_else(|| ".".into());
    let options = ExtractOptions::default().overwrite(args.force);
    let mut missing: HashSet<&str> = wanted.iter().map(|w| w.trim_end_matches('/')).collect();
    let all = missing.clone();
    let start = Instant::now();
    let report = archive.extract_if(folder, &options, |e| {
        if all.is_empty() {
            return true;
        }
        // The path itself, or a folder that it is in.
        let ends = e.path.match_indices('/').map(|(i, _)| i);
        let mut found = false;
        for end in ends.chain([e.path.len()]) {
            if let Some(w) = all.get(&e.path[..end]) {
                missing.remove(w);
                found = true;
            }
        }
        found
    })?;
    for (path, reason) in &report.skipped {
        eprintln!("skipped {path}: {reason}");
    }
    for path in &missing {
        eprintln!("not in the archive: {path}");
    }
    println!(
        "{} files, {} in {:.1} s",
        report.files,
        size(report.bytes),
        start.elapsed().as_secs_f64()
    );
    Ok(report.skipped.is_empty() && missing.is_empty())
}

fn list(args: &Args, archive: &str) -> Result<bool, Failure> {
    let archive = open(args, archive)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    let (mut count, mut bytes) = (0, 0);
    for e in archive.entries() {
        // Names could have characters that do something to the terminal.
        let path = e.path.replace(char::is_control, "?");
        match e.kind {
            EntryKind::Directory => writeln!(out, "{:>14}  {path}/", "")?,
            EntryKind::Symlink => {
                let target = e.link_target.as_deref().unwrap_or_default();
                let target = target.replace(char::is_control, "?");
                writeln!(out, "{:>14}  {path} -> {target}", "")?;
            }
            _ => {
                count += 1;
                bytes += e.size;
                writeln!(out, "{:>14}  {path}", e.size)?;
            }
        }
    }
    writeln!(
        out,
        "{count} files, {}, packed to {}{}{}",
        size(bytes),
        size(archive.packed_size()),
        if archive.is_encrypted() {
            ", encrypted"
        } else {
            ""
        },
        if archive.has_recovery() {
            ", with recovery data"
        } else {
            ""
        }
    )?;
    out.flush()?;
    Ok(true)
}

/// Reads all files of an archive. Returns whether they are fine.
fn test_files(archive: &Archive) -> bool {
    let mut walk = archive.walk();
    let (mut good, mut bad) = (0, 0);
    // What was wrong with the last file.
    let mut error = None;
    while let Some(e) = walk.next_entry() {
        if !e.is_file() {
            continue;
        }
        let (path, is_copy) = (e.path.clone(), e.is_copy);
        // A copy uses the same data, so it is damaged too if the file before it is.
        if !is_copy {
            error = io::copy(&mut walk, &mut io::sink()).err();
        }
        match &error {
            None => good += 1,
            Some(e) => {
                eprintln!("{path}: {e}");
                bad += 1;
            }
        }
    }
    println!("{good} files are fine, {bad} are damaged");
    bad == 0
}

fn test(args: &Args, path: &str) -> Result<bool, Failure> {
    let recovery = recovery(args)?;
    let archive = match open(args, path) {
        Ok(a) => a,
        Err(e) => {
            // It may still be possible to repair it.
            if let Ok(report) = recovery.check(&mut File::open(path)?)
                && !report.is_fine()
            {
                println!("{}", describe(&report));
            }
            return Err(e);
        }
    };
    let mut is_fine = test_files(&archive);
    if archive.has_recovery() {
        let report = recovery.check(&mut File::open(path)?)?;
        println!("{}", describe(&report));
        is_fine &= report.is_fine();
    }
    Ok(is_fine)
}

fn describe(report: &RecoveryReport) -> String {
    if report.is_fine() {
        return "the recovery data is fine".into();
    }
    let what = if report.damaged == 0 {
        "only a part of the recovery data is damaged".into()
    } else {
        format!(
            "{} of {} pieces of {} are damaged",
            report.damaged,
            report.pieces,
            size(report.piece_size)
        )
    };
    if report.is_repairable() {
        format!("{what}, and `taf repair` can repair everything")
    } else {
        format!("{what}, and {} of them are too many to repair", report.lost)
    }
}

fn protect(args: &Args, path: &str) -> Result<bool, Failure> {
    let recovery = recovery(args)?;
    let archive = open(args, path)?;
    // Recovery data would keep damage that is there already.
    if !test_files(&archive) {
        return Err(format!("{path} is damaged, so this did not change it").into());
    }
    let start = Instant::now();
    // If this is a link, it should stay one.
    let path = Path::new(path).canonicalize()?;
    let mut from = File::open(&path)?;
    let (old, new) = write_whole(&path, |part| {
        let mut out = new_file(part)?;
        let old = archive.packed_size() - archive.recovery_size();
        let copied = io::copy(&mut (&mut from).take(old), &mut out)?;
        if copied != old {
            return Err("the archive has changed".into());
        }
        recovery.add(&mut out)?;
        out.set_permissions(from.metadata()?.permissions())?;
        // On Windows, a file that is open cannot be replaced.
        drop((archive, from));
        Ok((old, out.metadata()?.len()))
    })?;
    println!(
        "added {} of recovery data ({:.1} %) in {:.1} s",
        size(new - old),
        (new - old) as f64 * 100.0 / old as f64,
        start.elapsed().as_secs_f64()
    );
    Ok(true)
}

fn repair(args: &Args, path: &str) -> Result<bool, Failure> {
    let recovery = recovery(args)?;
    let Some(to) = &args.output else {
        return Err("-o must say where to write the repaired archive".into());
    };
    // Even if this goes wrong, the damaged archive must stay as it is.
    if to
        .canonicalize()
        .is_ok_and(|t| Path::new(path).canonicalize().is_ok_and(|p| p == t))
    {
        return Err("the repaired archive needs another name than the damaged one".into());
    }
    if !args.force && to.exists() {
        return Err(format!("{} exists already. Use -f to replace it.", to.display()).into());
    }
    let failed = |e: Error| format!("{path}: {e}");
    let mut from = File::open(path).map_err(|e| failed(e.into()))?;
    let report = recovery.check(&mut from).map_err(failed)?;
    if report.is_fine() {
        println!("nothing is damaged, so there is no need for a repaired archive");
        return Ok(true);
    }
    let report = write_whole(to, |part| {
        Ok(recovery.repair(&mut from, &mut new_file(part)?)?)
    })?;
    if report.is_repairable() {
        println!(
            "repaired everything ({} of {} pieces were damaged)",
            report.damaged, report.pieces
        );
    } else {
        eprintln!(
            "{} of {} damaged pieces are too many to repair. {} has the rest, and `taf test` \
             shows which files are fine.",
            report.lost,
            report.damaged,
            to.display()
        );
    }
    Ok(report.is_repairable())
}

fn run() -> Result<bool, Failure> {
    // Names in archives are Unicode text, so others would be of no use.
    let args: Result<Vec<String>, _> = std::env::args_os()
        .skip(1)
        .map(|a| a.into_string())
        .collect();
    let args = args.map_err(|a| format!("{a:?} is not valid text"))?;
    let args = parse(args.into_iter())?;
    let words: Vec<&str> = args.words.iter().map(|w| w.as_str()).collect();
    match words[..] {
        [] | ["help", ..] => {
            print!("{HELP}");
            Ok(true)
        }
        ["version"] => {
            println!(
                "taf {}, for archives up to version {NEWEST_FORMAT} of the format",
                env!("CARGO_PKG_VERSION")
            );
            Ok(true)
        }
        ["create" | "c", archive, ..] => create(&args, archive, &args.words[2..]),
        ["extract" | "e" | "x", archive, ..] => extract(&args, archive, &args.words[2..]),
        ["list" | "l", archive] => list(&args, archive),
        ["test" | "t", archive] => test(&args, archive),
        ["protect" | "p", archive] => protect(&args, archive),
        ["repair" | "r", archive] => repair(&args, archive),
        _ => Err("this is not a complete command. `taf help` shows what there is.".into()),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            // When the output goes to a program that has seen enough, that is not a problem.
            let io = e.downcast_ref::<io::Error>();
            if io.is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) {
                return ExitCode::SUCCESS;
            }
            let hint = e.downcast_ref().map_or("", hint);
            eprintln!("taf: {e}{hint}");
            ExitCode::from(2)
        }
    }
}
