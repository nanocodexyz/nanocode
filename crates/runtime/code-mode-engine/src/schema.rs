use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TypeMask(u8);

impl Default for TypeMask {
    fn default() -> Self {
        Self(Self::ANY)
    }
}

impl TypeMask {
    pub(crate) const NULL: u8 = 1 << 0;
    pub(crate) const BOOL: u8 = 1 << 1;
    pub(crate) const INT: u8 = 1 << 2;
    pub(crate) const NUM: u8 = 1 << 3;
    pub(crate) const STR: u8 = 1 << 4;
    pub(crate) const ARR: u8 = 1 << 5;
    pub(crate) const OBJ: u8 = 1 << 6;
    pub(crate) const ANY: u8 = 0x7f;

    fn from_name(name: &str) -> u8 {
        match name {
            "null" => Self::NULL,
            "boolean" => Self::BOOL,
            "integer" => Self::INT,
            "number" => Self::NUM,
            "string" => Self::STR,
            "array" => Self::ARR,
            "object" => Self::OBJ,
            _ => Self::ANY,
        }
    }

    pub(crate) const fn is_any(self) -> bool {
        self.0 == Self::ANY
    }

    pub(crate) const fn allows(self, bit: u8) -> bool {
        (self.0 & bit) != 0
    }

    pub(crate) fn matches_value(self, value: &Value) -> bool {
        self.is_any()
            || match value {
                Value::Null => self.allows(Self::NULL),
                Value::Bool(_) => self.allows(Self::BOOL),
                Value::Number(n) => {
                    self.allows(Self::NUM) || (self.allows(Self::INT) && is_json_int(n))
                }
                Value::String(_) => self.allows(Self::STR),
                Value::Array(_) => self.allows(Self::ARR),
                Value::Object(_) => self.allows(Self::OBJ),
            }
    }

    #[cold]
    pub(crate) fn describe(self) -> String {
        let mut parts = Vec::new();
        for (bit, label) in [
            (Self::NULL, "null"),
            (Self::BOOL, "boolean"),
            (Self::NUM, "number"),
            (Self::STR, "string"),
            (Self::ARR, "array"),
            (Self::OBJ, "object"),
        ] {
            if self.allows(bit) {
                parts.push(label);
            } else if bit == Self::NUM && self.allows(Self::INT) {
                parts.push("integer");
            }
        }
        if parts.is_empty() {
            "any".into()
        } else {
            parts.join(" | ")
        }
    }
}

fn is_json_int(n: &serde_json::Number) -> bool {
    n.is_i64()
        || n.is_u64()
        || n.as_f64()
            .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
}

#[cold]
fn value_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if is_json_int(n) => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

struct ValidationErr(Vec<String>, String);

impl ValidationErr {
    #[cold]
    fn new(msg: impl Into<String>) -> Self {
        Self(Vec::new(), msg.into())
    }

    #[cold]
    fn with(mut self, seg: String) -> Self {
        self.0.push(seg);
        self
    }

    #[cold]
    fn into_string(self) -> String {
        if self.0.is_empty() {
            return self.1;
        }
        let joined: String = self.0.into_iter().rev().collect();
        format!(
            "{}: {}",
            joined.strip_prefix('.').unwrap_or(&joined),
            self.1
        )
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) enum AdditionalProps {
    #[default]
    Allow,
    Implicit,
    Deny,
    Schema(Box<CompiledSchema>),
}

pub(crate) enum PropRule<'a> {
    Schema(&'a CompiledSchema),
    HandRouting,
    Allow,
    Deny,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct CompiledSchema {
    pub(crate) types: TypeMask,
    pub(crate) properties: Box<[(Box<str>, CompiledSchema)]>,
    pub(crate) required: Box<[Box<str>]>,
    pub(crate) additional: AdditionalProps,
    pub(crate) items: Option<Box<CompiledSchema>>,
    pub(crate) prefix_items: Box<[CompiledSchema]>,
    pub(crate) enum_values: Option<Box<[Value]>>,
    pub(crate) const_value: Option<Value>,
    pub(crate) any_of: Box<[CompiledSchema]>,
    pub(crate) one_of: Box<[CompiledSchema]>,
    all_of: Box<[CompiledSchema]>,
    not: Option<Box<CompiledSchema>>,
    num_bounds: [Option<f64>; 4],
    len_bounds: [Option<usize>; 4],
    pub(crate) declares_hand: bool,
}

impl CompiledSchema {
    pub(crate) fn compile(root: &Value) -> Option<Self> {
        compile_node(root, root, &mut Vec::new(), 0).filter(|c| !c.is_unconstrained())
    }

    fn is_unconstrained(&self) -> bool {
        self.types.is_any()
            && self.properties.is_empty()
            && self.required.is_empty()
            && matches!(
                self.additional,
                AdditionalProps::Allow | AdditionalProps::Implicit
            )
            && self.items.is_none()
            && self.prefix_items.is_empty()
            && self.enum_values.is_none()
            && self.const_value.is_none()
            && self.any_of.is_empty()
            && self.one_of.is_empty()
            && self.all_of.is_empty()
            && self.not.is_none()
            && self.num_bounds == [None; 4]
            && self.len_bounds == [None; 4]
    }

    pub(crate) fn property_rule(&self, key: &str, is_root: bool) -> PropRule<'_> {
        let found = if self.properties.len() <= 8 {
            self.properties
                .iter()
                .find(|(k, _)| k.as_ref() == key)
                .map(|(_, v)| v)
        } else {
            self.properties
                .binary_search_by(|(k, _)| k.as_ref().cmp(key))
                .ok()
                .map(|i| &self.properties[i].1)
        };
        if let Some(prop) = found {
            PropRule::Schema(prop)
        } else if is_root && !self.declares_hand && key == "hand" {
            PropRule::HandRouting
        } else {
            match &self.additional {
                AdditionalProps::Allow | AdditionalProps::Implicit => PropRule::Allow,
                AdditionalProps::Deny => PropRule::Deny,
                AdditionalProps::Schema(sub) => PropRule::Schema(sub),
            }
        }
    }

    pub(crate) fn validate_root(&self, value: &Value) -> Result<(), String> {
        self.validate_at(value, true)
            .map_err(ValidationErr::into_string)
    }

    fn validate_at(&self, value: &Value, is_root: bool) -> Result<(), ValidationErr> {
        let fail = |msg: String| Err(ValidationErr::new(msg));
        if !self.types.matches_value(value) {
            return fail(format!(
                "expected {}, got {}",
                self.types.describe(),
                value_kind(value)
            ));
        }
        if let Some(exp) = &self.const_value
            && value != exp
        {
            return fail(format!("expected constant {exp}, got {value}"));
        }
        if let Some(allowed) = &self.enum_values
            && !allowed.iter().any(|v| v == value)
        {
            return fail(format!(
                "value {value} is not one of the allowed enum values"
            ));
        }
        match value {
            Value::Object(map) => {
                for req in &self.required {
                    if !map.contains_key(req.as_ref()) {
                        return fail(format!("missing required property '{req}'"));
                    }
                }
                for (k, v) in map {
                    match self.property_rule(k, is_root) {
                        PropRule::Schema(sub) if !sub.is_unconstrained() => {
                            sub.validate_at(v, false)
                                .map_err(|e| e.with(format!(".{k}")))?;
                        }
                        PropRule::HandRouting if !v.is_string() => {
                            return Err(ValidationErr::new("expected string for hand routing")
                                .with(format!(".{k}")));
                        }
                        PropRule::Deny => return fail(format!("unknown property '{k}'")),
                        _ => {}
                    }
                }
            }
            Value::Array(arr) => {
                let len = arr.len();
                if let Some(min) = self.len_bounds[2]
                    && len < min
                {
                    return fail(format!("expected at least {min} items, got {len}"));
                }
                if let Some(max) = self.len_bounds[3]
                    && len > max
                {
                    return fail(format!("expected at most {max} items, got {len}"));
                }
                for (i, item) in arr.iter().enumerate() {
                    if let Some(sub) = self.prefix_items.get(i).or(self.items.as_deref()) {
                        sub.validate_at(item, false)
                            .map_err(|e| e.with(format!("[{i}]")))?;
                    }
                }
            }
            Value::String(s) if self.len_bounds[0].is_some() || self.len_bounds[1].is_some() => {
                let len = s.chars().count();
                if let Some(min) = self.len_bounds[0]
                    && len < min
                {
                    return fail(format!("string length {len} is less than minLength {min}"));
                }
                if let Some(max) = self.len_bounds[1]
                    && len > max
                {
                    return fail(format!("string length {len} exceeds maxLength {max}"));
                }
            }
            Value::Number(n) if let Some(f) = n.as_f64() => {
                let msgs = [
                    "is less than minimum",
                    "exceeds maximum",
                    "must be greater than",
                    "must be less than",
                ];
                for (i, msg) in msgs.into_iter().enumerate() {
                    if let Some(b) = self.num_bounds[i]
                        && [f < b, f > b, f <= b, f >= b][i]
                    {
                        return fail(format!("{f} {msg} {b}"));
                    }
                }
            }
            _ => {}
        }
        for sub in &self.all_of {
            sub.validate_at(value, is_root)?;
        }
        let ok = |s: &Self| s.validate_at(value, is_root).is_ok();
        if !self.any_of.is_empty() && !self.any_of.iter().any(ok) {
            return fail("value did not match any allowed schema variant (anyOf)".into());
        }
        if !self.one_of.is_empty() {
            let m = self.one_of.iter().filter(|s| ok(s)).count();
            if m != 1 {
                return fail(format!(
                    "value matched {m} schema variants, expected exactly 1 (oneOf)"
                ));
            }
        }
        if self.not.as_deref().is_some_and(ok) {
            return fail("value matched disallowed schema (not)".into());
        }
        Ok(())
    }
}

fn compile_node(
    root: &Value,
    node: &Value,
    visited: &mut Vec<String>,
    depth: usize,
) -> Option<CompiledSchema> {
    let Value::Object(map) = node else {
        return None;
    };
    if depth > 32 {
        return None;
    }
    if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
        if visited.iter().any(|r| r == reference) {
            return None;
        }
        let target = reference.strip_prefix('#').and_then(|p| {
            if p.is_empty() {
                Some(root)
            } else {
                root.pointer(p)
            }
        });
        if let Some(target) = target {
            visited.push(reference.to_owned());
            let resolved = compile_node(root, target, visited, depth + 1);
            visited.pop();
            if map.len() == 1 {
                return resolved;
            }
            if let Some(ref_schema) = resolved {
                let mut rest = map.clone();
                rest.remove("$ref");
                let mut sibling = compile_object(root, &rest, visited, depth + 1);
                let mut all = vec![ref_schema];
                all.extend(sibling.all_of.into_vec());
                sibling.all_of = all.into_boxed_slice();
                return Some(sibling);
            }
        }
    }
    Some(compile_object(root, map, visited, depth))
}

fn compile_object(
    root: &Value,
    map: &Map<String, Value>,
    visited: &mut Vec<String>,
    depth: usize,
) -> CompiledSchema {
    let types = match map.get("type") {
        Some(Value::String(s)) => TypeMask(TypeMask::from_name(s)),
        Some(Value::Array(arr)) => {
            let m = arr
                .iter()
                .filter_map(Value::as_str)
                .fold(0u8, |a, s| a | TypeMask::from_name(s));
            TypeMask(if m == 0 { TypeMask::ANY } else { m })
        }
        _ => TypeMask::default(),
    };
    let mut properties: Vec<(Box<str>, CompiledSchema)> = Vec::new();
    let mut declares_hand = false;
    if let Some(Value::Object(props)) = map.get("properties") {
        for (k, v) in props {
            declares_hand |= k == "hand";
            properties.push((
                k.as_str().into(),
                compile_node(root, v, visited, depth + 1).unwrap_or_default(),
            ));
        }
        properties.sort_by(|a, b| a.0.cmp(&b.0));
    }
    let arr = |k: &str| map.get(k).and_then(Value::as_array);
    let mut required: Vec<Box<str>> = arr("required")
        .map(|a| a.iter().filter_map(Value::as_str).map(Into::into).collect())
        .unwrap_or_default();
    required.sort();
    let sub =
        |k: &str, v: &mut Vec<String>| map.get(k).and_then(|n| compile_node(root, n, v, depth + 1));
    let list = |k: &str, keep: bool, v: &mut Vec<String>| -> Box<[CompiledSchema]> {
        arr(k)
            .map(|a| {
                a.iter()
                    .filter_map(|n| {
                        compile_node(root, n, v, depth + 1)
                            .or_else(|| keep.then(CompiledSchema::default))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    let additional = match map.get("additionalProperties") {
        Some(Value::Bool(false)) => AdditionalProps::Deny,
        Some(Value::Bool(true)) => AdditionalProps::Allow,
        Some(Value::Object(_)) => sub("additionalProperties", visited)
            .filter(|s| !s.is_unconstrained())
            .map_or(AdditionalProps::Allow, |s| {
                AdditionalProps::Schema(Box::new(s))
            }),
        _ => AdditionalProps::Implicit,
    };
    CompiledSchema {
        types,
        properties: properties.into_boxed_slice(),
        required: required.into_boxed_slice(),
        additional,
        items: sub("items", visited)
            .filter(|s| !s.is_unconstrained())
            .map(Box::new),
        prefix_items: list("prefixItems", true, visited),
        enum_values: arr("enum").map(|a| a.clone().into_boxed_slice()),
        const_value: map.get("const").cloned(),
        any_of: list("anyOf", false, visited),
        one_of: list("oneOf", false, visited),
        all_of: list("allOf", false, visited),
        not: sub("not", visited).map(Box::new),
        num_bounds: ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"]
            .map(|k| map.get(k).and_then(Value::as_f64)),
        len_bounds: ["minLength", "maxLength", "minItems", "maxItems"]
            .map(|k| map.get(k).and_then(Value::as_u64).map(|v| v as usize)),
        declares_hand,
    }
}
