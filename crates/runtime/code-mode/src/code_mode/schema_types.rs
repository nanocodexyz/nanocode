use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::normalize_identifier;

const MAX_LOCAL_REF_EXPANSIONS_PER_PATH: usize = 2;
const MAX_TOTAL_LOCAL_REF_EXPANSIONS: usize = 32;
const MAX_RENDERED_SCHEMA_BYTES: usize = 16_000;
const MAX_RENDER_WORK_BYTES: usize = MAX_RENDERED_SCHEMA_BYTES * 4;

pub fn render_json_schema_to_typescript(schema: &Value) -> String {
    let rendered = Renderer::new(schema).render(schema);
    if rendered.len() > MAX_RENDERED_SCHEMA_BYTES {
        "unknown".into()
    } else {
        rendered
    }
}

struct Renderer<'a> {
    root: &'a Value,
    nested_depth: usize,
    active_refs: BTreeMap<String, usize>,
    remaining_refs: usize,
    remaining_work: usize,
    exhausted: bool,
}

impl<'a> Renderer<'a> {
    const fn new(root: &'a Value) -> Self {
        Self {
            root,
            nested_depth: 0,
            active_refs: BTreeMap::new(),
            remaining_refs: MAX_TOTAL_LOCAL_REF_EXPANSIONS,
            remaining_work: MAX_RENDER_WORK_BYTES,
            exhausted: false,
        }
    }

    fn consume(&mut self, bytes: usize) -> bool {
        if bytes > self.remaining_work {
            self.exhausted = true;
            false
        } else {
            self.remaining_work -= bytes;
            true
        }
    }

    fn push_line(&mut self, lines: &mut Vec<String>, line: String) -> bool {
        self.consume(line.len()).then(|| lines.push(line)).is_some()
    }

    fn join_items<T>(
        &mut self,
        items: impl IntoIterator<Item = T>,
        sep: &str,
        mut f: impl FnMut(&mut Self, T) -> Option<String>,
    ) -> Option<String> {
        let mut out = Vec::new();
        for item in items {
            if self.exhausted {
                return Some("unknown".into());
            }
            let part = f(self, item)?;
            if self.exhausted {
                return Some("unknown".into());
            }
            out.push(part);
        }
        (!out.is_empty()).then(|| out.join(sep))
    }

    fn render(&mut self, schema: &Value) -> String {
        if self.exhausted {
            return "unknown".into();
        }
        let enters = !std::ptr::eq(schema, self.root)
            && schema.as_object().is_some_and(|m| m.contains_key("$id"));
        if enters {
            self.nested_depth += 1;
        }
        let rendered = match schema {
            Value::Bool(false) => "never".into(),
            Value::Object(map) => self.render_map(map),
            _ => "unknown".into(),
        };
        if enters {
            self.nested_depth -= 1;
        }
        if self.consume(rendered.len()) {
            rendered
        } else {
            "unknown".into()
        }
    }

    fn render_map(&mut self, map: &Map<String, Value>) -> String {
        if self.exhausted {
            return "unknown".into();
        }
        if map.contains_key("$ref") {
            return self.render_ref(map);
        }
        if let Some(value) = map.get("const") {
            return self.render_literal(value);
        }
        if let Some(values) = map.get("enum").and_then(Value::as_array)
            && let Some(joined) = self.join_items(values, " | ", |this, value| {
                let lit = this.render_literal(value);
                if this.exhausted || !this.consume(lit.len()) {
                    Some("unknown".into())
                } else {
                    Some(lit)
                }
            })
        {
            return joined;
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(variants) = map.get(key).and_then(Value::as_array)
                && let Some(joined) =
                    self.join_items(variants, " | ", |this, v| Some(this.render(v)))
            {
                return joined;
            }
        }
        if let Some(variants) = map.get("allOf").and_then(Value::as_array)
            && let Some(joined) = self.join_items(variants, " & ", |this, v| {
                let s = this.render(v);
                Some(if s.contains(" | ") {
                    format!("({s})")
                } else {
                    s
                })
            })
        {
            return joined;
        }
        if let Some(schema_type) = map.get("type") {
            if let Some(types) = schema_type.as_array()
                && let Some(joined) =
                    self.join_items(types.iter().filter_map(Value::as_str), " | ", |this, ty| {
                        Some(this.render_type_keyword(map, ty))
                    })
            {
                return joined;
            }
            if let Some(ty) = schema_type.as_str() {
                return self.render_type_keyword(map, ty);
            }
        }
        if ["properties", "additionalProperties", "required"]
            .iter()
            .any(|k| map.contains_key(*k))
        {
            return self.render_object(map);
        }
        if map.contains_key("items") || map.contains_key("prefixItems") {
            return self.render_array(map);
        }
        "unknown".into()
    }

    fn render_ref(&mut self, map: &Map<String, Value>) -> String {
        let referenced = if self.nested_depth > 0 {
            None
        } else {
            map.get("$ref")
                .and_then(Value::as_str)
                .and_then(local_json_pointer)
                .and_then(|pointer| {
                    let active = self.active_refs.get(&pointer).copied().unwrap_or(0);
                    if active >= MAX_LOCAL_REF_EXPANSIONS_PER_PATH || self.remaining_refs == 0 {
                        return Some("unknown".into());
                    }
                    let target = if pointer.is_empty() {
                        Some(self.root)
                    } else {
                        self.root.pointer(&pointer)
                    }?;
                    self.remaining_refs -= 1;
                    self.active_refs.insert(pointer.clone(), active + 1);
                    let rendered = self.render(target);
                    if active == 0 {
                        self.active_refs.remove(&pointer);
                    } else {
                        self.active_refs.insert(pointer, active);
                    }
                    Some(rendered)
                })
        }
        .unwrap_or_else(|| "unknown".into());
        if self.exhausted {
            return "unknown".into();
        }
        let siblings: Map<String, Value> = map
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "$ref" | "$defs" | "definitions"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !SCHEMA_KEYWORDS.iter().any(|k| siblings.contains_key(*k)) {
            return referenced;
        }
        let sibling = self.render_map(&siblings);
        match (referenced.as_str(), sibling.as_str()) {
            ("unknown", _) => sibling,
            (_, "unknown") => referenced,
            _ => format!("({referenced}) & ({sibling})"),
        }
    }

    fn render_type_keyword(&mut self, map: &Map<String, Value>, schema_type: &str) -> String {
        match schema_type {
            "string" | "boolean" | "null" => schema_type.into(),
            "number" | "integer" => "number".into(),
            "array" => self.render_array(map),
            "object" => self.render_object(map),
            _ => "unknown".into(),
        }
    }

    fn render_array(&mut self, map: &Map<String, Value>) -> String {
        if let Some(items) = map.get("items") {
            let item = self.render(items);
            return if self.exhausted {
                "unknown".into()
            } else {
                format!("Array<{item}>")
            };
        }
        if let Some(items) = map.get("prefixItems").and_then(Value::as_array)
            && let Some(joined) = self.join_items(items, ", ", |this, item| Some(this.render(item)))
        {
            return if self.exhausted {
                "unknown".into()
            } else {
                format!("[{joined}]")
            };
        }
        "unknown[]".into()
    }

    fn render_object(&mut self, map: &Map<String, Value>) -> String {
        let required: Vec<&str> = map
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let empty = Map::new();
        let props = map
            .get("properties")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let mut sorted: Vec<_> = props.iter().collect();
        sorted.sort_unstable_by_key(|(name, _)| *name);
        let multiline = sorted.iter().any(|(_, v)| {
            v.get("description")
                .and_then(Value::as_str)
                .is_some_and(|d| !d.is_empty())
        });
        let indent = if multiline { "  " } else { "" };
        let mut lines = Vec::new();
        if multiline && !self.push_line(&mut lines, "{".into()) {
            return "unknown".into();
        }
        for (name, value) in sorted {
            if multiline && let Some(desc) = value.get("description").and_then(Value::as_str) {
                for line in desc.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    if line.len().saturating_add(5) > self.remaining_work
                        || !self.push_line(&mut lines, format!("  // {line}"))
                    {
                        return "unknown".into();
                    }
                }
            }
            if name.len() > self.remaining_work {
                self.exhausted = true;
                return "unknown".into();
            }
            let opt = if required.contains(&name.as_str()) {
                ""
            } else {
                "?"
            };
            let prop_name = if !name.is_empty() && normalize_identifier(name) == *name {
                name.clone()
            } else {
                serde_json::to_string(name)
                    .unwrap_or_else(|_| format!("\"{}\"", name.replace('"', "\\\"")))
            };
            let prop_ty = self.render(value);
            if self.exhausted
                || !self.push_line(&mut lines, format!("{indent}{prop_name}{opt}: {prop_ty};"))
            {
                return "unknown".into();
            }
        }
        let extra = match map.get("additionalProperties") {
            Some(Value::Bool(true)) => Some("unknown".into()),
            Some(Value::Bool(false)) => None,
            Some(v) => Some(self.render(v)),
            None if props.is_empty() => Some("unknown".into()),
            None => None,
        };
        if let Some(ty) = extra
            && !self.push_line(&mut lines, format!("{indent}[key: string]: {ty};"))
        {
            return "unknown".into();
        }
        if multiline {
            if !self.push_line(&mut lines, "}".into()) {
                return "unknown".into();
            }
            lines.join("\n")
        } else if lines.is_empty() {
            "{}".into()
        } else {
            format!("{{ {} }}", lines.join(" "))
        }
    }

    fn render_literal(&mut self, value: &Value) -> String {
        if literal_upper_bound(value) > self.remaining_work {
            self.exhausted = true;
            "unknown".into()
        } else {
            serde_json::to_string(value).unwrap_or_else(|_| "unknown".into())
        }
    }
}

const SCHEMA_KEYWORDS: &[&str] = &[
    "const",
    "enum",
    "anyOf",
    "oneOf",
    "allOf",
    "type",
    "properties",
    "additionalProperties",
    "required",
    "items",
    "prefixItems",
];

fn local_json_pointer(reference: &str) -> Option<String> {
    let bytes = reference.strip_prefix('#')?.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = (*bytes.get(i + 1)? as char).to_digit(16)? as u8;
            let lo = (*bytes.get(i + 2)? as char).to_digit(16)? as u8;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let pointer = String::from_utf8(out).ok()?;
    (pointer.is_empty() || pointer.starts_with('/')).then_some(pointer)
}

fn literal_upper_bound(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => s.len().saturating_mul(6).saturating_add(2),
        Value::Array(items) => items.iter().fold(2, |n, v| {
            n.saturating_add(1).saturating_add(literal_upper_bound(v))
        }),
        Value::Object(map) => map.iter().fold(2, |n, (k, v)| {
            n.saturating_add(4)
                .saturating_add(k.len().saturating_mul(6))
                .saturating_add(literal_upper_bound(v))
        }),
    }
}
