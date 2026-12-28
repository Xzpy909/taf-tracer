//! Packs JPEG pictures, with the library `lepton_jpeg`.
//!
//! JPEG has weak codes for its numbers. This undoes them and packs the numbers much better, which
//! makes most pictures about a fifth smaller. Unpacking makes the same codes again, so the file
//! comes back exactly, with everything else that is in it.
//!
//! What is stored is a whole file in the format of Lepton. The library must stay at one version:
//! another one could guess the numbers differently, and then archives could not be read any more.
//! `tests/data/jpeg.taf` notices that.

use crate::error::{Result, corrupt};
use crate::helpers::{Helper, Helpers};
use lepton_jpeg::{
    EnabledFeatures, ExitCode, LeptonError, LeptonThreadPool, SingleThreadPool,
    catch_unwind_result, decode_lepton, encode_lepton,
};
use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::thread;

/// Pictures must be smaller than this, because they are in memory as a whole.
pub(crate) const MAX_JPEG: usize = 1 << 26;

/// In how many parts a picture is packed. They can be unpacked at the same time, and cost about
/// half a percent of the size.
const PARTS: usize = 4;

/// What the library needs apart from the numbers of the picture.
const OTHER_MEMORY: u64 = 1 << 24;

/// How much memory the numbers of a picture may need, for a file of this size. Real pictures need
/// up to about 30 times their size, and only those with almost nothing on them need more. Without
/// this, a tiny block could use a lot of memory.
fn most_numbers(size: u64) -> u64 {
    size.saturating_mul(64).clamp(1 << 25, 1 << 29)
}

/// How much memory unpacking a picture of this size may need, apart from its data.
pub(super) fn unpack_memory(size: u64) -> u64 {
    most_numbers(size) + OTHER_MEMORY
}

/// Packing and unpacking use the same settings, so what one allows, the other does too.
fn settings(size: usize, numbers: u64) -> EnabledFeatures {
    EnabledFeatures {
        // Progressive pictures go over their numbers many times. This is enough for 64 times, or
        // fewer for very large ones, so that a tiny block cannot take minutes.
        max_jpeg_work_units: (numbers / 128 * 64).min(1 << 26),
        max_jpeg_coefficient_bytes: numbers,
        max_jpeg_file_size: size.min(MAX_JPEG) as u32,
        max_partitions: PARTS as u32,
        max_processor_threads: PARTS as u32,
        ..EnabledFeatures::compat_lepton_vector_write()
    }
}

/// Starts up to `most` threads for the parts of one picture.
struct Threads {
    most: usize,
    count: AtomicUsize,
}

/// Calls the library so that it can use this many threads. Its panics become errors.
fn with_threads<T>(
    count: usize,
    f: impl FnOnce(&dyn LeptonThreadPool) -> std::result::Result<T, LeptonError>,
) -> std::result::Result<T, LeptonError> {
    catch_unwind_result(|| {
        if count > 1 {
            f(&Threads {
                most: count,
                count: AtomicUsize::new(0),
            })
        } else {
            f(&SingleThreadPool::default())
        }
    })
}

impl LeptonThreadPool for Threads {
    fn max_parallelism(&self) -> usize {
        self.most
    }

    fn run(&self, f: Box<dyn FnOnce() + Send + 'static>) {
        // The library only uses `try_run`. Without the thread, it notices that nothing comes.
        let _ = self.try_run(f);
    }

    fn try_run(
        &self,
        f: Box<dyn FnOnce() + Send + 'static>,
    ) -> std::result::Result<(), LeptonError> {
        // The library asks for a thread for each part, but one is enough to do the work of all.
        if self.count.fetch_add(1, Relaxed) >= self.most {
            return Ok(());
        }
        match thread::Builder::new().spawn(f) {
            Ok(_) => {}
            Err(_) if self.count.load(Relaxed) > 1 => {}
            Err(e) => return Err(LeptonError::new(ExitCode::OsError, e.to_string())),
        }
        Ok(())
    }
}

/// Packs a JPEG file. Returns None if it does not get smaller, or if anything about it would not
/// come back exactly. `memory` is about how much may be used.
pub(super) fn pack(data: &[u8], memory: u64, helpers: &Helpers) -> Option<Vec<u8>> {
    if data.len() >= MAX_JPEG {
        return None;
    }
    let numbers = most_numbers(data.len() as u64).min(memory.max(1 << 26));
    let settings = settings(data.len(), numbers);
    let others = others(helpers);
    let threads = others.len() + 1;
    let mut packed = Vec::new();
    // The library puts the parts together in the same order with any number of threads.
    with_threads(threads, |pool| {
        let mut out = Cursor::new(&mut packed);
        encode_lepton(&mut Cursor::new(data), &mut out, &settings, pool)
    })
    .ok()?;
    if packed.len() >= data.len() {
        return None;
    }
    let again = unpack_with(&packed, data.len(), threads).ok()?;
    (again == data).then_some(packed)
}

/// Free processors that can help with a picture.
fn others(helpers: &Helpers) -> Vec<Helper> {
    (1..PARTS).map_while(|_| helpers.take()).collect()
}

/// Unpacks a JPEG file, which has `size` bytes.
pub(super) fn unpack(packed: &[u8], size: usize, helpers: &Helpers) -> Result<Vec<u8>> {
    let others = others(helpers);
    unpack_with(packed, size, others.len() + 1)
}

fn unpack_with(packed: &[u8], size: usize, threads: usize) -> Result<Vec<u8>> {
    if size >= MAX_JPEG {
        return corrupt("a picture is too large");
    }
    let settings = settings(size, most_numbers(size as u64));
    let mut data = super::empty(size)?;
    let mut input = Cursor::new(packed);
    let result = with_threads(threads, |pool| {
        decode_lepton(&mut input, &mut data, &settings, pool)
    });
    if result.is_err() || data.len() != size {
        return corrupt("a picture cannot be unpacked");
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PICTURES: [&[u8]; 3] = [
        include_bytes!("../../tests/data/pictures/color.jpg"),
        include_bytes!("../../tests/data/pictures/progressive.jpg"),
        include_bytes!("../../tests/data/pictures/gray.jpg"),
    ];

    fn pack(data: &[u8], processors: usize) -> Option<Vec<u8>> {
        super::pack(data, 1 << 30, &Helpers::new(processors))
    }

    #[test]
    fn same_with_any_number_of_threads() {
        for data in PICTURES {
            let packed = pack(data, 0).unwrap();
            for threads in 1..6 {
                assert!(pack(data, threads).unwrap() == packed);
                assert!(unpack_with(&packed, data.len(), threads).unwrap() == data);
            }
        }
    }

    #[test]
    fn wrong_sizes() {
        for data in PICTURES {
            let packed = pack(data, 0).unwrap();
            for threads in [1, 4] {
                for size in [0, 1, data.len() - 1, data.len() + 1, MAX_JPEG, 1 << 30] {
                    assert!(unpack_with(&packed, size, threads).is_err(), "{size}");
                }
                for n in (0..packed.len()).step_by(97) {
                    assert!(
                        unpack_with(&packed[..n], data.len(), threads).is_err(),
                        "{n}"
                    );
                }
            }
        }
    }

    /// A small file must not be able to say that it is an enormous picture.
    #[test]
    fn too_many_pixels() {
        let mut data = PICTURES[0].to_vec();
        let frame = data.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        data[frame + 5..frame + 9].copy_from_slice(&[0x3F, 0, 0x3F, 0]);
        let numbers = 1 << 29;
        let all = settings(data.len(), numbers);
        let read = |s: &EnabledFeatures| {
            let mut out = Cursor::new(Vec::new());
            let pool = SingleThreadPool::default();
            encode_lepton(&mut Cursor::new(&data), &mut out, s, &pool).map(|_| out.into_inner())
        };
        assert!(pack(&data, 0).is_none());
        // Even if someone made such an archive, it cannot be unpacked.
        if let Ok(packed) = read(&EnabledFeatures {
            max_jpeg_coefficient_bytes: u64::MAX,
            ..all
        }) {
            assert!(unpack_with(&packed, data.len(), 1).is_err());
        }
    }
}
