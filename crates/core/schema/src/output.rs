use std::{
    borrow::Cow,
    fmt::{Display, Formatter},
};

use serde::{
    Serialize,
    ser::{SerializeMap, SerializeSeq},
};

use crate::{ErrorKind, InstanceLocation, ValidationError, util::*};

impl<'s> ValidationError<'s, '_> {
    const fn absolute_keyword_location(&self) -> AbsoluteKeywordLocation<'s> {
        match &self.kind {
            ErrorKind::Reference { url, .. } => AbsoluteKeywordLocation {
                schema_url: url,
                keyword_path: None,
            },
            _ => AbsoluteKeywordLocation {
                schema_url: self.schema_url,
                keyword_path: self.kind.keyword_path(),
            },
        }
    }

    const fn skip(&self) -> bool {
        self.causes.len() == 1 && matches!(self.kind, ErrorKind::Reference { .. })
    }

    pub const fn flag_output(&self) -> FlagOutput {
        FlagOutput { valid: false }
    }

    pub fn basic_output(&self) -> OutputUnit<'_, '_, '_> {
        let mut outputs = Vec::new();
        let mut kw_loc = KeywordLocation::default();
        collect_basic(self, false, &mut kw_loc, &mut outputs);
        let error = if outputs.is_empty() {
            OutputError::Leaf(&self.kind)
        } else {
            OutputError::Branch(outputs)
        };
        OutputUnit {
            valid: false,
            keyword_location: String::new(),
            absolute_keyword_location: None,
            instance_location: &self.instance_location,
            error,
        }
    }

    pub fn detailed_output(&self) -> OutputUnit<'_, '_, '_> {
        let mut root = Vec::new();
        let mut kw_loc = KeywordLocation::default();
        build_detailed(self, false, &mut kw_loc, &mut root);
        root.pop().unwrap()
    }
}

fn collect_basic<'e, 's, 'v>(
    e: &'e ValidationError<'s, 'v>,
    in_ref: bool,
    kw_loc: &mut KeywordLocation<'s>,
    outputs: &mut Vec<OutputUnit<'e, 's, 'v>>,
) {
    let in_ref = in_ref || matches!(e.kind, ErrorKind::Reference { .. });
    kw_loc.pre(e);
    if !e.skip() && !matches!(e.kind, ErrorKind::Schema { .. }) {
        outputs.push(OutputUnit {
            valid: false,
            keyword_location: kw_loc.get(e),
            absolute_keyword_location: in_ref.then(|| e.absolute_keyword_location()),
            instance_location: &e.instance_location,
            error: OutputError::Leaf(&e.kind),
        });
    }
    for cause in &e.causes {
        collect_basic(cause, in_ref, kw_loc, outputs);
    }
    kw_loc.post();
}

fn build_detailed<'e, 's, 'v>(
    e: &'e ValidationError<'s, 'v>,
    in_ref: bool,
    kw_loc: &mut KeywordLocation<'s>,
    out: &mut Vec<OutputUnit<'e, 's, 'v>>,
) {
    let in_ref = in_ref || matches!(e.kind, ErrorKind::Reference { .. });
    kw_loc.pre(e);
    if e.skip() {
        for cause in &e.causes {
            build_detailed(cause, in_ref, kw_loc, out);
        }
    } else {
        let kw_location = kw_loc.get(e);
        let mut children = Vec::new();
        for cause in &e.causes {
            build_detailed(cause, in_ref, kw_loc, &mut children);
        }
        let error = if children.is_empty() {
            OutputError::Leaf(&e.kind)
        } else {
            OutputError::Branch(children)
        };
        out.push(OutputUnit {
            valid: false,
            keyword_location: kw_location,
            absolute_keyword_location: in_ref.then(|| e.absolute_keyword_location()),
            instance_location: &e.instance_location,
            error,
        });
    }
    kw_loc.post();
}

impl Display for ValidationError<'_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        fmt_error(self, 0, None, f)
    }
}

fn fmt_error(
    e: &ValidationError<'_, '_>,
    depth: usize,
    prev_base: Option<&str>,
    f: &mut Formatter<'_>,
) -> std::fmt::Result {
    if e.skip() {
        for cause in &e.causes {
            fmt_error(cause, depth, prev_base, f)?;
        }
        return Ok(());
    }
    if depth > 0 {
        writeln!(f)?;
        for _ in 0..depth - 1 {
            f.write_str("  ")?;
        }
        f.write_str("- ")?;
    }
    if matches!(e.kind, ErrorKind::Schema { .. }) {
        write!(f, "jsonschema {}", e.kind)?;
    } else {
        write!(f, "at {}", quote(&e.instance_location.to_string()))?;
        if f.alternate() {
            let cur: Cow<'_, str> = match &e.kind {
                ErrorKind::Schema { url } | ErrorKind::Reference { url, .. } => Cow::Borrowed(url),
                _ => Cow::Owned(e.absolute_keyword_location().to_string()),
            };
            let (c, frag) = split(&cur);
            if prev_base == Some(c) {
                write!(f, " [S#{frag}]")?;
            } else {
                write!(f, " [{cur}]")?;
            }
        }
        write!(f, ": {}", e.kind)?;
    }
    let this_base = match &e.kind {
        ErrorKind::Schema { url } | ErrorKind::Reference { url, .. } => split(url).0,
        _ => split(e.schema_url).0,
    };
    for cause in &e.causes {
        fmt_error(cause, depth + 1, Some(this_base), f)?;
    }
    Ok(())
}

#[derive(Default)]
struct KeywordLocation<'a> {
    loc: String,
    stack: Vec<(&'a str, usize)>,
}

impl<'a> KeywordLocation<'a> {
    fn pre(&mut self, e: &ValidationError<'a, '_>) {
        let cur = match &e.kind {
            ErrorKind::Schema { url } | ErrorKind::Reference { url, .. } => url,
            _ => e.schema_url,
        };
        if let Some((prev, _)) = self.stack.last() {
            self.loc.push_str(&e.schema_url[prev.len()..]);
            if let ErrorKind::Reference { kw, .. } = &e.kind {
                self.loc.push('/');
                self.loc.push_str(kw);
            }
        }
        self.stack.push((cur, self.loc.len()));
    }

    fn post(&mut self) {
        self.stack.pop();
        if let Some((_, len)) = self.stack.last() {
            self.loc.truncate(*len);
        }
    }

    fn get(&mut self, cur: &ValidationError) -> String {
        if !matches!(cur.kind, ErrorKind::Reference { .. })
            && let Some(kw_path) = cur.kind.keyword_path()
        {
            return format!("{}/{kw_path}", self.loc);
        }
        self.loc.clone()
    }
}

pub struct FlagOutput {
    pub valid: bool,
}

impl Serialize for FlagOutput {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("valid", &self.valid)?;
        map.end()
    }
}

impl Display for FlagOutput {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write_json_to_fmt(f, self)
    }
}

pub struct OutputUnit<'e, 's, 'v> {
    pub valid: bool,
    pub keyword_location: String,
    pub absolute_keyword_location: Option<AbsoluteKeywordLocation<'s>>,
    pub instance_location: &'e InstanceLocation<'v>,
    pub error: OutputError<'e, 's, 'v>,
}

impl Serialize for OutputUnit<'_, '_, '_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let n = 4 + usize::from(self.absolute_keyword_location.is_some());
        let mut map = serializer.serialize_map(Some(n))?;
        map.serialize_entry("valid", &self.valid)?;
        map.serialize_entry("keywordLocation", &self.keyword_location)?;
        if let Some(s) = &self.absolute_keyword_location {
            map.serialize_entry("absoluteKeywordLocation", &s.to_string())?;
        }
        map.serialize_entry("instanceLocation", &self.instance_location.to_string())?;
        let key = match self.error {
            OutputError::Leaf(_) => "error",
            OutputError::Branch(_) => "errors",
        };
        map.serialize_entry(key, &self.error)?;
        map.end()
    }
}

impl Display for OutputUnit<'_, '_, '_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write_json_to_fmt(f, self)
    }
}

pub enum OutputError<'e, 's, 'v> {
    Leaf(&'e ErrorKind<'s, 'v>),
    Branch(Vec<OutputUnit<'e, 's, 'v>>),
}

impl Serialize for OutputError<'_, '_, '_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            OutputError::Leaf(kind) => serializer.serialize_str(&kind.to_string()),
            OutputError::Branch(units) => {
                let mut seq = serializer.serialize_seq(Some(units.len()))?;
                for unit in units {
                    seq.serialize_element(unit)?;
                }
                seq.end()
            }
        }
    }
}

impl<'s> ErrorKind<'s, '_> {
    pub const fn keyword_path(&self) -> Option<KeywordPath<'s>> {
        use ErrorKind::*;
        let (keyword, token) = match self {
            Group | Schema { .. } | RefCycle { .. } | FalseSchema => return None,
            ContentSchema => ("contentSchema", None),
            PropertyName { .. } => ("propertyNames", None),
            Reference { kw, .. } => (*kw, None),
            Type { .. } => ("type", None),
            Enum { .. } => ("enum", None),
            Const { .. } => ("const", None),
            Format { .. } => ("format", None),
            MinProperties { .. } => ("minProperties", None),
            MaxProperties { .. } => ("maxProperties", None),
            AdditionalProperties { .. } => ("additionalProperty", None),
            Required { .. } => ("required", None),
            Dependency { prop, .. } => ("dependencies", Some(SchemaToken::Prop(prop))),
            DependentRequired { prop, .. } => ("dependentRequired", Some(SchemaToken::Prop(prop))),
            MinItems { .. } => ("minItems", None),
            MaxItems { .. } => ("maxItems", None),
            Contains => ("contains", None),
            MinContains { .. } => ("minContains", None),
            MaxContains { .. } => ("maxContains", None),
            UniqueItems { .. } => ("uniqueItems", None),
            AdditionalItems { .. } => ("additionalItems", None),
            MinLength { .. } => ("minLength", None),
            MaxLength { .. } => ("maxLength", None),
            Pattern { .. } => ("pattern", None),
            ContentEncoding { .. } => ("contentEncoding", None),
            ContentMediaType { .. } => ("contentMediaType", None),
            Minimum { .. } => ("minimum", None),
            Maximum { .. } => ("maximum", None),
            ExclusiveMinimum { .. } => ("exclusiveMinimum", None),
            ExclusiveMaximum { .. } => ("exclusiveMaximum", None),
            MultipleOf { .. } => ("multipleOf", None),
            Not => ("not", None),
            AllOf => ("allOf", None),
            AnyOf => ("anyOf", None),
            OneOf(_) => ("oneOf", None),
        };
        Some(KeywordPath { keyword, token })
    }
}

#[derive(Debug, Clone)]
pub struct AbsoluteKeywordLocation<'s> {
    pub schema_url: &'s str,
    pub keyword_path: Option<KeywordPath<'s>>,
}

impl Display for AbsoluteKeywordLocation<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.schema_url.fmt(f)?;
        if let Some(path) = &self.keyword_path {
            write!(f, "/{path}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct KeywordPath<'s> {
    pub keyword: &'static str,
    pub token: Option<SchemaToken<'s>>,
}

impl Display for KeywordPath<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.keyword.fmt(f)?;
        if let Some(token) = &self.token {
            write!(f, "/{token}")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum SchemaToken<'s> {
    Prop(&'s str),
    Item(usize),
}

impl Display for SchemaToken<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            SchemaToken::Prop(p) => f.write_str(&escape(p)),
            SchemaToken::Item(i) => write!(f, "{i}"),
        }
    }
}

fn write_json_to_fmt<T: ?Sized + Serialize>(f: &mut Formatter<'_>, value: &T) -> std::fmt::Result {
    let s = if f.alternate() {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|_| std::fmt::Error)?;
    f.write_str(&s)
}
