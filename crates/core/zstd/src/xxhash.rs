const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;

#[derive(Debug, Clone)]
pub(crate) struct Xxh64State {
    seed: u64,
    total_len: u64,
    v: [u64; 4],
    buffered: [u8; 32],
    buffered_len: usize,
}

impl Xxh64State {
    pub(crate) const fn new(seed: u64) -> Self {
        Self {
            seed,
            total_len: 0,
            v: [
                seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2),
                seed.wrapping_add(PRIME64_2),
                seed,
                seed.wrapping_sub(PRIME64_1),
            ],
            buffered: [0; 32],
            buffered_len: 0,
        }
    }

    pub(crate) fn update(&mut self, mut input: &[u8]) {
        self.total_len = self.total_len.wrapping_add(input.len() as u64);
        if self.buffered_len + input.len() < 32 {
            self.buffered[self.buffered_len..self.buffered_len + input.len()]
                .copy_from_slice(input);
            self.buffered_len += input.len();
            return;
        }
        if self.buffered_len != 0 {
            let fill = 32 - self.buffered_len;
            self.buffered[self.buffered_len..].copy_from_slice(&input[..fill]);
            let buffered = self.buffered;
            self.consume_chunk(&buffered);
            self.buffered_len = 0;
            input = &input[fill..];
        }
        while input.len() >= 32 {
            self.consume_chunk(&input[..32]);
            input = &input[32..];
        }
        self.buffered[..input.len()].copy_from_slice(input);
        self.buffered_len = input.len();
    }

    pub(crate) fn digest(&self) -> u64 {
        let mut hash = if self.total_len >= 32 {
            let mut value = self.v[0]
                .rotate_left(1)
                .wrapping_add(self.v[1].rotate_left(7))
                .wrapping_add(self.v[2].rotate_left(12))
                .wrapping_add(self.v[3].rotate_left(18));
            for lane in self.v {
                value = (value ^ round(0, lane))
                    .wrapping_mul(PRIME64_1)
                    .wrapping_add(PRIME64_4);
            }
            value
        } else {
            self.seed.wrapping_add(PRIME64_5)
        };
        hash = hash.wrapping_add(self.total_len);
        let mut rest = &self.buffered[..self.buffered_len];
        while let Some((chunk, tail)) = rest.split_first_chunk::<8>() {
            hash ^= round(0, u64::from_le_bytes(*chunk));
            hash = hash
                .rotate_left(27)
                .wrapping_mul(PRIME64_1)
                .wrapping_add(PRIME64_4);
            rest = tail;
        }
        if let Some((chunk, tail)) = rest.split_first_chunk::<4>() {
            hash ^= u64::from(u32::from_le_bytes(*chunk)).wrapping_mul(PRIME64_1);
            hash = hash
                .rotate_left(23)
                .wrapping_mul(PRIME64_2)
                .wrapping_add(PRIME64_3);
            rest = tail;
        }
        for &byte in rest {
            hash ^= u64::from(byte).wrapping_mul(PRIME64_5);
            hash = hash.rotate_left(11).wrapping_mul(PRIME64_1);
        }
        hash ^= hash >> 33;
        hash = hash.wrapping_mul(PRIME64_2);
        hash ^= hash >> 29;
        hash = hash.wrapping_mul(PRIME64_3);
        hash ^ (hash >> 32)
    }

    fn consume_chunk(&mut self, input: &[u8]) {
        for (i, chunk) in input.as_chunks::<8>().0.iter().enumerate() {
            self.v[i] = round(self.v[i], u64::from_le_bytes(*chunk));
        }
    }
}

const fn round(acc: u64, lane: u64) -> u64 {
    acc.wrapping_add(lane.wrapping_mul(PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(PRIME64_1)
}
