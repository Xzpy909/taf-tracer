//! Reading and writing single bits, from the lowest bit of each byte on.

/// How many bits there are for sure after `BitReader::refill`.
pub(crate) const REFILLED: u32 = 56;

#[derive(Default)]
pub(crate) struct BitWriter {
    pub(crate) out: Vec<u8>,
    bits: u64,
    count: u32,
}

impl BitWriter {
    /// Writes the lowest `n` bits of `value`, which must have no others. `n` is 32 at most.
    #[inline]
    pub(crate) fn put(&mut self, value: u64, n: u32) {
        debug_assert!(n <= 32 && value >> n == 0);
        self.bits |= value << self.count;
        self.count += n;
        if self.count >= 32 {
            self.out
                .extend_from_slice(&(self.bits as u32).to_le_bytes());
            self.bits >>= 32;
            self.count -= 32;
        }
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        let n = self.count.div_ceil(8) as usize;
        self.out.extend_from_slice(&self.bits.to_le_bytes()[..n]);
        self.out
    }
}

/// Reads bits. After the end of the data, there are only zeros. That is not an error here, as
/// damage is noticed later, by the checksum of the unpacked data.
pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bits: u64,
    count: u32,
}

impl<'a> BitReader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        BitReader {
            data,
            pos: 0,
            bits: 0,
            count: 0,
        }
    }

    /// Makes sure that there are at least `REFILLED` bits.
    #[inline(always)]
    pub(crate) fn refill(&mut self) {
        let next = match self.data.get(self.pos..).and_then(|d| d.first_chunk()) {
            Some(b) => u64::from_le_bytes(*b),
            None => self.last_bytes(),
        };
        self.bits |= next << self.count;
        self.pos += (63 - self.count as usize) >> 3;
        self.count |= 56;
    }

    #[cold]
    fn last_bytes(&self) -> u64 {
        let rest = self.data.get(self.pos..).unwrap_or(&[]);
        rest.iter().rev().fold(0, |v, b| v << 8 | *b as u64)
    }

    #[inline(always)]
    pub(crate) fn peek(&self) -> u64 {
        self.bits
    }

    /// Goes on by `n` bits, of which there must be enough.
    #[inline(always)]
    pub(crate) fn skip(&mut self, n: u32) {
        self.bits >>= n & 63;
        self.count = self.count.wrapping_sub(n);
    }

    /// Reads up to 32 bits, of which there must be enough.
    #[inline(always)]
    pub(crate) fn take(&mut self, n: u32) -> u32 {
        let v = self.bits & ((1u64 << (n & 63)) - 1);
        self.skip(n);
        v as u32
    }
}
