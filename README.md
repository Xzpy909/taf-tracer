# taf-tracer
 
A Rust library for the Tracer Archive Format (`.taf`), an archive format for storing files in less
space.
 
## Status
 
Just started. There is no code yet, and this page describes the plan.
 
## What it will be
 
- An encoder and a decoder for `.taf` archives, which hold files and folders. Compression is
  lossless: every file comes out exactly as it went in.
- Several compression profiles, from very fast to as small as possible, because a daily backup and
  a long-term archive need different things.
- A list of the contents, and single files, without unpacking the whole archive.
- Checksums, so that damage is noticed. Damaged archives will give errors, and never a panic.
- Archives larger than the memory of the computer.
 
## The format
 
TAF is made for storage and for programs that use this library. It is not meant as a standard for
exchanging files, so there is no separate specification: this library defines the format. That way,
the compression can get better without waiting for a new standard.
 
What this means for your files:
 
- Every archive says which version of the format it needs.
- Newer versions of the library will read all archives from older releases, starting with the first
  stable one. Until then, the format can change at any time, so do not keep your only copy of
  something in it.
- An older version of the library will give a clear error for an archive that is too new for it.
 
## Speed and unsafe code
 
Speed matters here, above all for the fast profiles and for unpacking. So the library may use
`unsafe` code, for example for SIMD instructions, where measurements show that it makes a real
difference. Each such place will have a comment that says why it is right, and the rest will be safe
Rust.
 
## Tracer Zip
 
A file manager for archives, Tracer Zip, is planned as a separate project. It will use this library
for `.taf` files, and will also open ZIP and other archive types. Those are not part of this library.
