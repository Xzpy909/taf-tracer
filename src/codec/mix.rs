//! The method for the smallest files: many guesses for each bit, mixed by how good they were.
//!
//! This is experimental. Several models predict the next bit, each from other parts of the data
//! before it, such as the last three bytes or the current word. Small neural networks learn while
//! the data goes through which of the models to trust. The better the prediction is, the less
//! space the bit needs.
//!
//! Unpacking has to make the same predictions, so it takes as long as packing. For the same
//! reason, everything here is part of the format: any change of the predictions makes older
//! archives unreadable. The calculations use only basic operations on numbers, which have the
//! same results on all processors.

use super::range::{Coder, Decoder, Encoder};
use crate::error::Result;

/// The most memory that this needs for a block, apart from its data.
pub(crate) const MEMORY: usize = (1 << MAX_LINE_BITS) * size_of::<Line>() + (1 << 24);

const MAX_LINE_BITS: u32 = 22;

/// `e` to the power of `x`, without the functions of the system, which are not the same
/// everywhere.
const fn exp(x: f64) -> f64 {
    // Close to 0, a few terms of the series are enough.
    let small = x / 1024.0;
    let mut term = 1.0;
    let mut sum = 1.0;
    let mut i = 1;
    while i < 8 {
        term = term * small / i as f64;
        sum += term;
        i += 1;
    }
    i = 0;
    while i < 10 {
        sum *= sum;
        i += 1;
    }
    sum
}

/// The networks work with ln(p / (1 - p)) instead of a probability p. These are the limits.
const MAX_LOGIT: f32 = 11.0;
const LOGIT_STEPS: f32 = 128.0;
const HALF_LOGITS: usize = (MAX_LOGIT * LOGIT_STEPS) as usize;

/// The probabilities for values from -`MAX_LOGIT` to `MAX_LOGIT`.
static SQUASH: [f32; 2 * HALF_LOGITS + 1] = {
    let mut t = [0.0; 2 * HALF_LOGITS + 1];
    let mut i = 0;
    while i < t.len() {
        let x = (i as f64 - HALF_LOGITS as f64) / LOGIT_STEPS as f64;
        t[i] = (1.0 / (1.0 + exp(-x))) as f32;
        i += 1;
    }
    t
};

/// The opposite, for probabilities in steps of 1/4096.
static STRETCH: [f32; 4096] = {
    let mut t = [0.0; 4096];
    let mut i = 0;
    // This is only a search for the right place, so that no logarithm is needed.
    let mut x = -9.5;
    while i < 4096 {
        let p = (i as f64 + 0.5) / 4096.0;
        while 1.0 / (1.0 + exp(-x)) < p {
            x += 1.0 / 256.0;
        }
        t[i] = x as f32;
        i += 1;
    }
    t
};

#[inline(always)]
fn squash(x: f32) -> f32 {
    SQUASH[((x + MAX_LOGIT) * LOGIT_STEPS) as usize & 4095]
}

#[inline(always)]
fn stretch(p: u16) -> f32 {
    STRETCH[p as usize >> 4]
}

#[inline(always)]
fn clamp(x: f32) -> f32 {
    x.clamp(-MAX_LOGIT, MAX_LOGIT)
}

/// How many contexts there are, with one model for each.
const CONTEXTS: usize = 8;
const MATCHES: usize = 2;
/// The inputs of the networks, rounded up so that they can be processed several at a time.
const INPUTS: usize = 24;
const NETWORKS: usize = 4;

/// What is known about one bit in one context.
#[derive(Clone, Copy)]
struct Slot {
    /// The probability of a 1, in steps of 1/65536.
    p: u16,
    /// The last bits here, after a 1. At the start there are fewer than seven.
    history: u8,
    count: u8,
}

const NEW_SLOT: Slot = Slot {
    p: 1 << 15,
    history: 1,
    count: 0,
};

/// All slots for half a byte in one context. They are in one line of the cache.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
struct Line {
    /// To notice if another context has the same place.
    check: u32,
    slots: [Slot; 15],
}

/// How much a new bit counts, by how many there were before it, in steps of 1/65536.
static RATES: [u32; 256] = {
    let mut t = [0; 256];
    let mut i = 0;
    while i < 256 {
        t[i] = 65536 * 2 / (2 * i as u32 + 3);
        i += 1;
    }
    t
};

const COUNT_LIMIT: u8 = 126;

#[inline(always)]
fn adapt(p: &mut u16, bit: u32, shift: u32) {
    let target = 0u32.wrapping_sub(bit) & 0xFFFF;
    *p = (*p as i32 + ((target as i32 - *p as i32) >> shift)) as u16;
}

#[inline(always)]
fn dot(a: &[f32; INPUTS], b: &[f32; INPUTS]) -> f32 {
    let mut sums = [0.0f32; 8];
    for (a, b) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        for i in 0..8 {
            sums[i] += a[i] * b[i];
        }
    }
    // The order matters for the result, and so it must stay like this.
    ((sums[0] + sums[4]) + (sums[1] + sums[5])) + ((sums[2] + sums[6]) + (sums[3] + sums[7]))
}

#[inline(always)]
fn train(weights: &mut [f32; INPUTS], inputs: &[f32; INPUTS], rate: f32) {
    for (w, x) in weights.iter_mut().zip(inputs) {
        *w += x * rate;
    }
}

/// Follows the data after the last place where the last few bytes were the same.
struct MatchModel {
    min: usize,
    heads: Vec<u32>,
    /// The next byte is expected to be the one here.
    at: usize,
    length: usize,
    expected: u32,
    /// How often the expected bit was right, by the length of the match.
    ps: [u16; 64],
    used: usize,
}

impl MatchModel {
    fn new(min: usize, bits: u32) -> Self {
        MatchModel {
            min,
            heads: vec![0; 1 << bits],
            at: 0,
            length: 0,
            expected: 0,
            ps: [0xC000; 64],
            used: 0,
        }
    }

    #[inline(always)]
    fn next_byte(&mut self, data: &[u8], pos: usize) {
        if self.length > 0 && data[self.at] == data[pos - 1] {
            self.at += 1;
            self.length += 1;
        } else {
            self.length = 0;
        }
        if pos < self.min {
            return;
        }
        let mut hash = 0u32;
        for b in &data[pos - self.min..pos] {
            hash = hash.wrapping_mul(0x2F0B_4C47).wrapping_add(*b as u32 + 1);
        }
        let bits = self.heads.len().ilog2();
        let head = &mut self.heads[(hash.wrapping_mul(0x9E37_79B1) >> (32 - bits)) as usize];
        if self.length == 0 && *head > 0 {
            self.at = *head as usize;
            while self.length < 400
                && self.length < self.at
                && data[self.at - 1 - self.length] == data[pos - 1 - self.length]
            {
                self.length += 1;
            }
            if self.length < self.min {
                self.length = 0;
            }
        }
        *head = pos as u32;
        self.expected = data[self.at] as u32 | 0x100;
    }

    fn bucket(&self) -> usize {
        match self.length {
            0 => 0,
            n @ 1..16 => n,
            n @ 16..32 => 16 + (n - 16) / 4,
            n @ 32..64 => 20 + (n - 32) / 8,
            n => (24 + (n.ilog2() - 6) as usize).min(31),
        }
    }

    /// The guess for the next bit, when `node` has the bits of this byte after a 1.
    #[inline(always)]
    fn predict(&mut self, node: u32, left: u32) -> (f32, f32) {
        self.used = usize::MAX;
        if self.length == 0 || self.expected >> (left + 1) != node {
            return (0.0, 0.0);
        }
        self.used = self.bucket();
        let x = stretch(self.ps[self.used]);
        let bit = self.expected >> left & 1;
        let one = self.length.min(32) as f32 / 16.0;
        if bit == 1 { (x, one) } else { (-x, -one) }
    }

    #[inline(always)]
    fn update(&mut self, bit: u32, left: u32) {
        if self.used < 64 {
            let right = (self.expected >> left & 1 == bit) as u32;
            adapt(&mut self.ps[self.used], right, 6);
        }
    }
}

/// Corrects a probability by what really happened after similar ones in the same context.
struct Correction {
    ps: Vec<[u16; 25]>,
    at: (usize, usize),
}

impl Correction {
    fn new(contexts: usize) -> Self {
        let start = std::array::from_fn(|i| (squash(clamp(i as f32 - 12.0)) * 65535.0) as u16);
        Correction {
            ps: vec![start; contexts],
            at: (0, 0),
        }
    }

    #[inline(always)]
    fn apply(&mut self, context: usize, logit: f32) -> f32 {
        let x = logit + 12.0;
        let i = (x as usize).min(23);
        let part = x - i as f32;
        self.at = (context, i + (part >= 0.5) as usize);
        let ps = &self.ps[context];
        (ps[i] as f32 * (1.0 - part) + ps[i + 1] as f32 * part) * (1.0 / 65536.0)
    }

    #[inline(always)]
    fn update(&mut self, bit: u32) {
        adapt(&mut self.ps[self.at.0][self.at.1], bit, 6);
    }
}

struct Predictor {
    lines: Vec<Line>,
    line_bits: u32,
    hashes: [u32; CONTEXTS],
    /// The lines for the current half of a byte.
    current: [usize; CONTEXTS],
    /// What follows after each history in each context.
    histories: Vec<[u16; 1024]>,
    used_histories: [usize; CONTEXTS],
    order0: [u16; 256],
    matches: [MatchModel; MATCHES],
    inputs: [f32; INPUTS],
    networks: [Vec<[f32; INPUTS]>; NETWORKS],
    chosen: [usize; NETWORKS],
    /// The outputs of the networks, and the network that mixes them.
    outputs: [f32; NETWORKS],
    last: Vec<[f32; NETWORKS]>,
    corrections: [Correction; 2],
    /// The bits of the current byte, after a 1.
    node: u32,
    /// The last eight bytes. The last one is the lowest.
    before: u64,
    word: u32,
    p: f32,
}

const RATE: f32 = 0.004;
const LAST_RATE: f32 = 0.0015;

impl Predictor {
    fn new(size: usize) -> Self {
        let line_bits = (size.max(1 << 8).ilog2() + 2).min(MAX_LINE_BITS);
        let sizes = [256, 256 * 3, 9 * 8, 256];
        let line = Line {
            check: 0,
            slots: [NEW_SLOT; 15],
        };
        let mut start = [0.0; INPUTS];
        start[..2 * CONTEXTS + 2 * MATCHES].fill(0.15);
        let match_bits = (size.max(1 << 10).ilog2()).min(22);
        Predictor {
            lines: vec![line; 1 << line_bits],
            line_bits,
            hashes: [0; CONTEXTS],
            current: [0; CONTEXTS],
            histories: vec![first_histories(); CONTEXTS],
            used_histories: [0; CONTEXTS],
            order0: [1 << 15; 256],
            matches: [
                MatchModel::new(5, match_bits),
                MatchModel::new(12, match_bits),
            ],
            inputs: [0.0; INPUTS],
            networks: sizes.map(|n| vec![start; n]),
            chosen: [0; NETWORKS],
            outputs: [0.0; NETWORKS],
            last: vec![[1.0 / NETWORKS as f32; NETWORKS]; 256],
            corrections: [Correction::new(1 << 16), Correction::new(1 << 16)],
            node: 1,
            before: 0,
            word: 0,
            p: 0.5,
        }
    }

    /// Chooses the contexts after a whole byte.
    #[inline(always)]
    fn next_byte(&mut self, data: &[u8], pos: usize) {
        if pos > 0 {
            let b = data[pos - 1];
            self.before = self.before << 8 | b as u64;
            self.word = if b.is_ascii_alphanumeric() || b >= 0x80 {
                (self.word + b.to_ascii_lowercase() as u32 + 1).wrapping_mul(0x2F0B_4C47 << 1 | 1)
            } else {
                0
            };
            for m in &mut self.matches {
                m.next_byte(data, pos);
            }
        }
        let b = self.before;
        let contexts = [
            b & 0xFF,
            b & 0xFFFF,
            b & 0xFF_FFFF,
            b & 0xFFFF_FFFF,
            b & 0xFFFF_FFFF_FFFF,
            (self.word as u64) << 8 | b & 0xFF,
            b & 0xFFFF_FF00,
            b & 0xF0F0_F0FF,
        ];
        for (i, (h, c)) in self.hashes.iter_mut().zip(contexts).enumerate() {
            let c = (c + 1).wrapping_mul(0x9E37_79B1_85EB_CA87) ^ i as u64;
            *h = (c.wrapping_mul(0xC2B2_AE3D_27D4_EB4F) >> 32) as u32;
        }
        self.node = 1;
        self.choose_lines();
    }

    /// Finds the lines for the next half of a byte.
    #[inline(always)]
    fn choose_lines(&mut self) {
        let hashes = self
            .hashes
            .map(|h| (h ^ self.node.wrapping_mul(0x3D4D_51CB)).wrapping_mul(0x9E37_79B1));
        let shift = 32 - self.line_bits;
        for (current, h) in self.current.iter_mut().zip(hashes) {
            let first = (h >> shift) as usize;
            // The bits that are not in the place, and some that are.
            let check = h.wrapping_mul(0x85EB_CA77) | 1;
            let mut best = first;
            let mut lowest = u32::MAX;
            for at in [first, first ^ 1, first ^ 2] {
                let l = &self.lines[at];
                if l.check == check {
                    best = at;
                    break;
                }
                let count = l.slots[0].count as u32 + (l.check != 0) as u32;
                if count < lowest {
                    lowest = count;
                    best = at;
                }
            }
            let l = &mut self.lines[best];
            if l.check != check {
                *l = Line {
                    check,
                    slots: [NEW_SLOT; 15],
                };
            }
            *current = best;
        }
    }

    /// The probability that the next bit is a 1. `left` is how many bits come after it.
    #[inline(always)]
    fn predict(&mut self, left: u32) -> u32 {
        let slot = self.slot(left);
        let mut known = 0;
        for i in 0..CONTEXTS {
            let s = self.lines[self.current[i]].slots[slot];
            let class = match s.count {
                0..8 => 0,
                8..16 => 1,
                16..40 => 2,
                _ => 3,
            };
            let h = class << 8 | s.history as usize;
            self.used_histories[i] = h;
            self.inputs[2 * i] = stretch(s.p);
            self.inputs[2 * i + 1] = if s.count > 0 {
                stretch(self.histories[i][h])
            } else {
                0.0
            };
            known += (s.count > 0) as usize;
        }
        let mut longest = 0;
        for (i, m) in self.matches.iter_mut().enumerate() {
            let at = 2 * CONTEXTS + 2 * i;
            (self.inputs[at], self.inputs[at + 1]) = m.predict(self.node, left);
            if m.used != usize::MAX {
                longest = longest.max(1 + (m.length >= 16) as usize);
            }
        }
        let at = 2 * CONTEXTS + 2 * MATCHES;
        self.inputs[at] = stretch(self.order0[self.node as usize]);
        self.inputs[at + 1] = 0.3;

        let c1 = self.before as usize & 0xFF;
        self.chosen = [
            self.node as usize,
            longest << 8 | c1,
            known << 3 | left as usize,
            self.before as usize >> 8 & 0xFF,
        ];
        for i in 0..NETWORKS {
            self.outputs[i] = clamp(dot(&self.inputs, &self.networks[i][self.chosen[i]]));
        }
        let mut x = 0.0;
        for (o, w) in self.outputs.iter().zip(&self.last[self.node as usize]) {
            x += o * w;
        }
        let x = clamp(x);
        self.p = squash(x);
        let two = (self.before as u32 & 0xFFFF) << 8 | self.node;
        let a = self.corrections[0].apply(c1 << 8 | self.node as usize, x);
        let b = self.corrections[1].apply((two.wrapping_mul(0x9E37_79B1) >> 16) as usize, x);
        let p = self.p * 0.25 + a * 0.25 + b * 0.5;
        ((p * 65536.0) as u32).clamp(1, 65535)
    }

    fn slot(&self, left: u32) -> usize {
        // Counts from 0 in each half of the byte.
        let node = self.node as usize;
        if left >= 4 {
            node - 1
        } else {
            let bits = 3 - left;
            (node & ((1 << bits) - 1)) + (1 << bits) - 1
        }
    }

    #[inline(always)]
    fn update(&mut self, bit: u32, left: u32) {
        let slot = self.slot(left);
        let target = bit as f32;
        for i in 0..NETWORKS {
            let error = target - squash(self.outputs[i]);
            train(
                &mut self.networks[i][self.chosen[i]],
                &self.inputs,
                error * RATE,
            );
        }
        let error = (target - self.p) * LAST_RATE;
        for (w, o) in self.last[self.node as usize].iter_mut().zip(&self.outputs) {
            *w += o * error;
        }
        for c in &mut self.corrections {
            c.update(bit);
        }
        for i in 0..CONTEXTS {
            adapt(&mut self.histories[i][self.used_histories[i]], bit, 7);
            let s = &mut self.lines[self.current[i]].slots[slot];
            let target = 0u32.wrapping_sub(bit) & 0xFFFF;
            let step = ((target as i64 - s.p as i64) * RATES[s.count as usize] as i64) >> 16;
            s.p = (s.p as i64 + step) as u16;
            s.count = (s.count + 1).min(COUNT_LIMIT);
            let h = (s.history as u32) << 1 | bit;
            s.history = if h >= 256 { h & 127 | 128 } else { h } as u8;
        }
        for m in &mut self.matches {
            m.update(bit, left);
        }
        adapt(&mut self.order0[self.node as usize], bit, 5);
        self.node = self.node << 1 | bit;
        if left == 4 {
            self.choose_lines();
        }
    }
}

/// A guess for each history: the ones in it, among all bits in it.
fn first_histories() -> [u16; 1024] {
    std::array::from_fn(|i| {
        let h = (i as u32 & 0xFF).max(1);
        let bits = h.ilog2();
        let ones = h.count_ones() - 1;
        ((ones * 2 + 1) * 65535 / (bits * 2 + 2)) as u16
    })
}

/// Packs or unpacks the data. Bytes are only read before they are written.
#[inline(always)]
fn run(c: &mut impl Coder, data: &mut [u8]) {
    let mut model = Predictor::new(data.len());
    for pos in 0..data.len() {
        model.next_byte(data, pos);
        let byte = data[pos] as u32;
        for left in (0..8).rev() {
            let p = model.predict(left);
            let bit = c.bit(p, byte >> left & 1);
            model.update(bit, left);
        }
        data[pos] = model.node as u8;
    }
}

pub(crate) fn pack(data: &mut [u8]) -> Vec<u8> {
    let mut c = Encoder::new(Vec::with_capacity(data.len() / 4));
    run(&mut c, data);
    c.finish()
}

pub(crate) fn unpack(data: &[u8], size: usize) -> Result<Vec<u8>> {
    let mut out = super::zeros(size)?;
    run(&mut Decoder::new(data), &mut out);
    Ok(out)
}
