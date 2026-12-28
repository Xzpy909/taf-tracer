//! Measures how small and how fast the profiles are, always with the same files, so that the
//! results before and after a change can be compared.

// Its tests are not run here.
#[allow(unused_imports)]
#[path = "../src/hash.rs"]
mod hash;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};
use taf_tracer::{Archive, ArchiveWriter, FileOptions, Limits, Profile, WriteOptions};

const HELP: &str = "\
Measures the size and the speed of archives.

cargo bench -- [options] [own files...]

  --profile <name>   Only this profile. It can be there more than once. The default is all except
                     `smallest`, which takes very long.
  --all              Also the three largest files
  --threads <count>  How many processors to use. The default is all.
  --save <name>      Keeps the results under this name
  --compare <name>   Shows the difference to results that were kept

Each file becomes an archive in memory, so the disk does not matter. The times are the best of
several. Differences of less than about 5 % can be chance, above all if the computer does
something else too.
";

type Failure = Box<dyn std::error::Error>;

/// Where the files come from. This is one exact version, so they never change.
const SOURCE: &str = "https://raw.githubusercontent.com/MiloszKrajewski/SilesiaCorpus/\
                      3f3fa2cdbbb3795c903b74e774acb309e1360337";

/// The files with their checksums. Those that take the longest come last.
const FILES: [(&str, u64); 12] = [
    ("dickens", 0x515A_D475_853F_5616), // English text
    ("mr", 0xF6FD_17EF_A56C_8953),      // a medical picture
    ("ooffice", 0x3937_B220_B0C3_49CB), // a program for Windows
    ("osdb", 0xF990_631B_433F_7A93),    // a database
    ("reymont", 0x2068_2F35_AA82_ADE3), // Polish text in a PDF file
    ("samba", 0x2696_6C63_E846_3F51),   // source code
    ("sao", 0xF55B_60A2_1597_4C10),     // a list of stars, in binary numbers
    ("x-ray", 0x4878_42B5_E548_B957),   // a medical picture with more noise
    ("xml", 0x5654_698E_4050_110E),     // XML files
    ("mozilla", 0x3F0A_FE6E_EABD_C0A5), // programs
    ("nci", 0x3E08_F024_A88D_829F),     // a list of chemicals, as text
    ("webster", 0xD8A3_AB6D_15E2_0AD1), // a dictionary
];
const LARGE: usize = 3;

const PROFILES: [(&str, Profile); 7] = [
    ("stored", Profile::Stored),
    ("fastest", Profile::Fastest),
    ("fast", Profile::Fast),
    ("game", Profile::Game),
    ("normal", Profile::Normal),
    ("small", Profile::Small),
    ("smallest", Profile::Smallest),
];

/// Everything is measured this often, unless it takes too long.
const MOST_ROUNDS: usize = 10;
const LEAST_ROUNDS: usize = 2;
const ENOUGH: Duration = Duration::from_secs(2);

/// Files and results stay here until `cargo clean`.
fn folder() -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join("speed")
}

fn run(command: &mut Command) -> Result<(), Failure> {
    let status = command.status().map_err(|e| format!("{command:?}: {e}"))?;
    if !status.success() {
        return Err(format!("{command:?} failed").into());
    }
    Ok(())
}

/// Reads one of `FILES`, and downloads it if it is not there yet.
fn load(name: &str, sum: u64) -> Result<Vec<u8>, Failure> {
    let folder = folder();
    let path = folder.join(name);
    if !path.exists() {
        eprintln!("downloading {name}");
        fs::create_dir_all(&folder)?;
        let zip = format!("{name}.zip");
        // Windows, macOS and nearly all others have these programs.
        run(Command::new("curl").current_dir(&folder).args([
            "-sSfL",
            "-o",
            &zip,
            &format!("{SOURCE}/{zip}"),
        ]))?;
        let mut unzip = if cfg!(any(windows, target_os = "macos")) {
            Command::new("tar")
        } else {
            Command::new("unzip")
        };
        unzip.current_dir(&folder);
        if cfg!(any(windows, target_os = "macos")) {
            unzip.args(["-xf", &zip, name]);
        } else {
            unzip.args(["-qo", &zip, name]);
        }
        run(&mut unzip)?;
        fs::remove_file(folder.join(zip))?;
    }
    let data = fs::read(&path)?;
    let is = hash::hash(&data);
    if is != sum {
        return Err(format!(
            "{} has the checksum {is:#018X}, which is wrong. Delete it to download it again.",
            path.display()
        )
        .into());
    }
    Ok(data)
}

/// How long `f` takes at best, in seconds, and what it returns.
fn best<T>(mut f: impl FnMut() -> Result<T, Failure>) -> Result<(f64, T), Failure> {
    let begin = Instant::now();
    let mut time = f64::INFINITY;
    let mut round = 0;
    loop {
        let start = Instant::now();
        let result = f()?;
        time = time.min(start.elapsed().as_secs_f64());
        round += 1;
        if round >= MOST_ROUNDS || (round >= LEAST_ROUNDS && begin.elapsed() >= ENOUGH) {
            return Ok((time, result));
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Measured {
    size: u64,
    packed: u64,
    pack: f64,
    unpack: f64,
}

fn measure(data: &[u8], options: &WriteOptions) -> Result<Measured, Failure> {
    let (pack, packed) = best(|| {
        let mut w = ArchiveWriter::new(Vec::new(), options)?;
        w.add_file("file", &FileOptions::default(), data)?;
        Ok(w.finish()?)
    })?;
    let size = packed.len() as u64;
    let mut archive = Archive::from_reader(Cursor::new(packed), Limits::trusted())?;
    if let Some(n) = options.threads {
        archive.set_threads(n);
    }
    // Reading checks the checksums, and a wrong size would be an error.
    let (unpack, _) = best(|| Ok(io::copy(&mut archive.read_entry(0)?, &mut io::sink())?))?;
    Ok(Measured {
        size: data.len() as u64,
        packed: size,
        pack,
        unpack,
    })
}

/// Results by profile and file.
type Results = HashMap<(String, String), Measured>;

fn results_path(name: &str) -> PathBuf {
    folder().join(format!("{name}.results"))
}

fn read_results(name: &str) -> Result<Results, Failure> {
    let path = results_path(name);
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut results = Results::new();
    for line in text.lines() {
        let [profile, file, size, packed, pack, unpack] = line.split('\t').collect::<Vec<_>>()[..]
        else {
            return Err(format!("{} is damaged", path.display()).into());
        };
        let m = Measured {
            size: size.parse()?,
            packed: packed.parse()?,
            pack: pack.parse()?,
            unpack: unpack.parse()?,
        };
        results.insert((profile.into(), file.into()), m);
    }
    Ok(results)
}

/// A line of the table. With `old`, it has how much each number changed.
fn show(name: &str, m: &Measured, old: Option<&Measured>) {
    let speed = |m: &Measured, time: f64| m.size as f64 / 1e6 / time;
    let ratio = |m: &Measured| m.packed as f64 * 100.0 / m.size.max(1) as f64;
    let change = |f: &dyn Fn(&Measured) -> f64| match old {
        Some(old) => format!(" {:>+7.2} %", (f(m) / f(old) - 1.0) * 100.0),
        None => String::new(),
    };
    println!(
        "  {name:<12}{:>8.2} %{}{:>10.1} MB/s{}{:>10.1} MB/s{}",
        ratio(m),
        change(&ratio),
        speed(m, m.pack),
        change(&|m| speed(m, m.pack)),
        speed(m, m.unpack),
        change(&|m| speed(m, m.unpack)),
    );
}

fn main() -> Result<(), Failure> {
    let mut profiles = Vec::new();
    let mut own = Vec::new();
    let mut options = WriteOptions::default();
    let (mut all, mut save, mut compare) = (false, None, None);
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            // Cargo adds this one.
            "--bench" => {}
            "--profile" => {
                let name = value()?;
                let found = PROFILES.iter().find(|p| p.0 == name);
                profiles.push(*found.ok_or(format!("there is no profile {name:?}"))?);
            }
            "--all" => all = true,
            "--threads" => options.threads = Some(value()?.parse()?),
            "--save" => save = Some(value()?),
            "--compare" => compare = Some(read_results(&value()?)?),
            "-h" | "--help" => {
                print!("{HELP}");
                return Ok(());
            }
            a if a.starts_with('-') => return Err(format!("unknown option {a}").into()),
            _ => own.push(arg),
        }
    }
    if profiles.is_empty() {
        profiles.extend(&PROFILES[..PROFILES.len() - 1]);
    }

    let mut files = Vec::new();
    for path in &own {
        let data = fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        let name = Path::new(path).file_name().unwrap_or_default();
        files.push((name.to_string_lossy().into_owned(), data));
    }
    if own.is_empty() {
        let count = FILES.len() - if all { 0 } else { LARGE };
        for (name, sum) in &FILES[..count] {
            files.push((name.to_string(), load(name, *sum)?));
        }
    }

    let mut lines = String::new();
    for (profile_name, profile) in profiles {
        println!("{profile_name}: size, packing, unpacking");
        let options = options.clone().profile(profile);
        let mut total = Measured::default();
        // The sum can only be compared if the old results have all of the files.
        let mut old_total = compare.as_ref().map(|_| Measured::default());
        for (file, data) in &files {
            let m = measure(data, &options)?;
            let key = (profile_name.to_owned(), file.clone());
            let old = compare.as_ref().and_then(|c| c.get(&key));
            let old = old.filter(|o| o.size == m.size);
            show(file, &m, old);
            let add = |t: &mut Measured, m: &Measured| {
                t.size += m.size;
                t.packed += m.packed;
                t.pack += m.pack;
                t.unpack += m.unpack;
            };
            add(&mut total, &m);
            old_total = old_total.zip(old).map(|(mut t, o)| {
                add(&mut t, o);
                t
            });
            lines += &format!(
                "{profile_name}\t{file}\t{}\t{}\t{}\t{}\n",
                m.size, m.packed, m.pack, m.unpack
            );
        }
        show("all", &total, old_total.as_ref());
    }
    if let Some(name) = save {
        fs::create_dir_all(folder())?;
        fs::write(results_path(&name), lines)?;
    }
    Ok(())
}
