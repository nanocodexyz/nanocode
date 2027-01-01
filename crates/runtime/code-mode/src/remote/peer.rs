use std::collections::VecDeque;

use nanocode_digest::Sha256;
use nanocode_zstd::{DecoderOptions, FlushingEncoder, StreamingDecoder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    ToolOutput,
    embedded::{CodeModeHost, CodeModeHostError},
};

pub const PEER_WIRE_PROTOCOL: &str = "zstd-peer-v1";
pub const PEER_CHUNK_BYTES: usize = 256 * 1024;
pub const PEER_RELAY_CHUNK_BYTES: usize = 256 * 1024;
pub const PEER_RELAY_WINDOW: usize = 8;
pub const PEER_TTL_MS: u64 = 15_000;
const PEER_WINDOW_LOG: u32 = 17;
const PEER_WINDOW_BYTES_MAX: u64 = 1_u64 << PEER_WINDOW_LOG;
const PEER_MAX_PACKET_BYTES: usize = 4 * 1024 * 1024;
const FLAG_ZSTD: u8 = 1;
const TAG_ENTRY: u8 = 1;
const TAG_CHUNK: u8 = 2;
const TAG_ENTRY_END: u8 = 3;
const TAG_DONE: u8 = 4;
const TAG_ACK: u8 = 5;
const TAG_ERROR: u8 = 6;
const ADAPTIVE_MIN_BYTES: usize = 16 * 1024;
const ADAPTIVE_SKIP_CHUNKS: u8 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerEntryKind {
    File,
    Directory,
}

fn err(msg: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(msg.to_string())
}

impl PeerEntryKind {
    const fn to_byte(self) -> u8 {
        match self {
            Self::File => 0,
            Self::Directory => 1,
        }
    }

    fn from_byte(byte: u8) -> Result<Self, CodeModeHostError> {
        match byte {
            0 => Ok(Self::File),
            1 => Ok(Self::Directory),
            _ => Err(err("invalid peer entry kind")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerTransport {
    Local,
    DirectPull,
    DirectPush,
    Relay,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCopyRequest {
    #[serde(default)]
    pub from_hand: Option<String>,
    pub from_path: String,
    #[serde(default)]
    pub to_hand: Option<String>,
    pub to_path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCopyResult {
    pub kind: PeerEntryKind,
    pub files: u64,
    pub bytes: u64,
    pub sha256: String,
    pub transport: PeerTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_addr: Option<String>,
    pub elapsed_ms: u64,
}

impl PeerCopyResult {
    #[must_use]
    pub fn into_tool_output(self) -> ToolOutput {
        let value = serde_json::to_value(&self).unwrap_or(Value::Null);
        let text = serde_json::to_string(&value).unwrap_or_default();
        ToolOutput::text(text).with_structured_result(value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerServeReply {
    pub addrs: Vec<String>,
    pub kind: PeerEntryKind,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerReceiveReply {
    pub addrs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerEntryMeta {
    pub rel_path: String,
    pub size: u64,
    pub mode: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerStatReply {
    pub kind: PeerEntryKind,
    pub files: u64,
    pub bytes: u64,
    pub entries: Vec<PeerEntryMeta>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerReadReply {
    pub data_b64: String,
    pub eof: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerCommit {
    pub kind: PeerEntryKind,
    pub files: u64,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum PeerOperation {
    Serve {
        path: String,
        token: String,
        ttl_ms: u64,
    },
    Pull {
        addrs: Vec<String>,
        token: String,
        dst_path: String,
    },
    Receive {
        dst_path: String,
        token: String,
        ttl_ms: u64,
    },
    Push {
        addrs: Vec<String>,
        token: String,
        src_path: String,
    },
    LocalCopy {
        src_path: String,
        dst_path: String,
    },
    Stat {
        path: String,
    },
    Read {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rel_path: Option<String>,
        offset: u64,
        length: u64,
    },
    Write {
        dst_path: String,
        stage_id: String,
        kind: PeerEntryKind,
        rel_path: String,
        offset: u64,
        data_b64: String,
        mode: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        commit: Option<PeerCommit>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerPacket {
    Entry {
        kind: PeerEntryKind,
        mode: u32,
        size: u64,
        rel_path: String,
    },
    Chunk(Vec<u8>),
    EntryEnd {
        sha256: [u8; 32],
    },
    Done {
        kind: PeerEntryKind,
        files: u64,
        bytes: u64,
        sha256: [u8; 32],
    },
    Ack {
        files: u64,
        bytes: u64,
        sha256: [u8; 32],
    },
    Error(String),
}

pub struct PeerFrameEncoder {
    encoder: FlushingEncoder,
    skip_compress: u8,
}

impl Default for PeerFrameEncoder {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerFrameEncoder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            encoder: FlushingEncoder::new(1, PEER_WINDOW_LOG)
                .expect("peer compression parameters are valid"),
            skip_compress: 0,
        }
    }

    fn raw(tag: u8, cap: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(2 + cap);
        out.push(0);
        out.push(tag);
        out
    }

    #[must_use]
    pub fn encode_entry(
        &mut self,
        kind: PeerEntryKind,
        mode: u32,
        size: u64,
        rel_path: &str,
    ) -> Vec<u8> {
        let rel = rel_path.as_bytes();
        let rel_len = u32::try_from(rel.len()).expect("relative path fits in u32");
        let mut out = Self::raw(TAG_ENTRY, 17 + rel.len());
        out.push(kind.to_byte());
        out.extend_from_slice(&mode.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&rel_len.to_le_bytes());
        out.extend_from_slice(rel);
        out
    }

    #[must_use]
    pub fn encode_chunk(&mut self, data: &[u8]) -> Vec<u8> {
        if data.len() < 256 || self.skip_compress > 0 {
            self.skip_compress = self.skip_compress.saturating_sub(1);
            let mut out = Self::raw(TAG_CHUNK, data.len());
            out.extend_from_slice(data);
            return out;
        }
        self.encoder.write(&[TAG_CHUNK]);
        self.encoder.write(data);
        let mut out = Vec::with_capacity(data.len().min(65_536) + 32);
        out.push(FLAG_ZSTD);
        self.encoder.flush(&mut out);
        if data.len() >= ADAPTIVE_MIN_BYTES
            && out.len().saturating_mul(100) > data.len().saturating_mul(92)
        {
            self.skip_compress = ADAPTIVE_SKIP_CHUNKS;
        }
        out
    }

    #[must_use]
    pub fn encode_entry_end(&mut self, sha256: [u8; 32]) -> Vec<u8> {
        let mut out = Self::raw(TAG_ENTRY_END, 32);
        out.extend_from_slice(&sha256);
        out
    }

    #[must_use]
    pub fn encode_done(
        &mut self,
        kind: PeerEntryKind,
        files: u64,
        bytes: u64,
        sha256: [u8; 32],
    ) -> Vec<u8> {
        let mut out = Self::raw(TAG_DONE, 49);
        out.push(kind.to_byte());
        out.extend_from_slice(&files.to_le_bytes());
        out.extend_from_slice(&bytes.to_le_bytes());
        out.extend_from_slice(&sha256);
        out
    }

    #[must_use]
    pub fn encode_ack(&mut self, files: u64, bytes: u64, sha256: [u8; 32]) -> Vec<u8> {
        let mut out = Self::raw(TAG_ACK, 48);
        out.extend_from_slice(&files.to_le_bytes());
        out.extend_from_slice(&bytes.to_le_bytes());
        out.extend_from_slice(&sha256);
        out
    }

    #[must_use]
    pub fn encode_error(&mut self, message: &str) -> Vec<u8> {
        let mut out = Self::raw(TAG_ERROR, message.len());
        out.extend_from_slice(message.as_bytes());
        out
    }
}

pub struct PeerFrameDecoder {
    decoder: StreamingDecoder,
}

impl Default for PeerFrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl PeerFrameDecoder {
    #[must_use]
    pub fn new() -> Self {
        let options = DecoderOptions {
            max_window_size: Some(PEER_WINDOW_BYTES_MAX),
            max_output_size: None,
            ..DecoderOptions::default()
        };
        Self {
            decoder: StreamingDecoder::new(options),
        }
    }

    pub fn decode(&mut self, frame: &[u8]) -> Result<PeerPacket, CodeModeHostError> {
        let (&flags, body) = frame.split_first().ok_or_else(|| err("empty peer frame"))?;
        if (flags & FLAG_ZSTD) != 0 {
            self.decoder
                .push_bounded(body, PEER_MAX_PACKET_BYTES)
                .map_err(|e| err(format!("peer zstd decode: {e}")))?;
            let packet = parse_packet(self.decoder.pending_output());
            let len = self.decoder.pending_output().len();
            self.decoder.consume_output(len);
            packet
        } else {
            parse_packet(body)
        }
    }
}

fn read_u32(s: &[u8]) -> u32 {
    u32::from_le_bytes(s[..4].try_into().unwrap())
}

fn read_u64(s: &[u8]) -> u64 {
    u64::from_le_bytes(s[..8].try_into().unwrap())
}

fn parse_packet(payload: &[u8]) -> Result<PeerPacket, CodeModeHostError> {
    let (&tag, r) = payload
        .split_first()
        .ok_or_else(|| err("empty peer packet payload"))?;
    match tag {
        TAG_ENTRY if r.len() >= 17 => {
            let (kind, mode, size, rel_len) = (
                PeerEntryKind::from_byte(r[0])?,
                read_u32(&r[1..]),
                read_u64(&r[5..]),
                read_u32(&r[13..]) as usize,
            );
            if r.len() != 17 + rel_len {
                return Err(err("invalid peer entry path length"));
            }
            let rel_path = std::str::from_utf8(&r[17..])
                .map_err(|e| err(format!("peer path UTF-8: {e}")))?
                .to_owned();
            Ok(PeerPacket::Entry {
                kind,
                mode,
                size,
                rel_path,
            })
        }
        TAG_ENTRY => Err(err("truncated peer entry packet")),
        TAG_CHUNK => Ok(PeerPacket::Chunk(r.to_vec())),
        TAG_ENTRY_END => Ok(PeerPacket::EntryEnd {
            sha256: r
                .try_into()
                .map_err(|_| err("invalid peer entry_end length"))?,
        }),
        TAG_DONE if r.len() == 49 => Ok(PeerPacket::Done {
            kind: PeerEntryKind::from_byte(r[0])?,
            files: read_u64(&r[1..]),
            bytes: read_u64(&r[9..]),
            sha256: r[17..49].try_into().unwrap(),
        }),
        TAG_DONE => Err(err("invalid peer done length")),
        TAG_ACK if r.len() == 48 => Ok(PeerPacket::Ack {
            files: read_u64(&r[0..]),
            bytes: read_u64(&r[8..]),
            sha256: r[16..48].try_into().unwrap(),
        }),
        TAG_ACK => Err(err("invalid peer ack length")),
        TAG_ERROR => Ok(PeerPacket::Error(
            std::str::from_utf8(r)
                .unwrap_or("remote peer error")
                .to_owned(),
        )),
        other => Err(err(format!("unknown peer packet tag {other}"))),
    }
}

pub fn parse_copy_request(input: Value) -> Result<PeerCopyRequest, CodeModeHostError> {
    let req: PeerCopyRequest =
        serde_json::from_value(input).map_err(|e| err(format!("invalid copy arguments: {e}")))?;
    if req.from_path.trim().is_empty() || req.to_path.trim().is_empty() {
        return Err(err("copy paths must be non-empty"));
    }
    Ok(req)
}

#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn random_token() -> Result<String, CodeModeHostError> {
    let mut bytes = [0_u8; 32];
    nanocode_platform::fill_random(&mut bytes)
        .map_err(|err| CodeModeHostError::new(format!("peer token randomness: {err}")))?;
    Ok(hex_encode(&bytes))
}

#[must_use]
pub fn base64_encode(input: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for c in input.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        out.push(T[((n >> 18) & 63) as usize] as char);
        out.push(T[((n >> 12) & 63) as usize] as char);
        out.push(if c.len() > 1 {
            T[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if c.len() > 2 {
            T[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

pub fn base64_decode(input: &str) -> Result<Vec<u8>, CodeModeHostError> {
    let bytes = input.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err(CodeModeHostError::new("invalid base64 length"));
    }
    let val = |c: u8| match c {
        b'A'..=b'Z' => Ok(u32::from(c - b'A')),
        b'a'..=b'z' => Ok(u32::from(c - b'a' + 26)),
        b'0'..=b'9' => Ok(u32::from(c - b'0' + 52)),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(CodeModeHostError::new("invalid base64 character")),
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for c in bytes.as_chunks::<4>().0 {
        let (a, b) = (val(c[0])?, val(c[1])?);
        if c[2] == b'=' {
            if c[3] != b'=' {
                return Err(CodeModeHostError::new("invalid base64 padding"));
            }
            out.push(((a << 2) | (b >> 4)) as u8);
        } else {
            let x = val(c[2])?;
            let n = (a << 18) | (b << 12) | (x << 6) | if c[3] == b'=' { 0 } else { val(c[3])? };
            out.push(((n >> 16) & 0xff) as u8);
            out.push(((n >> 8) & 0xff) as u8);
            if c[3] != b'=' {
                out.push((n & 0xff) as u8);
            }
        }
    }
    Ok(out)
}

#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0_u8, |d, (&x, &y)| d | (x ^ y)) == 0
}

pub async fn copy_between(
    from: &dyn CodeModeHost,
    from_path: &str,
    to: &dyn CodeModeHost,
    to_path: &str,
    same_hand: bool,
) -> Result<PeerCopyResult, CodeModeHostError> {
    if same_hand {
        let value = from
            .peer(PeerOperation::LocalCopy {
                src_path: from_path.to_owned(),
                dst_path: to_path.to_owned(),
            })
            .await?;
        return serde_json::from_value(value)
            .map_err(|err| CodeModeHostError::new(format!("local copy reply: {err}")));
    }
    let token = random_token()?;
    if let Ok(v) = from
        .peer(PeerOperation::Serve {
            path: from_path.to_owned(),
            token: token.clone(),
            ttl_ms: PEER_TTL_MS,
        })
        .await
        && let Ok(served) = serde_json::from_value::<PeerServeReply>(v)
        && !served.addrs.is_empty()
        && let Ok(v) = to
            .peer(PeerOperation::Pull {
                addrs: served.addrs,
                token,
                dst_path: to_path.to_owned(),
            })
            .await
        && let Ok(result) = serde_json::from_value::<PeerCopyResult>(v)
    {
        return Ok(result);
    }
    let push_token = random_token()?;
    if let Ok(v) = to
        .peer(PeerOperation::Receive {
            dst_path: to_path.to_owned(),
            token: push_token.clone(),
            ttl_ms: PEER_TTL_MS,
        })
        .await
        && let Ok(recv) = serde_json::from_value::<PeerReceiveReply>(v)
        && !recv.addrs.is_empty()
        && let Ok(v) = from
            .peer(PeerOperation::Push {
                addrs: recv.addrs,
                token: push_token,
                src_path: from_path.to_owned(),
            })
            .await
        && let Ok(result) = serde_json::from_value::<PeerCopyResult>(v)
    {
        return Ok(result);
    }
    relay_copy(from, from_path, to, to_path).await
}

async fn relay_copy(
    from: &dyn CodeModeHost,
    from_path: &str,
    to: &dyn CodeModeHost,
    to_path: &str,
) -> Result<PeerCopyResult, CodeModeHostError> {
    let started = nanocode_platform::now();
    let stat: PeerStatReply = serde_json::from_value(
        from.peer(PeerOperation::Stat {
            path: from_path.to_owned(),
        })
        .await?,
    )
    .map_err(|err| CodeModeHostError::new(format!("peer stat reply: {err}")))?;
    let stage_id = random_token()?;
    let mut total_hasher = Sha256::new();
    let mut total_bytes = 0_u64;
    let total_files = stat.entries.len() as u64;
    let write_op = |rel_path, offset, data_b64, mode, commit| PeerOperation::Write {
        dst_path: to_path.to_owned(),
        stage_id: stage_id.clone(),
        kind: stat.kind,
        rel_path,
        offset,
        data_b64,
        mode,
        commit,
    };

    for entry in &stat.entries {
        if stat.kind == PeerEntryKind::Directory {
            total_hasher.update(entry.rel_path.as_bytes());
            total_hasher.update(&[0]);
        }
        let rel_opt = (stat.kind == PeerEntryKind::Directory).then(|| entry.rel_path.clone());
        if entry.size == 0 {
            to.peer(write_op(
                entry.rel_path.clone(),
                0,
                String::new(),
                entry.mode,
                None,
            ))
            .await?;
            continue;
        }
        let chunk = PEER_RELAY_CHUNK_BYTES as u64;
        let mut next_offset = 0_u64;
        let mut inflight = VecDeque::with_capacity(PEER_RELAY_WINDOW);
        while next_offset < entry.size || !inflight.is_empty() {
            while inflight.len() < PEER_RELAY_WINDOW && next_offset < entry.size {
                let offset = next_offset;
                let length = chunk.min(entry.size - offset);
                next_offset = next_offset.saturating_add(length);
                inflight.push_back((
                    offset,
                    from.peer(PeerOperation::Read {
                        path: from_path.to_owned(),
                        rel_path: rel_opt.clone(),
                        offset,
                        length,
                    }),
                ));
            }
            if let Some((offset, fut)) = inflight.pop_front() {
                let read: PeerReadReply = serde_json::from_value(fut.await?)
                    .map_err(|err| CodeModeHostError::new(format!("peer read reply: {err}")))?;
                let raw = base64_decode(&read.data_b64)?;
                total_hasher.update(&raw);
                total_bytes = total_bytes.saturating_add(raw.len() as u64);
                to.peer(write_op(
                    entry.rel_path.clone(),
                    offset,
                    read.data_b64,
                    entry.mode,
                    None,
                ))
                .await?;
            }
        }
    }

    let sha256 = hex_encode(&total_hasher.finalize());
    to.peer(write_op(
        String::new(),
        0,
        String::new(),
        0o644,
        Some(PeerCommit {
            kind: stat.kind,
            files: total_files,
            bytes: total_bytes,
            sha256: sha256.clone(),
        }),
    ))
    .await?;

    Ok(PeerCopyResult {
        kind: stat.kind,
        files: total_files,
        bytes: total_bytes,
        sha256,
        transport: PeerTransport::Relay,
        peer_addr: None,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}
