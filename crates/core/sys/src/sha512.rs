pub const BLOCK_BYTES: usize = 128;
pub const STATE_WORDS: usize = 8;
pub const ROUNDS: usize = 80;

pub const ROUND_CONSTANTS: [u64; ROUNDS] = [
    0x428a2f98d728ae22,
    0x7137449123ef65cd,
    0xb5c0fbcfec4d3b2f,
    0xe9b5dba58189dbbc,
    0x3956c25bf348b538,
    0x59f111f1b605d019,
    0x923f82a4af194f9b,
    0xab1c5ed5da6d8118,
    0xd807aa98a3030242,
    0x12835b0145706fbe,
    0x243185be4ee4b28c,
    0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f,
    0x80deb1fe3b1696b1,
    0x9bdc06a725c71235,
    0xc19bf174cf692694,
    0xe49b69c19ef14ad2,
    0xefbe4786384f25e3,
    0x0fc19dc68b8cd5b5,
    0x240ca1cc77ac9c65,
    0x2de92c6f592b0275,
    0x4a7484aa6ea6e483,
    0x5cb0a9dcbd41fbd4,
    0x76f988da831153b5,
    0x983e5152ee66dfab,
    0xa831c66d2db43210,
    0xb00327c898fb213f,
    0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2,
    0xd5a79147930aa725,
    0x06ca6351e003826f,
    0x142929670a0e6e70,
    0x27b70a8546d22ffc,
    0x2e1b21385c26c926,
    0x4d2c6dfc5ac42aed,
    0x53380d139d95b3df,
    0x650a73548baf63de,
    0x766a0abb3c77b2a8,
    0x81c2c92e47edaee6,
    0x92722c851482353b,
    0xa2bfe8a14cf10364,
    0xa81a664bbc423001,
    0xc24b8b70d0f89791,
    0xc76c51a30654be30,
    0xd192e819d6ef5218,
    0xd69906245565a910,
    0xf40e35855771202a,
    0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8,
    0x1e376c085141ab53,
    0x2748774cdf8eeb99,
    0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63,
    0x4ed8aa4ae3418acb,
    0x5b9cca4f7763e373,
    0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc,
    0x78a5636f43172f60,
    0x84c87814a1f0ab72,
    0x8cc702081a6439ec,
    0x90befffa23631e28,
    0xa4506cebde82bde9,
    0xbef9a3f7b2c67915,
    0xc67178f2e372532b,
    0xca273eceea26619c,
    0xd186b8c721c0c207,
    0xeada7dd6cde0eb1e,
    0xf57d4f7fee6ed178,
    0x06f067aa72176fba,
    0x0a637dc5a2c898a6,
    0x113f9804bef90dae,
    0x1b710b35131c471b,
    0x28db77f523047d84,
    0x32caab7b40c72493,
    0x3c9ebe0a15c9bebc,
    0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6,
    0x597f299cfc657e2a,
    0x5fcb6fab3ad6faec,
    0x6c44198c4a475817,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    #[cfg(target_arch = "aarch64")]
    ArmSha512,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sha512Instructions(Kind);

#[cfg_attr(not(target_arch = "aarch64"), expect(clippy::missing_const_for_fn))]
impl Sha512Instructions {
    pub fn detect() -> Option<Self> {
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("sha3") {
            return Some(Self(Kind::ArmSha512));
        }
        None
    }

    pub fn compress(self, state: &mut [u64; STATE_WORDS], blocks: &[[u8; BLOCK_BYTES]]) {
        match (self.0, state, blocks) {
            #[cfg(target_arch = "aarch64")]
            (Kind::ArmSha512, state, blocks) => unsafe { arm::compress(state, blocks) },
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use core::arch::aarch64::*;

    use super::{BLOCK_BYTES, ROUND_CONSTANTS, STATE_WORDS};

    const PAIRS: usize = 8;

    #[target_feature(enable = "sha3")]
    fn rounds(
        words: &mut [uint64x2_t; PAIRS],
        pair: usize,
        gh: &mut uint64x2_t,
        ef: uint64x2_t,
        cd: &mut uint64x2_t,
        ab: uint64x2_t,
    ) {
        let msg = if pair < PAIRS {
            words[pair]
        } else {
            let next = vsha512su1q_u64(
                vsha512su0q_u64(words[pair % PAIRS], words[(pair + 1) % PAIRS]),
                words[(pair + 7) % PAIRS],
                vextq_u64(words[(pair + 4) % PAIRS], words[(pair + 5) % PAIRS], 1),
            );
            words[pair % PAIRS] = next;
            next
        };
        let input = vaddq_u64(msg, unsafe {
            vld1q_u64(ROUND_CONSTANTS[pair * 2..].as_ptr())
        });
        let sum = vaddq_u64(vextq_u64(input, input, 1), *gh);
        let mid = vsha512hq_u64(sum, vextq_u64(ef, *gh, 1), vextq_u64(*cd, ef, 1));
        *gh = vsha512h2q_u64(mid, *cd, ab);
        *cd = vaddq_u64(*cd, mid);
    }

    #[target_feature(enable = "sha3")]
    pub(super) fn compress(state: &mut [u64; STATE_WORDS], blocks: &[[u8; BLOCK_BYTES]]) {
        let mut s: [uint64x2_t; 4] =
            core::array::from_fn(|i| unsafe { vld1q_u64(state[i * 2..].as_ptr()) });
        for block in blocks {
            let saved = s;
            let chunks = block.as_chunks::<16>().0;
            let mut words: [_; PAIRS] = core::array::from_fn(|i| {
                vreinterpretq_u64_u8(vrev64q_u8(unsafe { vld1q_u8(chunks[i].as_ptr()) }))
            });
            let [mut ab, mut cd, mut ef, mut gh] = s;
            for pair in (0..40).step_by(4) {
                rounds(&mut words, pair, &mut gh, ef, &mut cd, ab);
                rounds(&mut words, pair + 1, &mut ef, cd, &mut ab, gh);
                rounds(&mut words, pair + 2, &mut cd, ab, &mut gh, ef);
                rounds(&mut words, pair + 3, &mut ab, gh, &mut ef, cd);
            }
            s = [
                vaddq_u64(ab, saved[0]),
                vaddq_u64(cd, saved[1]),
                vaddq_u64(ef, saved[2]),
                vaddq_u64(gh, saved[3]),
            ];
        }
        for i in 0..4 {
            unsafe { vst1q_u64(state[i * 2..].as_mut_ptr(), s[i]) };
        }
    }
}
