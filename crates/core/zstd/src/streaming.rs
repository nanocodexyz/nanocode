use std::{borrow::Cow, mem};

use crate::{
    DecoderOptions,
    block::{BLOCK_SIZE_MAX, BlockHeader, BlockType},
    decode_out::try_reserve,
    error::{Error, Result},
    frame::{FrameHeader, ZstandardFrameHeader, parse_frame_header_with_format, read_u32_le},
    literals::{LiteralsState, decode_literals_section_into},
    sequence::{
        INITIAL_REPEAT_OFFSETS, OutputLimit, RepeatOffsets, SequenceTablesState, decode_sequences,
    },
    xxhash::Xxh64State,
};

pub struct StreamingDecoder {
    options: DecoderOptions,
    input: Vec<u8>,
    input_pos: usize,
    output: Vec<u8>,
    output_pos: usize,
    literals_scratch: Vec<u8>,
    state: DecoderState,
    frame: Option<Box<FrameDecodeState>>,
    total_output_size: u64,
    finished_input: bool,
    input_dropped: usize,
    decoded_a_frame: bool,
    dictionary: Option<Cow<'static, [u8]>>,
}

impl Default for StreamingDecoder {
    fn default() -> Self {
        Self::new(DecoderOptions::default())
    }
}

impl StreamingDecoder {
    pub const RECOMMENDED_INPUT_SIZE: usize = BLOCK_SIZE_MAX + BlockHeader::SIZE;
    pub const RECOMMENDED_OUTPUT_SIZE: usize = BLOCK_SIZE_MAX;

    pub const fn new(options: DecoderOptions) -> Self {
        Self {
            options,
            input: Vec::new(),
            input_pos: 0,
            output: Vec::new(),
            output_pos: 0,
            literals_scratch: Vec::new(),
            state: DecoderState::FrameHeader,
            frame: None,
            total_output_size: 0,
            finished_input: false,
            input_dropped: 0,
            decoded_a_frame: false,
            dictionary: None,
        }
    }

    pub fn with_dictionary(
        options: DecoderOptions,
        dictionary: impl Into<Cow<'static, [u8]>>,
    ) -> Self {
        let mut decoder = Self::new(options);
        decoder.dictionary = Some(dictionary.into());
        decoder
    }

    pub fn push(&mut self, src: &[u8]) -> Result<()> {
        self.push_inner(src, None)
    }

    pub fn push_bounded(&mut self, src: &[u8], max_pending: usize) -> Result<()> {
        self.push_inner(src, Some(max_pending))
    }

    fn push_inner(&mut self, src: &[u8], max_pending: Option<usize>) -> Result<()> {
        if self.finished_input {
            return Err(Error::InvalidParameter("cannot push after finish"));
        }
        self.input.extend_from_slice(src);
        self.process(max_pending)
    }

    pub fn drain_output(&mut self, dst: &mut Vec<u8>) {
        if self.output_pos < self.output.len() {
            dst.extend_from_slice(&self.output[self.output_pos..]);
            self.output_pos = self.output.len();
            self.compact_output();
        }
    }

    pub fn finish(&mut self) -> Result<()> {
        if !self.finished_input {
            self.finished_input = true;
            self.process(None)?;
        }
        self.finish_status()
    }

    pub fn reset(&mut self) -> Result<()> {
        self.finish_status()?;
        self.reset_state();
        Ok(())
    }

    pub fn decompress_reuse(
        &mut self,
        frame: &[u8],
        options: DecoderOptions,
        dictionary: Option<Cow<'static, [u8]>>,
    ) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        self.decompress_into(frame, options, dictionary, &mut out)?;
        Ok(out)
    }

    pub fn decompress_into(
        &mut self,
        frame: &[u8],
        options: DecoderOptions,
        dictionary: Option<Cow<'static, [u8]>>,
        dst: &mut Vec<u8>,
    ) -> Result<()> {
        self.reset_state();
        dst.clear();
        if let Some(cap) = options.max_output_size
            && dst.capacity() < cap
        {
            dst.reserve_exact(cap - dst.len());
        }
        mem::swap(&mut self.output, dst);
        self.output_pos = 0;
        self.options = options;
        self.dictionary = dictionary;
        let outcome = (|| {
            if frame.is_empty() {
                return Err(Error::UnexpectedEof);
            }
            let mut pos = 0;
            loop {
                let offset = pos;
                if !self.step(frame, &mut pos, offset)? {
                    break;
                }
            }
            if pos != frame.len() || !matches!(self.state, DecoderState::FrameHeader) {
                return Err(Error::UnexpectedEof);
            }
            Ok(())
        })();
        mem::swap(&mut self.output, dst);
        self.output.clear();
        self.output_pos = 0;
        self.reset_state();
        for buf in [
            &mut self.input,
            &mut self.literals_scratch,
            &mut self.output,
        ] {
            if buf.capacity() > 262_144 {
                *buf = Vec::new();
            }
        }
        outcome
    }

    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let count = dst.len().min(self.pending_output_len());
        if count != 0 {
            dst[..count].copy_from_slice(&self.pending_output()[..count]);
            self.consume_output(count);
        }
        count
    }

    pub fn take_output(&mut self) -> Vec<u8> {
        if self.output_pos == 0 && !self.in_frame() {
            return mem::take(&mut self.output);
        }
        let out = self.output[self.output_pos..].to_vec();
        self.output_pos = self.output.len();
        self.compact_output();
        out
    }

    pub fn input_wanted(&self) -> usize {
        let wanted = match self.state {
            DecoderState::FrameHeader => 18,
            DecoderState::Skippable(remaining) => remaining,
            DecoderState::BlockHeader => BlockHeader::SIZE,
            DecoderState::BlockPayload(header) => header.payload_size(),
            DecoderState::Checksum => 4,
        };
        wanted
            .saturating_sub(self.input.len() - self.input_pos)
            .max(1)
    }

    pub const fn pending_output_len(&self) -> usize {
        self.output.len().saturating_sub(self.output_pos)
    }

    pub fn pending_output(&self) -> &[u8] {
        &self.output[self.output_pos..]
    }

    pub fn consume_output(&mut self, count: usize) {
        assert!(count <= self.pending_output_len());
        self.output_pos += count;
        self.compact_output();
    }

    pub fn unconsumed_input(&self) -> &[u8] {
        &self.input[self.input_pos..]
    }

    pub const fn input_consumed(&self) -> usize {
        self.input_dropped + self.input_pos
    }

    pub const fn is_finished(&self) -> bool {
        self.finished_input
            && matches!(self.state, DecoderState::FrameHeader)
            && self.input_pos == self.input.len()
    }

    fn process(&mut self, max_pending: Option<usize>) -> Result<()> {
        let input = mem::take(&mut self.input);
        let mut pos = self.input_pos;
        let result = (|| {
            loop {
                let offset = self.input_dropped + pos;
                let progress = self.step(&input, &mut pos, offset)?;
                if let Some(limit) = max_pending
                    && self.pending_output_len() > limit
                {
                    return Err(Error::OutputSizeTooLarge {
                        output_size: self.pending_output_len() as u64,
                        max_output_size: limit,
                    });
                }
                if !progress {
                    return Ok(());
                }
            }
        })();
        self.input = input;
        self.input_pos = pos;
        result?;
        if self.input_pos == self.input.len() {
            self.input_dropped += self.input_pos;
            self.input.clear();
            self.input_pos = 0;
        } else if self.input_pos >= 4096 || self.input_pos * 2 >= self.input.len() {
            self.input_dropped += self.input_pos;
            self.input.drain(..self.input_pos);
            self.input_pos = 0;
        }
        Ok(())
    }

    fn step(&mut self, src: &[u8], pos: &mut usize, stream_offset: usize) -> Result<bool> {
        let avail = src.len() - *pos;
        match self.state {
            DecoderState::FrameHeader => {
                if avail == 0 {
                    return Ok(false);
                }
                if self.options.single_frame && self.decoded_a_frame {
                    return Err(Error::TrailingInput {
                        offset: stream_offset,
                    });
                }
                match parse_frame_header_with_format(&src[*pos..], self.options.format) {
                    Ok(FrameHeader::Skippable(sk)) => {
                        if self.options.single_frame {
                            return Err(Error::TrailingInput {
                                offset: stream_offset,
                            });
                        }
                        *pos += sk.header_size;
                        self.state = DecoderState::Skippable(
                            usize::try_from(sk.size).map_err(|_| Error::UnexpectedEof)?,
                        );
                        Ok(true)
                    }
                    Ok(FrameHeader::Zstandard(header)) => {
                        *pos += header.header_size;
                        self.start_frame(header)?;
                        Ok(true)
                    }
                    Err(Error::UnexpectedEof) => Ok(false),
                    Err(err) => Err(err),
                }
            }
            DecoderState::Skippable(remaining) => {
                let consumed = avail.min(remaining);
                *pos += consumed;
                let left = remaining - consumed;
                self.state = if left == 0 {
                    DecoderState::FrameHeader
                } else {
                    DecoderState::Skippable(left)
                };
                Ok(consumed != 0)
            }
            DecoderState::BlockHeader => {
                if avail < BlockHeader::SIZE {
                    return Ok(false);
                }
                let header = BlockHeader::parse(&src[*pos..*pos + BlockHeader::SIZE])?;
                *pos += BlockHeader::SIZE;
                self.state = DecoderState::BlockPayload(header);
                Ok(true)
            }
            DecoderState::BlockPayload(header) => {
                let payload_size = header.payload_size();
                if avail < payload_size {
                    return Ok(false);
                }
                let payload = &src[*pos..*pos + payload_size];
                *pos += payload_size;
                let checksum = self.decode_block(header, payload)?;
                match (header.last_block, checksum) {
                    (false, _) => self.state = DecoderState::BlockHeader,
                    (true, true) => self.state = DecoderState::Checksum,
                    (true, false) => self.finish_frame()?,
                }
                Ok(true)
            }
            DecoderState::Checksum => {
                if avail < 4 {
                    return Ok(false);
                }
                let expected = read_u32_le(&src[*pos..*pos + 4]);
                *pos += 4;
                if self.options.verify_checksum {
                    let frame = self.frame.as_ref().ok_or(Error::Generic)?;
                    let actual = frame
                        .checksum
                        .as_ref()
                        .ok_or(Error::Corruption("missing frame checksum state"))?
                        .digest() as u32;
                    if actual != expected {
                        return Err(Error::ChecksumMismatch { expected, actual });
                    }
                }
                self.finish_frame()?;
                Ok(true)
            }
        }
    }

    fn start_frame(&mut self, header: ZstandardFrameHeader) -> Result<()> {
        if self.output_pos != 0 && self.output_pos * 2 >= self.output.len() {
            self.output.drain(..self.output_pos);
            self.output_pos = 0;
        }
        if let Some(id) = header.dictionary_id {
            return Err(Error::DictionaryRequired(Some(id)));
        }
        if let Some(max_window_size) = self.options.max_window_size
            && header.window_size > max_window_size
        {
            return Err(Error::WindowSizeTooLarge {
                window_size: header.window_size,
                max_window_size,
            });
        }
        if let Some(content_size) = header.content_size
            && let Some(max_output_size) = self.options.max_output_size
        {
            let output_size = self
                .total_output_size
                .checked_add(content_size)
                .ok_or(Error::OutputSizeOverflow)?;
            if output_size > max_output_size as u64 {
                return Err(Error::OutputSizeTooLarge {
                    output_size,
                    max_output_size,
                });
            }
        }
        let window_size = usize::try_from(header.window_size).unwrap_or(usize::MAX);
        let bounded = window_size
            .saturating_mul(2)
            .saturating_add(2 * BLOCK_SIZE_MAX)
            .min(
                header
                    .content_size
                    .map_or(usize::MAX, |s| usize::try_from(s).unwrap_or(usize::MAX)),
            );
        if bounded < usize::MAX {
            let _ = self
                .output
                .try_reserve_exact(bounded.saturating_sub(self.output.len()));
        }
        let frame_start = self.output.len();
        let frame = self
            .frame
            .get_or_insert_with(|| Box::new(FrameDecodeState::default()));
        frame.reset(header, window_size, frame_start);
        self.state = DecoderState::BlockHeader;
        Ok(())
    }

    fn decode_block(&mut self, bh: BlockHeader, payload: &[u8]) -> Result<bool> {
        let block_start = self.output.len();
        let released = self.total_output_size.saturating_sub(block_start as u64);
        let limit = OutputLimit::after(released, self.options.max_output_size);
        let frame = self.frame.as_mut().ok_or(Error::Generic)?;
        match bh.block_type {
            BlockType::Raw | BlockType::Rle if bh.block_size > frame.block_size_max => {
                return Err(Error::Corruption(
                    "block size exceeds frame block size limit",
                ));
            }
            BlockType::Raw => {
                limit.check_add(self.output.len(), payload.len())?;
                try_reserve(&mut self.output, payload.len())?;
                self.output.extend_from_slice(payload);
            }
            BlockType::Rle => {
                let count = bh.block_size as usize;
                let byte = *payload.first().ok_or(Error::UnexpectedEof)?;
                let new_len = limit.check_add(self.output.len(), count)?;
                try_reserve(&mut self.output, count)?;
                self.output.resize(new_len, byte);
            }
            BlockType::Compressed => {
                let (lit_size, literals) = decode_literals_section_into(
                    payload,
                    &mut frame.literals_state,
                    frame.block_size_max as usize,
                    &mut self.literals_scratch,
                )?;
                let seq_src = payload.get(lit_size..).ok_or(Error::UnexpectedEof)?;
                decode_sequences(
                    seq_src,
                    &mut frame.sequence_tables,
                    &mut self.output,
                    frame.frame_start,
                    frame.window_size,
                    frame.block_size_max as usize,
                    self.dictionary.as_deref(),
                    literals,
                    &mut frame.repeat_offsets,
                    limit,
                )?;
            }
        }
        let produced = &self.output[block_start..];
        if let Some(checksum) = frame.checksum.as_mut() {
            checksum.update(produced);
        }
        frame.frame_output_size += produced.len() as u64;
        self.total_output_size += produced.len() as u64;
        Ok(frame.has_checksum)
    }

    fn finish_frame(&mut self) -> Result<()> {
        self.state = DecoderState::FrameHeader;
        let frame = self.frame.as_ref().ok_or(Error::Generic)?;
        if let Some(expected) = frame.content_size
            && frame.frame_output_size != expected
        {
            return Err(Error::ContentSizeMismatch {
                expected,
                actual: frame.frame_output_size,
            });
        }
        self.decoded_a_frame = true;
        Ok(())
    }

    const fn finish_status(&self) -> Result<()> {
        if (self.input_dropped == 0 && self.input.is_empty())
            || !matches!(self.state, DecoderState::FrameHeader)
            || self.input_pos != self.input.len()
        {
            return Err(Error::UnexpectedEof);
        }
        Ok(())
    }

    fn compact_output(&mut self) {
        let retain = if self.in_frame() {
            self.frame
                .as_ref()
                .map_or(0, |f| f.window_size.saturating_add(1))
        } else {
            0
        };
        let droppable = self
            .output_pos
            .min(self.output.len().saturating_sub(retain));
        if droppable == 0 {
            return;
        }
        if droppable == self.output.len() {
            self.output.clear();
            self.output_pos = 0;
        } else if self.in_frame() && droppable * 2 >= self.output.len() {
            self.output.drain(..droppable);
            self.output_pos -= droppable;
        } else {
            return;
        }
        if self.in_frame()
            && let Some(frame) = self.frame.as_mut()
        {
            frame.frame_start = frame.frame_start.saturating_sub(droppable);
        }
    }

    const fn in_frame(&self) -> bool {
        !matches!(
            self.state,
            DecoderState::FrameHeader | DecoderState::Skippable(_)
        )
    }

    fn reset_state(&mut self) {
        self.input.clear();
        self.input_pos = 0;
        self.state = DecoderState::FrameHeader;
        self.total_output_size = 0;
        self.finished_input = false;
        self.input_dropped = 0;
        self.decoded_a_frame = false;
    }
}

#[derive(Clone, Copy)]
enum DecoderState {
    FrameHeader,
    Skippable(usize),
    BlockHeader,
    BlockPayload(BlockHeader),
    Checksum,
}

#[derive(Default)]
struct FrameDecodeState {
    block_size_max: u32,
    content_size: Option<u64>,
    has_checksum: bool,
    literals_state: LiteralsState,
    sequence_tables: SequenceTablesState,
    repeat_offsets: RepeatOffsets,
    checksum: Option<Xxh64State>,
    frame_output_size: u64,
    window_size: usize,
    frame_start: usize,
}

impl FrameDecodeState {
    fn reset(&mut self, header: ZstandardFrameHeader, window_size: usize, frame_start: usize) {
        self.block_size_max = header.block_size_max;
        self.content_size = header.content_size;
        self.has_checksum = header.checksum;
        self.literals_state.reset();
        self.sequence_tables.reset();
        self.repeat_offsets = INITIAL_REPEAT_OFFSETS;
        self.checksum = header.checksum.then(|| Xxh64State::new(0));
        self.frame_output_size = 0;
        self.window_size = window_size;
        self.frame_start = frame_start;
    }
}

impl std::fmt::Debug for StreamingDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamingDecoder")
            .field("pending_output_len", &self.pending_output_len())
            .field("finished", &self.is_finished())
            .finish_non_exhaustive()
    }
}
