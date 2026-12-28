//! Arithmetic coding of single bits, each with its own probability.

/// Something that packs or unpacks bits.
///
/// Both directions have to do the same with their models, so that code is written only once. The
/// bits that are passed in are what to pack. When unpacking they mean nothing, and what counts is
/// what comes back.
pub(crate) trait Coder {
    /// One bit, where `p` is the probability of a 1, in steps of 1/65536. It must not be 0.
    fn bit(&mut self, p: u32, bit: u32) -> u32;
    /// The lowest `n` bits of a value, up to 16, which are all equally likely.
    fn direct(&mut self, value: u32, n: u32) -> u32;

    /// A number without a useful guess of how large it is.
    fn number(&mut self, value: u32) -> u32 {
        let bits = self.direct(u32::BITS - value.leading_zeros(), 6).min(32);
        let high = self.direct(value >> 16, bits.saturating_sub(16));
        high << 16 | self.direct(value & 0xFFFF, bits.min(16))
    }
}

pub(crate) struct Encoder {
    out: Vec<u8>,
    low: u64,
    range: u64,
}

impl Encoder {
    /// Appends to `out`.
    pub(crate) fn new(out: Vec<u8>) -> Self {
        Encoder {
            out,
            low: 0,
            range: u64::MAX,
        }
    }

    #[inline(always)]
    fn add(&mut self, n: u64) {
        let (low, carry) = self.low.overflowing_add(n);
        self.low = low;
        if carry {
            self.carry();
        }
    }

    #[cold]
    fn carry(&mut self) {
        // The bytes are stored with the highest one first, so that this is an addition.
        for b in self.out.iter_mut().rev() {
            *b = b.wrapping_add(1);
            if *b != 0 {
                break;
            }
        }
    }

    #[inline(always)]
    fn normalize(&mut self) {
        if self.range >> 32 == 0 {
            self.out
                .extend_from_slice(&((self.low >> 32) as u32).to_be_bytes());
            self.low <<= 32;
            self.range <<= 32;
        }
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        // The range is at least 2^32, so it has a number that ends with 32 zeros.
        self.add(0xFFFF_FFFF);
        self.out
            .extend_from_slice(&((self.low >> 32) as u32).to_be_bytes());
        self.out
    }
}

impl Coder for Encoder {
    #[inline(always)]
    fn bit(&mut self, p: u32, bit: u32) -> u32 {
        debug_assert!(p > 0 && p < 1 << 16);
        let bound = (self.range >> 16) * p as u64;
        if bit != 0 {
            self.range = bound;
        } else {
            self.add(bound);
            self.range -= bound;
        }
        self.normalize();
        bit
    }

    #[inline(always)]
    fn direct(&mut self, value: u32, n: u32) -> u32 {
        self.range >>= n;
        self.add(value as u64 * self.range);
        self.normalize();
        value
    }
}

/// Forgets everything. This is for models that only have to learn.
pub(crate) struct Nowhere;

impl Coder for Nowhere {
    #[inline(always)]
    fn bit(&mut self, _: u32, bit: u32) -> u32 {
        bit
    }

    #[inline(always)]
    fn direct(&mut self, value: u32, _: u32) -> u32 {
        value
    }
}

pub(crate) struct Decoder<'a> {
    data: &'a [u8],
    code: u64,
    range: u64,
}

impl<'a> Decoder<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        let mut d = Decoder {
            data,
            code: 0,
            range: u64::MAX,
        };
        d.code = (d.next() as u64) << 32;
        d.code |= d.next() as u64;
        d
    }

    /// The next bytes, or zeros after the end.
    #[inline(always)]
    fn next(&mut self) -> u32 {
        match self.data.split_first_chunk() {
            Some((b, rest)) => {
                self.data = rest;
                u32::from_be_bytes(*b)
            }
            None => 0,
        }
    }

    #[inline(always)]
    fn normalize(&mut self) {
        if self.range >> 32 == 0 {
            self.range <<= 32;
            self.code = self.code << 32 | self.next() as u64;
        }
    }
}

impl Coder for Decoder<'_> {
    #[inline(always)]
    fn bit(&mut self, p: u32, _: u32) -> u32 {
        let bound = (self.range >> 16) * p as u64;
        let bit = self.code < bound;
        if bit {
            self.range = bound;
        } else {
            self.code -= bound;
            self.range -= bound;
        }
        self.normalize();
        bit as u32
    }

    #[inline(always)]
    fn direct(&mut self, _: u32, n: u32) -> u32 {
        self.range >>= n;
        // In damaged data, the code can be outside of the range.
        let value = (self.code / self.range).min((1 << n) - 1);
        self.code -= value * self.range;
        self.normalize();
        value as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        fn run(c: &mut impl Coder, bits: &[u32]) -> Vec<u32> {
            let ps = [1, 65535, 30000, 65535, 64000];
            let mut out = Vec::new();
            for (i, b) in bits.iter().enumerate() {
                out.push(c.bit(ps[i % 5], b & 1));
                out.push(c.direct(b & 0xFFF, 12));
                out.push(c.number(*b));
            }
            out
        }
        let bits: Vec<u32> = (0..5000u32)
            .map(|i| i.wrapping_mul(0x9E37_79B1) >> (i % 32))
            .chain([0, u32::MAX])
            .collect();
        let mut e = Encoder::new(Vec::new());
        let expected = run(&mut e, &bits);
        let packed = e.finish();
        assert!(run(&mut Decoder::new(&packed), &bits) == expected);
    }
}
