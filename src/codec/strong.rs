//! The method for small files that are still fast to unpack: matches with earlier data, and
//! arithmetic coding.
//!
//! This follows the ideas of LZMA. The main differences are that each probability is the average
//! of one that adapts fast and one that adapts slowly, and that blocks are independent, so that
//! the unpacked data itself is the dictionary.

use super::finder::Effort;
use super::range::{Coder, Decoder, Encoder, Nowhere};
use super::window::Window;
use super::{common_length, copy_match, pipeline};
use crate::error::{EARLY_END, Result, corrupt};
use crate::helpers::Helpers;

const MIN_MATCH: usize = 2;
/// How many bytes copying may write too much.
const SLACK: usize = 16;
/// Lengths from here on are stored in a way that the parser does not consider.
const LONG: usize = 16 + 255 + MIN_MATCH;
/// How far the parser looks ahead.
const AHEAD: usize = 1 << 12;

const LITERAL: u32 = u32::MAX;
/// What to add to distances, as smaller numbers mean one of the previous distances.
const NEW: u32 = 4;
const FIRST_REPS: [u32; 4] = [1; 4];

/// The probability of a 1.
#[derive(Clone, Copy)]
struct Prob([u16; 2]);

const HALF: Prob = Prob([1 << 15; 2]);

impl Prob {
    #[inline(always)]
    fn get(self) -> u32 {
        (self.0[0] as u32 + self.0[1] as u32) / 2
    }

    #[inline(always)]
    fn code(&mut self, c: &mut impl Coder, bit: u32) -> u32 {
        let bit = c.bit(self.get(), bit);
        let [fast, slow] = &mut self.0;
        // Neither can reach 0 or 65536.
        let target = 0u32.wrapping_sub(bit) & 0xFFFF;
        *fast = (*fast as i32 + ((target as i32 - *fast as i32) >> 4) + (bit ^ 1) as i32) as u16;
        *slow = (*slow as i32 + ((target as i32 - *slow as i32) >> 7) + (bit ^ 1) as i32) as u16;
        bit
    }

    #[inline(always)]
    fn price(self, bit: u32) -> u32 {
        let p = self.get();
        PRICES[(if bit != 0 { p } else { 65536 - p }) as usize >> 7 & 511]
    }
}

/// How many bits it takes to store something with a probability in steps of 1/512, times 64.
static PRICES: [u32; 512] = {
    let mut t = [0; 512];
    let mut i = 0;
    while i < t.len() {
        // The probability is this divided by 1024.
        let n = 2 * i as u64 + 1;
        let mut log = n.ilog2();
        // From 1 to 2, in steps of 1/2^31. The square has twice the logarithm.
        let mut x = n << (31 - log);
        let mut bits = 0;
        while bits < 6 {
            x = (x * x) >> 31;
            let is_large = x >= 1 << 32;
            log = log << 1 | is_large as u32;
            x >>= is_large as u32;
            bits += 1;
        }
        t[i] = 10 * BIT_PRICE - log - (n > 1) as u32;
        i += 1;
    }
    t
};
const BIT_PRICE: u32 = 64;

/// A value of `BITS` bits, from the highest bit on.
fn tree<const BITS: u32>(c: &mut impl Coder, probs: &mut [Prob], value: u32) -> u32 {
    let mut node = 1;
    for i in (0..BITS).rev() {
        node = node << 1 | probs[node as usize].code(c, value >> i & 1);
    }
    node - (1 << BITS)
}

fn tree_price<const BITS: u32>(probs: &[Prob], value: u32) -> u32 {
    let mut node = 1;
    let mut price = 0;
    for i in (0..BITS).rev() {
        let bit = value >> i & 1;
        price += probs[node as usize].price(bit);
        node = node << 1 | bit;
    }
    price
}

/// A value of `n` bits, from the lowest bit on.
fn reverse_tree(c: &mut impl Coder, probs: &mut [Prob], value: u32, n: u32) -> u32 {
    let mut node = 1;
    let mut out = 0;
    for i in 0..n {
        let bit = probs[node as usize].code(c, value >> i & 1);
        node = node << 1 | bit;
        out |= bit << i;
    }
    out
}

fn reverse_tree_price(probs: &[Prob], value: u32, n: u32) -> u32 {
    let mut node = 1;
    let mut price = 0;
    for i in 0..n {
        let bit = value >> i & 1;
        price += probs[node as usize].price(bit);
        node = node << 1 | bit;
    }
    price
}

/// The most different positions in a group of bytes, such as an instruction.
const POSITIONS: usize = 4;

#[derive(Clone)]
struct Lengths {
    choice: [Prob; 2],
    low: [[Prob; 8]; POSITIONS],
    mid: [[Prob; 8]; POSITIONS],
    high: [Prob; 256],
}

impl Lengths {
    fn new() -> Self {
        Lengths {
            choice: [HALF; 2],
            low: [[HALF; 8]; POSITIONS],
            mid: [[HALF; 8]; POSITIONS],
            high: [HALF; 256],
        }
    }

    #[inline(always)]
    fn code(&mut self, c: &mut impl Coder, at: usize, length: usize) -> usize {
        let n = length.wrapping_sub(MIN_MATCH) as u32;
        let n = if self.choice[0].code(c, (n >= 8) as u32) == 0 {
            tree::<3>(c, &mut self.low[at], n)
        } else if self.choice[1].code(c, (n >= 16) as u32) == 0 {
            8 + tree::<3>(c, &mut self.mid[at], n.wrapping_sub(8))
        } else {
            let high = n.wrapping_sub(16);
            match tree::<8>(c, &mut self.high, high.min(255)) {
                255 => c.number(high.wrapping_sub(255)).saturating_add(16 + 255),
                h => 16 + h,
            }
        };
        n as usize + MIN_MATCH
    }

    fn prices(&self, at: usize, out: &mut [u32; LONG]) {
        for (n, out) in out[MIN_MATCH..].iter_mut().enumerate() {
            let v = n as u32;
            *out = self.choice[0].price((n >= 8) as u32)
                + match n {
                    0..8 => tree_price::<3>(&self.low[at], v),
                    8..16 => self.choice[1].price(0) + tree_price::<3>(&self.mid[at], v - 8),
                    _ => self.choice[1].price(1) + tree_price::<8>(&self.high, v - 16),
                };
        }
    }
}

/// What the kinds of the last few steps were.
type State = u8;
const STATES: usize = 12;

fn after_literal(s: State) -> State {
    match s {
        0..4 => 0,
        4..10 => s - 3,
        _ => s - 6,
    }
}

fn after_match(s: State) -> State {
    if s < 7 { 7 } else { 10 }
}

fn after_rep(s: State) -> State {
    if s < 7 { 8 } else { 11 }
}

fn after_short_rep(s: State) -> State {
    if s < 7 { 9 } else { 11 }
}

/// Settings that depend on the kind of data.
#[derive(Clone, Copy)]
struct Params {
    /// How many bits of the position matter.
    position_bits: u8,
    /// How many bits of the previous byte matter for a literal.
    literal_bits: u8,
}

impl Params {
    fn choose(data: &[u8]) -> Self {
        let sample = data.chunks(4096).step_by(16).flatten();
        let (mut text, mut all) = (0, 0);
        for b in sample {
            all += 1;
            text += matches!(b, b'\t' | b'\n' | b'\r' | b' '..=b'~') as usize;
        }
        // In text, nothing starts at even positions more often than at others.
        if text * 10 > all * 9 {
            Params {
                position_bits: 0,
                literal_bits: 4,
            }
        } else {
            Params {
                position_bits: 2,
                literal_bits: 3,
            }
        }
    }

    fn to_byte(self) -> u8 {
        self.position_bits << 4 | self.literal_bits
    }

    fn from_byte(b: u8) -> Result<Self> {
        let p = Params {
            position_bits: b >> 4,
            literal_bits: b & 15,
        };
        if p.position_bits > 2 || p.literal_bits > 8 {
            return corrupt("wrong settings of a block");
        }
        Ok(p)
    }
}

#[derive(Clone)]
struct Model {
    params: Params,
    is_match: [[Prob; POSITIONS]; STATES],
    is_rep: [Prob; STATES],
    is_not_rep0: [Prob; STATES],
    is_long_rep0: [[Prob; POSITIONS]; STATES],
    is_not_rep1: [Prob; STATES],
    is_rep3: [Prob; STATES],
    match_lengths: Lengths,
    rep_lengths: Lengths,
    slots: [[Prob; 64]; 4],
    /// The lower bits of short distances.
    short: [[Prob; 32]; 14],
    align: [Prob; 16],
    literals: Vec<[Prob; 0x300]>,
}

/// Distances are stored as a slot, with their size and highest bits, and the other bits.
fn slot(d: u32) -> (u32, u32) {
    if d < 4 {
        return (d, 0);
    }
    let bits = d.ilog2() - 1;
    (bits * 2 + (d >> bits), bits)
}

/// The slot from which on most bits are not modeled.
const FAR_SLOT: u32 = 14;

fn length_group(length: usize) -> usize {
    (length - MIN_MATCH).min(3)
}

impl Model {
    fn new(params: Params) -> Self {
        Model {
            params,
            is_match: [[HALF; POSITIONS]; STATES],
            is_rep: [HALF; STATES],
            is_not_rep0: [HALF; STATES],
            is_long_rep0: [[HALF; POSITIONS]; STATES],
            is_not_rep1: [HALF; STATES],
            is_rep3: [HALF; STATES],
            match_lengths: Lengths::new(),
            rep_lengths: Lengths::new(),
            slots: [[HALF; 64]; 4],
            short: [[HALF; 32]; 14],
            align: [HALF; 16],
            literals: vec![[HALF; 0x300]; 1 << params.literal_bits],
        }
    }

    #[inline(always)]
    fn position(&self, pos: usize) -> usize {
        pos & ((1 << self.params.position_bits) - 1)
    }

    #[inline(always)]
    fn literal_context(&self, previous: u8) -> usize {
        previous as usize >> (8 - self.params.literal_bits)
    }

    /// A byte without a match. After a match, the byte that followed the earlier data is `other`,
    /// and what comes now is most likely something else.
    #[inline(always)]
    fn literal(&mut self, c: &mut impl Coder, previous: u8, other: Option<u8>, byte: u8) -> u8 {
        let context = self.literal_context(previous);
        let probs = &mut self.literals[context];
        let Some(other) = other else {
            let probs = probs.first_chunk_mut::<256>().expect("there are 768");
            return tree::<8>(c, probs, byte as u32) as u8;
        };
        let mut node = 1;
        let mut same = 0x100;
        for i in (0..8).rev() {
            let expected = other as u32 >> i & 1;
            let at = (same << expected) + node;
            let bit = probs[at as usize].code(c, byte as u32 >> i & 1);
            node = node << 1 | bit;
            same &= ((bit ^ expected) << 8) ^ 0x100;
        }
        node as u8
    }

    fn literal_price(&self, previous: u8, other: Option<u8>, byte: u8) -> u32 {
        let probs = &self.literals[self.literal_context(previous)];
        let Some(other) = other else {
            return tree_price::<8>(probs, byte as u32);
        };
        let mut node = 1;
        let mut same = 0x100;
        let mut price = 0;
        for i in (0..8).rev() {
            let expected = other as u32 >> i & 1;
            let bit = byte as u32 >> i & 1;
            price += probs[((same << expected) + node) as usize].price(bit);
            node = node << 1 | bit;
            same &= ((bit ^ expected) << 8) ^ 0x100;
        }
        price
    }

    /// The distance of a match, minus 1.
    #[inline(always)]
    fn distance(&mut self, c: &mut impl Coder, group: usize, d: u32) -> u32 {
        let s = tree::<6>(c, &mut self.slots[group], slot(d).0);
        if s < 4 {
            return s;
        }
        let bits = s / 2 - 1;
        let base = (2 | s & 1) << bits;
        let rest = d.wrapping_sub(base);
        if s < FAR_SLOT {
            return base + reverse_tree(c, &mut self.short[s as usize], rest, bits);
        }
        let mut high = 0;
        let mut left = bits - 4;
        while left > 0 {
            let n = left.min(16);
            left -= n;
            high = high << n | c.direct(rest >> (4 + left) & ((1 << n) - 1), n);
        }
        base + (high << 4) + reverse_tree(c, &mut self.align, rest & 15, 4)
    }

    /// Everything about a step except for the byte of a literal. A step is a literal, or a match
    /// with its length and its offset. That is a distance and `NEW`, or the number of a previous
    /// distance. The length is 1 for a single byte with the previous distance.
    #[inline(always)]
    fn step(
        &mut self,
        c: &mut impl Coder,
        state: State,
        at: usize,
        (length, offset): (usize, u32),
    ) -> (usize, u32) {
        let s = state as usize;
        if self.is_match[s][at].code(c, (offset != LITERAL) as u32) == 0 {
            return (1, LITERAL);
        }
        if self.is_rep[s].code(c, (offset < NEW) as u32) == 0 {
            let length = self.match_lengths.code(c, at, length);
            let d = self.distance(c, length_group(length), offset.wrapping_sub(NEW + 1));
            return (length, d.saturating_add(NEW + 1).min(LITERAL - 1));
        }
        let offset = if self.is_not_rep0[s].code(c, (offset > 0) as u32) == 0 {
            if self.is_long_rep0[s][at].code(c, (length > 1) as u32) == 0 {
                return (1, 0);
            }
            0
        } else if self.is_not_rep1[s].code(c, (offset > 1) as u32) == 0 {
            1
        } else {
            2 + self.is_rep3[s].code(c, (offset > 2) as u32)
        };
        (self.rep_lengths.code(c, at, length), offset)
    }
}

/// The state and the previous distances after a step.
#[inline(always)]
fn advance(state: &mut State, reps: &mut [u32; 4], length: usize, offset: u32) {
    match offset {
        LITERAL => *state = after_literal(*state),
        0 if length == 1 => *state = after_short_rep(*state),
        0..NEW => {
            *state = after_rep(*state);
            reps[..=offset as usize].rotate_right(1);
        }
        _ => {
            *state = after_match(*state);
            *reps = [offset - NEW, reps[0], reps[1], reps[2]];
        }
    }
}

pub(crate) fn unpack(data: &[u8], size: usize) -> Result<Vec<u8>> {
    let (&params, data) = data.split_first().ok_or(EARLY_END)?;
    let mut model = Model::new(Params::from_byte(params)?);
    let c = &mut Decoder::new(data);
    let mut out = super::zeros(size + SLACK)?;
    let mut pos = 0;
    let mut state = 0;
    let mut reps = FIRST_REPS;
    let mut previous = 0;
    while pos < size {
        let at = model.position(pos);
        let (length, offset) = model.step(c, state, at, (0, 0));
        if offset == LITERAL {
            // The state says that there was a match, so the distance is right.
            let other = (state >= 7).then(|| out[pos - reps[0] as usize]);
            previous = model.literal(c, previous, other, 0);
            out[pos] = previous;
            state = after_literal(state);
            pos += 1;
            continue;
        }
        advance(&mut state, &mut reps, length, offset);
        let distance = reps[0] as usize;
        if distance > pos {
            return corrupt("a match starts before the data");
        }
        if length > size - pos {
            return corrupt("a block is too large");
        }
        copy_match(&mut out, pos, distance, length);
        pos += length;
        previous = out[pos - 1];
    }
    out.truncate(size);
    Ok(out)
}

pub(crate) fn pack(data: &[u8], effort: Effort, helpers: &Helpers) -> Vec<u8> {
    let effort = Effort {
        nice: effort.nice.min(LONG - 1),
        ..effort
    };
    let params = Params::choose(data);
    let mut out = Vec::with_capacity(data.len() / 3);
    out.push(params.to_byte());
    pipeline::pack(data, effort, Packer::new(params, out), helpers)
}

/// A length and a distance, or 1 and 0 for a literal. The length is 1 for a single byte with the
/// previous distance.
pub(crate) type Step = (u32, u32);

/// What there is at the start of a part of the data, or before it.
#[derive(Clone)]
pub(crate) struct Start {
    model: Model,
    state: State,
    reps: [u32; 4],
}

/// Writes what the parsers chose.
pub(crate) struct Packer {
    now: Start,
    coder: Encoder,
    pos: usize,
    /// The last step of the part before, which can still get longer.
    last: Option<Step>,
}

impl Packer {
    /// Appends to `out`.
    fn new(params: Params, out: Vec<u8>) -> Self {
        Packer {
            now: Start {
                model: Model::new(params),
                state: 0,
                reps: FIRST_REPS,
            },
            coder: Encoder::new(out),
            pos: 0,
            last: None,
        }
    }

    /// The current model. A parser can start with it, also if it is for a later part.
    pub(crate) fn start(&self) -> Start {
        self.now.clone()
    }

    /// Adds the steps of the next part.
    pub(crate) fn add(&mut self, data: &[u8], mut steps: &[Step]) {
        if let (Some(last), Some((first, rest))) = (&mut self.last, steps.split_first())
            && first.1 > 0
            && first.1 == last.1
        {
            // This match only ended because the part did.
            last.0 += first.0;
            steps = rest;
        }
        let Some((last, steps)) = steps.split_last() else {
            return;
        };
        if let Some(before) = self.last.replace(*last) {
            self.step(data, before);
        }
        for step in steps {
            self.step(data, *step);
        }
    }

    pub(crate) fn finish(mut self, data: &[u8]) -> Vec<u8> {
        if let Some(last) = self.last.take() {
            self.step(data, last);
        }
        self.coder.finish()
    }

    #[inline(always)]
    fn step(&mut self, data: &[u8], (length, distance): Step) {
        // The parser may have had other previous distances at the start of the part.
        let offset = match self.now.reps.iter().position(|r| *r == distance) {
            Some(0) => 0,
            Some(rep) if length > 1 => rep as u32,
            None if length > 1 => distance + NEW,
            _ => LITERAL,
        };
        let step = (length as usize, offset);
        self.now.code(&mut self.coder, data, self.pos, step);
        self.pos += length as usize;
    }
}

impl Start {
    #[inline(always)]
    fn code(&mut self, c: &mut impl Coder, data: &[u8], pos: usize, step: (usize, u32)) {
        let at = self.model.position(pos);
        self.model.step(c, self.state, at, step);
        if step.1 == LITERAL {
            let (previous, other) = literal_neighbors(data, pos, self.state, self.reps[0]);
            self.model.literal(c, previous, other, data[pos]);
        }
        advance(&mut self.state, &mut self.reps, step.0, step.1);
    }
}

#[inline(always)]
fn literal_neighbors(data: &[u8], pos: usize, state: State, rep: u32) -> (u8, Option<u8>) {
    let previous = if pos > 0 { data[pos - 1] } else { 0 };
    (previous, (state >= 7).then(|| data[pos - rep as usize]))
}

/// The cheapest known way to get to a position.
#[derive(Clone, Copy)]
struct Node {
    /// Where the last step started.
    from: u32,
    length: u32,
    offset: u32,
    /// If this is not 0, the way from `from` is a first step with this length and `first_offset`,
    /// a literal, and then a match with the previous distance.
    first_length: u32,
    first_offset: u32,
    state: State,
    reps: [u32; 4],
}

const NO_NODE: Node = Node {
    from: 0,
    length: 0,
    offset: 0,
    first_length: 0,
    first_offset: 0,
    state: 0,
    reps: FIRST_REPS,
};

/// The positions that the parser looks at.
struct Nodes {
    /// The lowest known price for each one, or `u32::MAX`.
    prices: Vec<u32>,
    ways: Vec<Node>,
    /// The last one that can be reached.
    end: usize,
}

impl Nodes {
    #[inline(always)]
    fn offer(
        &mut self,
        to: usize,
        price: u32,
        from: usize,
        step: (usize, u32),
        first: (usize, u32),
    ) {
        if price < self.prices[to] {
            self.prices[to] = price;
            self.end = self.end.max(to);
            let n = &mut self.ways[to];
            n.from = from as u32;
            (n.length, n.offset) = (step.0 as u32, step.1);
            (n.first_length, n.first_offset) = (first.0 as u32, first.1);
        }
    }
}

/// Finds a cheap way to store the data with matches and literals.
pub(crate) struct Parser {
    nice: usize,
    /// This learns from what the parser chooses, as the one of the packer will do later.
    now: Start,
    nodes: Nodes,
    matches: Vec<(u32, u32)>,
    /// The result, from the last step to the first one.
    steps: Vec<(usize, u32)>,
    match_prices: [[u32; LONG]; POSITIONS],
    rep_prices: [[u32; LONG]; POSITIONS],
    slot_prices: [[u32; 64]; 4],
    short_prices: [[u32; 128]; 4],
    align_prices: [u32; 16],
}

impl Parser {
    pub(crate) fn new(effort: Effort, start: &Start) -> Self {
        Parser {
            nice: effort.nice,
            now: start.clone(),
            nodes: Nodes {
                prices: vec![u32::MAX; AHEAD + 2 * LONG + 2],
                ways: vec![NO_NODE; AHEAD + 2 * LONG + 2],
                end: 0,
            },
            matches: Vec::new(),
            steps: Vec::new(),
            match_prices: [[0; LONG]; POSITIONS],
            rep_prices: [[0; LONG]; POSITIONS],
            slot_prices: [[0; 64]; 4],
            short_prices: [[0; 128]; 4],
            align_prices: [0; 16],
        }
    }

    fn update_prices(&mut self) {
        let m = &self.now.model;
        for at in 0..1 << m.params.position_bits {
            m.match_lengths.prices(at, &mut self.match_prices[at]);
            m.rep_lengths.prices(at, &mut self.rep_prices[at]);
        }
        for group in 0..4 {
            for s in 0..64 {
                let direct = if s < FAR_SLOT { 0 } else { s / 2 - 5 };
                self.slot_prices[group][s as usize] =
                    tree_price::<6>(&m.slots[group], s) + direct * BIT_PRICE;
            }
            for d in 0..128 {
                let (s, bits) = slot(d);
                let rest = d & ((1 << bits) - 1);
                let price = match s {
                    0..4 => 0,
                    _ => reverse_tree_price(&m.short[s as usize], rest, bits),
                };
                self.short_prices[group][d as usize] = self.slot_prices[group][s as usize] + price;
            }
        }
        for v in 0..16 {
            self.align_prices[v as usize] = reverse_tree_price(&m.align, v, 4);
        }
    }

    #[inline(always)]
    fn distance_price(&self, length: usize, d: u32) -> u32 {
        let group = length_group(length);
        if d < 128 {
            self.short_prices[group][d as usize]
        } else {
            self.slot_prices[group][slot(d).0 as usize] + self.align_prices[d as usize & 15]
        }
    }

    /// The price of the bits that say which previous distance a longer match has.
    fn rep_price(&self, state: State, at: usize, rep: u32) -> u32 {
        let (m, s) = (&self.now.model, state as usize);
        m.is_match[s][at].price(1)
            + m.is_rep[s].price(1)
            + match rep {
                0 => m.is_not_rep0[s].price(0) + m.is_long_rep0[s][at].price(1),
                1 => m.is_not_rep0[s].price(1) + m.is_not_rep1[s].price(0),
                _ => {
                    m.is_not_rep0[s].price(1)
                        + m.is_not_rep1[s].price(1)
                        + m.is_rep3[s].price(rep - 2)
                }
            }
    }

    /// Tries a literal and a match with the previous distance after another step. Often only one
    /// byte is different, and this finds a way that is better only when it is taken as a whole.
    #[inline(always)]
    fn offer_after(
        &mut self,
        data: &[u8],
        pos: usize,
        node: usize,
        price: u32,
        before: (State, [u32; 4]),
        first: (usize, u32),
    ) {
        let distance = match first.1 {
            LITERAL => before.1[0],
            rep @ 0..NEW => before.1[rep as usize],
            new => new - NEW,
        };
        let at = pos + first.0 + 1;
        // Mostly this is all.
        if at + 2 <= data.len() && data[at..at + 2] == data[at - distance as usize..][..2] {
            self.offer_long_after(data, pos, node, price, before, first);
        }
    }

    #[inline(never)]
    fn offer_long_after(
        &mut self,
        data: &[u8],
        pos: usize,
        node: usize,
        price: u32,
        (mut state, mut reps): (State, [u32; 4]),
        first: (usize, u32),
    ) {
        let mid = pos + first.0;
        let rep_at = |r: u32| mid + 1 - r as usize;
        advance(&mut state, &mut reps, first.0, first.1);
        let end = data.len().min(mid + 1 + self.nice);
        let n = common_length(data, rep_at(reps[0]), mid + 1, end);
        let (previous, other) = literal_neighbors(data, mid, state, reps[0]);
        let price = price
            + self.now.model.is_match[state as usize][self.now.model.position(mid)].price(0)
            + self.now.model.literal_price(previous, other, data[mid]);
        let at = self.now.model.position(mid + 1);
        let price = price + self.rep_price(after_literal(state), at, 0) + self.rep_prices[at][n];
        self.nodes
            .offer(node + first.0 + 1 + n, price, node, (n, 0), first);
    }

    /// Finds steps for the data from `pos` to its end, and appends them to `out`.
    pub(crate) fn parse_part(
        &mut self,
        data: &[u8],
        mut pos: usize,
        start: &Start,
        window: &mut Window,
        out: &mut Vec<Step>,
    ) {
        self.now.clone_from(start);
        let mut next_update = pos;
        while pos < data.len() {
            if pos >= next_update {
                next_update = pos + (1 << 12);
                self.update_prices();
            }
            self.parse(data, window, pos);
            while let Some((length, offset)) = self.steps.pop() {
                let distance = match offset {
                    LITERAL => 0,
                    0..NEW => self.now.reps[offset as usize],
                    _ => offset - NEW,
                };
                out.push((length as u32, distance));
                self.now.code(&mut Nowhere, data, pos, (length, offset));
                pos += length;
            }
        }
    }

    /// Finds the steps from `start` on, and puts them into `steps`.
    fn parse(&mut self, data: &[u8], window: &mut Window, start: usize) {
        let Start { state, reps, .. } = self.now;
        self.steps.clear();
        self.nodes.end = 0;
        self.nodes.prices[0] = 0;
        self.nodes.ways[0] = Node {
            state,
            reps,
            ..NO_NODE
        };
        let mut cur = 0;
        loop {
            if cur > 0 {
                if cur == self.nodes.end || cur >= AHEAD {
                    break;
                }
                // If the next position costs no more, a good way hardly ever goes through this one.
                if self.nodes.prices[cur + 1] <= self.nodes.prices[cur] {
                    cur += 1;
                    continue;
                }
                self.arrive(cur);
            }
            if let Some(long) = self.offer_all(data, window, start + cur, cur) {
                self.steps.push(long);
                break;
            }
            cur += 1;
        }
        debug_assert!(start + cur <= data.len());
        self.nodes.prices[..=self.nodes.end].fill(u32::MAX);
        while cur > 0 {
            let n = &self.nodes.ways[cur];
            self.steps.push((n.length as usize, n.offset));
            if n.first_length > 0 {
                self.steps.push((1, LITERAL));
                self.steps.push((n.first_length as usize, n.first_offset));
            }
            cur = n.from as usize;
        }
    }

    /// Finds out the state at a node, now that the best way to it is known.
    fn arrive(&mut self, cur: usize) {
        let ways = &mut self.nodes.ways;
        let n = ways[cur];
        let Node {
            mut state,
            mut reps,
            ..
        } = ways[n.from as usize];
        if n.first_length > 0 {
            advance(
                &mut state,
                &mut reps,
                n.first_length as usize,
                n.first_offset,
            );
            advance(&mut state, &mut reps, 1, LITERAL);
        }
        advance(&mut state, &mut reps, n.length as usize, n.offset);
        ways[cur].state = state;
        ways[cur].reps = reps;
    }

    /// Tries all steps from a node on. If one is so long that it should be taken anyway, this
    /// returns only that.
    fn offer_all(
        &mut self,
        data: &[u8],
        window: &mut Window,
        pos: usize,
        cur: usize,
    ) -> Option<(usize, u32)> {
        let price = self.nodes.prices[cur];
        let Node { state, reps, .. } = self.nodes.ways[cur];
        let mut matches = std::mem::take(&mut self.matches);
        window.get(pos, &mut matches);
        let left = data.len() - pos;
        let limit = left.min(self.nice);
        // These can go on behind the end of the part.
        for m in &mut matches {
            m.0 = m.0.min(limit as u32);
        }
        if limit < MIN_MATCH {
            matches.clear();
        }

        let mut rep_lengths = [0; 4];
        for (n, &r) in rep_lengths.iter_mut().zip(&reps) {
            let r = r as usize;
            if r <= pos {
                *n = common_length(data, pos - r, pos, pos + limit);
            }
        }
        let mut long = rep_lengths
            .iter()
            .position(|n| *n == self.nice)
            .map(|i| i as u32);
        if let (None, Some(&(n, d))) = (long, matches.last())
            && n as usize == self.nice
        {
            long = Some(d + NEW);
        }
        if let Some(offset) = long {
            let d = match offset {
                0..NEW => reps[offset as usize],
                _ => offset - NEW,
            };
            let n = common_length(data, pos - d as usize, pos, data.len());
            self.matches = matches;
            return Some((n, offset));
        }

        let s = state as usize;
        let at = self.now.model.position(pos);
        let is_match = self.now.model.is_match[s][at];
        let (previous, other) = literal_neighbors(data, pos, state, reps[0]);
        let literal =
            price + is_match.price(0) + self.now.model.literal_price(previous, other, data[pos]);
        self.nodes
            .offer(cur + 1, literal, cur, (1, LITERAL), (0, 0));
        let is_rep = self.now.model.is_rep[s];
        if rep_lengths[0] > 0 {
            let short = price
                + is_match.price(1)
                + is_rep.price(1)
                + self.now.model.is_not_rep0[s].price(0)
                + self.now.model.is_long_rep0[s][at].price(0);
            self.nodes.offer(cur + 1, short, cur, (1, 0), (0, 0));
        } else if reps[0] as usize <= pos {
            self.offer_after(data, pos, cur, literal, (state, reps), (1, LITERAL));
        }
        for (i, &n) in rep_lengths.iter().enumerate() {
            if n < MIN_MATCH {
                continue;
            }
            let base = price + self.rep_price(state, at, i as u32);
            for (n, p) in (MIN_MATCH..=n).zip(&self.rep_prices[at][MIN_MATCH..]) {
                self.nodes
                    .offer(cur + n, base + p, cur, (n, i as u32), (0, 0));
            }
            let p = base + self.rep_prices[at][n];
            self.offer_after(data, pos, cur, p, (state, reps), (n, i as u32));
        }
        let base = price + is_match.price(1) + is_rep.price(0);
        let mut n = MIN_MATCH;
        for &(longest, d) in &matches {
            let longest = longest as usize;
            let step = |n| (n, d + NEW);
            // Only the shortest lengths make a difference for the price of the distance.
            while n < longest.min(MIN_MATCH + 3) {
                let p = base + self.match_prices[at][n] + self.distance_price(n, d - 1);
                self.nodes.offer(cur + n, p, cur, step(n), (0, 0));
                n += 1;
            }
            let base = base + self.distance_price(longest, d - 1);
            for (n, p) in (n..=longest).zip(&self.match_prices[at][n..]) {
                self.nodes.offer(cur + n, base + p, cur, step(n), (0, 0));
            }
            let p = base + self.match_prices[at][longest];
            self.offer_after(data, pos, cur, p, (state, reps), step(longest));
            n = longest + 1;
        }
        self.matches = matches;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::Effort as Profile;
    use super::super::pipeline::PART;
    use super::*;

    #[test]
    fn parts_fit_together() {
        let mut x = 1u32;
        let mut next = || {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            x >> 16
        };
        // Lines with a few changes, so that there are matches everywhere.
        let mut data = b"Whiplash, Moonforge and Calypso. ".repeat(8 * PART / 32);
        for _ in 0..40_000 {
            let at = (next() << 5) as usize % data.len();
            data[at] = next() as u8;
        }
        // One match that goes over several parts.
        data[2 * PART - 100..4 * PART + 100].fill(0);
        for size in [
            0,
            1,
            PART - 1,
            PART,
            PART + 1,
            PART + 2,
            3 * PART,
            7 * PART + 5,
        ] {
            let data = &data[..size];
            for profile in [Profile::NORMAL, Profile::SMALL] {
                let Profile::Strong(effort) = profile else {
                    panic!("both use this method");
                };
                let packed = pack(data, effort, &Helpers::new(0));
                assert!(unpack(&packed, size).unwrap() == data);
                assert!(packed == pack(data, effort, &Helpers::new(1)));
                assert!(packed == pack(data, effort, &Helpers::new(6)));
            }
        }
        let zeros = vec![0; 5 * PART];
        let Profile::Strong(effort) = Profile::NORMAL else {
            panic!("this uses this method");
        };
        // The parts cost nothing if a match goes through all of them.
        assert!(pack(&zeros, effort, &Helpers::new(2)).len() < 30);
    }
}
