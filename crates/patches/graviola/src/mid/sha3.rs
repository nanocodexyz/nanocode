use core::ops::Range;

use crate::low::{Blockwise, sha3_keccak_f1600, sha3_keccak2of4_f1600, sha3_keccak4_f1600};

pub struct Sha3_256Context {
    sponge: Sponge<SHA3_256_R_BYTES, SHA_PAD_BYTE>,
}

impl Sha3_256Context {
    pub const fn new() -> Self {
        Self {
            sponge: Sponge::new(),
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.sponge.absorb(bytes);
    }

    pub fn finish(self) -> [u8; Self::OUTPUT_SZ] {
        let squeezing = self.sponge.absorb_final();
        let mut digest = [0u8; Self::OUTPUT_SZ];
        squeezing.into_single_squeeze(&mut digest);
        digest
    }

    pub const OUTPUT_SZ: usize = 32;
}

pub struct Sha3_512Context {
    sponge: Sponge<SHA3_512_R_BYTES, SHA_PAD_BYTE>,
}

impl Sha3_512Context {
    pub const fn new() -> Self {
        Self {
            sponge: Sponge::new(),
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.sponge.absorb(bytes);
    }

    pub fn finish(self) -> [u8; Self::OUTPUT_SZ] {
        let sponge = self.sponge.absorb_final();
        let mut digest = [0u8; Self::OUTPUT_SZ];
        sponge.into_single_squeeze(&mut digest);
        digest
    }

    pub const OUTPUT_SZ: usize = 64;
}

pub struct Shake128 {
    sponge: SqueezingSponge<SHAKE_128_R_BYTES>,
    buffer: [u8; SHAKE_128_R_BYTES],
    buffer_offset: usize,
}

impl Shake128 {
    pub fn new(message: &[&[u8]]) -> Self {
        Self {
            sponge: Sponge::<SHAKE_128_R_BYTES, SHAKE_PAD_BYTE>::new_for_message(message),
            buffer: [0u8; SHAKE_128_R_BYTES],
            buffer_offset: SHAKE_128_R_BYTES,
        }
    }

    pub fn read(&mut self, output: &mut [u8]) {
        self.sponge
            .shake_read(output, &mut self.buffer, &mut self.buffer_offset);
    }
}

pub(crate) type Shake128Sponge = Sponge<SHAKE_128_R_BYTES, SHAKE_PAD_BYTE>;
pub(crate) type Shake128SqueezingSponge = SqueezingSponge<SHAKE_128_R_BYTES>;

pub struct Shake256 {
    sponge: SqueezingSponge<SHAKE_256_R_BYTES>,
    buffer: [u8; SHAKE_256_R_BYTES],
    buffer_offset: usize,
}

impl Shake256 {
    pub fn new(message: &[&[u8]]) -> Self {
        Self {
            sponge: Sponge::<SHAKE_256_R_BYTES, SHAKE_PAD_BYTE>::new_for_message(message),
            buffer: [0u8; SHAKE_256_R_BYTES],
            buffer_offset: SHAKE_256_R_BYTES,
        }
    }

    pub fn read(&mut self, output: &mut [u8]) {
        self.sponge
            .shake_read(output, &mut self.buffer, &mut self.buffer_offset);
    }

    pub(crate) fn one_shot_sextet(inputs: &[&[u8; 40]; 6], outputs: &mut [[u8; 128]; 6]) {
        debug_assert!(inputs.iter().all(|inp| inp[33] == SHAKE_PAD_BYTE));

        let mut s = [0; 25];
        s[SHAKE_256_R_BYTES / size_of::<u64>() - 1] = 0x8000_0000_0000_0000;

        let mut states = [
            {
                for (i, inp) in inputs[0].chunks_exact(8).enumerate() {
                    s[i] = u64::from_le_bytes(inp.try_into().unwrap());
                }
                s
            },
            {
                for (i, inp) in inputs[1].chunks_exact(8).enumerate() {
                    s[i] = u64::from_le_bytes(inp.try_into().unwrap());
                }
                s
            },
            {
                for (i, inp) in inputs[2].chunks_exact(8).enumerate() {
                    s[i] = u64::from_le_bytes(inp.try_into().unwrap());
                }
                s
            },
            {
                for (i, inp) in inputs[3].chunks_exact(8).enumerate() {
                    s[i] = u64::from_le_bytes(inp.try_into().unwrap());
                }
                s
            },
        ];

        sha3_keccak4_f1600(&mut states, &RC);
        squeeze(&states[0], &mut outputs[0]);
        squeeze(&states[1], &mut outputs[1]);
        squeeze(&states[2], &mut outputs[2]);
        squeeze(&states[3], &mut outputs[3]);

        states[0] = {
            for (i, inp) in inputs[4].chunks_exact(8).enumerate() {
                s[i] = u64::from_le_bytes(inp.try_into().unwrap());
            }
            s
        };
        states[1] = {
            for (i, inp) in inputs[5].chunks_exact(8).enumerate() {
                s[i] = u64::from_le_bytes(inp.try_into().unwrap());
            }
            s
        };

        sha3_keccak2of4_f1600(&mut states, &RC);
        squeeze(&states[0], &mut outputs[4]);
        squeeze(&states[1], &mut outputs[5]);

        fn squeeze(states: &[u64; 25], output: &mut [u8; 128]) {
            debug_assert!(output.len() <= SHAKE_256_R_BYTES);
            for (i, ch) in output.chunks_mut(8).enumerate() {
                ch.copy_from_slice(&states[i].to_le_bytes());
            }
        }
    }
}

pub(crate) struct SqueezingSponge<const R: usize> {
    s: [u64; 25],
}

impl<const R: usize> SqueezingSponge<R> {
    pub(crate) fn squeeze(&mut self, output: &mut [u8]) {
        for chunk in output.chunks_mut(R) {
            self.squeeze_current(chunk);
            sha3_keccak_f1600(&mut self.s, &RC);
        }
    }

    fn into_single_squeeze(mut self, output: &mut [u8]) {
        debug_assert!(output.len() < R);
        self.squeeze_current(output);
    }

    fn squeeze_current(&mut self, output: &mut [u8]) {
        for (i, ch) in output.chunks_mut(8).enumerate() {
            ch.copy_from_slice(&self.s[i].to_le_bytes()[..ch.len()]);
        }
    }

    fn shake_read(&mut self, output: &mut [u8], buffer: &mut [u8; R], buffer_offset: &mut usize) {
        let output = match *buffer_offset == buffer.len() {
            true => output,
            false => {
                let chunk = Ord::min(R - *buffer_offset, output.len());
                let (output, rest) = output.split_at_mut(chunk);
                output.copy_from_slice(&buffer[*buffer_offset..*buffer_offset + chunk]);
                *buffer_offset += chunk;
                rest
            }
        };

        if output.is_empty() {
            return;
        }

        let whole_chunks = output.len() / R;
        let (whole, tail) = output.split_at_mut(whole_chunks * R);
        self.squeeze(whole);

        if !tail.is_empty() {
            self.squeeze(buffer);
            let chunk = Ord::min(R, tail.len());
            tail.copy_from_slice(&buffer[..chunk]);
            *buffer_offset = chunk;
        }
    }
}

pub(crate) struct SqueezingSponge4xShake128 {
    states: [[u64; 25]; 4],
}

impl SqueezingSponge4xShake128 {
    pub(crate) fn new(inputs: &[&[u8; 40]; 4]) -> Self {
        debug_assert!(inputs.iter().all(|inp| inp[34] == SHAKE_PAD_BYTE));

        let mut s = [0; 25];

        s[SHAKE_128_R_BYTES / size_of::<u64>() - 1] = 0x8000_0000_0000_0000;

        let mut states = [
            {
                for (i, inp) in inputs[0].chunks_exact(8).enumerate() {
                    s[i] = u64::from_le_bytes(inp.try_into().unwrap());
                }
                s
            },
            {
                for (i, inp) in inputs[1].chunks_exact(8).enumerate() {
                    s[i] = u64::from_le_bytes(inp.try_into().unwrap());
                }
                s
            },
            {
                for (i, inp) in inputs[2].chunks_exact(8).enumerate() {
                    s[i] = u64::from_le_bytes(inp.try_into().unwrap());
                }
                s
            },
            {
                for (i, inp) in inputs[3].chunks_exact(8).enumerate() {
                    s[i] = u64::from_le_bytes(inp.try_into().unwrap());
                }
                s
            },
        ];

        sha3_keccak4_f1600(&mut states, &RC);

        Self { states }
    }

    pub(crate) fn squeeze(
        mut self,
        output: &mut [[u8; SHAKE_128_R_BYTES * 3]; 4],
    ) -> [SqueezingSpongeObligation<SHAKE_128_R_BYTES>; 4] {

        fn squeeze_rate(
            states: &[[u64; 25]; 4],
            output: &mut [[u8; SHAKE_128_R_BYTES * 3]; 4],
            span: Range<usize>,
        ) {
            for j in 0..4 {
                for (i, ch) in output[j][span.clone()].chunks_mut(8).enumerate() {
                    ch.copy_from_slice(&states[j][i].to_le_bytes());
                }
            }
        }

        squeeze_rate(&self.states, output, 0..SHAKE_128_R_BYTES);
        sha3_keccak4_f1600(&mut self.states, &RC);
        squeeze_rate(
            &self.states,
            output,
            SHAKE_128_R_BYTES..SHAKE_128_R_BYTES * 2,
        );
        sha3_keccak4_f1600(&mut self.states, &RC);
        squeeze_rate(
            &self.states,
            output,
            SHAKE_128_R_BYTES * 2..SHAKE_128_R_BYTES * 3,
        );

        let [s0, s1, s2, s3] = self.states;
        [
            SqueezingSpongeObligation(s0),
            SqueezingSpongeObligation(s1),
            SqueezingSpongeObligation(s2),
            SqueezingSpongeObligation(s3),
        ]
    }
}

pub(crate) struct SqueezingSpongeObligation<const R: usize>([u64; 25]);

impl<const R: usize> SqueezingSpongeObligation<R> {
    pub(crate) fn restitute(mut self) -> SqueezingSponge<R> {
        sha3_keccak_f1600(&mut self.0, &RC);
        SqueezingSponge { s: self.0 }
    }
}

pub(crate) struct Sponge<const R: usize, const PAD: u8> {
    sponge: SqueezingSponge<R>,
    buffer: Blockwise<R>,
}

impl<const R: usize, const PAD: u8> Sponge<R, PAD> {
    const fn new() -> Self {
        Self {
            sponge: SqueezingSponge { s: [0; _] },
            buffer: Blockwise::new(),
        }
    }

    pub(crate) fn new_for_message(message: &[&[u8]]) -> SqueezingSponge<R> {
        let mut s = Self::new();
        for m in message {
            s.absorb(m);
        }
        s.absorb_final()
    }

    fn absorb(&mut self, bytes: &[u8]) {
        let bytes = self.buffer.add_leading(bytes);

        if let Some(block) = self.buffer.take() {
            self.absorb_block(&block);
        }

        let (blocks, remainder) = bytes.as_chunks();
        for block in blocks {
            self.absorb_block(block);
        }

        self.buffer.add_trailing(remainder);
    }

    #[must_use]
    fn absorb_final(mut self) -> SqueezingSponge<R> {
        match R - self.buffer.used() {
            1 => {
                self.buffer.add_leading(&[PAD | 0x80]);
            }
            2 => {
                self.buffer.add_leading(&[PAD, 0x80]);
            }
            n => {
                self.buffer.add(&[PAD]);
                self.buffer.add_leading(&R_ZEROES[..n - 2]);
                self.buffer.add_leading(&[0x80]);
            }
        }
        let padded = self.buffer.take().unwrap();
        self.absorb_block(&padded);
        self.sponge
    }

    fn absorb_block(&mut self, block: &[u8; R]) {
        for (i, block) in block.chunks_exact(8).enumerate() {
            self.sponge.s[i] ^= u64::from_le_bytes(block.try_into().unwrap());
        }
        sha3_keccak_f1600(&mut self.sponge.s, &RC);
    }
}

const RC: [u64; 24] = [
    0x00000000_00000001,
    0x00000000_00008082,
    0x80000000_0000808A,
    0x80000000_80008000,
    0x00000000_0000808B,
    0x00000000_80000001,
    0x80000000_80008081,
    0x80000000_00008009,
    0x00000000_0000008A,
    0x00000000_00000088,
    0x00000000_80008009,
    0x00000000_8000000A,
    0x00000000_8000808B,
    0x80000000_0000008B,
    0x80000000_00008089,
    0x80000000_00008003,
    0x80000000_00008002,
    0x80000000_00000080,
    0x00000000_0000800A,
    0x80000000_8000000A,
    0x80000000_80008081,
    0x80000000_00008080,
    0x00000000_80000001,
    0x80000000_80008008,
];

const R_ZEROES: [u8; SHAKE_128_R_BYTES] = [0; SHAKE_128_R_BYTES];

pub(crate) const SHAKE_128_R_BYTES: usize = (1600 - 256) / 8;
const SHAKE_256_R_BYTES: usize = (1600 - 512) / 8;

const SHA3_256_R_BYTES: usize = (1600 - 512) / 8;
const SHA3_512_R_BYTES: usize = (1600 - 1024) / 8;

const SHA_PAD_BYTE: u8 = 0b0000_0110;

pub(crate) const SHAKE_PAD_BYTE: u8 = 0b0001_1111;

