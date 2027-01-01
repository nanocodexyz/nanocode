mod compiler;
mod draft;
mod formats;
mod loader;
mod output;
mod regex;
mod uri;
mod util;
mod validator;

pub use {
    compiler::{CompileError, Compiler, Draft},
    formats::Format,
    loader::{SchemeUrlLoader, UrlLoader},
    output::{
        AbsoluteKeywordLocation, FlagOutput, KeywordPath, OutputError, OutputUnit, SchemaToken,
    },
    validator::{InstanceLocation, InstanceToken},
};

use std::{borrow::Cow, collections::HashMap, error::Error, fmt::Display};

use serde::de::IgnoredAny;
use serde_json::{Number, Value};

use crate::{regex::Regex, util::*};

pub struct Validator {
    schemas: Schemas,
    index: SchemaIndex,
}

pub struct ValidationIssue {
    instance_path: String,
    schema_path: String,
}

impl ValidationIssue {
    pub fn instance_path(&self) -> &str {
        &self.instance_path
    }

    pub fn schema_path(&self) -> &str {
        &self.schema_path
    }
}

pub fn validator_for(schema: &Value) -> Result<Validator, CompileError> {
    let mut compiler = Compiler::new();
    compiler.set_default_draft(Draft::V2020_12);
    let location = "json-schema:///";
    compiler.add_resource(location, schema.clone())?;
    let mut schemas = Schemas::new();
    let index = compiler.compile(location, &mut schemas)?;
    Ok(Validator { schemas, index })
}

impl Validator {
    pub fn is_valid(&self, value: &Value) -> bool {
        self.schemas.is_valid(value, self.index)
    }

    pub fn iter_errors(&self, value: &Value) -> std::vec::IntoIter<ValidationIssue> {
        let mut issues = Vec::new();
        if let Err(error) = self.schemas.validate(value, self.index) {
            collect_issues(error.basic_output(), &mut issues);
        }
        issues.into_iter()
    }
}

fn collect_issues(output: OutputUnit<'_, '_, '_>, issues: &mut Vec<ValidationIssue>) {
    match output.error {
        OutputError::Leaf(_) => issues.push(ValidationIssue {
            instance_path: output.instance_location.to_string(),
            schema_path: output.keyword_location,
        }),
        OutputError::Branch(children) => {
            for child in children {
                collect_issues(child, issues);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct Decoder {
    pub name: &'static str,
    #[allow(clippy::type_complexity)]
    pub func: fn(s: &str) -> Result<Vec<u8>, Box<dyn Error>>,
}

#[derive(Clone, Copy)]
pub struct MediaType {
    pub name: &'static str,
    pub json_compatible: bool,
    #[allow(clippy::type_complexity)]
    pub func: fn(bytes: &[u8], deserialize: bool) -> Result<Option<Value>, Box<dyn Error>>,
}

pub(crate) fn default_decoder(name: &str) -> Option<Decoder> {
    (name == "base64").then_some(Decoder {
        name: "base64",
        func: |s| Ok(nanocode_sys::base64::STANDARD.decode(s)?),
    })
}

pub(crate) fn default_media_type(name: &str) -> Option<MediaType> {
    (name == "application/json").then_some(MediaType {
        name: "application/json",
        json_compatible: true,
        func: |bytes, deserialize| {
            if deserialize {
                Ok(Some(serde_json::from_slice(bytes)?))
            } else {
                serde_json::from_slice::<IgnoredAny>(bytes)?;
                Ok(None)
            }
        },
    })
}

#[derive(Default, Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaIndex(usize);

#[derive(Default)]
pub struct Schemas {
    list: Vec<Schema>,
    map: HashMap<UrlPtr, usize>,
}

impl Schemas {
    pub fn new() -> Self {
        Self::default()
    }

    fn insert(&mut self, locs: Vec<UrlPtr>, compiled: Vec<Schema>) {
        for (up, sch) in locs.into_iter().zip(compiled) {
            let i = self.list.len();
            self.list.push(sch);
            self.map.insert(up, i);
        }
    }

    fn get(&self, idx: SchemaIndex) -> &Schema {
        &self.list[idx.0]
    }

    fn get_by_loc(&self, up: &UrlPtr) -> Option<&Schema> {
        self.map.get(up).and_then(|&i| self.list.get(i))
    }

    pub fn contains(&self, sch_index: SchemaIndex) -> bool {
        self.list.get(sch_index.0).is_some()
    }

    pub const fn size(&self) -> usize {
        self.list.len()
    }

    pub fn is_valid(&self, value: &Value, index: SchemaIndex) -> bool {
        validator::validate(value, self.get(index), self, true).is_ok()
    }

    pub fn validate<'s, 'v>(
        &'s self,
        v: &'v Value,
        sch_index: SchemaIndex,
    ) -> Result<(), ValidationError<'s, 'v>> {
        let Some(sch) = self.list.get(sch_index.0) else {
            panic!("Schemas::validate: schema index out of bounds");
        };
        validator::validate(v, sch, self, false)
    }
}

#[derive(Default)]
struct Schema {
    draft_version: usize,
    idx: SchemaIndex,
    loc: String,
    resource: SchemaIndex,
    dynamic_anchors: HashMap<String, SchemaIndex>,
    all_props_evaluated: bool,
    all_items_evaluated: bool,
    num_items_evaluated: usize,
    boolean: Option<bool>,
    ref_: Option<SchemaIndex>,
    recursive_ref: Option<SchemaIndex>,
    recursive_anchor: bool,
    dynamic_ref: Option<DynamicRef>,
    dynamic_anchor: Option<String>,
    types: Types,
    enum_: Option<Enum>,
    constant: Option<Value>,
    not: Option<SchemaIndex>,
    all_of: Vec<SchemaIndex>,
    any_of: Vec<SchemaIndex>,
    one_of: Vec<SchemaIndex>,
    if_: Option<SchemaIndex>,
    then: Option<SchemaIndex>,
    else_: Option<SchemaIndex>,
    format: Option<Format>,
    min_properties: Option<Number>,
    max_properties: Option<Number>,
    required: Vec<String>,
    properties: HashMap<String, SchemaIndex>,
    pattern_properties: Vec<(Regex, SchemaIndex)>,
    property_names: Option<SchemaIndex>,
    additional_properties: Option<Additional>,
    dependent_required: Vec<(String, Vec<String>)>,
    dependent_schemas: Vec<(String, SchemaIndex)>,
    dependencies: Vec<(String, Dependency)>,
    unevaluated_properties: Option<SchemaIndex>,
    min_items: Option<Number>,
    max_items: Option<Number>,
    unique_items: bool,
    min_contains: Option<Number>,
    max_contains: Option<Number>,
    contains: Option<SchemaIndex>,
    items: Option<Items>,
    additional_items: Option<Additional>,
    prefix_items: Vec<SchemaIndex>,
    items2020: Option<SchemaIndex>,
    unevaluated_items: Option<SchemaIndex>,
    min_length: Option<Number>,
    max_length: Option<Number>,
    pattern: Option<Regex>,
    content_encoding: Option<Decoder>,
    content_media_type: Option<MediaType>,
    content_schema: Option<SchemaIndex>,
    minimum: Option<Number>,
    maximum: Option<Number>,
    exclusive_minimum: Option<Number>,
    exclusive_maximum: Option<Number>,
    multiple_of: Option<Number>,
}

#[derive(Debug)]
struct Enum {
    types: Types,
    values: Vec<Value>,
}

#[derive(Debug)]
enum Items {
    SchemaRef(SchemaIndex),
    SchemaRefs(Vec<SchemaIndex>),
}

#[derive(Debug)]
enum Additional {
    Bool(bool),
    SchemaRef(SchemaIndex),
}

#[derive(Debug)]
enum Dependency {
    Props(Vec<String>),
    SchemaRef(SchemaIndex),
}

struct DynamicRef {
    sch: SchemaIndex,
    anchor: Option<String>,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Type {
    Null = 1,
    Boolean = 2,
    Number = 4,
    Integer = 8,
    String = 16,
    Array = 32,
    Object = 64,
}

impl Type {
    const fn of(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Boolean,
            Value::Number(_) => Self::Number,
            Value::String(_) => Self::String,
            Value::Array(_) => Self::Array,
            Value::Object(_) => Self::Object,
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "null" => Some(Self::Null),
            "boolean" => Some(Self::Boolean),
            "number" => Some(Self::Number),
            "integer" => Some(Self::Integer),
            "string" => Some(Self::String),
            "array" => Some(Self::Array),
            "object" => Some(Self::Object),
            _ => None,
        }
    }

    const fn primitive(v: &Value) -> bool {
        !matches!(v, Value::Array(_) | Value::Object(_))
    }
}

impl Display for Type {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Null => "null",
            Self::Boolean => "boolean",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::String => "string",
            Self::Array => "array",
            Self::Object => "object",
        })
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Types(u8);

impl Types {
    const fn is_empty(self) -> bool {
        self.0 == 0
    }

    const fn add(&mut self, t: Type) {
        self.0 |= t as u8;
    }

    pub const fn contains(&self, t: Type) -> bool {
        self.0 & t as u8 != 0
    }

    pub fn iter(&self) -> impl Iterator<Item = Type> + '_ {
        static TYPES: [Type; 7] = [
            Type::Null,
            Type::Boolean,
            Type::Number,
            Type::Integer,
            Type::String,
            Type::Array,
            Type::Object,
        ];
        TYPES.iter().copied().filter(|t| self.contains(*t))
    }
}

impl FromIterator<Type> for Types {
    fn from_iter<T: IntoIterator<Item = Type>>(iter: T) -> Self {
        let mut types = Self::default();
        for t in iter {
            types.add(t);
        }
        types
    }
}

#[derive(Debug)]
pub struct ValidationError<'s, 'v> {
    pub schema_url: &'s str,
    pub instance_location: InstanceLocation<'v>,
    pub kind: ErrorKind<'s, 'v>,
    pub causes: Vec<Self>,
}

impl Error for ValidationError<'_, '_> {}

#[derive(Debug)]
pub enum ErrorKind<'s, 'v> {
    Group,
    Schema {
        url: &'s str,
    },
    ContentSchema,
    PropertyName {
        prop: String,
    },
    Reference {
        kw: &'static str,
        url: &'s str,
    },
    RefCycle {
        url: &'s str,
        kw_loc1: String,
        kw_loc2: String,
    },
    FalseSchema,
    Type {
        got: Type,
        want: Types,
    },
    Enum {
        want: &'s Vec<Value>,
    },
    Const {
        want: &'s Value,
    },
    Format {
        got: Cow<'v, Value>,
        want: &'static str,
        err: Box<dyn Error>,
    },
    MinProperties {
        got: usize,
        want: &'s Number,
    },
    MaxProperties {
        got: usize,
        want: &'s Number,
    },
    AdditionalProperties {
        got: Vec<Cow<'v, str>>,
    },
    Required {
        want: Vec<&'s str>,
    },
    Dependency {
        prop: &'s str,
        missing: Vec<&'s str>,
    },
    DependentRequired {
        prop: &'s str,
        missing: Vec<&'s str>,
    },
    MinItems {
        got: usize,
        want: &'s Number,
    },
    MaxItems {
        got: usize,
        want: &'s Number,
    },
    Contains,
    MinContains {
        got: Vec<usize>,
        want: &'s Number,
    },
    MaxContains {
        got: Vec<usize>,
        want: &'s Number,
    },
    UniqueItems {
        got: [usize; 2],
    },
    AdditionalItems {
        got: usize,
    },
    MinLength {
        got: usize,
        want: &'s Number,
    },
    MaxLength {
        got: usize,
        want: &'s Number,
    },
    Pattern {
        got: Cow<'v, str>,
        want: &'s str,
    },
    ContentEncoding {
        want: &'static str,
        err: Box<dyn Error>,
    },
    ContentMediaType {
        got: Vec<u8>,
        want: &'static str,
        err: Box<dyn Error>,
    },
    Minimum {
        got: Cow<'v, Number>,
        want: &'s Number,
    },
    Maximum {
        got: Cow<'v, Number>,
        want: &'s Number,
    },
    ExclusiveMinimum {
        got: Cow<'v, Number>,
        want: &'s Number,
    },
    ExclusiveMaximum {
        got: Cow<'v, Number>,
        want: &'s Number,
    },
    MultipleOf {
        got: Cow<'v, Number>,
        want: &'s Number,
    },
    Not,
    AllOf,
    AnyOf,
    OneOf(Option<(usize, usize)>),
}

impl Display for ErrorKind<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Group | Self::Reference { .. } => f.write_str("validation failed"),
            Self::Schema { url } => write!(f, "validation failed with {url}"),
            Self::ContentSchema => f.write_str("contentSchema failed"),
            Self::PropertyName { prop } => write!(f, "invalid property {}", quote(prop)),
            Self::RefCycle {
                url,
                kw_loc1,
                kw_loc2,
            } => write!(
                f,
                "both {} and {} resolve to {url} causing reference cycle",
                quote(kw_loc1),
                quote(kw_loc2)
            ),
            Self::FalseSchema => f.write_str("false schema"),
            Self::Type { got, want } => {
                write!(f, "want {}, but got {got}", join_iter(want.iter(), " or "))
            }
            Self::Enum { want } => {
                if !want.iter().all(Type::primitive) {
                    f.write_str("enum failed")
                } else if want.len() == 1 {
                    write!(f, "value must be {}", fmt_value(&want[0]))
                } else {
                    write!(
                        f,
                        "value must be one of {}",
                        join_iter(want.iter().map(fmt_value), ", ")
                    )
                }
            }
            Self::Const { want } => {
                if Type::primitive(want) {
                    write!(f, "value must be {}", fmt_value(want))
                } else {
                    f.write_str("const failed")
                }
            }
            Self::Format { got, want, err } => {
                write!(f, "{} is not valid {want}: {err}", fmt_value(got))
            }
            Self::MinProperties { got, want } => write!(
                f,
                "minimum {want} properties required, but got {got} properties"
            ),
            Self::MaxProperties { got, want } => write!(
                f,
                "maximum {want} properties required, but got {got} properties"
            ),
            Self::AdditionalProperties { got } => write!(
                f,
                "additionalProperties {} not allowed",
                join_iter(got.iter().map(quote), ", ")
            ),
            Self::Required { want } => write!(
                f,
                "missing properties {}",
                join_iter(want.iter().map(quote), ", ")
            ),
            Self::Dependency { prop, missing } | Self::DependentRequired { prop, missing } => {
                write!(
                    f,
                    "properties {} required, if {} property exists",
                    join_iter(missing.iter().map(quote), ", "),
                    quote(prop)
                )
            }
            Self::MinItems { got, want } => {
                write!(f, "minimum {want} items required, but got {got} items")
            }
            Self::MaxItems { got, want } => {
                write!(f, "maximum {want} items required, but got {got} items")
            }
            Self::Contains => f.write_str("no items match contains schema"),
            Self::MinContains { got, want } if got.is_empty() => write!(
                f,
                "minimum {want} items required to match contains schema, but found none"
            ),
            Self::MinContains { got, want } => write!(
                f,
                "minimum {want} items required to match contains schema, but found {} items at {}",
                got.len(),
                join_iter(got, ", ")
            ),
            Self::MaxContains { got, want } => write!(
                f,
                "maximum {want} items required to match contains schema, but found {} items at {}",
                got.len(),
                join_iter(got, ", ")
            ),
            Self::UniqueItems { got: [i, j] } => write!(f, "items at {i} and {j} are equal"),
            Self::AdditionalItems { got } => write!(f, "last {got} additionalItems not allowed"),
            Self::MinLength { got, want } => write!(f, "length must be >={want}, but got {got}"),
            Self::MaxLength { got, want } => write!(f, "length must be <={want}, but got {got}"),
            Self::Pattern { got, want } => {
                write!(f, "{} does not match pattern {}", quote(got), quote(want))
            }
            Self::ContentEncoding { want, err } => {
                write!(f, "value is not {} encoded: {err}", quote(want))
            }
            Self::ContentMediaType { want, err, .. } => {
                write!(f, "value is not of mediatype {}: {err}", quote(want))
            }
            Self::Minimum { got, want } => write!(f, "must be >={want}, but got {got}"),
            Self::Maximum { got, want } => write!(f, "must be <={want}, but got {got}"),
            Self::ExclusiveMinimum { got, want } => write!(f, "must be > {want} but got {got}"),
            Self::ExclusiveMaximum { got, want } => write!(f, "must be < {want} but got {got}"),
            Self::MultipleOf { got, want } => write!(f, "{got} is not multipleOf {want}"),
            Self::Not => f.write_str("not failed"),
            Self::AllOf => f.write_str("allOf failed"),
            Self::AnyOf => f.write_str("anyOf failed"),
            Self::OneOf(None) => f.write_str("oneOf failed, none matched"),
            Self::OneOf(Some((i, j))) => write!(f, "oneOf failed, subschemas {i}, {j} matched"),
        }
    }
}

fn fmt_value(v: &Value) -> String {
    match v {
        Value::String(s) => quote(s),
        Value::Array(_) | Value::Object(_) => "value".to_owned(),
        _ => v.to_string(),
    }
}
