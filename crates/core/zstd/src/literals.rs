use crate::{
    entropy::huff0::{HuffmanDTable, decompress_using_dtable, read_dtable},
    error::{Error, Result},
    frame::{read_u24_le, read_u32_le},
};

#[derive(Default)]
pub(crate) struct LiteralsState {
    huffman_table: Option<HuffmanDTable>,
    valid: bool,
}

impl LiteralsState {
    pub(crate) const fn reset(&mut self) {
        self.valid = false;
    }
}

pub(crate) fn decode_literals_section_into<'a>(
    src: &'a [u8],
    state: &mut LiteralsState,
    block_size_max: usize,
    scratch: &'a mut Vec<u8>,
) -> Result<(usize, &'a [u8])> {
    let header0 = *src.first().ok_or(Error::UnexpectedEof)?;
    let block_type = header0 & 0x3;
    let size_format = (header0 >> 2) & 0x3;
    if block_type < 2 {
        let (header_size, regen) = match size_format {
            0 | 2 => (1usize, usize::from(header0 >> 3)),
            1 => {
                let h = src.get(..2).ok_or(Error::UnexpectedEof)?;
                (2, (usize::from(h[0]) >> 4) | (usize::from(h[1]) << 4))
            }
            _ => (
                3,
                (read_u24_le(src.get(..3).ok_or(Error::UnexpectedEof)?) as usize) >> 4,
            ),
        };
        if regen > block_size_max {
            return Err(Error::Corruption(
                "literals section exceeds block size limit",
            ));
        }
        if block_type == 0 {
            let end = header_size
                .checked_add(regen)
                .ok_or(Error::OutputSizeOverflow)?;
            return Ok((end, src.get(header_size..end).ok_or(Error::UnexpectedEof)?));
        }
        let byte = *src.get(header_size).ok_or(Error::UnexpectedEof)?;
        scratch.clear();
        scratch.resize(regen, byte);
        return Ok((header_size + 1, scratch.as_slice()));
    }
    let (header_size, regen, compressed_size, four_streams): (usize, usize, usize, bool) =
        match size_format {
            0 | 1 => {
                let v = read_u24_le(src.get(..3).ok_or(Error::UnexpectedEof)?) as usize;
                (3, (v >> 4) & 0x03ff, (v >> 14) & 0x03ff, size_format == 1)
            }
            2 => {
                let v = read_u32_le(src.get(..4).ok_or(Error::UnexpectedEof)?) as usize;
                (4, (v >> 4) & 0x3fff, (v >> 18) & 0x3fff, true)
            }
            _ => {
                let h = src.get(..5).ok_or(Error::UnexpectedEof)?;
                let v = u64::from(read_u32_le(h)) | (u64::from(h[4]) << 32);
                (
                    5,
                    ((v >> 4) & 0x3ffff) as usize,
                    ((v >> 22) & 0x3ffff) as usize,
                    true,
                )
            }
        };
    if compressed_size == 0 || (four_streams && compressed_size < 10) {
        return Err(Error::Corruption(
            "invalid compressed literals payload size",
        ));
    }
    if regen > block_size_max {
        return Err(Error::Corruption(
            "literals section exceeds block size limit",
        ));
    }
    let payload_end = header_size
        .checked_add(compressed_size)
        .ok_or(Error::OutputSizeOverflow)?;
    let payload = src
        .get(header_size..payload_end)
        .ok_or(Error::UnexpectedEof)?;
    let table_size = if block_type == 2 {
        let table = state
            .huffman_table
            .get_or_insert_with(HuffmanDTable::default);
        match read_dtable(payload, table) {
            Ok(size) => {
                state.valid = true;
                size
            }
            Err(err) => {
                state.valid = false;
                return Err(err);
            }
        }
    } else {
        0
    };
    let dtable = state
        .huffman_table
        .as_ref()
        .filter(|_| state.valid)
        .ok_or(Error::Corruption(
            "treeless literals require a prior Huff0 table",
        ))?;
    let streams = payload.get(table_size..).ok_or(Error::UnexpectedEof)?;
    if streams.is_empty() {
        return Err(Error::Corruption(
            "compressed literals missing Huff0 streams",
        ));
    }
    if scratch.len() < regen {
        scratch.resize(regen, 0);
    }
    decompress_using_dtable(&mut scratch[..regen], streams, dtable, four_streams)?;
    Ok((payload_end, &scratch[..regen]))
}
