use std::fmt::{self, Write};

const ALPHABET: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";
const DIGIT_BITS: u32 = 5;
const DIGITS: usize = u64::BITS.div_ceil(DIGIT_BITS) as usize;
const CAPACITY: usize = 24;

#[derive(Clone, Copy)]
pub struct RowKey {
    bytes: [u8; CAPACITY],
    len: usize,
}

impl RowKey {
    const EMPTY: Self = Self {
        bytes: [0; CAPACITY],
        len: 0,
    };

    pub fn entry(key: u64) -> Self {
        let mut row = Self::EMPTY;
        row.bytes[0] = b'e';
        row.len = 1 + DIGITS;
        for (place, byte) in row.bytes[1..=DIGITS].iter_mut().enumerate() {
            let digits = (key >> (place as u32 * DIGIT_BITS)) as usize % ALPHABET.len();
            *byte = ALPHABET[digits];
        }
        row
    }

    pub fn indexed(kind: char, index: usize) -> Self {
        let mut row = Self::EMPTY;
        #[expect(clippy::expect_used)]
        write!(row, "{kind}{index}").expect("an index fits a row key");
        row
    }

    pub fn as_str(&self) -> &str {
        #[expect(clippy::expect_used)]
        std::str::from_utf8(&self.bytes[..self.len]).expect("row keys are text")
    }
}

impl Write for RowKey {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.len + text.len();
        self.bytes
            .get_mut(self.len..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.len = end;
        Ok(())
    }
}
