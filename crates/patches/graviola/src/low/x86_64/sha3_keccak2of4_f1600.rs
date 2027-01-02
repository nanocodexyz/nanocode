#[inline]
pub(crate) fn sha3_keccak2of4_f1600(a: &mut [[u64; 25]; 4], rc: &[u64; 24]) {
    super::sha3_keccak4_f1600_shim::sha3_keccak4_f1600(a, rc);
}
