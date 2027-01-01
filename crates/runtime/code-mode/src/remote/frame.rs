use std::borrow::Cow;

use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor, value::MapAccessDeserializer},
};
use serde_json::Value;

use super::{RemoteCatalog, RemoteContext, RemoteFrame, RemoteOperation};

#[derive(Deserialize)]
struct Detached {
    session_id: String,
    origin_call_id: String,
    #[serde(default)]
    update: Option<Value>,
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
    macro_rules! decode {
        ($name:ident => $variant:ident { $($(# $attr:tt)* $field:ident: $ty:ty),+ $(,)? }) => {{
            #[derive(Deserialize)]
            struct $name {
                $($(# $attr)* $field: $ty,)+
            }
            let $name { $($field,)+ } = $name::deserialize(body)?;
            RemoteFrame::$variant { $($field,)+ }
        }};
    }

    Ok(match tag {
        "catalog" => RemoteCatalog::deserialize(body)?.into(),
        "request" => decode!(Request => Request {
            id: u64,
            operation: RemoteOperation,
            #[serde(default)]
            max_frame_bytes: Option<usize>,
            #[serde(default)]
            resumable: bool,
            #[serde(default)]
            extend_yield: bool,
        }),
        "reply" => decode!(Reply => Reply {
            id: u64,
            result: Result<Option<Value>, String>,
        }),
        "update" => decode!(Update => Update { id: u64, update: Value }),
        "callback" => decode!(Callback => Callback {
            id: u64,
            name: String,
            input: Value,
            freeform: bool,
            context: RemoteContext,
            #[serde(default)]
            hand: Option<String>,
        }),
        "callback_cancel" => decode!(Id => CallbackCancel { id: u64 }),
        "detached_update" | "detached_complete" => {
            let Detached {
                session_id,
                origin_call_id,
                update,
            } = Detached::deserialize(body)?;
            if tag == "detached_update" {
                RemoteFrame::DetachedUpdate {
                    session_id,
                    origin_call_id,
                    update: update.ok_or_else(|| de::Error::missing_field("update"))?,
                }
            } else {
                RemoteFrame::DetachedComplete {
                    session_id,
                    origin_call_id,
                }
            }
        }
        "callback_result" => decode!(CallbackResult => CallbackResult {
            id: u64,
            result: Result<Value, String>,
        }),
        "ack" => decode!(Ids => Ack { ids: Vec<u64> }),
        "resume" => decode!(Pending => Resume { pending: Vec<u64> }),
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
