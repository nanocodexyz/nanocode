use std::sync::{Arc, OnceLock};

use nanocode_types_core::responses::{JsonSchema, StaticSchema, compact_json, compact_json_length};
use serde_json::{Value, json};

pub const TOOL_DEFINITIONS: &str = include_str!("tools/upstream.json");

const LENGTH: usize = compact_json_length(TOOL_DEFINITIONS);
static COMPACT: [u8; LENGTH] = compact_json::<LENGTH>(TOOL_DEFINITIONS);

pub struct Tool {
    pub description: Arc<str>,
    pub name: &'static str,
    schema: StaticSchema,
}

impl Tool {
    #[must_use]
    pub const fn input_schema(&'static self) -> JsonSchema {
        JsonSchema::from_static(&self.schema)
    }
}

const fn string_end(json: &[u8], mut i: usize) -> usize {
    while json[i] != b'"' {
        i += if json[i] == b'\\' { 2 } else { 1 };
    }
    i + 1
}

const fn value_end(json: &[u8], mut i: usize) -> usize {
    match json[i] {
        b'"' => string_end(json, i + 1),
        b'{' | b'[' => {
            let mut depth = 0_usize;
            loop {
                match json[i] {
                    b'"' => {
                        i = string_end(json, i + 1);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' if depth == 1 => return i + 1,
                    b'}' | b']' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
        }
        _ => {
            while !matches!(json[i], b',' | b'}' | b']') {
                i += 1;
            }
            i
        }
    }
}

fn parse_tools(json: &'static [u8]) -> Vec<Tool> {
    assert_eq!(json[0], b'[');
    let (mut out, mut i) = (Vec::new(), 1);
    while json[i] != b']' {
        assert_eq!(json[i], b'{');
        i += 1;
        let (mut name, mut description, mut schema) = (None, None, None);
        while json[i] != b'}' {
            assert_eq!(json[i], b'"');
            let key_end = string_end(json, i + 1) - 1;
            let key = core::str::from_utf8(&json[i + 1..key_end]).expect("utf8");
            i = key_end + 2;
            let end = value_end(json, i);
            match key {
                "name" => name = Some(core::str::from_utf8(&json[i + 1..end - 1]).expect("utf8")),
                "description" => {
                    let s: String = serde_json::from_slice(&json[i..end]).expect("description");
                    description = Some(Arc::<str>::from(s));
                }
                "input_schema" => schema = Some(StaticSchema::new(&json[i..end])),
                _ => {}
            }
            i = end + usize::from(json[end] == b',');
        }
        out.push(Tool {
            description: description.expect("description"),
            name: name.expect("name"),
            schema: schema.expect("input_schema"),
        });
        i += 1 + usize::from(json[i + 1] == b',');
    }
    assert_eq!(i + 1, json.len());
    out
}

pub fn tools() -> &'static [Tool] {
    static TOOLS: OnceLock<Vec<Tool>> = OnceLock::new();
    TOOLS.get_or_init(|| parse_tools(&COMPACT))
}

pub fn tool(name: &str) -> &'static Tool {
    tools()
        .iter()
        .find(|t| t.name == name)
        .expect("verified upstream Claude tool name")
}

pub fn tool_value(name: &str) -> Value {
    let t = tool(name);
    json!({"name": t.name, "description": &*t.description, "input_schema": t.input_schema().as_value()})
}
