use std::{
    borrow::Cow,
    collections::BTreeMap,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use djs_embed::{ErrorKind, HostCall, Throw};
use nanocode_platform::Instant;
use nanocode_sync::{Atom, Slot};
use nanocode_sys::base64::{Alphabet, DecodePadding, Engine};

use crate::{
    cell::{ExecutionState, Reply},
    setup::{
        BYTES_DECODE as DECODE, BYTES_DIGEST as DIGEST, BYTES_DISCARD as DISCARD,
        BYTES_ENCODE as ENCODE, BYTES_FROM_BASE64 as FROM_BASE64, BYTES_PUT as PUT,
        BYTES_RANDOM as RANDOM, BYTES_TAKE as TAKE, BYTES_TEXT as TEXT,
        BYTES_TO_BASE64 as TO_BASE64,
    },
};

struct Buffer {
    at: Instant,
    bytes: Slot<Vec<u8>>,
}

static BUFFERS: OnceLock<Atom<BTreeMap<u64, Arc<Buffer>>>> = OnceLock::new();
static NEXT: AtomicU64 = AtomicU64::new(1);
const FORGIVING: Engine = Engine::new(Alphabet::Standard, true, DecodePadding::Indifferent, true);
const UNCLAIMED: Duration = Duration::from_secs(600);

fn buffers() -> &'static Atom<BTreeMap<u64, Arc<Buffer>>> {
    BUFFERS.get_or_init(Atom::default)
}

pub fn put(bytes: Vec<u8>) -> u64 {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let buffer = Arc::new(Buffer {
        at: nanocode_platform::now(),
        bytes: Slot::new(Some(bytes)),
    });
    buffers().update(|map| {
        map.retain(|_, b| nanocode_platform::elapsed(b.at) < UNCLAIMED);
        map.insert(id, Arc::clone(&buffer));
    });
    id
}

pub fn take(id: u64) -> Option<Vec<u8>> {
    buffers().update(|map| map.remove(&id))?.bytes.take()
}

fn index(call: &HostCall<'_>, at: usize) -> Option<usize> {
    call.arg(at).as_number().map(|n| n as usize)
}

fn view<'a>(call: &'a HostCall<'_>, buf: usize) -> Result<&'a [u8], Throw> {
    let bytes = call
        .arg(buf)
        .as_bytes()
        .ok_or_else(|| Throw::type_error("expected an ArrayBuffer"))?;
    let start = index(call, buf + 1).unwrap_or(0);
    let end = index(call, buf + 2)
        .map_or(Some(bytes.len()), |n| start.checked_add(n))
        .filter(|&end| end <= bytes.len() && start <= end)
        .ok_or_else(|| Throw::range_error("byte range is outside the ArrayBuffer"))?;
    Ok(&bytes[start..end])
}

fn source<'a>(call: &'a HostCall<'_>) -> Result<Cow<'a, [u8]>, Throw> {
    let arg = call.arg(0);
    if let Some(text) = arg.as_str() {
        return Ok(Cow::Owned(text.into_owned().into_bytes()));
    }
    if arg.as_bytes().is_none() {
        return Err(Throw::type_error("expected a string or an ArrayBuffer"));
    }
    view(call, 0).map(Cow::Borrowed)
}

fn decode_utf8(bytes: Vec<u8>, fatal: bool) -> Result<Reply<'static>, Throw> {
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Reply::Text(Cow::Owned(text))),
        Err(_) if fatal => Err(Throw::type_error("The encoded data was not valid utf-8")),
        Err(err) => Ok(Reply::Lossy(err.into_bytes())),
    }
}

fn stored(call: &HostCall<'_>) -> Result<Vec<u8>, Throw> {
    let id = call.arg(0).as_number().unwrap_or(0.0);
    take(id as u64).ok_or_else(|| {
        Throw::new(
            ErrorKind::ReferenceError,
            format!("byte buffer {id} is gone"),
        )
    })
}

pub(crate) fn host_call(
    state: &mut ExecutionState,
    call: &HostCall<'_>,
) -> Result<Reply<'static>, Throw> {
    let fatal = |i| call.arg(i).as_bool().unwrap_or(false);
    match call.fn_id() {
        PUT => Ok(Reply::Number(put(source(call)?.into_owned()) as f64)),
        TAKE => stored(call).map(Reply::Bytes),
        TEXT => decode_utf8(stored(call)?, fatal(1)),
        DISCARD => {
            take(call.arg(0).as_number().unwrap_or(0.0) as u64);
            Ok(Reply::Nothing)
        }
        DECODE => decode_utf8(view(call, 0)?.to_vec(), fatal(3)),
        ENCODE => Ok(Reply::Bytes(source(call)?.into_owned())),
        TO_BASE64 => Ok(Reply::Text(Cow::Owned(
            nanocode_sys::base64::STANDARD.encode(view(call, 0)?),
        ))),
        FROM_BASE64 => {
            let mut clean: Vec<u8> = crate::cell::text(call, 0)?
                .bytes()
                .filter_map(|b| match b {
                    b'-' => Some(b'+'),
                    b'_' => Some(b'/'),
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' => Some(b),
                    _ => None,
                })
                .collect();
            if clean.len() % 4 == 1 {
                clean.pop();
            }
            FORGIVING
                .decode(&clean)
                .map(Reply::Bytes)
                .map_err(|_| Throw::type_error("invalid base64: Base64Error"))
        }
        DIGEST => {
            let bytes = view(call, 1)?;
            let digest = match crate::cell::text(call, 0)?.as_str() {
                "SHA-1" => nanocode_digest::Sha1::digest(bytes).to_vec(),
                "SHA-256" => nanocode_digest::Sha256::digest(bytes).to_vec(),
                "SHA-384" => nanocode_digest::Sha384::digest(bytes).to_vec(),
                "SHA-512" => nanocode_digest::Sha512::digest(bytes).to_vec(),
                other => return Err(Throw::type_error(format!("unsupported digest {other}"))),
            };
            Ok(Reply::Bytes(digest))
        }
        RANDOM => {
            let mut bytes = vec![0; index(call, 0).unwrap_or(0)];
            nanocode_platform::fill_random(&mut bytes)
                .map_err(|e| Throw::error(format!("no randomness: {e}")))?;
            Ok(Reply::Bytes(state.random_bytes(bytes)))
        }
        other => Err(Throw::error(format!("unknown host function {other}"))),
    }
}
