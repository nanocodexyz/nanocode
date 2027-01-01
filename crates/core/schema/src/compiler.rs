use std::{cmp::Ordering, collections::HashMap, error::Error, fmt::Display};

use nanocode_url::Url;
use serde_json::{Map, Value};

use crate::{draft::*, formats::*, loader::*, regex::Regex, util::*, *};

#[non_exhaustive]
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Draft {
    V4,
    V6,
    V7,
    V2019_09,
    #[default]
    V2020_12,
}

impl Draft {
    pub fn from_url(url: &str) -> Option<Self> {
        match crate::draft::Draft::from_url(url)?.version {
            4 => Some(Self::V4),
            6 => Some(Self::V6),
            7 => Some(Self::V7),
            2019 => Some(Self::V2019_09),
            2020 => Some(Self::V2020_12),
            _ => None,
        }
    }

    pub(crate) fn internal(&self) -> &'static crate::draft::Draft {
        match self {
            Self::V4 => &DRAFT4,
            Self::V6 => &DRAFT6,
            Self::V7 => &DRAFT7,
            Self::V2019_09 => &DRAFT2019,
            Self::V2020_12 => &DRAFT2020,
        }
    }
}

#[derive(Default)]
pub struct Compiler {
    roots: Roots,
    assert_format: bool,
    assert_content: bool,
    formats: HashMap<&'static str, Format>,
    decoders: HashMap<&'static str, Decoder>,
    media_types: HashMap<&'static str, MediaType>,
}

impl Compiler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_default_draft(&mut self, d: Draft) {
        self.roots.default_draft = d.internal();
    }

    pub const fn enable_format_assertions(&mut self) {
        self.assert_format = true;
    }

    pub const fn enable_content_assertions(&mut self) {
        self.assert_content = true;
    }

    pub fn use_loader(&mut self, url_loader: Box<dyn UrlLoader>) {
        self.roots.loader.use_loader(url_loader);
    }

    pub fn register_format(&mut self, format: Format) {
        if format.name != "regex" {
            self.formats.insert(format.name, format);
        }
    }

    pub fn register_content_encoding(&mut self, decoder: Decoder) {
        self.decoders.insert(decoder.name, decoder);
    }

    pub fn register_content_media_type(&mut self, media_type: MediaType) {
        self.media_types.insert(media_type.name, media_type);
    }

    pub fn add_resource(&mut self, loc: &str, json: Value) -> Result<(), CompileError> {
        let uf = UrlFrag::absolute(loc)?;
        self.roots.loader.add_doc(uf.url, json);
        Ok(())
    }

    pub fn compile(
        &mut self,
        loc: &str,
        target: &mut Schemas,
    ) -> Result<SchemaIndex, CompileError> {
        let uf = UrlFrag::absolute(loc)?;
        let up = self.roots.resolve_fragment(uf)?;
        let result = self.do_compile(up, target);
        if let Err(bug @ CompileError::Bug(_)) = &result {
            debug_assert!(false, "{bug}");
        }
        result
    }

    fn do_compile(
        &mut self,
        up: UrlPtr,
        target: &mut Schemas,
    ) -> Result<SchemaIndex, CompileError> {
        let mut queue = Queue::default();
        let mut compiled = Vec::new();
        let index = queue.enqueue_schema(target, up);
        if queue.schemas.is_empty() {
            return Ok(index);
        }
        while queue.schemas.len() > compiled.len() {
            let up = queue.schemas[compiled.len()].clone();
            self.roots.ensure_subschema(&up)?;
            let root = self
                .roots
                .get(&up.url)
                .ok_or_else(|| CompileError::Bug("or_load didn't add".into()))?;
            let doc = self.roots.loader.load(&root.url)?;
            let v = up.lookup(doc)?;
            let sch = self.compile_value(target, v, &up, root, &mut queue)?;
            compiled.push(sch);
            self.roots.insert(&mut queue.roots);
        }
        target.insert(queue.schemas, compiled);
        Ok(index)
    }

    fn compile_value(
        &self,
        schemas: &Schemas,
        v: &Value,
        up: &UrlPtr,
        root: &Root,
        queue: &mut Queue,
    ) -> Result<Schema, CompileError> {
        let mut s = Schema {
            loc: up.to_string(),
            draft_version: root.draft.version,
            ..Default::default()
        };
        let len = queue.schemas.len();
        s.idx = queue.enqueue_schema(schemas, up.to_owned());
        debug_assert_eq!(queue.schemas.len(), len, "{up} should already be in queue");
        s.resource = queue.enqueue_schema(
            schemas,
            UrlPtr {
                url: up.url.clone(),
                ptr: root.resource(&up.ptr).ptr.clone(),
            },
        );
        if s.idx == s.resource && root.draft.version >= 2020 {
            let res = root.resource(&up.ptr);
            for (anchor, anchor_ptr) in &res.anchors {
                if res.dynamic_anchors.contains(anchor) {
                    let d_idx = queue.enqueue_schema(
                        schemas,
                        UrlPtr {
                            url: up.url.clone(),
                            ptr: anchor_ptr.clone(),
                        },
                    );
                    s.dynamic_anchors.insert(anchor.to_string(), d_idx);
                }
            }
        }
        match v {
            Value::Object(obj) if obj.is_empty() => s.boolean = Some(true),
            Value::Object(obj) => ObjCompiler {
                c: self,
                obj,
                up,
                schemas,
                root,
                queue,
            }
            .compile_obj(&mut s)?,
            Value::Bool(b) => s.boolean = Some(*b),
            _ => {}
        }
        s.all_props_evaluated = s.additional_properties.is_some();
        s.all_items_evaluated = if s.draft_version < 2020 {
            s.additional_items.is_some() || matches!(s.items, Some(Items::SchemaRef(_)))
        } else {
            s.items2020.is_some()
        };
        s.num_items_evaluated = match &s.items {
            Some(Items::SchemaRefs(list)) => list.len(),
            _ => s.prefix_items.len(),
        };
        Ok(s)
    }
}

struct ObjCompiler<'c, 'v, 'l, 's, 'r, 'q> {
    c: &'c Compiler,
    obj: &'v Map<String, Value>,
    up: &'l UrlPtr,
    schemas: &'s Schemas,
    root: &'r Root,
    queue: &'q mut Queue,
}

impl<'v> ObjCompiler<'_, 'v, '_, '_, '_, '_> {
    const fn version(&self) -> usize {
        self.root.draft.version
    }

    fn has_vocab(&self, name: &str) -> bool {
        self.root.has_vocab(name)
    }

    fn value(&self, k: &str) -> Option<&'v Value> {
        self.obj.get(k)
    }

    fn bool(&self, k: &str) -> bool {
        matches!(self.obj.get(k), Some(Value::Bool(true)))
    }

    fn num(&self, k: &str) -> Option<Number> {
        match self.obj.get(k) {
            Some(Value::Number(n)) => Some(n.clone()),
            _ => None,
        }
    }

    fn enqueue_schema(&mut self, ptr: JsonPointer) -> SchemaIndex {
        self.queue.enqueue_schema(
            self.schemas,
            UrlPtr {
                url: self.up.url.clone(),
                ptr,
            },
        )
    }

    fn enqueue_prop(&mut self, k: &'static str) -> Option<SchemaIndex> {
        self.obj
            .contains_key(k)
            .then(|| self.enqueue_schema(self.up.ptr.append(k)))
    }

    fn enqueue_arr(&mut self, k: &'static str) -> Vec<SchemaIndex> {
        match self.obj.get(k) {
            Some(Value::Array(arr)) => (0..arr.len())
                .map(|i| self.enqueue_schema(self.up.ptr.append2(k, &i.to_string())))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn enqueue_map<T: Default + FromIterator<(String, SchemaIndex)>>(
        &mut self,
        k: &'static str,
    ) -> T {
        match self.obj.get(k) {
            Some(Value::Object(obj)) => obj
                .keys()
                .map(|pname| {
                    (
                        pname.clone(),
                        self.enqueue_schema(self.up.ptr.append2(k, pname)),
                    )
                })
                .collect(),
            _ => T::default(),
        }
    }

    fn enqueue_ref(&mut self, k: &str) -> Result<Option<SchemaIndex>, CompileError> {
        let Some(Value::String(ref_)) = self.obj.get(k) else {
            return Ok(None);
        };
        let abs_ref = UrlFrag::join(self.root.base_url(&self.up.ptr), ref_)?;
        if let Some(resolved) = self.root.resolve(&abs_ref)? {
            return Ok(Some(self.enqueue_schema(resolved.ptr)));
        }
        let up = self.queue.resolve_anchor(abs_ref, &self.c.roots)?;
        Ok(Some(self.queue.enqueue_schema(self.schemas, up)))
    }

    fn enqueue_additional(&mut self, k: &'static str) -> Option<Additional> {
        match self.obj.get(k) {
            Some(Value::Bool(b)) => Some(Additional::Bool(*b)),
            _ => self.enqueue_prop(k).map(Additional::SchemaRef),
        }
    }

    fn compile_obj(&mut self, s: &mut Schema) -> Result<(), CompileError> {
        if self.has_vocab("core") {
            s.ref_ = self.enqueue_ref("$ref")?;
            if s.ref_.is_some() && self.version() < 2019 {
                return Ok(());
            }
            if self.version() >= 2019 {
                s.recursive_ref = self.enqueue_ref("$recursiveRef")?;
                s.recursive_anchor = self.bool("$recursiveAnchor");
            }
            if self.version() >= 2020 {
                if let Some(sch) = self.enqueue_ref("$dynamicRef")?
                    && let Some(Value::String(dref)) = self.value("$dynamicRef")
                {
                    let Ok((_, frag)) = Fragment::split(dref) else {
                        return Err(CompileError::ParseAnchorError {
                            loc: self.up.format("$dynamicRef"),
                        });
                    };
                    let anchor = match frag {
                        Fragment::Anchor(Anchor(a)) => Some(a),
                        Fragment::JsonPointer(_) => None,
                    };
                    s.dynamic_ref = Some(DynamicRef { sch, anchor });
                }
                if let Some(Value::String(anchor)) = self.value("$dynamicAnchor") {
                    s.dynamic_anchor = Some(anchor.to_owned());
                }
            }
        }

        if self.has_vocab("applicator") {
            s.all_of = self.enqueue_arr("allOf");
            s.any_of = self.enqueue_arr("anyOf");
            s.one_of = self.enqueue_arr("oneOf");
            s.not = self.enqueue_prop("not");
            if self.version() < 2020 {
                match self.value("items") {
                    Some(Value::Array(_)) => {
                        s.items = Some(Items::SchemaRefs(self.enqueue_arr("items")));
                        s.additional_items = self.enqueue_additional("additionalItems");
                    }
                    _ => s.items = self.enqueue_prop("items").map(Items::SchemaRef),
                }
            } else {
                s.prefix_items = self.enqueue_arr("prefixItems");
                s.items2020 = self.enqueue_prop("items");
            }
            s.properties = self.enqueue_map("properties");
            if let Some(Value::Object(obj)) = self.value("patternProperties") {
                for pname in obj.keys() {
                    let regex = Regex::new(pname).map_err(|e| CompileError::InvalidRegex {
                        url: self.up.format("patternProperties"),
                        regex: pname.to_owned(),
                        src: e.into(),
                    })?;
                    let sch = self.enqueue_schema(self.up.ptr.append2("patternProperties", pname));
                    s.pattern_properties.push((regex, sch));
                }
            }
            s.additional_properties = self.enqueue_additional("additionalProperties");
            if let Some(Value::Object(deps)) = self.value("dependencies") {
                s.dependencies = deps
                    .iter()
                    .map(|(k, v)| {
                        let dep = match v {
                            Value::Array(_) => Dependency::Props(to_strings(v)),
                            _ => Dependency::SchemaRef(
                                self.enqueue_schema(self.up.ptr.append2("dependencies", k)),
                            ),
                        };
                        (k.clone(), dep)
                    })
                    .collect();
            }
            if self.version() >= 6 {
                s.contains = self.enqueue_prop("contains");
                s.property_names = self.enqueue_prop("propertyNames");
            }
            if self.version() >= 7 {
                s.if_ = self.enqueue_prop("if");
                if s.if_.is_some() {
                    if !matches!(self.value("if"), Some(Value::Bool(false))) {
                        s.then = self.enqueue_prop("then");
                    }
                    if !matches!(self.value("if"), Some(Value::Bool(true))) {
                        s.else_ = self.enqueue_prop("else");
                    }
                }
            }
            if self.version() >= 2019 {
                s.dependent_schemas = self.enqueue_map("dependentSchemas");
            }
        }

        if self.version() >= 2019
            && self.has_vocab(if self.version() == 2019 {
                "applicator"
            } else {
                "unevaluated"
            })
        {
            s.unevaluated_items = self.enqueue_prop("unevaluatedItems");
            s.unevaluated_properties = self.enqueue_prop("unevaluatedProperties");
        }

        if self.has_vocab("validation") {
            match self.value("type") {
                Some(Value::String(t)) => {
                    if let Some(t) = Type::from_str(t) {
                        s.types.add(t);
                    }
                }
                Some(Value::Array(arr)) => {
                    for t in arr {
                        if let Value::String(t) = t
                            && let Some(t) = Type::from_str(t)
                        {
                            s.types.add(t);
                        }
                    }
                }
                _ => {}
            }
            if let Some(Value::Array(e)) = self.value("enum") {
                s.enum_ = Some(Enum {
                    types: e.iter().map(Type::of).collect(),
                    values: e.clone(),
                });
            }
            s.multiple_of = self.num("multipleOf");
            s.maximum = self.num("maximum");
            s.exclusive_maximum = match self.value("exclusiveMaximum") {
                Some(Value::Bool(true)) => s.maximum.take(),
                Some(Value::Bool(false)) => None,
                _ => self.num("exclusiveMaximum"),
            };
            s.minimum = self.num("minimum");
            s.exclusive_minimum = match self.value("exclusiveMinimum") {
                Some(Value::Bool(true)) => s.minimum.take(),
                Some(Value::Bool(false)) => None,
                _ => self.num("exclusiveMinimum"),
            };
            s.max_length = self.num("maxLength");
            s.min_length = self.num("minLength");
            if let Some(Value::String(p)) = self.value("pattern") {
                s.pattern = Some(Regex::new(p).map_err(|e| CompileError::Bug(e.into()))?);
            }
            s.max_items = self.num("maxItems");
            s.min_items = self.num("minItems");
            s.unique_items = self.bool("uniqueItems");
            s.max_properties = self.num("maxProperties");
            s.min_properties = self.num("minProperties");
            if let Some(req) = self.value("required") {
                s.required = to_strings(req);
            }
            if self.version() >= 6 {
                s.constant = self.value("const").cloned();
            }
            if self.version() >= 2019 {
                if s.contains.is_some() {
                    s.max_contains = self.num("maxContains");
                    s.min_contains = self.num("minContains");
                }
                if let Some(Value::Object(dep_req)) = self.value("dependentRequired") {
                    for (k, v) in dep_req {
                        s.dependent_required.push((k.clone(), to_strings(v)));
                    }
                }
            }
        }

        let fmt_vocab = match self.version().cmp(&2019) {
            Ordering::Less => "core",
            Ordering::Equal => "format",
            Ordering::Greater => "format-assertion",
        };
        if (self.c.assert_format || self.has_vocab(fmt_vocab))
            && let Some(Value::String(format)) = self.value("format")
        {
            s.format = if format == "hostname" && self.version() < 7 {
                Some(Format {
                    name: "hostname",
                    func: validate_legacy_hostname,
                })
            } else {
                self.c
                    .formats
                    .get(format.as_str())
                    .copied()
                    .or_else(|| get_format(format.as_str()))
            };
        }

        if self.version() >= 7 && (self.c.assert_content || self.version() < 2019) {
            if let Some(Value::String(enc)) = self.value("contentEncoding") {
                s.content_encoding = self
                    .c
                    .decoders
                    .get(enc.as_str())
                    .copied()
                    .or_else(|| default_decoder(enc.as_str()));
            }
            if let Some(Value::String(mt)) = self.value("contentMediaType") {
                s.content_media_type = self
                    .c
                    .media_types
                    .get(mt.as_str())
                    .copied()
                    .or_else(|| default_media_type(mt.as_str()));
            }
        }
        if self.version() >= 2019
            && self.c.assert_content
            && s.content_media_type.is_some_and(|mt| mt.json_compatible)
        {
            s.content_schema = self.enqueue_prop("contentSchema");
        }
        Ok(())
    }
}

#[derive(Debug)]
pub enum CompileError {
    ParseUrlError {
        url: String,
        src: Box<dyn Error>,
    },
    LoadUrlError {
        url: String,
        src: Box<dyn Error>,
    },
    UnsupportedUrlScheme {
        url: String,
    },
    InvalidMetaSchemaUrl {
        url: String,
        src: Box<dyn Error>,
    },
    UnsupportedDraft {
        url: String,
    },
    MetaSchemaCycle {
        url: String,
    },
    ValidationError {
        url: String,
        src: ValidationError<'static, 'static>,
    },
    ParseIdError {
        loc: String,
    },
    ParseAnchorError {
        loc: String,
    },
    DuplicateId {
        url: String,
        id: String,
        ptr1: String,
        ptr2: String,
    },
    DuplicateAnchor {
        anchor: String,
        url: String,
        ptr1: String,
        ptr2: String,
    },
    InvalidJsonPointer(String),
    JsonPointerNotFound(String),
    AnchorNotFound {
        url: String,
        reference: String,
    },
    UnsupportedVocabulary {
        url: String,
        vocabulary: String,
    },
    InvalidRegex {
        url: String,
        regex: String,
        src: Box<dyn Error>,
    },
    Bug(Box<dyn Error>),
}

impl Error for CompileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ParseUrlError { src, .. }
            | Self::LoadUrlError { src, .. }
            | Self::InvalidMetaSchemaUrl { src, .. }
            | Self::Bug(src) => Some(src.as_ref()),
            Self::ValidationError { src, .. } => Some(src),
            _ => None,
        }
    }
}

impl Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ParseUrlError { url, src } => {
                if f.alternate() {
                    write!(f, "error parsing url {url}: {src}")
                } else {
                    write!(f, "error parsing {url}")
                }
            }
            Self::LoadUrlError { url, src } => {
                write!(f, "error loading {url}")?;
                if f.alternate() {
                    write!(f, ": {src}")?;
                }
                Ok(())
            }
            Self::UnsupportedUrlScheme { url } => write!(f, "unsupported scheme in {url}"),
            Self::InvalidMetaSchemaUrl { url, src } => {
                write!(f, "invalid $schema in {url}")?;
                if f.alternate() {
                    write!(f, ": {src}")?;
                }
                Ok(())
            }
            Self::UnsupportedDraft { url } => write!(f, "draft {url} is not supported"),
            Self::MetaSchemaCycle { url } => write!(f, "cycle in resolving $schema in {url}"),
            Self::ValidationError { url, src } => {
                write!(f, "{url} is not valid against metaschema")?;
                if f.alternate() {
                    write!(f, ": {src}")?;
                }
                Ok(())
            }
            Self::ParseIdError { loc } => write!(f, "error in parsing id at {loc}"),
            Self::ParseAnchorError { loc } => write!(f, "error in parsing anchor at {loc}"),
            Self::DuplicateId {
                url,
                id,
                ptr1,
                ptr2,
            } => {
                write!(f, "duplicate $id {id} in {url} at {ptr1:?} and {ptr2:?}")
            }
            Self::DuplicateAnchor {
                anchor,
                url,
                ptr1,
                ptr2,
            } => {
                write!(
                    f,
                    "duplicate anchor {anchor:?} in {url} at {ptr1:?} and {ptr2:?}"
                )
            }
            Self::InvalidJsonPointer(loc) => write!(f, "invalid json-pointer {loc}"),
            Self::JsonPointerNotFound(loc) => write!(f, "json-pointer in {loc} not found"),
            Self::AnchorNotFound { url, reference } => {
                write!(
                    f,
                    "anchor in reference {reference} is not found in schema {url}"
                )
            }
            Self::UnsupportedVocabulary { url, vocabulary } => {
                write!(f, "unsupported vocabulary {vocabulary} in {url}")
            }
            Self::InvalidRegex { url, regex, src } => {
                write!(f, "invalid regex {} at {url}", quote(regex))?;
                if f.alternate() {
                    write!(f, ": {src}")?;
                }
                Ok(())
            }
            Self::Bug(src) => write!(
                f,
                "encountered bug in jsonschema compiler. please report: {src}"
            ),
        }
    }
}

fn to_strings(v: &Value) -> Vec<String> {
    match v {
        Value::Array(a) => a
            .iter()
            .filter_map(|t| t.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

#[derive(Default)]
struct Queue {
    schemas: Vec<UrlPtr>,
    roots: HashMap<Url, Root>,
}

impl Queue {
    fn resolve_anchor(&mut self, uf: UrlFrag, roots: &Roots) -> Result<UrlPtr, CompileError> {
        match uf.frag {
            Fragment::JsonPointer(ptr) => Ok(UrlPtr { url: uf.url, ptr }),
            Fragment::Anchor(_) => {
                let root = match roots.get(&uf.url).or_else(|| self.roots.get(&uf.url)) {
                    Some(root) => root,
                    None => {
                        let doc = roots.loader.load(&uf.url)?;
                        let r = roots.create_root(uf.url.clone(), doc)?;
                        self.roots.entry(uf.url).or_insert(r)
                    }
                };
                root.resolve_fragment(&uf.frag)
            }
        }
    }

    fn enqueue_schema(&mut self, schemas: &Schemas, up: UrlPtr) -> SchemaIndex {
        if let Some(sch) = schemas.get_by_loc(&up) {
            return sch.idx;
        }
        if let Some(qindex) = self.schemas.iter().position(|e| *e == up) {
            return SchemaIndex(schemas.size() + qindex);
        }
        self.schemas.push(up);
        SchemaIndex(schemas.size() + self.schemas.len() - 1)
    }
}
