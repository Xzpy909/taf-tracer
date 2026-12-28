//! Changes some kinds of data so that it can be packed better, in a way that can be undone.

use crate::error::{Result, corrupt};
use std::ops::Range;

/// The numbers are part of the format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filter {
    /// Programs for x86 and x86-64. Calls and jumps have the distance to their target. This
    /// replaces it with the target itself, which is the same each time a function is called.
    X86,
    /// The same for 64 bit ARM.
    Arm64,
    /// Replaces each byte with the difference to the one so many bytes before. This is for
    /// sound and pictures that are not packed.
    Delta(u8),
}

/// A part of a file, and the filter for it.
pub(crate) type Section = (Range<u64>, Filter);

/// More sections than this are not worth it.
const MAX_SECTIONS: usize = 64;

fn u16_at(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(*data.get(at..)?.first_chunk()?))
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*data.get(at..)?.first_chunk()?))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*data.get(at..)?.first_chunk()?))
}

/// Where the code is in a program for Linux and similar systems.
fn elf_code(data: &[u8]) -> Option<Vec<Range<u64>>> {
    let is_64 = *data.get(4)? == 2;
    let (headers, size, count) = if is_64 {
        (u64_at(data, 32)?, 56, u16_at(data, 56)?)
    } else {
        (u32_at(data, 28)? as u64, 32, u16_at(data, 44)?)
    };
    let headers = usize::try_from(headers).ok()?;
    let mut code = Vec::new();
    for i in 0..count as usize {
        let h = data.get(headers.checked_add(i * size)?..)?;
        let (flags, start, len) = if is_64 {
            (u32_at(h, 4)?, u64_at(h, 8)?, u64_at(h, 32)?)
        } else {
            (u32_at(h, 24)?, u32_at(h, 4)? as u64, u32_at(h, 16)? as u64)
        };
        // Loaded into memory, and can be run.
        if u32_at(h, 0)? == 1 && flags & 1 != 0 {
            code.push(start..start.saturating_add(len));
        }
    }
    Some(code)
}

/// Where the code is in a program for Windows. `start` is where its main header is.
fn pe_code(data: &[u8], start: usize) -> Option<Vec<Range<u64>>> {
    let count = u16_at(data, start + 6)? as usize;
    let sections = start + 24 + u16_at(data, start + 20)? as usize;
    let mut code = Vec::new();
    for i in 0..count {
        let h = data.get(sections + i * 40..)?;
        if u32_at(h, 36)? & 0x2000_0000 != 0 {
            let (len, start) = (u32_at(h, 16)? as u64, u32_at(h, 20)? as u64);
            code.push(start..start + len);
        }
    }
    Some(code)
}

impl Filter {
    /// Chooses filters for a file by how it starts. The more there is of it, the better.
    ///
    /// In programs, only the code gets one, because it would make other data larger.
    pub(crate) fn choose(data: &[u8]) -> Vec<Section> {
        let Some(filter) = Self::for_kind(data) else {
            return Vec::new();
        };
        let code = if data.starts_with(b"\x7FELF") {
            elf_code(data)
        } else if data.starts_with(b"MZ") {
            u32_at(data, 0x3C).and_then(|start| pe_code(data, start as usize))
        } else {
            None
        };
        let mut code = code.unwrap_or_else(|| std::iter::once(0..u64::MAX).collect());
        code.sort_by_key(|r| r.start);
        code.truncate(MAX_SECTIONS);
        // In files that make no sense, they could overlap.
        let mut end = 0;
        code.retain(|r| {
            let is_good = r.start >= end && r.end > r.start;
            if is_good {
                end = r.end;
            }
            is_good
        });
        code.into_iter().map(|r| (r, filter)).collect()
    }

    fn for_kind(data: &[u8]) -> Option<Self> {
        if data.starts_with(b"\x7FELF") {
            return match u16_at(data, 18)? {
                3 | 62 => Some(Filter::X86),
                183 => Some(Filter::Arm64),
                _ => None,
            };
        }
        if data.starts_with(b"MZ") {
            let start = u32_at(data, 0x3C)? as usize;
            if start > 1 << 20 || u32_at(data, start)? != u32::from_le_bytes(*b"PE\0\0") {
                return None;
            }
            return match u16_at(data, start + 4)? {
                0x14C | 0x8664 => Some(Filter::X86),
                0xAA64 => Some(Filter::Arm64),
                _ => None,
            };
        }
        if data.starts_with(&[0xCF, 0xFA, 0xED, 0xFE]) {
            return match u32_at(data, 4)? {
                0x0100_0007 => Some(Filter::X86),
                0x0100_000C => Some(Filter::Arm64),
                _ => None,
            };
        }
        let bytes = if data.starts_with(b"RIFF") && data.get(8..16)? == b"WAVEfmt " {
            // Only plain numbers, in one of the two ways to say so.
            if !matches!(u16_at(data, 20)?, 1 | 0xFFFE) {
                return None;
            }
            u16_at(data, 32)?
        } else if data.starts_with(b"BM") && u32_at(data, 30)? == 0 && u32_at(data, 14)? >= 40 {
            match u16_at(data, 28)? {
                24 => 3,
                32 => 4,
                _ => return None,
            }
        } else {
            return None;
        };
        u8::try_from(bytes)
            .ok()
            .filter(|b| *b > 0)
            .map(Filter::Delta)
    }

    pub(crate) fn number(self) -> (u8, u8) {
        match self {
            Filter::X86 => (1, 0),
            Filter::Arm64 => (2, 0),
            Filter::Delta(n) => (3, n),
        }
    }

    pub(crate) fn from_number(kind: u8, n: u8) -> Result<Self> {
        match (kind, n) {
            (1, 0) => Ok(Filter::X86),
            (2, 0) => Ok(Filter::Arm64),
            (3, 1..) => Ok(Filter::Delta(n)),
            _ => corrupt("unknown filter"),
        }
    }

    pub(crate) fn apply(self, data: &mut [u8]) {
        match self {
            Filter::X86 => x86::<true>(data),
            Filter::Arm64 => arm64::<true>(data),
            Filter::Delta(n) => {
                for i in (n as usize..data.len()).rev() {
                    data[i] = data[i].wrapping_sub(data[i - n as usize]);
                }
            }
        }
    }

    pub(crate) fn undo(self, data: &mut [u8]) {
        match self {
            Filter::X86 => x86::<false>(data),
            Filter::Arm64 => arm64::<false>(data),
            Filter::Delta(n) => {
                for i in n as usize..data.len() {
                    data[i] = data[i].wrapping_add(data[i - n as usize]);
                }
            }
        }
    }
}

/// Distances are changed if they fit into 25 bits with a sign, and so do the results. So the
/// highest byte says in both directions which ones to change.
///
/// The results are stored with the highest byte first, because the following bytes depend on it.
fn x86<const APPLY: bool>(data: &mut [u8]) {
    let mut i = 0;
    while i + 6 <= data.len() {
        let at = match data[i] {
            0xE8 | 0xE9 => i + 1,
            // Jumps with a condition.
            0x0F if data[i + 1] & 0xF0 == 0x80 => i + 2,
            _ => {
                i += 1;
                continue;
            }
        };
        let next = at + 4;
        let Some(b) = data.get_mut(at..next) else {
            break;
        };
        let bytes = [b[0], b[1], b[2], b[3]];
        let v = if APPLY {
            u32::from_le_bytes(bytes)
        } else {
            u32::from_be_bytes(bytes)
        };
        let is_near = matches!(v >> 24, 0 | 0xFF);
        let v = if !is_near {
            v
        } else {
            let v = if APPLY {
                v.wrapping_add(next as u32)
            } else {
                v.wrapping_sub(next as u32)
            };
            // Copies the sign to the upper bits.
            ((v << 7) as i32 >> 7) as u32
        };
        b.copy_from_slice(&if APPLY {
            v.to_be_bytes()
        } else {
            v.to_le_bytes()
        });
        // Always go past all of it. Otherwise something could look like a call in one direction,
        // but not in the other.
        i = next;
    }
}

fn arm64<const APPLY: bool>(data: &mut [u8]) {
    for (i, b) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let v = u32::from_le_bytes(*b);
        // The instruction `bl`, with a distance of 26 bits.
        if v >> 26 == 0b10_0101 {
            let i = i as u32;
            let to = if APPLY {
                v.wrapping_add(i)
            } else {
                v.wrapping_sub(i)
            };
            *b = (v & 0xFC00_0000 | to & 0x03FF_FFFF).to_le_bytes();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_code() {
        let mut elf = vec![0; 64 + 2 * 56];
        elf[..5].copy_from_slice(b"\x7FELF\x02");
        elf[18] = 62;
        elf[32] = 64;
        elf[56] = 2;
        // The first section is only data.
        elf[64] = 1;
        elf[64 + 4] = 4;
        elf[64 + 56] = 1;
        elf[64 + 56 + 4] = 5;
        elf[64 + 56 + 9] = 0x10;
        elf[64 + 56 + 33] = 0x20;
        let code = vec![(0x1000..0x3000, Filter::X86)];
        assert_eq!(Filter::choose(&elf), code);

        let mut pe = vec![0; 0x80 + 24 + 16 + 40];
        pe[..2].copy_from_slice(b"MZ");
        pe[0x3C] = 0x80;
        pe[0x80..0x82].copy_from_slice(b"PE");
        pe[0x84..0x86].copy_from_slice(&0x8664u16.to_le_bytes());
        pe[0x86] = 1;
        pe[0x80 + 20] = 16;
        let section = 0x80 + 24 + 16;
        pe[section + 17] = 0x20;
        pe[section + 21] = 0x10;
        pe[section + 39] = 0x20;
        assert_eq!(Filter::choose(&pe), code);

        // Whatever is missing, it must not panic.
        for data in [&elf, &pe] {
            for n in 0..data.len() {
                Filter::choose(&data[..n]);
            }
        }
    }

    #[test]
    fn can_be_undone() {
        let mut x = 7u32;
        let mut data: Vec<u8> = (0..200_000)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Many bytes that mean something.
                [
                    0xE8,
                    0xE9,
                    0x0F,
                    0x80,
                    0x85,
                    0,
                    0xFF,
                    0x94,
                    1,
                    (x >> 9) as u8,
                ][(x >> 20) as usize % 10]
            })
            .collect();
        for cut in 0..8 {
            data.truncate(data.len() - cut);
            for f in [
                Filter::X86,
                Filter::Arm64,
                Filter::Delta(1),
                Filter::Delta(6),
            ] {
                let mut changed = data.clone();
                f.apply(&mut changed);
                assert!(changed != data);
                f.undo(&mut changed);
                assert!(changed == data, "{f:?}");
            }
        }
    }
}
