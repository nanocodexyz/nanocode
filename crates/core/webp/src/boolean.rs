use crate::error::WebpError;

pub(crate) const LEAF: u8 = 0x80;

pub(crate) struct BooleanDecoder<'a> {
    data: &'a [u8],
    position: usize,
    value: u64,
    range: u32,
    bit_count: i32,
    trailing_zero_read: bool,
    exhausted: bool,
}

impl<'a> BooleanDecoder<'a> {
    pub(crate) const fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            position: 0,
            value: 0,
            range: 255,
            bit_count: -8,
            trailing_zero_read: false,
            exhausted: false,
        }
    }

    #[cold]
    fn load_tail(&mut self) -> bool {
        if self.position < self.data.len() {
            self.value = (self.value << 8) | u64::from(self.data[self.position]);
            self.position += 1;
            self.bit_count += 8;
            return true;
        }
        if !self.trailing_zero_read {
            self.trailing_zero_read = true;
            self.value <<= 8;
            self.bit_count += 8;
            return true;
        }
        self.exhausted = true;
        false
    }

    #[inline(always)]
    fn load(&mut self) -> bool {
        if let Some(word) = self.data.get(self.position..self.position + 4) {
            self.value =
                (self.value << 32) | u64::from(u32::from_be_bytes(word.try_into().unwrap()));
            self.position += 4;
            self.bit_count += 32;
            return true;
        }
        self.load_tail()
    }

    #[inline(always)]
    pub(crate) fn read_bit(&mut self, probability: u8) -> bool {
        if self.bit_count < 0 && !self.load() {
            return false;
        }
        let split = 1 + (((self.range - 1) * u32::from(probability)) >> 8);
        let split_shifted = u64::from(split) << self.bit_count;
        let bit = if self.value >= split_shifted {
            self.range -= split;
            self.value -= split_shifted;
            true
        } else {
            self.range = split;
            false
        };
        let shift = self.range.leading_zeros().saturating_sub(24);
        self.range <<= shift;
        self.bit_count -= shift as i32;
        bit
    }

    pub(crate) fn read_flag(&mut self) -> bool {
        self.read_bit(128)
    }

    pub(crate) fn read_literal(&mut self, bits: u8) -> u8 {
        (0..bits).fold(0u8, |v, _| (v << 1) + u8::from(self.read_flag()))
    }

    pub(crate) fn read_signed(&mut self, bits: u8) -> i32 {
        if !self.read_flag() {
            return 0;
        }
        let mag = i32::from(self.read_literal(bits));
        if self.read_flag() { -mag } else { mag }
    }

    #[inline(always)]
    pub(crate) fn read_tree(&mut self, tree: &[[u8; 2]], probs: &[u8], mut index: usize) -> u8 {
        for _ in 0..tree.len() {
            let next = tree[index][usize::from(self.read_bit(probs[index]))];
            if next & LEAF != 0 {
                return next & !LEAF;
            }
            index = usize::from(next);
        }
        unreachable!()
    }

    pub(crate) const fn ensure(&self) -> Result<(), WebpError> {
        if self.exhausted {
            Err(WebpError::Bitstream)
        } else {
            Ok(())
        }
    }
}

pub(crate) const fn tree<const N: usize, const B: usize>(branches: [i8; B]) -> [[u8; 2]; N] {
    let mut nodes = [[0u8; 2]; N];
    let mut i = 0;
    while i < B {
        let b = branches[i];
        nodes[i / 2][i % 2] = if b > 0 {
            (b as u8) / 2
        } else {
            LEAF | ((-b) as u8)
        };
        i += 1;
    }
    nodes
}
