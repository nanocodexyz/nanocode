pub(crate) const CHECK_ID_MAX: u32 = 15;
pub(crate) const CHECK_ID_NONE: u32 = 0;
pub(crate) const CHECK_BYTES_MAX: usize = 64;
const CHECK_BYTES: [usize; 16] = [0, 4, 4, 4, 8, 8, 8, 16, 16, 16, 32, 32, 32, 64, 64, 64];

pub(crate) static CRC32_TABLE: [u32; 256] = crc32_table();
static CRC64_TABLE: [u64; 256] = crc64_table();

const SHA256_INIT: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];

const SHA256_K: [u32; 64] = [
    0x428A2F98, 0x71374491, 0xB5C0FBCF, 0xE9B5DBA5, 0x3956C25B, 0x59F111F1, 0x923F82A4, 0xAB1C5ED5,
    0xD807AA98, 0x12835B01, 0x243185BE, 0x550C7DC3, 0x72BE5D74, 0x80DEB1FE, 0x9BDC06A7, 0xC19BF174,
    0xE49B69C1, 0xEFBE4786, 0x0FC19DC6, 0x240CA1CC, 0x2DE92C6F, 0x4A7484AA, 0x5CB0A9DC, 0x76F988DA,
    0x983E5152, 0xA831C66D, 0xB00327C8, 0xBF597FC7, 0xC6E00BF3, 0xD5A79147, 0x06CA6351, 0x14292967,
    0x27B70A85, 0x2E1B2138, 0x4D2C6DFC, 0x53380D13, 0x650A7354, 0x766A0ABB, 0x81C2C92E, 0x92722C85,
    0xA2BFE8A1, 0xA81A664B, 0xC24B8B70, 0xC76C51A3, 0xD192E819, 0xD6990624, 0xF40E3585, 0x106AA070,
    0x19A4C116, 0x1E376C08, 0x2748774C, 0x34B0BCB5, 0x391C0CB3, 0x4ED8AA4A, 0x5B9CCA4F, 0x682E6FF3,
    0x748F82EE, 0x78A5636F, 0x84C87814, 0x8CC70208, 0x90BEFFFA, 0xA4506CEB, 0xBEF9A3F7, 0xC67178F2,
];

const fn crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut v = i as u32;
        let mut b = 0;
        while b < 8 {
            v = (v >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(v & 1));
            b += 1;
        }
        table[i] = v;
        i += 1;
    }
    table
}

const fn crc64_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut i = 0;
    while i < 256 {
        let mut v = i as u64;
        let mut b = 0;
        while b < 8 {
            v = (v >> 1) ^ (0xC96C_5795_D787_0F42 & 0u64.wrapping_sub(v & 1));
            b += 1;
        }
        table[i] = v;
        i += 1;
    }
    table
}

pub(crate) fn crc32(crc: u32, input: &[u8]) -> u32 {
    crate::checksum::crc32(crc, input)
}

fn crc64(crc: u64, input: &[u8]) -> u64 {
    let mut v = !crc;
    for &byte in input {
        v = CRC64_TABLE[((v ^ u64::from(byte)) & 0xFF) as usize] ^ (v >> 8);
    }
    !v
}

pub(crate) struct Sha256 {
    state: [u32; 8],
    block: [u8; 64],
    total: u64,
}

impl Sha256 {
    pub(crate) const fn new() -> Self {
        Self {
            state: SHA256_INIT,
            block: [0; 64],
            total: 0,
        }
    }

    pub(crate) fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            let pos = (self.total & 63) as usize;
            if pos == 0
                && let Some((chunk, rest)) = input.split_first_chunk::<64>()
            {
                sha256_compress(&mut self.state, chunk);
                self.total = self.total.wrapping_add(64);
                input = rest;
                continue;
            }
            let n = (64 - pos).min(input.len());
            self.block[pos..pos + n].copy_from_slice(&input[..n]);
            self.total = self.total.wrapping_add(n as u64);
            input = &input[n..];
            if pos + n == 64 {
                sha256_compress(&mut self.state, &self.block);
            }
        }
    }

    pub(crate) fn finish(mut self) -> [u8; 32] {
        let mut pos = (self.total & 63) as usize;
        self.block[pos] = 0x80;
        pos += 1;
        if pos > 56 {
            self.block[pos..].fill(0);
            sha256_compress(&mut self.state, &self.block);
            pos = 0;
        }
        self.block[pos..56].fill(0);
        self.block[56..].copy_from_slice(&self.total.wrapping_mul(8).to_be_bytes());
        sha256_compress(&mut self.state, &self.block);
        let mut digest = [0u8; 32];
        for (dst, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(self.state) {
            *dst = word.to_be_bytes();
        }
        digest
    }
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (dst, chunk) in w[..16].iter_mut().zip(block.as_chunks::<4>().0) {
        *dst = u32::from_be_bytes(*chunk);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ (!e & g);
        let t1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let t2 = s0.wrapping_add((a & b) ^ (a & c) ^ (b & c));
        (a, b, c, d, e, f, g, h) = (t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g);
    }
    for (dst, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *dst = dst.wrapping_add(v);
    }
}

pub(crate) const fn check_bytes(check_id: u32) -> usize {
    assert!(check_id <= CHECK_ID_MAX);
    CHECK_BYTES[check_id as usize]
}

pub(crate) enum CheckState {
    None,
    Crc32(u32),
    Crc64(u64),
    Sha256(Sha256),
}

impl CheckState {
    pub(crate) const fn new(check_id: u32) -> Self {
        match check_id {
            1 => Self::Crc32(0),
            4 => Self::Crc64(0),
            10 => Self::Sha256(Sha256::new()),
            _ => Self::None,
        }
    }

    pub(crate) fn update(&mut self, input: &[u8]) {
        match self {
            Self::None => {}
            Self::Crc32(crc) => *crc = crc32(*crc, input),
            Self::Crc64(crc) => *crc = crc64(*crc, input),
            Self::Sha256(sha) => sha.update(input),
        }
    }

    pub(crate) fn finish(self) -> [u8; CHECK_BYTES_MAX] {
        let mut out = [0; CHECK_BYTES_MAX];
        match self {
            Self::None => {}
            Self::Crc32(crc) => out[..4].copy_from_slice(&crc.to_le_bytes()),
            Self::Crc64(crc) => out[..8].copy_from_slice(&crc.to_le_bytes()),
            Self::Sha256(sha) => out[..32].copy_from_slice(&sha.finish()),
        }
        out
    }
}
