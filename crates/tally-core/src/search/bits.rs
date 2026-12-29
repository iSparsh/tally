pub(crate) const UNKNOWN: u64 = 1 << 63;
pub(crate) const LITERALS: u64 = ((1 << 16) - 1) << 26;
pub(crate) const CLASS_COUNT: usize = 42;

const LUT: [u64; 256] = {
    let mut table = [UNKNOWN; 256];
    let mut i = 0;
    while i < table.len() {
        let byte = i as u8;
        table[i] = match byte.to_ascii_lowercase() {
            b'a'..=b'z' => 1 << (byte.to_ascii_lowercase() - b'a'),
            b'0'..=b'9' => 1 << (26 + byte - b'0'),
            b'/' => 1 << 36,
            b'-' => 1 << 37,
            b'_' => 1 << 38,
            b'.' => 1 << 39,
            b' ' => 1 << 40,
            b'+' => 1 << 41,
            _ => UNKNOWN,
        };
        i += 1;
    }
    table
};

pub(crate) fn set_bits(mut bits: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if bits == 0 {
            return None;
        }
        let bit = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        Some(bit)
    })
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Unknown {
    pub editable: usize,
    pub literal: usize,
}

impl Unknown {
    pub(crate) fn from_mask(mask: u64) -> Self {
        Self {
            editable: usize::from(mask & UNKNOWN != 0),
            literal: 0,
        }
    }
}

pub(crate) fn mask(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |bits, &byte| bits | LUT[byte as usize])
}

pub(crate) fn char_mask(c: char) -> u64 {
    if c.is_ascii() {
        LUT[c as usize]
    } else {
        UNKNOWN
    }
}

pub(crate) fn analyze(
    needle: &[char],
    prefix: usize,
    editable: fn(char) -> bool,
) -> (u64, u64, Vec<u64>, Unknown) {
    let mut suffix_bits = vec![0; needle.len() + 1];
    let mut parent_bits = 0;
    let mut unknown = Unknown::default();
    for (at, &c) in needle.iter().enumerate().rev() {
        let bits = char_mask(c);
        suffix_bits[at] = suffix_bits[at + 1] | bits;
        if at < prefix {
            parent_bits |= bits;
        }
        if bits & UNKNOWN != 0 {
            if editable(c) {
                unknown.editable += 1;
            } else {
                unknown.literal += 1;
            }
        }
    }
    (suffix_bits[0], parent_bits, suffix_bits, unknown)
}

pub(crate) fn possible(query: u64, candidate: u64, edits: usize) -> bool {
    possible_unknown(query, candidate, edits, Unknown::from_mask(query))
}

pub(crate) fn possible_unknown(query: u64, candidate: u64, edits: usize, unknown: Unknown) -> bool {
    if candidate & UNKNOWN != 0 {
        return true;
    }
    if unknown.literal > 0 || unknown.editable > edits {
        return false;
    }
    let missing = (query & !UNKNOWN) & !candidate;
    missing & LITERALS == 0 && missing.count_ones() as usize <= edits - unknown.editable
}
