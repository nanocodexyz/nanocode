use std::{
    borrow::Cow,
    cmp::Ordering,
    marker::PhantomData,
    ops::Range,
    sync::{Arc, OnceLock},
};

use nanocode_digest::Sha256;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::RawValue};

use crate::{ClaudeError, ContentBlock, Message, MessagesRequest, Role, WireMessage};

pub const CLAUDE_CODE_VERSION: &str = "2.1.341";
pub const CLAUDE_CODE_SDK_VERSION: &str = "0.128.0";
pub const IDENTITY: &str = "You are a Claude agent, built on Anthropic's Claude Agent SDK.";
const LEGACY_IDENTITY: &str = "You are Claude Code, Anthropic's official CLI for Claude.";
const BILLING: &str = "x-anthropic-billing-header:";
const PLACEHOLDER: &[u8] = b"cch=00000";
const MARKER: &[u8] = b"\"system\":[{\"type\":\"text\",\"text\":\"x-anthropic-billing-header:";

fn is_legacy_user_id(value: &str) -> bool {
    let Some((device, rest)) = value
        .strip_prefix("user_")
        .and_then(|v| v.split_once("_account_"))
    else {
        return false;
    };
    let Some((account, session)) = rest.split_once("_session_") else {
        return false;
    };
    let lc_uuid = |s: &str| {
        s.len() == nanocode_platform::Uuid::HYPHENATED_BYTES
            && !s.bytes().any(|b| b.is_ascii_uppercase())
            && nanocode_platform::Uuid::parse_str(s).is_ok()
    };
    device.len() == 64
        && device.bytes().all(|b| b.is_ascii_hexdigit())
        && lc_uuid(account)
        && lc_uuid(session)
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubscriptionIdentity {
    pub install_id: Option<String>,
    pub account_uuid: Option<String>,
    pub user_id: Option<String>,
    pub platform: Option<String>,
    pub arch: Option<String>,
    pub version: Option<String>,
}
impl SubscriptionIdentity {
    pub fn validate(&self) -> Result<(), ClaudeError> {
        let fields = [
            &self.install_id,
            &self.account_uuid,
            &self.user_id,
            &self.platform,
            &self.arch,
            &self.version,
        ];
        if fields
            .into_iter()
            .flatten()
            .any(|v| v.is_empty() || v.len() > 8192 || v.chars().any(char::is_control))
        {
            return Err(ClaudeError::Protocol(
                "invalid subscription wire identity".into(),
            ));
        }
        Ok(())
    }
    pub fn version(&self) -> &str {
        self.version.as_deref().unwrap_or(CLAUDE_CODE_VERSION)
    }
    pub fn os(&self) -> String {
        let default = if cfg!(target_os = "macos") {
            "darwin"
        } else if cfg!(target_os = "windows") {
            "win32"
        } else {
            "linux"
        };
        match self
            .platform
            .as_deref()
            .unwrap_or(default)
            .to_lowercase()
            .as_str()
        {
            "darwin" => "MacOS".into(),
            "windows" | "win32" => "Windows".into(),
            "linux" => "Linux".into(),
            "freebsd" => "FreeBSD".into(),
            other => format!("Other::{other}"),
        }
    }
    pub fn arch(&self) -> String {
        let default = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else if cfg!(target_arch = "x86") {
            "ia32"
        } else {
            "x64"
        };
        match self
            .arch
            .as_deref()
            .unwrap_or(default)
            .to_lowercase()
            .as_str()
        {
            "amd64" | "x64" => "x64".into(),
            "arm64" | "aarch64" => "arm64".into(),
            "386" | "x86" | "ia32" => "x86".into(),
            other => format!("other::{other}"),
        }
    }
    pub fn metadata(&self, session: &str) -> Result<Value, ClaudeError> {
        if let Some(user) = &self.user_id {
            let json_id = user.starts_with('{')
                && serde_json::from_str::<Value>(user).ok().is_some_and(|v| {
                    v.get("session_id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty())
                });
            if json_id || is_legacy_user_id(user) {
                return Ok(json!({ "user_id": user }));
            }
        }
        #[derive(Serialize)]
        struct User<'a> {
            device_id: String,
            session_id: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            account_uuid: Option<&'a str>,
        }
        let user = User {
            device_id: self.device_id(session),
            session_id: session,
            account_uuid: self.account_uuid.as_deref(),
        };
        Ok(json!({ "user_id": serde_json::to_string(&user)? }))
    }
    pub(crate) fn api_metadata(&self, session: &str) -> Result<Value, ClaudeError> {
        Ok(json!({ "user_id": self.api_user_id(session)? }))
    }
    pub fn api_user_id(&self, session: &str) -> Result<String, ClaudeError> {
        #[derive(Serialize)]
        struct User<'a> {
            device_id: String,
            account_uuid: &'a str,
            session_id: &'a str,
        }
        Ok(serde_json::to_string(&User {
            device_id: self.device_id(session),
            account_uuid: self.account_uuid.as_deref().unwrap_or_default(),
            session_id: session,
        })?)
    }
    pub fn session_digest(&self) -> Option<SessionDigest> {
        self.install_id.is_none().then(|| self.device_digest())
    }
    fn device_digest(&self) -> SessionDigest {
        self.account_uuid.as_ref().map_or_else(
            || SessionDigest {
                prefix: "omp-claude-device-id-v1:".into(),
                suffix: String::new(),
            },
            |acc| SessionDigest {
                prefix: "omp-claude-device-id-v2\0".into(),
                suffix: format!("\0{acc}"),
            },
        )
    }
    fn device_id(&self, session: &str) -> String {
        let install = self.install_id.as_deref().unwrap_or(session);
        let d = self.device_digest();
        hex_digest(format!("{}{install}{}", d.prefix, d.suffix).as_bytes())
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SessionDigest {
    pub prefix: String,
    pub suffix: String,
}
pub(crate) fn hex_digest(input: &[u8]) -> String {
    hex_sha256(std::iter::once(input))
}
pub(crate) fn hex_sha256<'a>(input: impl IntoIterator<Item = impl AsRef<[u8]> + 'a>) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut engine = Sha256::new();
    input
        .into_iter()
        .for_each(|piece| engine.update(piece.as_ref()));
    let digest = engine.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        hex.push(char::from(HEX[usize::from(b >> 4)]));
        hex.push(char::from(HEX[usize::from(b & 0xf)]));
    }
    hex
}
pub fn prefix(name: &str) -> String {
    name.into()
}
pub const fn strip(_: &mut String) {}

fn block_text(block: &Value) -> Option<&str> {
    block.get("text").and_then(Value::as_str)
}
fn is_billing(block: &Value) -> bool {
    block_text(block).is_some_and(|t| t.starts_with(BILLING))
}
fn is_identity(block: &Value) -> bool {
    matches!(block_text(block), Some(IDENTITY | LEGACY_IDENTITY))
}
fn fingerprint<M: WireMessage>(messages: &[M], version: &str) -> String {
    let first = messages
        .iter()
        .map(WireMessage::message)
        .find(|m| m.role == Role::User);
    let text = first
        .as_deref()
        .and_then(|m| {
            m.content.iter().find_map(|b| match b {
                ContentBlock::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
        })
        .unwrap_or("");
    let units: Vec<u16> = text.encode_utf16().collect();
    let selected = [4, 7, 20].map(|i| units.get(i).copied().unwrap_or(u16::from(b'0')));
    hex_digest(
        format!(
            "59cf53e54c78{}{version}",
            String::from_utf16_lossy(&selected)
        )
        .as_bytes(),
    )[..3]
        .into()
}
pub(crate) fn added_breakpoints(system: Option<&Value>) -> usize {
    let blocks = match system {
        Some(Value::Array(b)) => b.as_slice(),
        _ => &[],
    };
    let replaced = if blocks.first().is_some_and(is_billing) {
        blocks.get(1).filter(|b| is_identity(b))
    } else {
        blocks.first().filter(|b| is_identity(b))
    };
    if replaced.is_none() && blocks.iter().any(is_billing) {
        return 0;
    }
    usize::from(replaced.is_none_or(|b| b.get("cache_control").is_none()))
}
pub fn prepare(request: &mut MessagesRequest, identity: &SubscriptionIdentity) {
    let messages = std::mem::take(&mut request.messages);
    prepare_with(request, &messages, identity);
    request.messages = messages;
}
fn prepare_with<M: WireMessage>(
    request: &mut MessagesRequest,
    messages: &[M],
    identity: &SubscriptionIdentity,
) {
    let mut existing = match request.system.take().map(Arc::unwrap_or_clone) {
        Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
        Some(Value::Array(v)) => v,
        Some(v) => vec![v],
        None => vec![],
    };
    if existing.first().is_some_and(is_billing) && existing.get(1).is_some_and(is_identity) {
        existing.drain(..2);
    } else if existing.iter().any(is_billing) {
        request.system = Some(Arc::new(Value::Array(existing)));
        return;
    }
    if existing.first().is_some_and(is_identity) {
        existing.remove(0);
    }
    existing.retain(|v| block_text(v) != Some(""));
    let billing = format!(
        "{BILLING} cc_version={}.{}; cc_entrypoint=cli; cch=00000;",
        identity.version(),
        fingerprint(messages, identity.version())
    );
    let control = request.cache_control.as_ref().map_or_else(
        || {
            if existing.iter().any(|v| {
                v.get("cache_control")
                    .and_then(|c| c.get("ttl"))
                    .and_then(Value::as_str)
                    == Some("1h")
            }) {
                json!({ "type": "ephemeral", "ttl": "1h" })
            } else {
                json!({ "type": "ephemeral" })
            }
        },
        |c| serde_json::to_value(c).expect("cache policy serializes"),
    );
    let mut blocks = vec![
        json!({ "type": "text", "text": billing }),
        json!({ "type": "text", "text": IDENTITY, "cache_control": control }),
    ];
    blocks.extend(existing);
    request.system = Some(Arc::new(Value::Array(blocks)));
}
fn stringify(value: &Value, out: &mut Vec<u8>) -> Result<(), ClaudeError> {
    match value {
        Value::Array(a) => {
            out.push(b'[');
            for (i, v) in a.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                stringify(v, out)?;
            }
            out.push(b']');
        }
        Value::Object(map) => stringify_object(map, out, |_, v, out| stringify(v, out))?,
        _ => serde_json::to_writer(&mut *out, value)?,
    }
    Ok(())
}
fn stringify_object(
    map: &serde_json::Map<String, Value>,
    out: &mut Vec<u8>,
    mut field: impl FnMut(&str, &Value, &mut Vec<u8>) -> Result<(), ClaudeError>,
) -> Result<(), ClaudeError> {
    out.push(b'{');
    let mut first = true;
    for key in ["type", "text"]
        .into_iter()
        .filter(|k| map.contains_key(*k))
        .chain(
            map.keys()
                .map(String::as_str)
                .filter(|k| !matches!(*k, "type" | "text")),
        )
    {
        if !first {
            out.push(b',');
        }
        first = false;
        serde_json::to_writer(&mut *out, key)?;
        out.push(b':');
        field(key, &map[key], out)?;
    }
    out.push(b'}');
    Ok(())
}
fn sorted_maps() -> bool {
    static SORTED: OnceLock<bool> = OnceLock::new();
    *SORTED.get_or_init(|| {
        let mut map = serde_json::Map::new();
        map.insert("b".to_owned(), Value::Null);
        map.insert("a".to_owned(), Value::Null);
        map.keys().next().is_some_and(|k| k == "a")
    })
}
struct RawEntries<'a>(Vec<(Cow<'a, str>, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for RawEntries<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<'a>(PhantomData<&'a ()>);
        impl<'de: 'a, 'a> serde::de::Visitor<'de> for V<'a> {
            type Value = RawEntries<'a>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                mut map: M,
            ) -> Result<Self::Value, M::Error> {
                let mut entries: Vec<(Cow<'a, str>, &'a RawValue)> = Vec::new();
                while let Some((k, v)) = map.next_entry::<Cow<'de, str>, &'de RawValue>()? {
                    match entries.iter_mut().find(|(seen, _)| *seen == k) {
                        Some(e) => e.1 = v,
                        None => entries.push((k, v)),
                    }
                }
                Ok(RawEntries(entries))
            }
        }
        d.deserialize_map(V(PhantomData))
    }
}
fn entry_rank(key: &str) -> u8 {
    match key {
        "type" => 0,
        "text" => 1,
        _ => 2,
    }
}
fn restringify(raw: &str, out: &mut Vec<u8>) -> Result<(), ClaudeError> {
    match raw.as_bytes().first() {
        Some(b'[') => {
            let items: Vec<&RawValue> = serde_json::from_str(raw)?;
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                restringify(item.get(), out)?;
            }
            out.push(b']');
        }
        Some(b'{') => {
            let RawEntries(mut entries) = serde_json::from_str(raw)?;
            let sorted = sorted_maps();
            nanocode_sync::sort::sort_by(&mut entries, |l, r| {
                let ord = entry_rank(&l.0).cmp(&entry_rank(&r.0));
                if ord == Ordering::Equal && sorted {
                    l.0.cmp(&r.0)
                } else {
                    ord
                }
            });
            out.push(b'{');
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k.as_ref())?;
                out.push(b':');
                restringify(v.get(), out)?;
            }
            out.push(b'}');
        }
        _ => out.extend_from_slice(raw.as_bytes()),
    }
    Ok(())
}
#[doc(hidden)]
pub fn encode_record(record: &str) -> Result<String, ClaudeError> {
    let mut bytes = Vec::with_capacity(record.len());
    restringify(record, &mut bytes)?;
    String::from_utf8(bytes)
        .map_err(|_| ClaudeError::Protocol("invalid subscription wire bytes".into()))
}
pub(crate) fn encode_message(message: &Message) -> Result<String, ClaudeError> {
    encode_record(&serde_json::to_string(message)?)
}
pub fn body(
    request: &MessagesRequest,
    streaming: bool,
    identity: &SubscriptionIdentity,
    session: &str,
    explicit_cache_tail: bool,
) -> Result<String, ClaudeError> {
    wire(
        request,
        &request.messages,
        streaming,
        identity,
        session,
        explicit_cache_tail,
    )
    .map(|(body, _)| body)
}
pub(crate) fn wire<M: WireMessage>(
    head: &MessagesRequest,
    messages: &[M],
    streaming: bool,
    identity: &SubscriptionIdentity,
    session: &str,
    explicit_cache_tail: bool,
) -> Result<(String, Range<usize>), ClaudeError> {
    identity.validate()?;
    let mut prepared = head.head();
    prepare_with(&mut prepared, messages, identity);
    crate::validate_cache_layout(
        &prepared.tools,
        prepared.system.as_deref(),
        crate::MessageLayout::of(messages),
        prepared.cache_control.as_ref(),
    )?;
    let mut patched = None;
    if explicit_cache_tail && let Some(control) = prepared.cache_control.take() {
        let marker = serde_json::to_value(&control)?;
        match crate::cache_tail(messages) {
            Some((idx, blk)) => {
                let mut msg = messages[idx].message().clone();
                msg.content[blk]
                    .extra_mut()
                    .entry("cache_control".to_owned())
                    .or_insert(marker);
                patched = Some((idx, msg));
            }
            None => crate::mark_system_tail(prepared.system.as_mut().map(Arc::make_mut), marker),
        }
    }
    let encoded = messages
        .iter()
        .enumerate()
        .map(|(i, m)| match &patched {
            Some((at, p)) if *at == i => encode_message(p).map(crate::Encoded::Owned),
            _ => m.encoded(true, &encode_message),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut value = serde_json::to_value(&prepared)?;
    value["stream"] = json!(streaming);
    value["metadata"] = identity.metadata(session)?;
    if value.get("tools").is_none() {
        value["tools"] = json!([]);
    }
    let Value::Object(map) = &value else {
        return Err(ClaudeError::Protocol(
            "subscription wire request is not an object".into(),
        ));
    };
    let mut head = Vec::with_capacity(4096);
    let mut at = None;
    stringify_object(map, &mut head, |k, v, out| {
        if k == "messages" {
            at = Some(out.len());
            Ok(())
        } else {
            stringify(v, out)
        }
    })?;
    drop(value);
    let at = at
        .ok_or_else(|| ClaudeError::Protocol("subscription wire request has no messages".into()))?;
    let mut bytes =
        Vec::with_capacity(head.len() + 2 + encoded.iter().map(|m| m.len() + 1).sum::<usize>());
    bytes.extend_from_slice(&head[..at]);
    bytes.push(b'[');
    let messages_start = bytes.len();
    for (i, m) in encoded.iter().enumerate() {
        if i > 0 {
            bytes.push(b',');
        }
        bytes.extend_from_slice(m.as_bytes());
    }
    let messages_at = messages_start..bytes.len();
    bytes.push(b']');
    bytes.extend_from_slice(&head[at..]);
    if let Some(marker) = memchr::memmem::find(&bytes, MARKER) {
        let start = marker + MARKER.len();
        let window = &bytes[start..bytes.len().min(start + 150 + PLACEHOLDER.len())];
        if let Some(offset) = memchr::memmem::find(window, PLACEHOLDER) {
            let checksum = format!(
                "{:05x}",
                nanocode_digest::xxh64(&bytes, 0x4d65_9218_e32a_3268) & 0xfffff
            );
            bytes[start + offset + 4..start + offset + 9].copy_from_slice(checksum.as_bytes());
        }
    }
    String::from_utf8(bytes)
        .map(|body| (body, messages_at))
        .map_err(|_| ClaudeError::Protocol("invalid subscription wire bytes".into()))
}
