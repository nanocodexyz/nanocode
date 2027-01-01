use crate::sim;
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor},
};
use std::{borrow::Cow, collections::BTreeMap, fmt};

pub const MAX_TEXT_BYTES: usize = 65_536;
pub const MAX_PAYLOAD_BYTES: usize = 65_536;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeMeta {
    pub tenant: String,
    pub kind: String,
    pub excluded: bool,
}

impl ScopeMeta {
    #[must_use]
    pub fn excluded(tenant: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            tenant: tenant.into(),
            kind: kind.into(),
            excluded: true,
        }
    }

    #[must_use]
    pub fn included(tenant: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            tenant: tenant.into(),
            kind: kind.into(),
            excluded: false,
        }
    }
}

pub trait ScopeClassifier: Send + Sync {
    fn classify(&self, scope: &str) -> ScopeMeta;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultClassifier;

impl ScopeClassifier for DefaultClassifier {
    fn classify(&self, _scope: &str) -> ScopeMeta {
        ScopeMeta::default()
    }
}

#[derive(Clone, Debug, Default)]
pub struct PrefixClassifier {
    rules: Vec<(String, ScopeMeta)>,
    default_meta: ScopeMeta,
}

impl PrefixClassifier {
    #[must_use]
    pub const fn new(default_meta: ScopeMeta) -> Self {
        Self {
            rules: Vec::new(),
            default_meta,
        }
    }

    #[must_use]
    pub fn rule(mut self, prefix: impl Into<String>, meta: ScopeMeta) -> Self {
        self.rules.push((prefix.into(), meta));
        self
    }

    #[must_use]
    pub fn exclude_prefix(self, prefix: impl Into<String>, kind: impl Into<String>) -> Self {
        let tenant = self.default_meta.tenant.clone();
        self.rule(prefix, ScopeMeta::excluded(tenant, kind))
    }
}

impl ScopeClassifier for PrefixClassifier {
    fn classify(&self, scope: &str) -> ScopeMeta {
        self.rules
            .iter()
            .find(|(prefix, _)| scope.starts_with(prefix.as_str()))
            .map_or_else(|| self.default_meta.clone(), |(_, meta)| meta.clone())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeRow {
    pub scope: String,
    pub tenant: String,
    pub kind: String,
    pub excluded: bool,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDelta {
    pub scope: String,
    #[serde(default)]
    pub tenant: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub excluded: bool,
    pub parent_scope: Option<String>,
    pub title: String,
    pub harness: String,
    pub model: String,
    pub turn_count: i64,
    pub event_count: i64,
    pub first_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnDelta {
    pub scope: String,
    pub turn_id: String,
    #[serde(default)]
    pub tenant: String,
    #[serde(default)]
    pub scope_kind: String,
    #[serde(default)]
    pub excluded: bool,
    pub seq: i64,
    pub status: String,
    pub outcome: String,
    pub actor: String,
    pub prompt: String,
    pub response: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventRow {
    pub scope: String,
    pub seq: i64,
    pub ordinal: i32,
    #[serde(default)]
    pub tenant: String,
    #[serde(default)]
    pub scope_kind: String,
    #[serde(default)]
    pub excluded: bool,
    pub turn_id: String,
    pub kind: String,
    pub tool: String,
    pub call_id: String,
    pub status: String,
    pub text: String,
    pub payload: String,
    pub at_ms: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectedBatch {
    pub scopes: BTreeMap<String, ScopeRow>,
    pub sessions: BTreeMap<String, SessionDelta>,
    pub turns: BTreeMap<(String, String), TurnDelta>,
    pub events: Vec<EventRow>,
}

fn fill_empty(dst: &mut String, src: String) {
    if dst.is_empty() && !src.is_empty() {
        *dst = src;
    }
}

const fn min_positive(dst: &mut i64, val: i64) {
    if val > 0 && (*dst == 0 || val < *dst) {
        *dst = val;
    }
}

impl ProjectedBatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.scopes.is_empty()
            && self.sessions.is_empty()
            && self.turns.is_empty()
            && self.events.is_empty()
    }

    pub fn record_scope(&mut self, scope: &str, meta: ScopeMeta, at_ms: i64) {
        let excluded = !sim::mutated(sim::Mutation::SkipExclusion) && meta.excluded;
        let entry = self
            .scopes
            .entry(scope.to_owned())
            .or_insert_with(|| ScopeRow {
                scope: scope.to_owned(),
                tenant: meta.tenant,
                kind: meta.kind,
                excluded,
                updated_at_ms: at_ms,
            });
        entry.updated_at_ms = entry.updated_at_ms.max(at_ms);
        let (tenant, kind, excl) = (entry.tenant.clone(), entry.kind.clone(), entry.excluded);
        if let Some(session) = self.sessions.get_mut(scope) {
            fill_empty(&mut session.tenant, tenant);
            fill_empty(&mut session.kind, kind);
            session.excluded = excl;
        }
    }

    fn scope_meta(&self, scope: &str) -> Option<(String, String, bool)> {
        self.scopes
            .get(scope)
            .map(|row| (row.tenant.clone(), row.kind.clone(), row.excluded))
    }

    pub fn touch_session(&mut self, scope: &str, at_ms: i64) -> &mut SessionDelta {
        let meta = self.scope_meta(scope);
        let session = self
            .sessions
            .entry(scope.to_owned())
            .or_insert_with(|| SessionDelta {
                scope: scope.to_owned(),
                first_at_ms: at_ms,
                updated_at_ms: at_ms,
                ..SessionDelta::default()
            });
        if let Some((tenant, kind, excluded)) = meta {
            fill_empty(&mut session.tenant, tenant);
            fill_empty(&mut session.kind, kind);
            session.excluded = excluded;
        }
        min_positive(&mut session.first_at_ms, at_ms);
        session.updated_at_ms = session.updated_at_ms.max(at_ms);
        session
    }

    pub fn touch_turn(
        &mut self,
        scope: &str,
        turn_id: &str,
        seq: i64,
        at_ms: i64,
    ) -> &mut TurnDelta {
        let key = (scope.to_owned(), turn_id.to_owned());
        let (tenant, scope_kind, excluded) = self.scope_meta(scope).unwrap_or_default();
        if !self.turns.contains_key(&key) {
            self.touch_session(scope, at_ms).turn_count += 1;
        }
        let turn = self.turns.entry(key).or_insert_with(|| TurnDelta {
            scope: scope.to_owned(),
            turn_id: turn_id.to_owned(),
            seq,
            started_at_ms: at_ms,
            ..TurnDelta::default()
        });
        fill_empty(&mut turn.tenant, tenant);
        fill_empty(&mut turn.scope_kind, scope_kind);
        turn.excluded |= excluded;
        min_positive(&mut turn.seq, seq);
        min_positive(&mut turn.started_at_ms, at_ms);
        turn
    }

    pub fn push_event(&mut self, mut event: EventRow) {
        if sim::mutated(sim::Mutation::DropEvent) && self.events.len() % 5 == 4 {
            return;
        }
        let (tenant, scope_kind, excluded) = self.scope_meta(&event.scope).unwrap_or_default();
        fill_empty(&mut event.tenant, tenant);
        fill_empty(&mut event.scope_kind, scope_kind);
        event.excluded |= excluded;
        self.touch_session(&event.scope, event.at_ms).event_count += 1;
        self.events.push(event);
    }
}

const TEXT_KEYS: &str = "text content prompt instruction message output result";

fn push_text_piece(out: &mut String, text: &str) {
    if text.is_empty() || out.len() >= MAX_TEXT_BYTES {
        return;
    }
    if !out.is_empty() {
        out.push(' ');
    }
    append_bounded(out, text, MAX_TEXT_BYTES);
}

enum Extract<'a> {
    Text(&'a mut String),
    Field(&'a str, &'a mut String),
    StringValue(&'a mut String),
}

struct JsonExtract<'a>(Extract<'a>);

impl<'de> DeserializeSeed<'de> for JsonExtract<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for JsonExtract<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any json value")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }
    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<(), E> {
        match self.0 {
            Extract::Text(out) => push_text_piece(out, value),
            Extract::StringValue(out) => *out = bounded(value, 256),
            Extract::Field(..) => {}
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        match self.0 {
            Extract::Text(out) => {
                while seq
                    .next_element_seed(JsonExtract(Extract::Text(out)))?
                    .is_some()
                {}
            }
            _ => while seq.next_element::<IgnoredAny>()?.is_some() {},
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        match self.0 {
            Extract::Text(out) => {
                let mut slots: [Option<String>; 7] = Default::default();
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if let Some(pos) = TEXT_KEYS.split(' ').position(|k| k == key.as_ref()) {
                        let mut piece = String::new();
                        map.next_value_seed(JsonExtract(Extract::Text(&mut piece)))?;
                        slots[pos] = Some(piece);
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                for piece in slots.into_iter().rev().flatten() {
                    push_text_piece(out, &piece);
                    if out.len() >= MAX_TEXT_BYTES {
                        break;
                    }
                }
            }
            Extract::Field(target, out) => {
                while let Some(key) = map.next_key::<Cow<'de, str>>()? {
                    if key.as_ref() == target {
                        map.next_value_seed(JsonExtract(Extract::StringValue(out)))?;
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
            }
            Extract::StringValue(_) => {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            }
        }
        Ok(())
    }
}

#[must_use]
pub fn text_of(json: &str) -> String {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut de = serde_json::Deserializer::from_str(trimmed);
    if JsonExtract(Extract::Text(&mut out))
        .deserialize(&mut de)
        .is_ok()
        && de.end().is_ok()
    {
        return out;
    }
    bounded(json, MAX_TEXT_BYTES)
}

#[must_use]
pub fn field_of(json: &str, field: &str) -> String {
    let trimmed = json.trim();
    if trimmed.is_empty()
        || trimmed == "{}"
        || trimmed == "null"
        || !trimmed.starts_with('{')
        || !trimmed.contains(field)
    {
        return String::new();
    }
    let mut out = String::new();
    let mut de = serde_json::Deserializer::from_str(trimmed);
    if JsonExtract(Extract::Field(field, &mut out))
        .deserialize(&mut de)
        .is_ok()
    {
        out
    } else {
        String::new()
    }
}

pub fn append_bounded(target: &mut String, extra: &str, max_bytes: usize) {
    if target.len() >= max_bytes {
        return;
    }
    let end = floor_boundary(extra, max_bytes - target.len());
    if let Some(slice) = extra.get(..end) {
        target.push_str(slice);
    }
}

#[must_use]
pub fn bounded(input: &str, max_bytes: usize) -> String {
    let end = floor_boundary(input, max_bytes);
    input.get(..end).unwrap_or_default().to_owned()
}

const fn floor_boundary(input: &str, max_bytes: usize) -> usize {
    if input.len() <= max_bytes {
        return input.len();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    end
}
