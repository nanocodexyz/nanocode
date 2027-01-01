use alloc::boxed::Box;
use alloc::vec::Vec;

use super::check::{CHECK_BYTES_MAX, CHECK_ID_NONE, CheckState, Sha256, check_bytes, crc32};
use super::filter::{
    self, FILTERS_MAX, MEMUSAGE_BASE_BYTES, VLI_MAX, vli_decode, vli_decode_whole,
    vli_encode_whole, vli_size,
};
use super::lzma::{DICT_SIZE_MIN, decode_lclppb, decoder_options, encode_lclppb, round_dict_size};
use super::stream::{
    Action, Check, Code, Coder, Error, Filter, LzmaOptions, Status, buffer_copy, check_is_supported,
};
use super::{lzma_dec, lzma_enc};

const HEADER_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0];
const BACKWARD_SIZE_MAX: u64 = 1 << 34;
const UNPADDED_SIZE_MAX: u64 = VLI_MAX & !3;
const COMPRESSED_SIZE_MAX: u64 = (VLI_MAX - 1024 - CHECK_BYTES_MAX as u64) & !3;

fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

const fn ceil4(v: u64) -> u64 {
    v.wrapping_add(3) & !3
}

const fn index_unpadded(count: u64, list_size: u64) -> u64 {
    1u64.wrapping_add(vli_size(count) as u64)
        .wrapping_add(list_size)
}

const fn index_size(count: u64, list_size: u64) -> u64 {
    ceil4(index_unpadded(count, list_size)).wrapping_add(4)
}

const fn index_padding(count: u64, list_size: u64) -> usize {
    (4u64.wrapping_sub(index_unpadded(count, list_size)) & 3) as usize
}

const fn unpadded_block_size(header_size: usize, compressed: u64, check_id: u32) -> Option<u64> {
    if compressed == 0 || compressed > VLI_MAX {
        return None;
    }
    let total = compressed + header_size as u64 + check_bytes(check_id) as u64;
    if total <= UNPADDED_SIZE_MAX {
        Some(total)
    } else {
        None
    }
}

const fn decode_stream_flags(flags: [u8; 2]) -> Result<u32, Error> {
    if flags[0] != 0 || flags[1] & 0xF0 != 0 {
        Err(Error::Options)
    } else {
        Ok((flags[1] & 0x0F) as u32)
    }
}

fn encode_stream_header(check_id: u32) -> [u8; 12] {
    let mut buf = [0; 12];
    buf[..6].copy_from_slice(&HEADER_MAGIC);
    buf[7] = check_id as u8;
    let crc = crc32(0, &buf[6..8]);
    buf[8..].copy_from_slice(&crc.to_le_bytes());
    buf
}

fn encode_stream_footer(check_id: u32, backward_size: u64) -> [u8; 12] {
    let mut buf = [0; 12];
    buf[4..8].copy_from_slice(&((backward_size / 4 - 1) as u32).to_le_bytes());
    buf[9] = check_id as u8;
    let crc = crc32(0, &buf[4..10]);
    buf[..4].copy_from_slice(&crc.to_le_bytes());
    buf[10..].copy_from_slice(b"YZ");
    buf
}

fn fill_buf(buf: &mut [u8], pos: &mut usize, input: &[u8], in_pos: &mut usize) -> bool {
    buffer_copy(input, in_pos, buf, pos);
    if *pos < buf.len() {
        return false;
    }
    *pos = 0;
    true
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockPhase {
    Code,
    Padding,
    Check,
}

struct BlockCoder {
    coder: Coder,
    phase: BlockPhase,
    check: CheckState,
    computed: [u8; CHECK_BYTES_MAX],
    stored: [u8; CHECK_BYTES_MAX],
    check_pos: usize,
    check_id: u32,
    header_size: usize,
    expected_compressed: Option<u64>,
    expected_uncompressed: Option<u64>,
    compressed: u64,
    uncompressed: u64,
    compressed_limit: u64,
    uncompressed_limit: u64,
    unpadded_compressed: u64,
}

impl BlockCoder {
    fn new_decoder(
        header_size: usize,
        compressed_size: Option<u64>,
        uncompressed_size: Option<u64>,
        filters: &[Filter],
        check_id: u32,
    ) -> Result<Self, Error> {
        let overhead = (header_size + check_bytes(check_id)) as u64;
        Ok(Self {
            coder: filter::raw_decoder(filters)?,
            phase: BlockPhase::Code,
            check: CheckState::new(check_id),
            computed: [0; CHECK_BYTES_MAX],
            stored: [0; CHECK_BYTES_MAX],
            check_pos: 0,
            check_id,
            header_size,
            expected_compressed: compressed_size,
            expected_uncompressed: uncompressed_size,
            compressed: 0,
            uncompressed: 0,
            compressed_limit: compressed_size.unwrap_or(UNPADDED_SIZE_MAX - overhead),
            uncompressed_limit: uncompressed_size.unwrap_or(VLI_MAX),
            unpadded_compressed: 0,
        })
    }

    fn new_encoder(filters: &[Filter], check_id: u32) -> Result<Self, Error> {
        if filters.is_empty() || filters.len() > FILTERS_MAX {
            return Err(Error::Program);
        }
        let mut fields = 0;
        for f in filters {
            fields += filter::flags_size(f)?;
        }
        Ok(Self {
            coder: filter::raw_encoder(filters)?,
            phase: BlockPhase::Code,
            check: CheckState::new(check_id),
            computed: [0; CHECK_BYTES_MAX],
            stored: [0; CHECK_BYTES_MAX],
            check_pos: 0,
            check_id,
            header_size: (6 + fields).next_multiple_of(4),
            expected_compressed: None,
            expected_uncompressed: None,
            compressed: 0,
            uncompressed: 0,
            compressed_limit: COMPRESSED_SIZE_MAX,
            uncompressed_limit: VLI_MAX,
            unpadded_compressed: 0,
        })
    }

    const fn unpadded_size(&self) -> u64 {
        match unpadded_block_size(self.header_size, self.unpadded_compressed, self.check_id) {
            Some(v) => v,
            None => 0,
        }
    }

    fn finish_check(&mut self) {
        self.computed = core::mem::replace(&mut self.check, CheckState::None).finish();
        self.phase = BlockPhase::Check;
    }

    fn decode(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        if self.phase == BlockPhase::Code {
            let (in_start, out_start) = (*in_pos, *out_pos);
            let in_room = (self.compressed_limit - self.compressed)
                .min((input.len() - in_start) as u64) as usize;
            let out_room = (self.uncompressed_limit - self.uncompressed)
                .min((output.len() - out_start) as u64) as usize;
            let res = self.coder.code(
                &input[..in_start + in_room],
                in_pos,
                &mut output[..out_start + out_room],
                out_pos,
                action,
            );
            self.compressed += (*in_pos - in_start) as u64;
            self.uncompressed += (*out_pos - out_start) as u64;
            if let Ok(Status::Ok) = res {
                let c_done = Some(self.compressed) == self.expected_compressed;
                let u_done = Some(self.uncompressed) == self.expected_uncompressed;
                if (c_done && u_done)
                    || (c_done && *out_pos < output.len())
                    || (u_done && *in_pos < input.len())
                {
                    return Err(Error::Data);
                }
            }
            self.check.update(&output[out_start..*out_pos]);
            if res? != Status::StreamEnd {
                return Ok(Status::Ok);
            }
            if self
                .expected_compressed
                .is_some_and(|s| s != self.compressed)
                || self
                    .expected_uncompressed
                    .is_some_and(|s| s != self.uncompressed)
            {
                return Err(Error::Data);
            }
            self.unpadded_compressed = self.compressed;
            self.phase = BlockPhase::Padding;
        }
        if self.phase == BlockPhase::Padding {
            while self.compressed & 3 != 0 {
                if *in_pos >= input.len() {
                    return Ok(Status::Ok);
                }
                self.compressed += 1;
                let b = input[*in_pos];
                *in_pos += 1;
                if b != 0 {
                    return Err(Error::Data);
                }
            }
            if self.check_id == CHECK_ID_NONE {
                return Ok(Status::StreamEnd);
            }
            self.finish_check();
        }
        let size = check_bytes(self.check_id);
        buffer_copy(input, in_pos, &mut self.stored[..size], &mut self.check_pos);
        if self.check_pos < size {
            return Ok(Status::Ok);
        }
        if check_is_supported(self.check_id) && self.computed[..size] != self.stored[..size] {
            return Err(Error::Data);
        }
        Ok(Status::StreamEnd)
    }

    fn encode(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        if VLI_MAX - self.uncompressed < (input.len() - *in_pos) as u64 {
            return Err(Error::Data);
        }
        if self.phase == BlockPhase::Code {
            let (in_start, out_start) = (*in_pos, *out_pos);
            let res = self.coder.code(input, in_pos, output, out_pos, action);
            let used = (*out_pos - out_start) as u64;
            if COMPRESSED_SIZE_MAX - self.compressed < used {
                return Err(Error::Data);
            }
            self.compressed += used;
            self.uncompressed += (*in_pos - in_start) as u64;
            self.check.update(&input[in_start..*in_pos]);
            if res? != Status::StreamEnd {
                return Ok(Status::Ok);
            }
            self.unpadded_compressed = self.compressed;
            self.phase = BlockPhase::Padding;
        }
        if self.phase == BlockPhase::Padding {
            while self.compressed & 3 != 0 {
                if *out_pos >= output.len() {
                    return Ok(Status::Ok);
                }
                output[*out_pos] = 0;
                *out_pos += 1;
                self.compressed += 1;
            }
            if self.check_id == CHECK_ID_NONE {
                return Ok(Status::StreamEnd);
            }
            self.finish_check();
        }
        let size = check_bytes(self.check_id);
        buffer_copy(&self.computed[..size], &mut self.check_pos, output, out_pos);
        Ok(if self.check_pos < size {
            Status::Ok
        } else {
            Status::StreamEnd
        })
    }
}

struct HashInfo {
    blocks_size: u64,
    uncompressed_size: u64,
    count: u64,
    list_size: u64,
    sha: Sha256,
}

impl HashInfo {
    const fn new() -> Self {
        Self {
            blocks_size: 0,
            uncompressed_size: 0,
            count: 0,
            list_size: 0,
            sha: Sha256::new(),
        }
    }

    fn append(&mut self, unpadded: u64, uncompressed: u64) {
        self.blocks_size = self.blocks_size.wrapping_add(ceil4(unpadded));
        self.uncompressed_size = self.uncompressed_size.wrapping_add(uncompressed);
        self.list_size = self
            .list_size
            .wrapping_add((vli_size(unpadded) + vli_size(uncompressed)) as u64);
        self.count = self.count.wrapping_add(1);
        self.sha.update(&unpadded.to_le_bytes());
        self.sha.update(&uncompressed.to_le_bytes());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HashSeq {
    Block,
    Count,
    Unpadded,
    Uncompressed,
    Padding,
    Crc32,
}

struct IndexHash {
    seq: HashSeq,
    blocks: HashInfo,
    records: HashInfo,
    remaining: u64,
    unpadded: u64,
    uncompressed: u64,
    pos: usize,
    crc: u32,
}

impl IndexHash {
    const fn new() -> Self {
        Self {
            seq: HashSeq::Block,
            blocks: HashInfo::new(),
            records: HashInfo::new(),
            remaining: 0,
            unpadded: 0,
            uncompressed: 0,
            pos: 0,
            crc: 0,
        }
    }

    const fn size(&self) -> u64 {
        index_size(self.blocks.count, self.blocks.list_size)
    }

    fn append(&mut self, unpadded: u64, uncompressed: u64) -> Result<(), Error> {
        if self.seq != HashSeq::Block
            || !(5..=UNPADDED_SIZE_MAX).contains(&unpadded)
            || uncompressed > VLI_MAX
        {
            return Err(Error::Program);
        }
        self.blocks.append(unpadded, uncompressed);
        let b = &self.blocks;
        let idx = index_size(b.count, b.list_size);
        let total = 24u64.wrapping_add(b.blocks_size).wrapping_add(idx);
        if b.blocks_size > VLI_MAX
            || b.uncompressed_size > VLI_MAX
            || idx > BACKWARD_SIZE_MAX
            || total > VLI_MAX
        {
            return Err(Error::Data);
        }
        Ok(())
    }

    fn decode(&mut self, input: &[u8], in_pos: &mut usize) -> Result<Status, Error> {
        let start = *in_pos;
        while *in_pos < input.len() {
            match self.seq {
                HashSeq::Block => {
                    let b = input[*in_pos];
                    *in_pos += 1;
                    if b != 0 {
                        return Err(Error::Data);
                    }
                    self.seq = HashSeq::Count;
                }
                HashSeq::Count => {
                    if !vli_decode(&mut self.remaining, &mut self.pos, input, in_pos)? {
                        break;
                    }
                    if self.remaining != self.blocks.count {
                        return Err(Error::Data);
                    }
                    self.pos = 0;
                    self.next_record();
                }
                HashSeq::Unpadded | HashSeq::Uncompressed => {
                    let is_u = self.seq == HashSeq::Unpadded;
                    let val = if is_u {
                        &mut self.unpadded
                    } else {
                        &mut self.uncompressed
                    };
                    if !vli_decode(val, &mut self.pos, input, in_pos)? {
                        break;
                    }
                    self.pos = 0;
                    if is_u {
                        if !(5..=UNPADDED_SIZE_MAX).contains(&self.unpadded) {
                            return Err(Error::Data);
                        }
                        self.seq = HashSeq::Uncompressed;
                    } else {
                        self.records.append(self.unpadded, self.uncompressed);
                        if self.blocks.blocks_size < self.records.blocks_size
                            || self.blocks.uncompressed_size < self.records.uncompressed_size
                            || self.blocks.list_size < self.records.list_size
                        {
                            return Err(Error::Data);
                        }
                        self.remaining -= 1;
                        self.next_record();
                    }
                }
                HashSeq::Padding => {
                    if self.pos == 0 {
                        let a = core::mem::replace(&mut self.blocks.sha, Sha256::new()).finish();
                        let b = core::mem::replace(&mut self.records.sha, Sha256::new()).finish();
                        if self.blocks.blocks_size != self.records.blocks_size
                            || self.blocks.uncompressed_size != self.records.uncompressed_size
                            || self.blocks.list_size != self.records.list_size
                            || a != b
                        {
                            return Err(Error::Data);
                        }
                        self.crc = crc32(self.crc, &input[start..*in_pos]);
                        self.seq = HashSeq::Crc32;
                        continue;
                    }
                    self.pos -= 1;
                    let b = input[*in_pos];
                    *in_pos += 1;
                    if b != 0 {
                        return Err(Error::Data);
                    }
                }
                HashSeq::Crc32 => {
                    while *in_pos < input.len() {
                        let b = input[*in_pos];
                        *in_pos += 1;
                        if (self.crc >> (self.pos * 8)) as u8 != b {
                            return Err(Error::Data);
                        }
                        self.pos += 1;
                        if self.pos == 4 {
                            return Ok(Status::StreamEnd);
                        }
                    }
                    return Ok(Status::Ok);
                }
            }
        }
        self.crc = crc32(self.crc, &input[start..*in_pos]);
        Ok(Status::Ok)
    }

    const fn next_record(&mut self) {
        if self.remaining == 0 {
            self.pos = index_padding(self.records.count, self.records.list_size);
            self.seq = HashSeq::Padding;
        } else {
            self.seq = HashSeq::Unpadded;
        }
    }
}

enum StreamDecSeq {
    Header,
    BlockHeader(usize),
    BlockInit(usize),
    BlockRun(BlockCoder),
    Index,
    Footer,
}

pub(crate) struct StreamDecoder {
    seq: StreamDecSeq,
    index_hash: IndexHash,
    memlimit: u64,
    check_id: u32,
    pos: usize,
    buf: [u8; 1024],
}

impl StreamDecoder {
    pub(crate) const fn new(memlimit: u64) -> Self {
        Self {
            seq: StreamDecSeq::Header,
            index_hash: IndexHash::new(),
            memlimit: if memlimit == 0 { 1 } else { memlimit },
            check_id: CHECK_ID_NONE,
            pos: 0,
            buf: [0; 1024],
        }
    }
}

impl Code for StreamDecoder {
    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        loop {
            match &mut self.seq {
                StreamDecSeq::Header => {
                    if !fill_buf(&mut self.buf[..12], &mut self.pos, input, in_pos) {
                        return Ok(Status::Ok);
                    }
                    if self.buf[..6] != HEADER_MAGIC {
                        return Err(Error::Format);
                    }
                    if crc32(0, &self.buf[6..8]) != read_u32_le(&self.buf[8..12]) {
                        return Err(Error::Data);
                    }
                    self.check_id = decode_stream_flags([self.buf[6], self.buf[7]])?;
                    self.seq = StreamDecSeq::BlockHeader(0);
                    return Ok(if self.check_id == CHECK_ID_NONE {
                        Status::NoCheck
                    } else {
                        Status::GetCheck
                    });
                }
                StreamDecSeq::BlockHeader(size) => {
                    if *in_pos >= input.len() {
                        return Ok(Status::Ok);
                    }
                    if self.pos == 0 {
                        let b = input[*in_pos];
                        if b == 0 {
                            self.seq = StreamDecSeq::Index;
                            continue;
                        }
                        *size = (usize::from(b) + 1) * 4;
                    }
                    let target = *size;
                    if !fill_buf(&mut self.buf[..target], &mut self.pos, input, in_pos) {
                        return Ok(Status::Ok);
                    }
                    self.seq = StreamDecSeq::BlockInit(target);
                }
                StreamDecSeq::BlockInit(size) => {
                    let h = &self.buf[..*size];
                    let fields_end = h.len() - 4;
                    if crc32(0, &h[..fields_end]) != read_u32_le(&h[fields_end..]) {
                        return Err(Error::Data);
                    }
                    let flags = h[1];
                    if flags & 0x3C != 0 {
                        return Err(Error::Options);
                    }
                    let fields = &h[..fields_end];
                    let mut p = 2;
                    let csize = if flags & 0x40 != 0 {
                        let s = vli_decode_whole(fields, &mut p)?;
                        if unpadded_block_size(h.len(), s, self.check_id).is_none() {
                            return Err(Error::Data);
                        }
                        Some(s)
                    } else {
                        None
                    };
                    let usize_ = if flags & 0x80 != 0 {
                        Some(vli_decode_whole(fields, &mut p)?)
                    } else {
                        None
                    };
                    let count = usize::from(flags & 3) + 1;
                    let mut filters = Vec::with_capacity(count);
                    for _ in 0..count {
                        filters.push(filter::decode_flags(fields, &mut p)?);
                    }
                    if fields[p..].iter().any(|&b| b != 0) {
                        return Err(Error::Options);
                    }
                    if filter::raw_decoder_memusage(&filters).ok_or(Error::Options)? > self.memlimit
                    {
                        return Err(Error::MemoryLimit);
                    }
                    let block =
                        BlockCoder::new_decoder(h.len(), csize, usize_, &filters, self.check_id)?;
                    self.seq = StreamDecSeq::BlockRun(block);
                }
                StreamDecSeq::BlockRun(block) => {
                    let st = block.decode(input, in_pos, output, out_pos, action)?;
                    if st != Status::StreamEnd {
                        return Ok(st);
                    }
                    self.index_hash
                        .append(block.unpadded_size(), block.uncompressed)?;
                    self.seq = StreamDecSeq::BlockHeader(0);
                }
                StreamDecSeq::Index => {
                    if *in_pos >= input.len() {
                        return Ok(Status::Ok);
                    }
                    let st = self.index_hash.decode(input, in_pos)?;
                    if st != Status::StreamEnd {
                        return Ok(st);
                    }
                    self.seq = StreamDecSeq::Footer;
                }
                StreamDecSeq::Footer => {
                    if !fill_buf(&mut self.buf[..12], &mut self.pos, input, in_pos) {
                        return Ok(Status::Ok);
                    }
                    if &self.buf[10..12] != b"YZ"
                        || crc32(0, &self.buf[4..10]) != read_u32_le(&self.buf[..4])
                    {
                        return Err(Error::Data);
                    }
                    let check_id = decode_stream_flags([self.buf[8], self.buf[9]])?;
                    let backward = (u64::from(read_u32_le(&self.buf[4..8])) + 1) * 4;
                    if self.index_hash.size() != backward || check_id != self.check_id {
                        return Err(Error::Data);
                    }
                    return Ok(Status::StreamEnd);
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamEncSeq {
    Header,
    BlockInit,
    BlockHeader,
    BlockEncode,
    IndexAndFooter,
}

pub(crate) struct StreamEncoder {
    seq: StreamEncSeq,
    filters: Vec<Filter>,
    check_id: u32,
    block: Option<BlockCoder>,
    records: Vec<(u64, u64)>,
    list_size: u64,
    out_buf: Vec<u8>,
    out_pos: usize,
}

impl StreamEncoder {
    pub(crate) fn new(filters: &[Filter], check: Check) -> Result<Self, Error> {
        if filters.len() > FILTERS_MAX {
            return Err(Error::Options);
        }
        let check_id = check.id();
        let block = BlockCoder::new_encoder(filters, check_id)?;
        let mut copy = Vec::new();
        copy.try_reserve_exact(filters.len())
            .map_err(|_| Error::Memory)?;
        copy.extend_from_slice(filters);
        Ok(Self {
            seq: StreamEncSeq::Header,
            filters: copy,
            check_id,
            block: Some(block),
            records: Vec::new(),
            list_size: 0,
            out_buf: encode_stream_header(check_id).to_vec(),
            out_pos: 0,
        })
    }

    fn build_index_and_footer(&mut self) -> Result<(), Error> {
        let count = self.records.len() as u64;
        let idx_size = index_size(count, self.list_size) as usize;
        let mut buf = Vec::new();
        buf.try_reserve_exact(idx_size + 12)
            .map_err(|_| Error::Memory)?;
        buf.resize(idx_size + 12, 0);
        let mut p = 1;
        vli_encode_whole(count, &mut buf, &mut p);
        for &(u, d) in &self.records {
            vli_encode_whole(u, &mut buf, &mut p);
            vli_encode_whole(d, &mut buf, &mut p);
        }
        p += index_padding(count, self.list_size);
        let crc = crc32(0, &buf[..p]);
        buf[p..p + 4].copy_from_slice(&crc.to_le_bytes());
        buf[idx_size..].copy_from_slice(&encode_stream_footer(self.check_id, idx_size as u64));
        self.out_buf = buf;
        self.out_pos = 0;
        Ok(())
    }
}

impl Code for StreamEncoder {
    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        while *out_pos < output.len() {
            match self.seq {
                StreamEncSeq::Header | StreamEncSeq::BlockHeader | StreamEncSeq::IndexAndFooter => {
                    buffer_copy(&self.out_buf, &mut self.out_pos, output, out_pos);
                    if self.out_pos < self.out_buf.len() {
                        return Ok(Status::Ok);
                    }
                    self.out_pos = 0;
                    self.seq = match self.seq {
                        StreamEncSeq::Header => StreamEncSeq::BlockInit,
                        StreamEncSeq::BlockHeader => StreamEncSeq::BlockEncode,
                        _ => return Ok(Status::StreamEnd),
                    };
                }
                StreamEncSeq::BlockInit => {
                    if *in_pos == input.len() {
                        if action != Action::Finish {
                            return Ok(Status::Ok);
                        }
                        self.build_index_and_footer()?;
                        self.seq = StreamEncSeq::IndexAndFooter;
                        continue;
                    }
                    if self.block.is_none() {
                        self.block = Some(BlockCoder::new_encoder(&self.filters, self.check_id)?);
                    }
                    let hsize = self.block.as_ref().expect("block").header_size;
                    self.out_buf.resize(hsize, 0);
                    let fields_end = hsize - 4;
                    self.out_buf[0] = (fields_end / 4) as u8;
                    self.out_buf[1] = (self.filters.len() - 1) as u8;
                    let mut p = 2;
                    for f in &self.filters {
                        filter::encode_flags(f, &mut self.out_buf[..fields_end], &mut p);
                    }
                    self.out_buf[p..fields_end].fill(0);
                    let crc = crc32(0, &self.out_buf[..fields_end]);
                    self.out_buf[fields_end..hsize].copy_from_slice(&crc.to_le_bytes());
                    self.out_pos = 0;
                    self.seq = StreamEncSeq::BlockHeader;
                }
                StreamEncSeq::BlockEncode => {
                    let block = self.block.as_mut().expect("block");
                    let st = block.encode(input, in_pos, output, out_pos, action)?;
                    if st != Status::StreamEnd {
                        return Ok(st);
                    }
                    let (u, d) = (block.unpadded_size(), block.uncompressed);
                    if !(5..=UNPADDED_SIZE_MAX).contains(&u) || d > VLI_MAX {
                        return Err(Error::Program);
                    }
                    let bytes = (vli_size(u) + vli_size(d)) as u64;
                    if index_size(self.records.len() as u64 + 1, self.list_size + bytes)
                        > BACKWARD_SIZE_MAX
                    {
                        return Err(Error::Data);
                    }
                    self.records.try_reserve(1).map_err(|_| Error::Memory)?;
                    self.records.push((u, d));
                    self.list_size += bytes;
                    self.block = None;
                    self.seq = StreamEncSeq::BlockInit;
                }
            }
        }
        Ok(Status::Ok)
    }
}

pub(crate) struct AloneDecoder {
    buf: [u8; 13],
    pos: usize,
    picky: bool,
    memlimit: u64,
    coder: Option<Coder>,
}

impl AloneDecoder {
    pub(crate) const fn new(memlimit: u64, picky: bool) -> Self {
        Self {
            buf: [0; 13],
            pos: 0,
            picky,
            memlimit: if memlimit == 0 { 1 } else { memlimit },
            coder: None,
        }
    }
}

impl Code for AloneDecoder {
    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        while *out_pos < output.len() {
            if let Some(coder) = &mut self.coder {
                return coder.code(input, in_pos, output, out_pos, action);
            }
            if self.pos < 13 {
                if *in_pos >= input.len() {
                    return Ok(Status::Ok);
                }
                buffer_copy(input, in_pos, &mut self.buf, &mut self.pos);
                if self.pos >= 1 && decode_lclppb(self.buf[0]).is_none() {
                    return Err(Error::Format);
                }
                if self.pos >= 5 && self.picky {
                    let d = read_u32_le(&self.buf[1..5]);
                    if d != u32::MAX && round_dict_size(d).wrapping_add(1) != d {
                        return Err(Error::Format);
                    }
                }
                if self.pos < 13 {
                    return Ok(Status::Ok);
                }
            }
            let (lc, lp, pb) = decode_lclppb(self.buf[0]).ok_or(Error::Format)?;
            let dict = read_u32_le(&self.buf[1..5]);
            let raw_size = u64::from_le_bytes(self.buf[5..13].try_into().expect("8 bytes"));
            if self.picky && raw_size != u64::MAX && raw_size >= (1 << 38) {
                return Err(Error::Format);
            }
            let opts = decoder_options(dict, lc, lp, pb);
            if lzma_dec::lzma1_decoder_memusage(&opts).expect("valid") + MEMUSAGE_BASE_BYTES
                > self.memlimit
            {
                return Err(Error::MemoryLimit);
            }
            self.coder = Some(lzma_dec::lzma1_decoder(
                &opts,
                (raw_size != u64::MAX).then_some(raw_size),
                true,
            )?);
        }
        Ok(Status::Ok)
    }
}

pub(crate) struct AloneEncoder {
    coder: Coder,
    header: [u8; 13],
    pos: usize,
}

impl AloneEncoder {
    pub(crate) fn new(options: &LzmaOptions) -> Result<Self, Error> {
        let lclppb = encode_lclppb(options).ok_or(Error::Options)?;
        if options.dict_size < DICT_SIZE_MIN {
            return Err(Error::Options);
        }
        let mut header = [0; 13];
        header[0] = lclppb;
        header[1..5].copy_from_slice(
            &round_dict_size(options.dict_size)
                .saturating_add(1)
                .to_le_bytes(),
        );
        header[5..].copy_from_slice(&u64::MAX.to_le_bytes());
        Ok(Self {
            coder: lzma_enc::lzma1_encoder(options, None)?,
            header,
            pos: 0,
        })
    }
}

impl Code for AloneEncoder {
    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        if self.pos < 13 {
            buffer_copy(&self.header, &mut self.pos, output, out_pos);
            if self.pos < 13 {
                return Ok(Status::Ok);
            }
        }
        self.coder.code(input, in_pos, output, out_pos, action)
    }
}

pub(crate) struct AutoDecoder {
    memlimit: u64,
    inner: Option<Coder>,
}

impl AutoDecoder {
    pub(crate) const fn new(memlimit: u64) -> Self {
        Self {
            memlimit,
            inner: None,
        }
    }
}

impl Code for AutoDecoder {
    fn code(
        &mut self,
        input: &[u8],
        in_pos: &mut usize,
        output: &mut [u8],
        out_pos: &mut usize,
        action: Action,
    ) -> Result<Status, Error> {
        if self.inner.is_none() {
            if *in_pos >= input.len() {
                return Ok(Status::Ok);
            }
            if input[*in_pos] == HEADER_MAGIC[0] {
                self.inner = Some(Box::new(StreamDecoder::new(self.memlimit)));
            } else {
                self.inner = Some(Box::new(AloneDecoder::new(self.memlimit, true)));
                return Ok(Status::NoCheck);
            }
        }
        self.inner
            .as_mut()
            .expect("init")
            .code(input, in_pos, output, out_pos, action)
    }
}
