use std::{
    collections::{HashMap, hash_map::Entry},
    str::FromStr,
    sync::LazyLock,
};

use nanocode_url::Url;
use serde_json::{Map, Value};

use crate::{SchemaIndex, Schemas, compiler::*, loader::Resource, util::*};

const POS_SELF: u8 = 1 << 0;
const POS_PROP: u8 = 1 << 1;
const POS_ITEM: u8 = 1 << 2;

const SUBSCHEMAS: &[(&str, u8, usize)] = &[
    ("definitions", POS_PROP, 4),
    ("not", POS_SELF, 4),
    ("allOf", POS_ITEM, 4),
    ("anyOf", POS_ITEM, 4),
    ("oneOf", POS_ITEM, 4),
    ("properties", POS_PROP, 4),
    ("additionalProperties", POS_SELF, 4),
    ("patternProperties", POS_PROP, 4),
    ("items", POS_SELF | POS_ITEM, 4),
    ("additionalItems", POS_SELF, 4),
    ("dependencies", POS_PROP, 4),
    ("propertyNames", POS_SELF, 6),
    ("contains", POS_SELF, 6),
    ("if", POS_SELF, 7),
    ("then", POS_SELF, 7),
    ("else", POS_SELF, 7),
    ("$defs", POS_PROP, 2019),
    ("dependentSchemas", POS_PROP, 2019),
    ("unevaluatedProperties", POS_SELF, 2019),
    ("unevaluatedItems", POS_SELF, 2019),
    ("contentSchema", POS_SELF, 2019),
    ("prefixItems", POS_ITEM, 2020),
];

pub(crate) static DRAFT4: Draft = Draft {
    version: 4,
    id: "id",
    url: "http://json-schema.org/draft-04/schema",
    vocab_prefix: "",
    all_vocabs: &[],
    default_vocabs: &[],
};

pub(crate) static DRAFT6: Draft = Draft {
    version: 6,
    id: "$id",
    url: "http://json-schema.org/draft-06/schema",
    vocab_prefix: "",
    all_vocabs: &[],
    default_vocabs: &[],
};

pub(crate) static DRAFT7: Draft = Draft {
    version: 7,
    id: "$id",
    url: "http://json-schema.org/draft-07/schema",
    vocab_prefix: "",
    all_vocabs: &[],
    default_vocabs: &[],
};

pub(crate) static DRAFT2019: Draft = Draft {
    version: 2019,
    id: "$id",
    url: "https://json-schema.org/draft/2019-09/schema",
    vocab_prefix: "https://json-schema.org/draft/2019-09/vocab/",
    all_vocabs: &[
        "core",
        "applicator",
        "validation",
        "meta-data",
        "format",
        "content",
    ],
    default_vocabs: &["core", "applicator", "validation"],
};

pub(crate) static DRAFT2020: Draft = Draft {
    version: 2020,
    id: "$id",
    url: "https://json-schema.org/draft/2020-12/schema",
    vocab_prefix: "https://json-schema.org/draft/2020-12/vocab/",
    all_vocabs: &[
        "core",
        "applicator",
        "unevaluated",
        "validation",
        "meta-data",
        "format-annotation",
        "format-assertion",
        "content",
    ],
    default_vocabs: &["core", "applicator", "unevaluated", "validation"],
};

pub(crate) static STD_METASCHEMAS: LazyLock<Schemas> = LazyLock::new(|| {
    let mut schemas = Schemas::new();
    let mut compiler = Compiler::new();
    compiler.enable_format_assertions();
    for url in [
        DRAFT2020.url,
        DRAFT2019.url,
        DRAFT7.url,
        DRAFT6.url,
        DRAFT4.url,
    ] {
        compiler
            .compile(url, &mut schemas)
            .expect("std metaschemas must be compilable");
    }
    schemas
});

pub(crate) fn latest() -> &'static Draft {
    crate::Draft::default().internal()
}

pub(crate) struct Draft {
    pub(crate) version: usize,
    pub(crate) url: &'static str,
    id: &'static str,
    pub(crate) vocab_prefix: &'static str,
    pub(crate) all_vocabs: &'static [&'static str],
    pub(crate) default_vocabs: &'static [&'static str],
}

impl Draft {
    pub(crate) fn from_url(url: &str) -> Option<&'static Self> {
        let (url, frag) = split(url);
        if !frag.is_empty() {
            return None;
        }
        let url = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("https://"))
            .unwrap_or(url);
        match url {
            "json-schema.org/schema" => Some(latest()),
            "json-schema.org/draft/2020-12/schema" => Some(&DRAFT2020),
            "json-schema.org/draft/2019-09/schema" => Some(&DRAFT2019),
            "json-schema.org/draft-07/schema" => Some(&DRAFT7),
            "json-schema.org/draft-06/schema" => Some(&DRAFT6),
            "json-schema.org/draft-04/schema" => Some(&DRAFT4),
            _ => None,
        }
    }

    fn get_schema(&self) -> Option<SchemaIndex> {
        let up = UrlPtr {
            url: Url::parse(self.url)
                .unwrap_or_else(|_| panic!("{} should be valid url", self.url)),
            ptr: "".into(),
        };
        STD_METASCHEMAS.get_by_loc(&up).map(|s| s.idx)
    }

    pub(crate) fn validate(&self, up: &UrlPtr, v: &Value) -> Result<(), CompileError> {
        let Some(sch) = self.get_schema() else {
            return Err(CompileError::Bug(
                format!("no metaschema preloaded for draft {}", self.version).into(),
            ));
        };
        STD_METASCHEMAS
            .validate(v, sch)
            .map_err(|src| CompileError::ValidationError {
                url: up.to_string(),
                src: src.clone_static(),
            })
    }

    fn get_id<'a>(&self, obj: &'a Map<String, Value>) -> Option<&'a str> {
        if self.version < 2019 && obj.contains_key("$ref") {
            return None;
        }
        let Value::String(id) = obj.get(self.id)? else {
            return None;
        };
        let (id, _) = split(id);
        Some(id).filter(|id| !id.is_empty())
    }

    pub(crate) fn get_vocabs(
        &self,
        url: &Url,
        doc: &Value,
    ) -> Result<Option<Vec<String>>, CompileError> {
        if self.version < 2019 {
            return Ok(None);
        }
        let Some(Value::Object(obj)) = doc.as_object().and_then(|o| o.get("$vocabulary")) else {
            return Ok(None);
        };
        let mut vocabs = Vec::new();
        for (vocab, reqd) in obj {
            if let Value::Bool(required) = reqd {
                if let Some(name) = vocab
                    .strip_prefix(self.vocab_prefix)
                    .filter(|name| self.all_vocabs.contains(name))
                {
                    vocabs.push(name.to_owned());
                } else if *required {
                    return Err(CompileError::UnsupportedVocabulary {
                        url: url.as_str().to_owned(),
                        vocabulary: vocab.to_owned(),
                    });
                }
            }
        }
        Ok(Some(vocabs))
    }

    pub(crate) fn collect_anchors(
        &self,
        sch: &Value,
        sch_ptr: &JsonPointer,
        res: &mut Resource,
        url: &Url,
    ) -> Result<(), CompileError> {
        let Value::Object(obj) = sch else {
            return Ok(());
        };
        let mut add_anchor = |anchor: Anchor| match res.anchors.entry(anchor) {
            Entry::Occupied(entry) if entry.get() == sch_ptr => Ok(()),
            Entry::Occupied(entry) => Err(CompileError::DuplicateAnchor {
                url: url.as_str().to_owned(),
                anchor: entry.key().to_string(),
                ptr1: entry.get().to_string(),
                ptr2: sch_ptr.to_string(),
            }),
            entry => {
                entry.or_insert(sch_ptr.to_owned());
                Ok(())
            }
        };
        if self.version < 2019 {
            if obj.contains_key("$ref") {
                return Ok(());
            }
            if let Some(Value::String(id)) = obj.get(self.id) {
                let Ok((_, frag)) = Fragment::split(id) else {
                    return Err(CompileError::ParseAnchorError {
                        loc: UrlFrag::format(url, sch_ptr.as_str()),
                    });
                };
                if let Fragment::Anchor(anchor) = frag {
                    add_anchor(anchor)?;
                }
                return Ok(());
            }
        }
        if self.version >= 2019
            && let Some(Value::String(anchor)) = obj.get("$anchor")
        {
            add_anchor(anchor.as_str().into())?;
        }
        if self.version >= 2020
            && let Some(Value::String(anchor)) = obj.get("$dynamicAnchor")
        {
            add_anchor(anchor.as_str().into())?;
            res.dynamic_anchors.insert(anchor.as_str().into());
        }
        Ok(())
    }

    pub(crate) fn collect_resources(
        &self,
        sch: &Value,
        base: &Url,
        sch_ptr: JsonPointer,
        url: &Url,
        resources: &mut HashMap<JsonPointer, Resource>,
    ) -> Result<(), CompileError> {
        if resources.contains_key(&sch_ptr) {
            return Ok(());
        }
        if sch.is_boolean() {
            if sch_ptr.is_empty() {
                resources.insert(sch_ptr.clone(), Resource::new(sch_ptr, base.clone()));
            }
            return Ok(());
        }
        let Value::Object(obj) = sch else {
            return Ok(());
        };
        let mut base = base;
        let tmp;
        let res = if let Some(id) = self.get_id(obj) {
            let Ok(id) = UrlFrag::join(base, id) else {
                return Err(CompileError::ParseIdError {
                    loc: UrlFrag::format(url, sch_ptr.as_str()),
                });
            };
            tmp = id.url;
            base = &tmp;
            Some(Resource::new(sch_ptr.clone(), base.clone()))
        } else if sch_ptr.is_empty() {
            Some(Resource::new(sch_ptr.clone(), base.clone()))
        } else {
            None
        };
        if let Some(res) = res {
            if let Some(dup) = resources.values().find(|r| r.id == *base) {
                return Err(CompileError::DuplicateId {
                    url: url.to_string(),
                    id: base.to_string(),
                    ptr1: res.ptr.to_string(),
                    ptr2: dup.ptr.to_string(),
                });
            }
            resources.insert(sch_ptr.clone(), res);
        }
        if let Some(res) = resources.values_mut().find(|r| r.id == *base) {
            self.collect_anchors(sch, &sch_ptr, res, url)?;
        } else {
            debug_assert!(false, "base resource must exist");
        }
        for &(kw, pos, min_v) in SUBSCHEMAS {
            if min_v > self.version {
                continue;
            }
            let Some(v) = obj.get(kw) else {
                continue;
            };
            if pos & POS_SELF != 0 {
                self.collect_resources(v, base, sch_ptr.append(kw), url, resources)?;
            }
            if pos & POS_ITEM != 0
                && let Value::Array(arr) = v
            {
                for (i, item) in arr.iter().enumerate() {
                    self.collect_resources(
                        item,
                        base,
                        sch_ptr.append2(kw, &i.to_string()),
                        url,
                        resources,
                    )?;
                }
            }
            if pos & POS_PROP != 0
                && let Value::Object(map) = v
            {
                for (pname, pvalue) in map {
                    self.collect_resources(
                        pvalue,
                        base,
                        sch_ptr.append2(kw, pname),
                        url,
                        resources,
                    )?;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn is_subschema(&self, ptr: &str) -> bool {
        if ptr.is_empty() {
            return true;
        }
        fn split_tok(p: &str) -> (&str, &str) {
            let p = &p[1..];
            p.find('/').map_or((p, ""), |i| (&p[..i], &p[i..]))
        }
        let (tok, rest) = split_tok(ptr);
        let Some(&(_, pos, _)) = SUBSCHEMAS
            .iter()
            .find(|&&(kw, _, min_v)| min_v <= self.version && kw == tok)
        else {
            return false;
        };
        if pos & POS_SELF != 0 && self.is_subschema(rest) {
            return true;
        }
        if !rest.is_empty() {
            let (next_tok, next_rest) = split_tok(rest);
            if pos & POS_PROP != 0 && self.is_subschema(next_rest) {
                return true;
            }
            if pos & POS_ITEM != 0
                && usize::from_str(next_tok).is_ok()
                && self.is_subschema(next_rest)
            {
                return true;
            }
        }
        false
    }
}
