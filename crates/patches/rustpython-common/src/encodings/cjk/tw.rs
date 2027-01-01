use super::mappings_tw::{BIG5_DECMAP, BIG5_ENCMAP, CP950EXT_DECMAP, CP950EXT_ENCMAP};
use super::{DecodeOne, EncodeOne};

fn encode_ascii(c: u32) -> Option<EncodeOne> {
    if c >= 0x80 {
        return None;
    }
    let mut output = [0; 8];
    output[0] = c as u8;
    Some(EncodeOne::Bytes(output, 1, 1))
}

fn encode_dbcs(code: u16) -> EncodeOne {
    let mut output = [0; 8];
    output[0] = (code >> 8) as u8;
    output[1] = code as u8;
    EncodeOne::Bytes(output, 2, 1)
}

pub(super) fn encode_big5(c: u32) -> EncodeOne {
    if let Some(output) = encode_ascii(c) {
        return output;
    }
    BIG5_ENCMAP
        .encode(c)
        .map_or(EncodeOne::Illegal(1), encode_dbcs)
}

pub(super) fn decode_big5(input: &[u8]) -> DecodeOne {
    let c = input[0];
    if c < 0x80 {
        return DecodeOne::Char(u32::from(c), 1);
    }
    if input.len() < 2 {
        return DecodeOne::Incomplete;
    }
    BIG5_DECMAP
        .decode(c, input[1])
        .map_or(DecodeOne::Illegal(1), |value| DecodeOne::Char(value, 2))
}

pub(super) fn encode_cp950(c: u32) -> EncodeOne {
    if let Some(output) = encode_ascii(c) {
        return output;
    }
    CP950EXT_ENCMAP
        .encode(c)
        .or_else(|| BIG5_ENCMAP.encode(c))
        .map_or(EncodeOne::Illegal(1), encode_dbcs)
}

pub(super) fn decode_cp950(input: &[u8]) -> DecodeOne {
    let c = input[0];
    if c < 0x80 {
        return DecodeOne::Char(u32::from(c), 1);
    }
    if input.len() < 2 {
        return DecodeOne::Incomplete;
    }
    CP950EXT_DECMAP
        .decode(c, input[1])
        .or_else(|| BIG5_DECMAP.decode(c, input[1]))
        .map_or(DecodeOne::Illegal(1), |value| DecodeOne::Char(value, 2))
}
