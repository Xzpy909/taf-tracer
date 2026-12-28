<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/taf-tracer-logo-dark.svg">
    <img src="assets/taf-tracer-logo-light.svg" alt="taf-tracer" width="480">
  </picture>
</p>

# taf-tracer
 
A Rust library and a command for the Tracer Archive Format (`.taf`), an archive format for storing
files in less space.
 
## Status
 
Archives can be made, listed, checked and unpacked. The format is not stable yet: the next version
may not be able to read the archives of this one, so do not keep your only copy of something in it.
 
## The command
 
`cargo install --path .` installs it. `taf help` shows all options.
 
```text
taf create album.taf Moonforge              pack a folder
taf create -p fastest album.taf Moonforge   the same, to move it somewhere quickly
taf list album.taf
taf test album.taf
taf extract album.taf -o copy               unpack everything to the folder `copy`
taf extract album.taf Moonforge/notes.txt   unpack one file
taf create -e album.taf Moonforge           protect it with a password
taf create -r 5 album.taf Moonforge         add recovery data, to repair damage later
taf repair album.taf -o repaired.taf        repair a damaged archive
```
 
## The library
 
```rust
use taf_tracer::{Archive, ArchiveWriter, ExtractOptions, Profile, WriteOptions};

let options = WriteOptions::default().profile(Profile::Fast);
let mut archive = ArchiveWriter::create("album.taf", &options)?;
let report = archive.add_tree("Moonforge", "Moonforge")?;
// `report.skipped` has what could not be added.
archive.finish()?;

let archive = Archive::open("album.taf")?;
for entry in archive.entries() {
    println!("{} ({} bytes)", entry.path, entry.size);
}
let report = archive.extract("copy", &ExtractOptions::default())?;
// `report.skipped` has what was left out because it was not safe.
```

`cargo doc --open` shows the rest. The library needs Rust 1.99.1. It only uses
other libraries for passwords, recovery data, JPEG pictures and finding files that are the same, see
below, and
[extract-tracer](https://github.com/Xzpy909/extract-tracer) to write files when unpacking.
 
## Profiles
 
| Profile | For | How it works |
|---|---|---|
| `stored` | files that are packed already | not packed |
| `fastest` | moving many files | matches and Huffman codes |
| `fast` | daily backups | the same, with a better search |
| `game` | games, and programs that read single files all the time | like `fast`, but each file has small blocks of its own |
| `normal` | most files | matches and arithmetic coding, like LZMA |
| `small` | archives that are kept for long | the same, with a longer search and larger blocks |
| `smallest` | experiments | context mixing: many models guess each bit, and small neural networks weigh them |
 
Here is how they compare to 7-Zip 26.06, on a Linux computer with four slow processors. The sizes
are in percent of the original, and the times in seconds, for packing and unpacking. The mixed files
are the first nine files of `cargo bench`, the source code is 4300 small files, and the programs are
libraries and commands of Linux.
 
| | Mixed files, 86 MB | | Source code, 43 MB | | Programs, 63 MB | |
|---|---|---|---|---|---|---|
| `fastest` | 41.6 % | 0.2 / 0.05 | 20.3 % | 0.1 / 0.08 | 40.1 % | 0.1 / 0.05 |
| `fast` | 35.9 % | 0.5 / 0.07 | 15.7 % | 0.3 / 0.08 | 33.1 % | 0.3 / 0.09 |
| `normal` | 29.7 % | 4.6 / 0.9 | 13.1 % | 1.9 / 0.3 | 26.6 % | 2.9 / 0.6 |
| `small` | 28.9 % | 11 / 1.7 | 12.1 % | 5.1 / 0.4 | 25.2 % | 9.7 / 1.1 |
| `smallest` | 24.2 % | 129 / 176 | 8.8 % | 65 / 65 | 21.7 % | 119 / 123 |
| 7z `-mx5` | 29.7 % | 16 / 1.2 | 12.5 % | 7.4 / 0.3 | 25.4 % | 14 / 0.8 |
| 7z `-mx9` | 29.5 % | 18 / 1.2 | 12.2 % | 8.9 / 0.3 | 24.1 % | 14 / 0.7 |
 
With `normal` and `small`, processors without a block of their own help with the others. `smallest`
uses one processor for each 64 MiB of data, so it only gets faster than this with more data. `-b`
makes these blocks smaller.
 
### Measuring changes
 
`cargo bench` measures the size and the speed with files that are always the same, from the
[Silesia corpus](https://github.com/MiloszKrajewski/SilesiaCorpus). It downloads them the first
time. To see what a change does, run it before and after:
 
```text
cargo bench -- --save before
cargo bench -- --compare before
cargo bench -- --help          the other options
```
 
## Pictures
 
JPEG pictures are packed already, but not well. `normal`, `small` and `smallest` undo that and pack
them better, which makes them about 15 to 25 % smaller. Unpacking brings back exactly the same file,
with everything in it, and packing checks this for each picture. If something is unusual about one,
it is packed like any other file. That happens for many progressive pictures with large empty areas.
 
Each picture has a block of its own, so reading one from a large archive takes less than a tenth of a
second for most. AVIF, HEIC, WebP, JPEG XL and MP4 files cannot get smaller, so these profiles store
them right away, also in their own blocks.
 
On the same computer as above, with sizes in percent and seconds for packing:
 
| | 65 camera photos, 153 MB | | 16 gray comic pages, 28 MB | | 40 AVIF pages, 16 MB | |
|---|---|---|---|---|---|---|
| `normal` | 76.7 % | 8.4 | 80.5 % | 1.6 | 100.0 % | 0.05 |
| `normal` before 0.3.0 | 99.3 % | 11.4 | 94.0 % | 2.5 | 100.0 % | 1.8 |
| 7z `-mx5` | 99.0 % | 16 | 93.8 % | 2.1 | 100.0 % | 1.1 |
 
`taf create --keep-jpeg` packs JPEG pictures like other files. The packing comes from the library
[lepton_jpeg](https://github.com/microsoft/lepton_jpeg_rust), and `src/codec/jpeg.rs` has the
details.
 
## Games
 
Most profiles pack many files together, so all of them have to be unpacked to read one. `game` packs
each file on its own, in blocks of 256 KiB, for programs that keep an archive open and load single
files from it. `Archive::read_entry` does that, and several threads can call it at the same time.
 
Here are 4578 files of a free game with 419 MB, mostly textures, meshes, sounds and XML. The
computer is the same as above, and the archives were in memory already. The level is 500 files from
all over the archive, read with four threads for `game`, and with `Archive::walk` for `fast`.
 
| | Size | One file, typical | One file, slowest 5 % | A level of 47 MB |
|---|---|---|---|---|
| `fast` | 53.7 % | 9 ms | from 16 ms | 210 ms |
| `game` | 56.0 % | 0.02 ms | from 0.7 ms | 25 ms |
| Zstandard 3, each file on its own | 56.3 % | 0.01 ms | from 0.5 ms | 15 ms |
 
Unpacking everything takes about twice as long as with `fast`. `normal` makes these files
smaller, 45.4 %, but reading one of them takes about 350 ms.
 
Encryption hardly protects the files of a game, because the game has to contain the password.
 
## What it does
 
- Compression is lossless: every file comes out exactly as it went in.
- Lists the contents, and unpacks single files without unpacking the whole archive.
- Checksums for all data. Damaged archives give errors, and never a panic, and what is not in a
  damaged block can still be read.
- Files with the same data are stored only once, however large they are and wherever they are. All of
  them come out again. `add_tree` and the command do this, but not `add_file`.
- Keeps when files were modified, and the permissions of Unix. On Windows, it keeps when files were
  made, and whether they are hidden or read-only. Other systems leave out what they do not have.
- Archives larger than the memory of the computer.
- Files cannot be written outside the folder that you unpack to, whatever names or links the archive
  contains. Limits on the unpacked size protect against small archives that grow enormously.
- Files that exist are only replaced when the new ones are complete. A program can decide for each of
  them, go on after a damaged file, show the progress, and stop.
 
- Archives can have a password, which hides the names of the files too.
- Archives can have recovery data, which repairs them after some of the file was damaged.
 
Files cannot be added to an archive that exists.
 
## Passwords
 
`taf create -e` asks for a password, and then all other commands ask for it too. In scripts,
`--password-file` reads it from a file. There is no option for the password itself, because it
would stay in the history of the shell. The library has `WriteOptions::password` and
`Archive::open_with_password`.
 
- **Without the password, the files are lost.** Nobody can recover them, so keep it somewhere safe.
- The contents, names, sizes and dates of the files are hidden. What can still be seen is that the
  archive has a password, how large it is, and roughly how long the list of files is.
- Every change of the data is noticed, not only accidental damage.
- The data is encrypted with AES-256-GCM. Argon2id makes the key from the password, with 256 MiB of
  memory, which makes it slow to try many passwords. It also means that opening such an archive
  needs this much memory. A long password is still much better than a short one.
 
The encryption comes from the libraries of the [RustCrypto](https://github.com/RustCrypto) project.
`src/crypt.rs` has the details.
 
## Recovery data
 
Disks can lose some of their data over the years. `taf create -r 5` adds recovery data with about
5 % of the size of the archive, and `taf protect` adds it to an archive that exists. `taf test` finds
damage, and `taf repair` writes a repaired copy. If everything could be repaired, that copy is
exactly what the archive was before. The library has `Recovery` for all of this.
 
- Recovery data does not replace a second copy on another disk. It cannot help if the whole file is
  gone.
- With 5 %, about 5 % of the archive can be damaged, wherever that is, also in the list of files or
  in the recovery data. Larger archives are protected in groups of 0.5 to 1 GB, and
  this applies to each group. So 5 % of a large archive cannot all be damaged in one place.
- The archive is repaired in pieces of 64 KiB, or 4 KiB up to a size of 64 MiB. Each place that is
  damaged costs a whole piece, even if it is only one bit.
- If the file was cut off, about as much as the size of the recovery data can be missing. If bytes
  were added or lost in more than one place, it often cannot be repaired.
- Archives with a password can be repaired without it, and the recovery data does not say anything
  more about the files.
- Large archives need 1 to 1.5 GiB of memory for this.
 
The Reed-Solomon code that does this comes from the library
[reed-solomon-simd](https://github.com/AndersTrier/reed-solomon-simd). `src/recovery.rs` has the
details.
 
## The format
 
TAF is made for storage and for programs that use this library. It is not meant as a standard for
exchanging files, so there is no separate specification: this library defines the format. That way,
the compression can get better without waiting for a new standard.
 
What this means for your files:
 
- Every archive says which version of the format it needs.
- Newer versions of the library will read all archives from older releases, starting with the first
  stable one. Until then, the format can change at any time, so do not keep your only copy of
  something in it.
- This version also reads all archives from before it had copies, details from Windows and JPEG
  pictures.
- An older version of the library will give a clear error for an archive that is too new for it.
  `Error::is_too_new` tells this apart from damage, and works without the password. `NEWEST_FORMAT`
  is the newest version that the library can read.

The version of the format is not the version of taf-tracer, because most releases do not change the
format. `taf version` shows both. This is which release came with which version of the format:

| Format | taf-tracer | New |
|---|---|---|
| 1 | 0.2.0 | the first version |
| 2 | 0.2.0 | the same with a password |
| 3 | 0.2.0 | files with the same data are stored once, and details from Windows |
| 4 | 0.2.0 | the same with a password |
| 5 | 0.3.0 | JPEG pictures get a packing of their own |
| 6 | 0.3.0 | the same with a password |

0.2.0 is the first numbered release. Everything before it was called 0.1.0, whatever it could read.
Each release writes the newest two versions that it knows, and reads all before them too. Recovery
data does not change the version of an archive.
 
In short, the data of all files is cut into blocks, which are packed independently of each other.
That is why all processors can work at the same time, and why a single file does not need the whole
archive. The list of files comes at the end. It says which files have the same data as another one,
so if that data gets damaged, all of these files are. BLAKE2b with 256 bits decides whether data is
the same. The details are in `src/index.rs`.
 
## Speed and unsafe code
 
Speed matters here, above all for the fast profiles and for unpacking. So the library may use
`unsafe` code where measurements show that it makes a real difference. For now there is one such
place, which loads data into the cache of the processor before it is needed. It has a comment that
says why it is right, and the rest is safe Rust.
 
## Tracer Zip
 
A file manager for archives, Tracer Zip, is planned as a separate project. It will use this library
for `.taf` files, and will also open ZIP and other archive types. Those are not part of this library.
