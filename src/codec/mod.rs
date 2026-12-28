//! The methods that pack the data of a block.

mod bits;
mod fast;
mod finder;
mod huffman;
mod jpeg;
mod mix;
mod pipeline;
mod range;
mod rows;
mod strong;
mod trees;
mod window;

use crate::error::{Error, Result, corrupt};
use crate::helpers::Helpers;
pub(crate) use jpeg::MAX_JPEG;

/// How the data of a block is packed. The numbers are part of the format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Stored = 0,
    Fast = 1,
    Strong = 2,
    Mix = 3,
    /// The block is one JPEG file.
    Jpeg = 4,
}

impl Method {
    pub(crate) fn from_number(n: u8) -> Result<Self> {
        Ok(match n {
            0 => Method::Stored,
            1 => Method::Fast,
            2 => Method::Strong,
            3 => Method::Mix,
            4 => Method::Jpeg,
            _ => return corrupt("unknown method of packing"),
        })
    }

    /// How much memory unpacking needs for a block of this size, apart from its data.
    pub(crate) fn unpack_memory(self, size: u64) -> u64 {
        match self {
            Method::Mix => mix::MEMORY as u64,
            Method::Jpeg => jpeg::unpack_memory(size),
            _ => 1 << 20,
        }
    }
}

/// How much work to put into packing.
#[derive(Clone, Copy)]
pub(crate) enum Effort {
    Stored,
    Fast(fast::Effort),
    Strong(finder::Effort),
    Mix,
}

impl Effort {
    pub(crate) const FASTEST: Effort = Effort::Fast(fast::Effort { depth: 0, nice: 0 });
    pub(crate) const FAST: Effort = Effort::Fast(fast::Effort { depth: 4, nice: 48 });
    pub(crate) const NORMAL: Effort = Effort::Strong(finder::Effort {
        method: finder::Method::Rows,
        nice: 48,
    });
    pub(crate) const SMALL: Effort = Effort::Strong(finder::Effort {
        method: finder::Method::Trees(48),
        nice: 273,
    });

    /// How much memory packing needs for a block of this size, with its data.
    pub(crate) fn memory(self, block: u64) -> u64 {
        match self {
            Effort::Stored => block,
            Effort::Fast(_) => 6 * block + (1 << 21),
            Effort::Strong(_) => 14 * block + (1 << 24),
            Effort::Mix => 2 * block + mix::MEMORY as u64,
        }
    }
}

/// Packs the data of a block. Data that does not get smaller is stored.
pub(crate) fn pack(mut data: Vec<u8>, effort: Effort, helpers: &Helpers) -> (Method, Vec<u8>) {
    let (method, packed) = match effort {
        Effort::Stored => return (Method::Stored, data),
        Effort::Fast(e) => (Method::Fast, fast::pack(&data, e)),
        Effort::Strong(e) => (Method::Strong, strong::pack(&data, e, helpers)),
        Effort::Mix => (Method::Mix, mix::pack(&mut data)),
    };
    if packed.len() < data.len() {
        (method, packed)
    } else {
        (Method::Stored, data)
    }
}

/// Packs a block that is one JPEG file, which can use about as much memory as other blocks with
/// this effort. If that is not possible, it is packed like other data, or stored if it has more than
/// `usual` bytes.
pub(crate) fn pack_jpeg(
    data: Vec<u8>,
    effort: Effort,
    usual: usize,
    helpers: &Helpers,
) -> (Method, Vec<u8>) {
    if let Some(packed) = jpeg::pack(&data, effort.memory(usual as u64), helpers) {
        return (Method::Jpeg, packed);
    }
    let effort = if data.len() <= usual {
        effort
    } else {
        Effort::Stored
    };
    pack(data, effort, helpers)
}

/// Unpacks a block, which has `size` bytes. Free processors can help with some methods.
pub(crate) fn unpack(
    method: Method,
    data: Vec<u8>,
    size: usize,
    helpers: &Helpers,
) -> Result<Vec<u8>> {
    match method {
        Method::Stored if data.len() == size => Ok(data),
        Method::Stored => corrupt("a stored block has the wrong size"),
        Method::Fast => fast::unpack(&data, size),
        Method::Strong => strong::unpack(&data, size),
        Method::Mix => mix::unpack(&data, size),
        Method::Jpeg => jpeg::unpack(&data, size, helpers),
    }
}

/// Memory for the unpacked data. This gives an error if there is not enough, and the system only
/// has to provide the memory when it is used.
pub(crate) fn zeros(size: usize) -> Result<Vec<u8>> {
    // `vec!` is much faster than `resize`, because it gets memory that is zero already. But it
    // cannot fail, so this tries first.
    drop(empty(size)?);
    Ok(vec![0; size])
}

/// The same, but nothing is in it yet.
fn empty(size: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    data.try_reserve_exact(size)
        .map_err(|_| Error::LimitExceeded("there is not enough memory"))?;
    Ok(data)
}

/// Loads an element into the cache, because it will be needed soon. It does nothing if there is no
/// such element.
///
/// Looking things up in large tables is mostly waiting for the memory. With this, packing with
/// `Effort::FAST` is 1.4 times as fast, and with the strong ones about 1.3 times.
#[inline(always)]
fn prefetch<T>(table: &[T], at: usize) {
    #[cfg(target_arch = "x86_64")]
    if let Some(t) = table.get(at) {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        // SAFETY: all x86-64 processors have this instruction, and it cannot change or fail
        // anything. The address is that of a real element.
        #[allow(unsafe_code)]
        unsafe {
            _mm_prefetch::<_MM_HINT_T0>(std::ptr::from_ref(t).cast());
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (table, at);
}

#[inline(always)]
fn read_u32(data: &[u8], pos: usize) -> u32 {
    let b: &[u8; 4] = data[pos..pos + 4].try_into().expect("4 bytes");
    u32::from_le_bytes(*b)
}

#[inline(always)]
fn read_u64(data: &[u8], pos: usize) -> u64 {
    let b: &[u8; 8] = data[pos..pos + 8].try_into().expect("8 bytes");
    u64::from_le_bytes(*b)
}

/// How many bytes are the same from `a` and from `b` on, where `b` comes later and stops at `end`.
#[inline(always)]
fn common_length(data: &[u8], a: usize, b: usize, end: usize) -> usize {
    let mut n = 0;
    while b + n + 8 <= end {
        let diff = read_u64(data, a + n) ^ read_u64(data, b + n);
        if diff != 0 {
            return n + (diff.trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    while b + n < end && data[a + n] == data[b + n] {
        n += 1;
    }
    n
}

/// Copies `n` bytes from `distance` bytes before `pos`. `out` must have 16 bytes more than that,
/// which can be overwritten.
#[inline(always)]
fn copy_match(out: &mut [u8], mut pos: usize, distance: usize, n: usize) {
    let end = pos + n;
    if distance >= 16 {
        while pos < end {
            let b: [u8; 16] = out[pos - distance..pos - distance + 16]
                .try_into()
                .expect("16 bytes");
            out[pos..pos + 16].copy_from_slice(&b);
            pos += 16;
        }
    } else if n < 32 {
        for p in pos..end {
            out[p] = out[p - distance];
        }
    } else {
        // What was copied can be copied again, so each step can be twice as long.
        let start = pos - distance;
        while pos < end {
            let step = (pos - start).min(end - pos);
            out.copy_within(start..start + step, pos);
            pos += step;
        }
    }
}
