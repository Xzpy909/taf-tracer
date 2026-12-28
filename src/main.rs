//! The command `taf`, which makes and unpacks archives.

use std::collections::HashSet;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;
use taf_tracer::{
    Archive, ArchiveWriter, EntryKind, Error, ExtractOptions, Limits, Password, Profile,
    WriteOptions,
};

const HELP: &str = "\
Makes and unpacks .taf archives.

taf create [options] <archive> <files and folders...>
taf extract [options] <archive> [paths in the archive...]
taf list <archive>
taf test <archive>

The first letter of a command is enough, or x for extract.

Options for create:
  -p, --profile <name>   How small the archive should be:
                           stored    not packed at all
                           fastest   for moving files quickly
                           fast
                           normal    the default
                           small     more time and memory
                           smallest  experimental, and very slow, also to unpack
  -b, --block <MiB>      How much data to pack together
  -e, --encrypt          Protect the archive with a password, which this asks for. Without the
                         password, nothing in the archive can be recovered.
  -f, --force            Replace the archive if it exists

Options for extract:
  -o, --output <folder>  Where to unpack to. The default is the current folder.
  -f, --force            Replace files that exist

For all commands:
  -t, --threads <count>  How many blocks to work on at the same time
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
                    "normal" => Profile::Normal,
                    "small" => Profile::Small,
                    "smallest" => Profile::Smallest,
                    other => return Err(format!("there is no profile {other:?}").into()),
                }
            }
            "-b" | "--block" => out.block = Some(value()?.parse()?),
            "-t" | "--threads" => out.threads = Some(value()?.parse()?),
            "-o" | "--output" => out.output = Some(value()?.into()),
            "-e" | "--encrypt" => out.encrypt = true,
            "--password-file" => out.password_file = Some(value()?.into()),
            "-f" | "--force" => out.force = true,
            "--no-limits" => out.no_limits = true,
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
    options.password = new_password(args)?;
    options.threads = args.threads;
    options.block_size = args.block.map(|b| b.saturating_mul(1 << 20));
    // Only a complete archive gets the right name.
    let mut part = archive.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);
    let start = Instant::now();
    let result = fill(&options, &part, archive, files);
    let result = result.and_then(|r| {
        std::fs::rename(&part, archive)?;
        Ok(r)
    });
    let (count, bytes, complete) = match result {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    let packed = std::fs::metadata(archive)?.len();
    println!(
        "{count} files, {} -> {} ({:.1} %) in {:.1} s",
        size(bytes),
        size(packed),
        packed as f64 * 100.0 / bytes.max(1) as f64,
        start.elapsed().as_secs_f64()
    );
    Ok(complete)
}

fn fill(
    options: &WriteOptions,
    part: &Path,
    archive: &Path,
    files: &[String],
) -> Result<(u64, u64, bool), Failure> {
    let mut writer = ArchiveWriter::create(part, options)?;
    // The archive must not become a part of itself.
    let own = [part, archive].map(|p| p.canonicalize().ok());
    let is_own = |p: &Path| {
        own.iter()
            .flatten()
            .any(|o| o.file_name() == p.file_name() && p.canonicalize().is_ok_and(|p| p == *o))
    };
    let (mut count, mut bytes, mut complete) = (0, 0, true);
    for file in files {
        let path = Path::new(file);
        let report = writer
            .add_tree_if(path, &name(path)?, |p| !is_own(p))
            .map_err(|e| format!("{file}: {e}"))?;
        count += report.files;
        bytes += report.bytes;
        for (path, reason) in &report.skipped {
            eprintln!("skipped {}: {reason}", path.display());
            complete = false;
        }
    }
    writer.finish()?;
    Ok((count, bytes, complete))
}

fn open(args: &Args, archive: &str) -> Result<Archive, Failure> {
    let limits = if args.no_limits {
        Limits::trusted()
    } else {
        Limits::default()
    };
    let failed = |e: Error| format!("{archive}: {e}");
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
        "{count} files, {}, packed to {}{}",
        size(bytes),
        size(archive.packed_size()),
        if archive.is_encrypted() {
            ", encrypted"
        } else {
            ""
        }
    )?;
    out.flush()?;
    Ok(true)
}

fn test(args: &Args, archive: &str) -> Result<bool, Failure> {
    let archive = open(args, archive)?;
    let mut walk = archive.walk();
    let (mut good, mut bad) = (0, 0);
    while let Some(e) = walk.next_entry() {
        if !e.is_file() {
            continue;
        }
        let path = e.path.clone();
        match io::copy(&mut walk, &mut io::sink()) {
            Ok(_) => good += 1,
            Err(e) => {
                eprintln!("{path}: {e}");
                bad += 1;
            }
        }
    }
    println!("{good} files are fine, {bad} are damaged");
    Ok(bad == 0)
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
        ["create" | "c", archive, ..] => create(&args, archive, &args.words[2..]),
        ["extract" | "e" | "x", archive, ..] => extract(&args, archive, &args.words[2..]),
        ["list" | "l", archive] => list(&args, archive),
        ["test" | "t", archive] => test(&args, archive),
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
            eprintln!("taf: {e}");
            ExitCode::from(2)
        }
    }
}
