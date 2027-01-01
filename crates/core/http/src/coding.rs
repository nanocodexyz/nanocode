use std::{error::Error, io, mem};

use crate::types::{
    HeaderMap, HeaderValue,
    header::{ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_LENGTH, Entry},
};
use nanocode_bytes::Bytes;
use nanocode_compression::{
    brotli::{Decoder as BrotliDecoder, Status as BrotliStatus},
    checksum::crc32,
    inflate::{Inflate, InflateFlush, InflateStatus},
    miniz::{self, Format, Level},
};
use nanocode_sync::{Stream, StreamExt, stream};
use nanocode_zstd::{BlockHeader, BlockType, FrameHeader, StreamingDecoder, parse_frame_header};

const CHUNK_BYTES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlateCoding {
    Gzip,
    Deflate,
}

impl FlateCoding {
    #[must_use]
    pub fn from_headers(headers: &HeaderMap) -> Option<Self> {
        match headers.get(CONTENT_ENCODING)?.as_bytes() {
            b"gzip" => Some(Self::Gzip),
            b"deflate" => Some(Self::Deflate),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Checksum {
    crc: u32,
    size: u32,
}

enum FlatePhase {
    Header {
        bytes: [u8; 10],
        filled: usize,
    },
    ExtraLen {
        flags: u8,
        bytes: [u8; 2],
        filled: usize,
    },
    Extra {
        flags: u8,
        remaining: usize,
    },
    CString {
        flags: u8,
        comment: bool,
    },
    Body(Option<Checksum>),
    Footer {
        checksum: Checksum,
        bytes: [u8; 8],
        filled: usize,
    },
    Done,
}

const fn next_gzip_phase(flags: u8, stage: u8) -> FlatePhase {
    if stage == 0 && flags & 0x04 != 0 {
        FlatePhase::ExtraLen {
            flags,
            bytes: [0; 2],
            filled: 0,
        }
    } else if stage <= 1 && flags & 0x08 != 0 {
        FlatePhase::CString {
            flags,
            comment: false,
        }
    } else if stage <= 2 && flags & 0x10 != 0 {
        FlatePhase::CString {
            flags,
            comment: true,
        }
    } else {
        FlatePhase::Body(Some(Checksum { crc: 0, size: 0 }))
    }
}

fn fill<const N: usize>(bytes: &mut [u8; N], filled: &mut usize, input: &[u8]) -> usize {
    let count = (N - *filled).min(input.len());
    bytes[*filled..*filled + count].copy_from_slice(&input[..count]);
    *filled += count;
    count
}

struct FlateDecoder {
    phase: FlatePhase,
    inflate: Box<Inflate>,
}

impl FlateDecoder {
    fn new(coding: FlateCoding) -> Self {
        let (phase, bits) = match coding {
            FlateCoding::Gzip => (
                FlatePhase::Header {
                    bytes: [0; 10],
                    filled: 0,
                },
                -15,
            ),
            FlateCoding::Deflate => (FlatePhase::Body(None), 15),
        };
        Self {
            phase,
            inflate: Box::new(Inflate::new(bits).expect("deflate window bits are in range")),
        }
    }

    const fn is_done(&self) -> bool {
        matches!(self.phase, FlatePhase::Done)
    }

    fn finish(&self) -> io::Result<()> {
        match self.phase {
            FlatePhase::Done => Ok(()),
            FlatePhase::Body(None) => Err(io::Error::other("unexpected BufError")),
            _ => Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
        }
    }

    fn decode(&mut self, input: &[u8], output: &mut [u8]) -> (usize, usize, io::Result<()>) {
        assert!(!output.is_empty());
        let (mut consumed, mut written) = (0, 0);
        while !self.is_done() && written < output.len() {
            let before = mem::discriminant(&self.phase);
            let (c, w, res) = self.step(&input[consumed..], &mut output[written..]);
            consumed += c;
            written += w;
            if res.is_err() {
                return (consumed, written, res);
            }
            if c == 0 && w == 0 && before == mem::discriminant(&self.phase) {
                break;
            }
        }
        (consumed, written, Ok(()))
    }

    fn step(&mut self, input: &[u8], output: &mut [u8]) -> (usize, usize, io::Result<()>) {
        let mut consumed;
        let mut written = 0;
        let result = match &mut self.phase {
            FlatePhase::Header { bytes, filled } => {
                consumed = fill(bytes, filled, input);
                if *filled < 10 {
                    Ok(())
                } else if bytes[..3] == [0x1f, 0x8b, 0x08] {
                    self.phase = next_gzip_phase(bytes[3], 0);
                    Ok(())
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid gzip header",
                    ))
                }
            }
            FlatePhase::ExtraLen {
                flags,
                bytes,
                filled,
            } => {
                consumed = fill(bytes, filled, input);
                if *filled == 2 {
                    let remaining = usize::from(u16::from_le_bytes(*bytes));
                    self.phase = if remaining == 0 {
                        next_gzip_phase(*flags, 1)
                    } else {
                        FlatePhase::Extra {
                            flags: *flags,
                            remaining,
                        }
                    };
                }
                Ok(())
            }
            FlatePhase::Extra { flags, remaining } => {
                consumed = input.len().min(*remaining);
                *remaining -= consumed;
                if *remaining == 0 {
                    self.phase = next_gzip_phase(*flags, 1);
                }
                Ok(())
            }
            FlatePhase::CString { flags, comment } => {
                consumed = input.len();
                if let Some(end) = input.iter().position(|&b| b == 0) {
                    consumed = end + 1;
                    self.phase = next_gzip_phase(*flags, if *comment { 3 } else { 2 });
                }
                Ok(())
            }
            FlatePhase::Body(checksum) => {
                let (in0, out0) = (self.inflate.total_in(), self.inflate.total_out());
                let status = self.inflate.inflate(input, output, InflateFlush::NoFlush);
                consumed = usize::try_from(self.inflate.total_in() - in0)
                    .expect("one inflate call reads at most its input slice");
                match status {
                    Ok(status) => {
                        written = usize::try_from(self.inflate.total_out().wrapping_sub(out0))
                            .expect("one inflate call writes at most its output slice");
                        if let Some(cs) = checksum.as_mut() {
                            cs.crc = crc32(cs.crc, &output[..written]);
                            cs.size = cs.size.wrapping_add(
                                u32::try_from(written).expect("a decoded chunk fits in 32 bits"),
                            );
                        }
                        if status == InflateStatus::StreamEnd {
                            self.phase = match *checksum {
                                Some(cs) => FlatePhase::Footer {
                                    checksum: cs,
                                    bytes: [0; 8],
                                    filled: 0,
                                },
                                None => FlatePhase::Done,
                            };
                        }
                        Ok(())
                    }
                    Err(_) => Err(io::Error::other("deflate decompression error")),
                }
            }
            FlatePhase::Footer {
                checksum,
                bytes,
                filled,
            } => {
                consumed = fill(bytes, filled, input);
                if *filled < 8 {
                    Ok(())
                } else if bytes[..4] != checksum.crc.to_le_bytes() {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "CRC computed does not match",
                    ))
                } else if bytes[4..] != checksum.size.to_le_bytes() {
                    Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "amount of bytes read does not match",
                    ))
                } else {
                    self.phase = FlatePhase::Done;
                    Ok(())
                }
            }
            FlatePhase::Done => unreachable!("a finished decoder takes no more input"),
        };
        (consumed, written, result)
    }
}

pub fn decode_body(coding: FlateCoding, body: &[u8]) -> io::Result<Vec<u8>> {
    let mut decoded = Vec::new();
    if body.is_empty() {
        return Ok(decoded);
    }
    let mut decoder = FlateDecoder::new(coding);
    let mut output = [0; CHUNK_BYTES];
    let mut offset = 0;
    while !decoder.is_done() {
        let (consumed, written, res) = decoder.decode(&body[offset..], &mut output);
        decoded.extend_from_slice(&output[..written]);
        res?;
        offset += consumed;
        if offset == body.len() && written < output.len() {
            decoder.finish()?;
        }
    }
    Ok(decoded)
}

fn flate_stream<S, B, E>(coding: FlateCoding, source: S) -> impl Stream<Item = io::Result<Vec<u8>>>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
    E: Error + Send + Sync + 'static,
{
    let state = (
        Box::pin(source),
        FlateDecoder::new(coding),
        None::<(B, usize)>,
        false,
        None::<io::Error>,
    );
    stream::try_unfold(
        state,
        |(mut source, mut decoder, mut pending, mut received, mut failure)| async move {
            if let Some(err) = failure.take() {
                return Err(err);
            }
            loop {
                if decoder.is_done() {
                    return match source.next().await {
                        Some(Ok(b)) if !b.as_ref().is_empty() => Err(io::Error::other(
                            "there are extra bytes after body has been decompressed",
                        )),
                        Some(Ok(_)) | None => Ok(None),
                        Some(Err(e)) => Err(io::Error::other(e)),
                    };
                }
                let Some((bytes, offset)) = pending.as_mut() else {
                    match source.next().await {
                        Some(Ok(b)) => {
                            received = true;
                            pending = Some((b, 0));
                            continue;
                        }
                        Some(Err(e)) => return Err(io::Error::other(e)),
                        None if received => {
                            decoder.finish()?;
                            return Ok(None);
                        }
                        None => return Ok(None),
                    }
                };
                let input = &bytes.as_ref()[*offset..];
                let mut output = vec![0; CHUNK_BYTES];
                let (consumed, written, res) = decoder.decode(input, &mut output);
                *offset += consumed;
                if (consumed == input.len() && written < output.len()) || decoder.is_done() {
                    pending = None;
                }
                output.truncate(written);
                match res {
                    Err(err) if output.is_empty() => return Err(err),
                    Err(err) => {
                        failure = Some(err);
                        return Ok(Some((
                            output,
                            (source, decoder, pending, received, failure),
                        )));
                    }
                    Ok(()) if output.is_empty() => {}
                    Ok(()) => {
                        return Ok(Some((
                            output,
                            (source, decoder, pending, received, failure),
                        )));
                    }
                }
            }
        },
    )
}

fn brotli_stream<S, B, E>(source: S) -> impl Stream<Item = io::Result<Vec<u8>>>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
    E: Error + Send + Sync + 'static,
{
    let state = (
        Box::pin(source),
        Box::new(BrotliDecoder::new()),
        None::<(B, usize)>,
        BrotliStatus::NeedsInput,
        false,
    );
    stream::try_unfold(
        state,
        |(mut source, mut decoder, mut pending, mut status, mut eof)| async move {
            loop {
                if status == BrotliStatus::Done {
                    return Ok(None);
                }
                if pending.is_none() && status == BrotliStatus::NeedsInput && !eof {
                    match source.next().await {
                        Some(Ok(bytes)) => pending = Some((bytes, 0)),
                        Some(Err(e)) => return Err(io::Error::other(e)),
                        None => eof = true,
                    }
                }
                let input = pending
                    .as_ref()
                    .map_or(&[][..], |(b, off)| &b.as_ref()[*off..]);
                let mut output = vec![0; CHUNK_BYTES];
                let progress = decoder.decompress(input, &mut output).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid Brotli response body")
                })?;
                status = progress.status;
                if let Some((b, off)) = pending.as_mut() {
                    *off += progress.consumed;
                    if *off == b.as_ref().len() {
                        pending = None;
                    }
                }
                if progress.written != 0 {
                    output.truncate(progress.written);
                    return Ok(Some((output, (source, decoder, pending, status, eof))));
                }
                if eof && status == BrotliStatus::NeedsInput {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "truncated Brotli response body",
                    ));
                }
            }
        },
    )
}

pub fn zstd_stream<S, B, E>(source: S) -> impl Stream<Item = io::Result<Vec<u8>>>
where
    S: Stream<Item = Result<B, E>>,
    B: AsRef<[u8]>,
    E: Error + Send + Sync + 'static,
{
    let state = (
        Box::pin(source),
        StreamingDecoder::default(),
        ZstdFraming::default(),
        None::<(B, usize)>,
    );
    stream::try_unfold(
        state,
        |(mut source, mut decoder, mut framing, mut pending)| async move {
            loop {
                if decoder.pending_output_len() != 0 {
                    return Ok(Some((
                        decoder.take_output(),
                        (source, decoder, framing, pending),
                    )));
                }
                if let Some((chunk, offset)) = pending.as_mut() {
                    let bytes = chunk.as_ref();
                    if *offset == bytes.len() {
                        pending = None;
                        continue;
                    }
                    *offset += framing.feed(&bytes[*offset..], &mut decoder)?;
                    continue;
                }
                match source.next().await {
                    Some(Ok(chunk)) => pending = Some((chunk, 0)),
                    Some(Err(e)) => return Err(io::Error::other(e)),
                    None => {
                        if !framing.header.is_empty() {
                            decoder.push(&framing.header).map_err(zstd_error)?;
                        }
                        decoder.finish().map_err(zstd_error)?;
                        return Ok(None);
                    }
                }
            }
        },
    )
}

#[derive(Default)]
struct ZstdFraming {
    state: ZstdSection,
    header: Vec<u8>,
    checksum: bool,
}

#[derive(Default)]
enum ZstdSection {
    #[default]
    Frame,
    Block,
    Passthrough {
        remaining: usize,
        after: Option<bool>,
    },
}

impl ZstdFraming {
    const fn after_block(&self, last: bool) -> ZstdSection {
        if !last {
            ZstdSection::Block
        } else if self.checksum {
            ZstdSection::Passthrough {
                remaining: size_of::<u32>(),
                after: None,
            }
        } else {
            ZstdSection::Frame
        }
    }

    fn feed(&mut self, bytes: &[u8], decoder: &mut StreamingDecoder) -> io::Result<usize> {
        match &mut self.state {
            ZstdSection::Frame => {
                self.header.push(bytes[0]);
                match parse_frame_header(&self.header) {
                    Ok(header) => {
                        decoder.push(&self.header).map_err(zstd_error)?;
                        self.header.clear();
                        self.state = match header {
                            FrameHeader::Zstandard(h) => {
                                self.checksum = h.checksum;
                                ZstdSection::Block
                            }
                            FrameHeader::Skippable(h) if h.size == 0 => ZstdSection::Frame,
                            FrameHeader::Skippable(h) => ZstdSection::Passthrough {
                                remaining: h.size as usize,
                                after: None,
                            },
                        };
                    }
                    Err(nanocode_zstd::Error::UnexpectedEof) => {}
                    Err(e) => return Err(zstd_error(e)),
                }
                Ok(1)
            }
            ZstdSection::Block => {
                let count = (BlockHeader::SIZE - self.header.len()).min(bytes.len());
                self.header.extend_from_slice(&bytes[..count]);
                if self.header.len() == BlockHeader::SIZE {
                    let h = BlockHeader::parse(&self.header).map_err(zstd_error)?;
                    decoder.push(&self.header).map_err(zstd_error)?;
                    self.header.clear();
                    let remaining = match h.block_type {
                        BlockType::Rle => 1,
                        BlockType::Raw | BlockType::Compressed => h.block_size as usize,
                    };
                    self.state = if remaining == 0 {
                        self.after_block(h.last_block)
                    } else {
                        ZstdSection::Passthrough {
                            remaining,
                            after: Some(h.last_block),
                        }
                    };
                }
                Ok(count)
            }
            ZstdSection::Passthrough { remaining, after } => {
                let count = (*remaining).min(bytes.len());
                decoder.push(&bytes[..count]).map_err(zstd_error)?;
                *remaining -= count;
                if *remaining == 0 {
                    let after = *after;
                    self.state = match after {
                        Some(last) => self.after_block(last),
                        None => ZstdSection::Frame,
                    };
                }
                Ok(count)
            }
        }
    }
}

fn zstd_error(error: nanocode_zstd::Error) -> io::Error {
    let kind = if matches!(error, nanocode_zstd::Error::UnexpectedEof) {
        io::ErrorKind::UnexpectedEof
    } else {
        io::ErrorKind::InvalidData
    };
    io::Error::new(kind, error)
}

pub fn gzip(bytes: &[u8], level: u32) -> io::Result<Vec<u8>> {
    let level = Level::new(level).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let xfl = if level.get() >= Level::BEST.get() {
        2
    } else if level.get() <= Level::FAST.get() {
        4
    } else {
        0
    };
    let mut encoded = Vec::from([0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 255]);
    encoded.extend_from_slice(&miniz::compress(bytes, level, Format::Raw));
    encoded.extend_from_slice(&crc32(0, bytes).to_le_bytes());
    encoded.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    Ok(encoded)
}

#[must_use]
pub fn accept_encoding(mut headers: HeaderMap) -> HeaderMap {
    if let Entry::Vacant(entry) = headers.entry(ACCEPT_ENCODING) {
        entry.insert(HeaderValue::from_static("gzip,deflate"));
    }
    headers
}

#[must_use]
pub fn client() -> crate::Client {
    crate::Client::builder()
        .default_headers(accept_encoding(HeaderMap::new()))
        .build()
        .expect("the default HTTP client builds")
}

pub fn decode_flate_response(response: crate::Response) -> crate::Response {
    if stacked(response.headers()) {
        return undecodable(response);
    }
    match FlateCoding::from_headers(response.headers()) {
        Some(coding) => replace_body(response, |body| {
            Box::pin(decoded(flate_stream(coding, body)))
        }),
        None => response,
    }
}

pub fn decode_response(response: crate::Response) -> crate::Response {
    if stacked(response.headers()) {
        return undecodable(response);
    }
    if FlateCoding::from_headers(response.headers()).is_some() {
        return decode_flate_response(response);
    }
    let Some(encoding) = response.headers().get(CONTENT_ENCODING) else {
        return response;
    };
    let zstd = match encoding.to_str().map(str::trim) {
        Ok(v) if v.eq_ignore_ascii_case("zstd") => true,
        Ok(v) if v.eq_ignore_ascii_case("br") => false,
        _ => return response,
    };
    if response
        .headers()
        .get(CONTENT_LENGTH)
        .is_some_and(|v| v == "0")
    {
        return response;
    }
    replace_body(response, |body| {
        if zstd {
            Box::pin(decoded(zstd_stream(body)))
        } else {
            Box::pin(decoded(brotli_stream(body)))
        }
    })
}

fn stacked(headers: &HeaderMap) -> bool {
    headers
        .get_all(CONTENT_ENCODING)
        .iter()
        .flat_map(|v| v.as_bytes().split(|b| *b == b','))
        .filter(|c| !c.trim_ascii().is_empty())
        .nth(1)
        .is_some()
}

fn undecodable(response: crate::Response) -> crate::Response {
    replace_body(response, |_| {
        Box::pin(decoded(stream::once(async {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response body with more than one content-coding",
            ))
        })))
    })
}

fn decoded(
    stream: impl Stream<Item = io::Result<Vec<u8>>> + Send + 'static,
) -> impl Stream<Item = crate::client::Result<Bytes>> + Send + 'static {
    stream.map(|chunk| chunk.map(Bytes::from).map_err(crate::Error::body))
}

fn replace_body(
    mut response: crate::Response,
    body: impl FnOnce(
        nanocode_sync::stream::BoxStream<'static, crate::client::Result<Bytes>>,
    ) -> crate::ResponseStream,
) -> crate::Response {
    response.headers_mut().remove(CONTENT_ENCODING);
    response.headers_mut().remove(CONTENT_LENGTH);
    response.map_body(body)
}
