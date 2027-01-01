use std::{
    cell::{Cell, OnceCell, RefCell},
    collections::{HashMap, HashSet},
    error::Error,
    sync::LazyLock,
};

use nanocode_url::Url;
use serde_json::Value;

use crate::{
    UrlPtr,
    compiler::CompileError,
    draft::{Draft, latest},
    util::*,
};

struct AppendList<T> {
    chunks: [OnceCell<Box<[OnceCell<T>]>>; usize::BITS as usize],
    length: Cell<usize>,
}

impl<T> AppendList<T> {
    fn new() -> Self {
        Self {
            chunks: std::array::from_fn(|_| OnceCell::new()),
            length: Cell::new(0),
        }
    }

    const fn locate(index: usize) -> (usize, usize) {
        let pos = index + 1;
        let chunk = (usize::BITS - 1 - pos.leading_zeros()) as usize;
        (chunk, pos - (1 << chunk))
    }

    const fn len(&self) -> usize {
        self.length.get()
    }

    fn push(&self, value: T) {
        let index = self.length.get();
        let (chunk, offset) = Self::locate(index);
        let slots = self.chunks[chunk]
            .get_or_init(|| (0..1usize << chunk).map(|_| OnceCell::new()).collect());
        assert!(slots[offset].set(value).is_ok());
        self.length.set(index + 1);
    }

    fn get(&self, index: usize) -> Option<&T> {
        if index >= self.length.get() {
            return None;
        }
        let (chunk, offset) = Self::locate(index);
        self.chunks[chunk].get()?[offset].get()
    }
}

pub trait UrlLoader {
    fn load(&self, url: &str) -> Result<Value, Box<dyn Error>>;
}

#[derive(Default)]
pub struct SchemeUrlLoader {
    loaders: HashMap<&'static str, Box<dyn UrlLoader>>,
}

impl SchemeUrlLoader {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, scheme: &'static str, url_loader: Box<dyn UrlLoader>) {
        self.loaders.insert(scheme, url_loader);
    }
}

impl UrlLoader for SchemeUrlLoader {
    fn load(&self, url: &str) -> Result<Value, Box<dyn Error>> {
        let url = Url::parse(url)?;
        let Some(loader) = self.loaders.get(url.scheme()) else {
            return Err(CompileError::UnsupportedUrlScheme {
                url: url.as_str().to_owned(),
            }
            .into());
        };
        loader.load(url.as_str())
    }
}

pub(crate) struct DefaultUrlLoader {
    doc_map: RefCell<HashMap<Url, usize>>,
    doc_list: AppendList<Value>,
    loader: Box<dyn UrlLoader>,
}

impl DefaultUrlLoader {
    pub fn new() -> Self {
        Self {
            doc_map: Default::default(),
            doc_list: AppendList::new(),
            loader: Box::new(SchemeUrlLoader::new()),
        }
    }

    pub fn get_doc(&self, url: &Url) -> Option<&Value> {
        self.doc_map
            .borrow()
            .get(url)
            .and_then(|i| self.doc_list.get(*i))
    }

    pub fn add_doc(&self, url: Url, json: Value) {
        if self.get_doc(&url).is_some() {
            return;
        }
        self.doc_list.push(json);
        self.doc_map
            .borrow_mut()
            .insert(url, self.doc_list.len() - 1);
    }

    pub fn use_loader(&mut self, loader: Box<dyn UrlLoader>) {
        self.loader = loader;
    }

    pub(crate) fn load(&self, url: &Url) -> Result<&Value, CompileError> {
        if let Some(doc) = self.get_doc(url) {
            return Ok(doc);
        }
        let doc = if let Some(content) = load_std_meta(url.as_str()) {
            serde_json::from_str::<Value>(content).map_err(|e| CompileError::LoadUrlError {
                url: url.to_string(),
                src: e.into(),
            })?
        } else {
            self.loader
                .load(url.as_str())
                .map_err(|src| CompileError::LoadUrlError {
                    url: url.as_str().to_owned(),
                    src,
                })?
        };
        self.add_doc(url.clone(), doc);
        self.get_doc(url)
            .ok_or(CompileError::Bug("doc must exist".into()))
    }

    pub(crate) fn get_draft(
        &self,
        up: &UrlPtr,
        doc: &Value,
        default_draft: &'static Draft,
        mut cycle: HashSet<Url>,
    ) -> Result<&'static Draft, CompileError> {
        let Some(Value::String(sch)) = doc.as_object().and_then(|o| o.get("$schema")) else {
            return Ok(default_draft);
        };
        if let Some(draft) = Draft::from_url(sch) {
            return Ok(draft);
        }
        let sch = Url::parse(split(sch).0).map_err(|e| CompileError::InvalidMetaSchemaUrl {
            url: up.to_string(),
            src: e.into(),
        })?;
        if up.ptr.is_empty() && sch == up.url {
            return Err(CompileError::UnsupportedDraft { url: sch.into() });
        }
        if !cycle.insert(sch.clone()) {
            return Err(CompileError::MetaSchemaCycle { url: sch.into() });
        }
        let doc = self.load(&sch)?;
        self.get_draft(
            &UrlPtr {
                url: sch,
                ptr: "".into(),
            },
            doc,
            default_draft,
            cycle,
        )
    }

    pub(crate) fn get_meta_vocabs(
        &self,
        doc: &Value,
        draft: &'static Draft,
    ) -> Result<Option<Vec<String>>, CompileError> {
        let Some(Value::String(sch)) = doc.as_object().and_then(|o| o.get("$schema")) else {
            return Ok(None);
        };
        if Draft::from_url(sch).is_some() {
            return Ok(None);
        }
        let (sch_str, _) = split(sch);
        let sch = Url::parse(sch_str).map_err(|e| CompileError::ParseUrlError {
            url: sch_str.to_string(),
            src: e.into(),
        })?;
        draft.get_vocabs(&sch, self.load(&sch)?)
    }
}

pub(crate) static STD_METAFILES: LazyLock<HashMap<&'static str, &'static str>> =
    LazyLock::new(|| {
        HashMap::from([
            (
                "draft-04/schema",
                include_str!("metaschemas/draft-04/schema"),
            ),
            (
                "draft-06/schema",
                include_str!("metaschemas/draft-06/schema"),
            ),
            (
                "draft-07/schema",
                include_str!("metaschemas/draft-07/schema"),
            ),
            (
                "draft/2019-09/schema",
                include_str!("metaschemas/draft/2019-09/schema"),
            ),
            (
                "draft/2019-09/meta/core",
                include_str!("metaschemas/draft/2019-09/meta/core"),
            ),
            (
                "draft/2019-09/meta/applicator",
                include_str!("metaschemas/draft/2019-09/meta/applicator"),
            ),
            (
                "draft/2019-09/meta/validation",
                include_str!("metaschemas/draft/2019-09/meta/validation"),
            ),
            (
                "draft/2019-09/meta/meta-data",
                include_str!("metaschemas/draft/2019-09/meta/meta-data"),
            ),
            (
                "draft/2019-09/meta/format",
                include_str!("metaschemas/draft/2019-09/meta/format"),
            ),
            (
                "draft/2019-09/meta/content",
                include_str!("metaschemas/draft/2019-09/meta/content"),
            ),
            (
                "draft/2020-12/schema",
                include_str!("metaschemas/draft/2020-12/schema"),
            ),
            (
                "draft/2020-12/meta/core",
                include_str!("metaschemas/draft/2020-12/meta/core"),
            ),
            (
                "draft/2020-12/meta/applicator",
                include_str!("metaschemas/draft/2020-12/meta/applicator"),
            ),
            (
                "draft/2020-12/meta/unevaluated",
                include_str!("metaschemas/draft/2020-12/meta/unevaluated"),
            ),
            (
                "draft/2020-12/meta/validation",
                include_str!("metaschemas/draft/2020-12/meta/validation"),
            ),
            (
                "draft/2020-12/meta/meta-data",
                include_str!("metaschemas/draft/2020-12/meta/meta-data"),
            ),
            (
                "draft/2020-12/meta/content",
                include_str!("metaschemas/draft/2020-12/meta/content"),
            ),
            (
                "draft/2020-12/meta/format-annotation",
                include_str!("metaschemas/draft/2020-12/meta/format-annotation"),
            ),
            (
                "draft/2020-12/meta/format-assertion",
                include_str!("metaschemas/draft/2020-12/meta/format-assertion"),
            ),
        ])
    });

fn load_std_meta(url: &str) -> Option<&'static str> {
    let meta = url
        .strip_prefix("http://json-schema.org/")
        .or_else(|| url.strip_prefix("https://json-schema.org/"))?;
    if meta == "schema" {
        return load_std_meta(latest().url);
    }
    STD_METAFILES.get(meta).copied()
}

#[derive(Debug)]
pub(crate) struct Resource {
    pub(crate) ptr: JsonPointer,
    pub(crate) id: Url,
    pub(crate) anchors: HashMap<Anchor, JsonPointer>,
    pub(crate) dynamic_anchors: HashSet<Anchor>,
}

impl Resource {
    pub(crate) fn new(ptr: JsonPointer, id: Url) -> Self {
        Self {
            ptr,
            id,
            anchors: HashMap::new(),
            dynamic_anchors: HashSet::new(),
        }
    }
}

pub(crate) struct Root {
    pub(crate) draft: &'static Draft,
    pub(crate) resources: HashMap<JsonPointer, Resource>,
    pub(crate) url: Url,
    pub(crate) meta_vocabs: Option<Vec<String>>,
}

impl Root {
    pub(crate) fn has_vocab(&self, name: &str) -> bool {
        if self.draft.version < 2019 || name == "core" {
            return true;
        }
        match &self.meta_vocabs {
            Some(vocabs) => vocabs.iter().any(|s| s == name),
            None => self.draft.default_vocabs.contains(&name),
        }
    }

    fn root_resource(&self) -> Result<&Resource, CompileError> {
        self.resources.get("").ok_or_else(|| {
            CompileError::Bug(format!("no root resource found for {}", self.url).into())
        })
    }

    fn resolve_fragment_in(&self, frag: &Fragment, res: &Resource) -> Result<UrlPtr, CompileError> {
        let ptr =
            match frag {
                Fragment::Anchor(anchor) => res.anchors.get(anchor).cloned().ok_or_else(|| {
                    CompileError::AnchorNotFound {
                        url: self.url.to_string(),
                        reference: UrlFrag::format(&res.id, frag.as_str()),
                    }
                })?,
                Fragment::JsonPointer(ptr) => res.ptr.concat(ptr),
            };
        Ok(UrlPtr {
            url: self.url.clone(),
            ptr,
        })
    }

    pub(crate) fn resolve_fragment(&self, frag: &Fragment) -> Result<UrlPtr, CompileError> {
        self.resolve_fragment_in(frag, self.root_resource()?)
    }

    pub(crate) fn resolve(&self, uf: &UrlFrag) -> Result<Option<UrlPtr>, CompileError> {
        let res = if uf.url == self.url {
            self.root_resource()?
        } else {
            let Some(res) = self.resources.values().find(|r| r.id == uf.url) else {
                return Ok(None);
            };
            res
        };
        self.resolve_fragment_in(&uf.frag, res).map(Some)
    }

    pub(crate) fn resource(&self, ptr: &JsonPointer) -> &Resource {
        let mut p = ptr.as_str();
        loop {
            if let Some(res) = self.resources.get(p) {
                return res;
            }
            let Some((prefix, _)) = p.rsplit_once('/') else {
                break;
            };
            p = prefix;
        }
        self.resources.get("").expect("root resource should exist")
    }

    pub(crate) fn base_url(&self, ptr: &JsonPointer) -> &Url {
        &self.resource(ptr).id
    }

    pub(crate) fn add_subschema(
        &mut self,
        doc: &Value,
        ptr: &JsonPointer,
    ) -> Result<(), CompileError> {
        let v = ptr.lookup(doc, &self.url)?;
        let base_url = self.base_url(ptr).clone();
        self.draft
            .collect_resources(v, &base_url, ptr.clone(), &self.url, &mut self.resources)?;
        if !self.resources.contains_key(ptr) {
            let res_ptr = self.resource(ptr).ptr.clone();
            if let Some(res) = self.resources.get_mut(&res_ptr) {
                self.draft.collect_anchors(v, ptr, res, &self.url)?;
            }
        }
        Ok(())
    }
}

pub(crate) struct Roots {
    pub(crate) default_draft: &'static Draft,
    map: HashMap<Url, Root>,
    pub(crate) loader: DefaultUrlLoader,
}

impl Default for Roots {
    fn default() -> Self {
        Self {
            default_draft: latest(),
            map: HashMap::new(),
            loader: DefaultUrlLoader::new(),
        }
    }
}

impl Roots {
    pub(crate) fn get(&self, url: &Url) -> Option<&Root> {
        self.map.get(url)
    }

    pub(crate) fn resolve_fragment(&mut self, uf: UrlFrag) -> Result<UrlPtr, CompileError> {
        self.or_load(uf.url.clone())?;
        self.map
            .get(&uf.url)
            .ok_or_else(|| CompileError::Bug("or_load didn't add".into()))?
            .resolve_fragment(&uf.frag)
    }

    pub(crate) fn ensure_subschema(&mut self, up: &UrlPtr) -> Result<(), CompileError> {
        self.or_load(up.url.clone())?;
        let root = self
            .map
            .get_mut(&up.url)
            .ok_or_else(|| CompileError::Bug("or_load didn't add".into()))?;
        if !root.draft.is_subschema(up.ptr.as_str()) {
            let doc = self.loader.load(&root.url)?;
            let v = up.ptr.lookup(doc, &up.url)?;
            root.draft.validate(up, v)?;
            root.add_subschema(doc, &up.ptr)?;
        }
        Ok(())
    }

    pub(crate) fn or_load(&mut self, url: Url) -> Result<(), CompileError> {
        debug_assert!(url.fragment().is_none(), "trying to add root with fragment");
        if !self.map.contains_key(&url) {
            let doc = self.loader.load(&url)?;
            let r = self.create_root(url.clone(), doc)?;
            self.map.insert(url, r);
        }
        Ok(())
    }

    pub(crate) fn create_root(&self, url: Url, doc: &Value) -> Result<Root, CompileError> {
        let up = UrlPtr {
            url: url.clone(),
            ptr: "".into(),
        };
        let draft = self
            .loader
            .get_draft(&up, doc, self.default_draft, HashSet::new())?;
        let meta_vocabs = self.loader.get_meta_vocabs(doc, draft)?;
        let mut resources = HashMap::new();
        draft.collect_resources(doc, &url, "".into(), &url, &mut resources)?;
        if !matches!(url.host_str(), Some("json-schema.org")) {
            draft.validate(&up, doc)?;
        }
        Ok(Root {
            draft,
            resources,
            url,
            meta_vocabs,
        })
    }

    pub(crate) fn insert(&mut self, roots: &mut HashMap<Url, Root>) {
        self.map.extend(roots.drain());
    }
}
