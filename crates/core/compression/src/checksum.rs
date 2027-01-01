use nanocode_sys::adler32::Adler32Instructions;
use nanocode_sys::crc32::Crc32Instructions;

const CRC32_POLY: u32 = 0xEDB8_8320;
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ CRC32_POLY
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

const ADLER32_MOD: u32 = 65_521;
const ADLER32_CHUNK: usize = 5_552;

#[inline]
pub fn crc32(start: u32, data: &[u8]) -> u32 {
    if let Some(instructions) = Crc32Instructions::detect() {
        return instructions.update(start, data);
    }
    let mut crc = !start;
    for &byte in data {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc as u8) ^ byte) as usize];
    }
    !crc
}

#[inline]
pub fn adler32(start: u32, data: &[u8]) -> u32 {
    if let Some(instructions) = Adler32Instructions::detect() {
        return instructions.update(start, data);
    }
    let mut low = start & 0xFFFF;
    let mut high = start >> 16;
    for chunk in data.chunks(ADLER32_CHUNK) {
        for &byte in chunk {
            low += u32::from(byte);
            high += low;
        }
        low %= ADLER32_MOD;
        high %= ADLER32_MOD;
    }
    (high << 16) | low
}
