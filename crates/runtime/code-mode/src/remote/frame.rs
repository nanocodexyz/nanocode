use std::borrow::Cow;

use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor, value::MapAccessDeserializer},
};
use serde_json::Value;

use super::{RemoteCatalog, RemoteContext, RemoteFrame, RemoteOperation};

#[derive(Deserialize)]
struct Request {
    id: u64,
    operation: RemoteOperation,
    #[serde(default)]
    max_frame_bytes: Option<usize>,
    #[serde(default)]
    resumable: bool,
    #[serde(default)]
    extend_yield: bool,
}

#[derive(Deserialize)]
struct Reply {
    id: u64,
    result: Result<Option<Value>, String>,
}

#[derive(Deserialize)]
struct Update {
    id: u64,
    update: Value,
}

#[derive(Deserialize)]
struct Callback {
    id: u64,
    name: String,
    input: Value,
    freeform: bool,
    context: RemoteContext,
    #[serde(default)]
    hand: Option<String>,
}

#[derive(Deserialize)]
struct CallbackResult {
    id: u64,
    result: Result<Value, String>,
}

#[derive(Deserialize)]
struct Detached {
    session_id: String,
    origin_call_id: String,
    #[serde(default)]
    update: Option<Value>,
}

#[derive(Deserialize)]
struct Id {
    id: u64,
}

#[derive(Deserialize)]
struct Ids {
    ids: Vec<u64>,
}

#[derive(Deserialize)]
struct Pending {
    pending: Vec<u64>,
}

#[derive(Deserialize)]
struct Empty {}

const TYPES: &[&str] = &[
    "catalog",
    "request",
    "reply",
    "update",
    "callback",
    "callback_cancel",
    "detached_update",
    "detached_complete",
    "callback_result",
    "ack",
    "resume",
    "move",
];

fn body<'de, D: Deserializer<'de>>(tag: &str, body: D) -> Result<RemoteFrame, D::Error> {
    Ok(match tag {
        "catalog" => RemoteCatalog::deserialize(body)?.into(),
        "request" => {
            let r = Request::deserialize(body)?;
            RemoteFrame::Request {
                id: r.id,
                operation: r.operation,
                max_frame_bytes: r.max_frame_bytes,
                resumable: r.resumable,
                extend_yield: r.extend_yield,
            }
        }
        "reply" => {
            let r = Reply::deserialize(body)?;
            RemoteFrame::Reply {
                id: r.id,
                result: r.result,
            }
        }
        "update" => {
            let u = Update::deserialize(body)?;
            RemoteFrame::Update {
                id: u.id,
                update: u.update,
            }
        }
        "callback" => {
            let c = Callback::deserialize(body)?;
            RemoteFrame::Callback {
                id: c.id,
                name: c.name,
                input: c.input,
                freeform: c.freeform,
                context: c.context,
                hand: c.hand,
            }
        }
        "callback_cancel" => RemoteFrame::CallbackCancel {
            id: Id::deserialize(body)?.id,
        },
        "detached_update" => {
            let d = Detached::deserialize(body)?;
            RemoteFrame::DetachedUpdate {
                session_id: d.session_id,
                origin_call_id: d.origin_call_id,
                update: d.update.ok_or_else(|| de::Error::missing_field("update"))?,
            }
        }
        "detached_complete" => {
            let d = Detached::deserialize(body)?;
            RemoteFrame::DetachedComplete {
                session_id: d.session_id,
                origin_call_id: d.origin_call_id,
            }
        }
        "callback_result" => {
            let r = CallbackResult::deserialize(body)?;
            RemoteFrame::CallbackResult {
                id: r.id,
                result: r.result,
            }
        }
        "ack" => RemoteFrame::Ack {
            ids: Ids::deserialize(body)?.ids,
        },
        "resume" => RemoteFrame::Resume {
            pending: Pending::deserialize(body)?.pending,
        },
        "move" => {
            Empty::deserialize(body)?;
            RemoteFrame::Move
        }
        other => return Err(de::Error::unknown_variant(other, TYPES)),
    })
}

struct FrameVisitor;

impl<'de> Visitor<'de> for FrameVisitor {
    type Value = RemoteFrame;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a remote frame object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<RemoteFrame, A::Error> {
        let Some(key) = map.next_key::<Cow<'de, str>>()? else {
            return Err(de::Error::missing_field("type"));
        };
        if key == "type" {
            let tag = map.next_value::<Cow<'de, str>>()?;
            return body(&tag, MapAccessDeserializer::new(map));
        }
        let mut fields = serde_json::Map::new();
        fields.insert(key.into_owned(), map.next_value()?);
        while let Some((k, v)) = map.next_entry::<String, Value>()? {
            fields.insert(k, v);
        }
        let Some(Value::String(tag)) = fields.remove("type") else {
            return Err(de::Error::missing_field("type"));
        };
        reordered(&tag, fields).map_err(de::Error::custom)
    }
}

fn reordered(tag: &str, fields: serde_json::Map<String, Value>) -> Result<RemoteFrame, String> {
    let rest = serde_json::to_string(&Value::Object(fields)).map_err(|e| e.to_string())?;
    let tag = serde_json::to_string(tag).map_err(|e| e.to_string())?;
    let text = match rest.strip_prefix('{').filter(|r| *r != "}") {
        Some(rest) => format!(r#"{{"type":{tag},{rest}"#),
        None => format!(r#"{{"type":{tag}}}"#),
    };
    serde_json::from_str(&text).map_err(|error| {
        let message = error.to_string();
        let pos = format!(" at line {} column {}", error.line(), error.column());
        match message.strip_suffix(&pos) {
            Some(stripped) if error.line() != 0 => stripped.to_owned(),
            _ => message,
        }
    })
}

impl<'de> Deserialize<'de> for RemoteFrame {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(FrameVisitor)
    }
}
