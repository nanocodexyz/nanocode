use nanocode_zstd::{DecoderOptions, FlushingEncoder, StreamingDecoder};

use super::oversized;
use crate::embedded::CodeModeHostError;

pub const WIRE_HEADER: &str = "nanocode-wire";
pub const WIRE_ZSTD_STREAM: &str = "zstd-stream";
pub const WIRE_WINDOW_LOG: u32 = 17;
pub const WIRE_LEVEL: i32 = 1;
pub const WIRE_CHUNK_BYTES_MAX: usize = 512 * 1024;
const WIRE_WINDOW_BYTES_MAX: u64 = 1_u64 << WIRE_WINDOW_LOG;
const LENGTH_PREFIX_BYTES: usize = 4;
const PENDING_SHRINK_THRESHOLD: usize = 256 * 1024;
const BATCH_OUTPUT_FLOOR: usize = 4 * 1024 * 1024;

#[must_use]
pub fn negotiate_wire(header: Option<&str>) -> Option<&'static str> {
    header?
        .split(',')
        .map(str::trim)
        .any(|token| token.eq_ignore_ascii_case(WIRE_ZSTD_STREAM))
        .then_some(WIRE_ZSTD_STREAM)
}

pub trait WireText {
    fn as_wire_str(&self) -> &str;
}

impl WireText for str {
    fn as_wire_str(&self) -> &str {
        self
    }
}
impl WireText for &str {
    fn as_wire_str(&self) -> &str {
        self
    }
}
impl WireText for String {
    fn as_wire_str(&self) -> &str {
        self
    }
}
impl WireText for std::sync::Arc<String> {
    fn as_wire_str(&self) -> &str {
        self
    }
}
impl WireText for std::sync::Arc<str> {
    fn as_wire_str(&self) -> &str {
        self
    }
}

pub struct WireEncoder {
    encoder: FlushingEncoder,
}

impl Default for WireEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl WireEncoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            encoder: FlushingEncoder::new(WIRE_LEVEL, WIRE_WINDOW_LOG)
                .expect("wire compression parameters are valid"),
        }
    }

    fn write_frame(&mut self, bytes: &[u8]) {
        let len = u32::try_from(bytes.len()).expect("frame length fits in u32");
        self.encoder.write(&len.to_le_bytes());
        self.encoder.write(bytes);
    }

    #[must_use]
    pub fn encode_one(&mut self, frame: &str) -> Vec<u8> {
        self.encode_batch(&[frame])
    }

    #[must_use]
    pub fn encode_batch<S: WireText>(&mut self, frames: &[S]) -> Vec<u8> {
        let mut total = 0_usize;
        for frame in frames {
            let bytes = frame.as_wire_str().as_bytes();
            self.write_frame(bytes);
            total = total.saturating_add(LENGTH_PREFIX_BYTES + bytes.len());
        }
        let mut out = Vec::with_capacity(total.min(65_536) + 32);
        self.encoder.flush(&mut out);
        out
    }

    #[must_use]
    pub fn encode_one_chunks(&mut self, frame: &str, max_chunk_bytes: usize) -> Vec<Vec<u8>> {
        self.encode_batch_chunks(&[frame], max_chunk_bytes)
    }

    #[must_use]
    pub fn encode_batch_chunks<S: WireText>(
        &mut self,
        frames: &[S],
        max_chunk_bytes: usize,
    ) -> Vec<Vec<u8>> {
        let limit = max_chunk_bytes.max(1);
        let mut chunks = Vec::new();
        let mut batch_raw = 0_usize;
        let mut scratch = Vec::new();
        for frame in frames {
            let bytes = frame.as_wire_str().as_bytes();
            let framed = LENGTH_PREFIX_BYTES.saturating_add(bytes.len());
            if batch_raw > 0 && batch_raw.saturating_add(framed) > limit {
                self.encoder.flush(&mut scratch);
                push_chunks(&mut chunks, &mut scratch, limit);
                batch_raw = 0;
            }
            self.write_frame(bytes);
            batch_raw = batch_raw.saturating_add(framed);
        }
        if batch_raw > 0 {
            self.encoder.flush(&mut scratch);
            push_chunks(&mut chunks, &mut scratch, limit);
        }
        chunks
    }
}

fn push_chunks(chunks: &mut Vec<Vec<u8>>, scratch: &mut Vec<u8>, limit: usize) {
    if scratch.is_empty() {
        return;
    }
    if scratch.len() <= limit {
        chunks.push(std::mem::take(scratch));
        return;
    }
    chunks.extend(scratch.chunks(limit).map(<[u8]>::to_vec));
    scratch.clear();
}

pub struct WireDecoder {
    decoder: StreamingDecoder,
    pending: Vec<u8>,
    pos: usize,
    max_frame_bytes: usize,
}

fn parse_frames(
    buf: &[u8],
    mut pos: usize,
    max_frame_bytes: usize,
    frames: &mut Vec<String>,
) -> Result<usize, CodeModeHostError> {
    while buf.len() - pos >= LENGTH_PREFIX_BYTES {
        let len = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        if len > max_frame_bytes {
            return Err(oversized(len, max_frame_bytes));
        }
        let start = pos + LENGTH_PREFIX_BYTES;
        let end = start.saturating_add(len);
        if end > buf.len() {
            break;
        }
        let text = std::str::from_utf8(&buf[start..end])
            .map_err(|err| CodeModeHostError::new(format!("wire frame is not UTF-8: {err}")))?
            .to_owned();
        frames.push(text);
        pos = end;
    }
    Ok(pos)
}

impl WireDecoder {
    #[must_use]
    pub fn new(max_frame_bytes: usize) -> Self {
        let options = DecoderOptions {
            max_window_size: Some(WIRE_WINDOW_BYTES_MAX),
            max_output_size: None,
            ..DecoderOptions::default()
        };
        Self {
            decoder: StreamingDecoder::new(options),
            pending: Vec::new(),
            pos: 0,
            max_frame_bytes,
        }
    }

    pub fn decode(&mut self, bytes: &[u8]) -> Result<Vec<String>, CodeModeHostError> {
        let max_pending = self
            .max_frame_bytes
            .saturating_add(WIRE_CHUNK_BYTES_MAX)
            .max(BATCH_OUTPUT_FLOOR);
        let remaining = max_pending.saturating_sub(self.pending.len().saturating_sub(self.pos));
        self.decoder
            .push_bounded(bytes, remaining)
            .map_err(|err| CodeModeHostError::new(format!("wire decode failed: {err}")))?;
        let mut frames = Vec::new();
        if self.pending.is_empty() {
            let view = self.decoder.pending_output();
            let consumed = parse_frames(view, 0, self.max_frame_bytes, &mut frames)?;
            if consumed < view.len() {
                self.pending.extend_from_slice(&view[consumed..]);
            }
            let total = view.len();
            self.decoder.consume_output(total);
            return Ok(frames);
        }
        self.decoder.drain_output(&mut self.pending);
        self.pos = parse_frames(&self.pending, self.pos, self.max_frame_bytes, &mut frames)?;
        if self.pos == self.pending.len() {
            self.pending.clear();
            self.pos = 0;
            if self.pending.capacity() > PENDING_SHRINK_THRESHOLD {
                self.pending = Vec::new();
            }
        } else if self.pos >= 4096 && self.pos * 2 >= self.pending.len() {
            self.pending.drain(..self.pos);
            self.pos = 0;
        }
        Ok(frames)
    }
}
