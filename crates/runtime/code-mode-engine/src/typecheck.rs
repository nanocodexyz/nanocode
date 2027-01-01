use serde_json::Value;

use crate::{
    cell::CellTools,
    schema::{AdditionalProps, CompiledSchema, PropRule, TypeMask},
};

const MAX_DEPTH: u32 = 64;

#[derive(Clone, Debug, PartialEq)]
enum AdditionalTy {
    AllowAny,
    Deny,
    Typed(Box<Ty>),
}

#[derive(Clone, Debug, PartialEq)]
struct PropTy(Box<str>, Ty, bool);

#[derive(Clone, Debug, PartialEq)]
struct ObjTy {
    props: Vec<PropTy>,
    additional: AdditionalTy,
    closed: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum Ty {
    Any,
    Null,
    Undefined,
    Bool,
    Int,
    Number,
    String,
    StrLit(Box<str>),
    Array(Box<Self>),
    Tuple(Box<[Self]>),
    Promise(Box<Self>),
    Object(ObjTy),
    Union(Box<[Self]>),
    Func(Vec<(Box<str>, Self)>, Box<Self>),
}

fn closed_obj(props: Vec<PropTy>) -> Ty {
    Ty::Object(ObjTy {
        props,
        additional: AdditionalTy::Deny,
        closed: true,
    })
}

fn missing_prop(line: u32, prop: &str, desc: &str) -> String {
    format!("TypeError at line {line}: property '{prop}' does not exist on type {desc}")
}

fn merge_prop(props: &mut Vec<PropTy>, incoming: PropTy) {
    if let Some(ex) = props.iter_mut().find(|p| p.0 == incoming.0) {
        ex.1 = incoming.1;
    } else {
        props.push(incoming);
    }
}

fn has_word(list: &str, needle: &str) -> bool {
    list.split_whitespace().any(|w| w == needle)
}

fn lookup_method(prop: &str, groups: &[(&str, Ty)]) -> Option<Ty> {
    groups
        .iter()
        .find_map(|(names, ret)| has_word(names, prop).then(|| Ty::func_ret(ret.clone())))
}

fn prim_prop(ty: &Ty, prop: &str) -> Option<Ty> {
    match ty {
        Ty::String | Ty::StrLit(_) if prop == "length" => Some(Ty::Number),
        Ty::String | Ty::StrLit(_) => lookup_method(
            prop,
            &[
                (
                    "trim trimStart trimEnd trimLeft trimRight slice substring substr toLowerCase toUpperCase toLocaleLowerCase toLocaleUpperCase replace replaceAll padStart padEnd repeat charAt concat normalize at toString valueOf",
                    Ty::String,
                ),
                ("split", Ty::arr(Ty::String)),
                ("includes startsWith endsWith", Ty::Bool),
                (
                    "indexOf lastIndexOf search charCodeAt codePointAt localeCompare",
                    Ty::Number,
                ),
                ("match matchAll", Ty::Any),
            ],
        ),
        Ty::Array(_) | Ty::Tuple(_) if prop == "length" => Some(Ty::Number),
        Ty::Array(_) | Ty::Tuple(_) => {
            let elem = ty.elem_ty().unwrap_or(Ty::Any);
            lookup_method(
                prop,
                &[
                    ("join toString toLocaleString", Ty::String),
                    ("includes some every", Ty::Bool),
                    (
                        "indexOf lastIndexOf findIndex findLastIndex push unshift",
                        Ty::Number,
                    ),
                    (
                        "pop shift at find findLast",
                        Ty::union(vec![elem.clone(), Ty::Undefined]),
                    ),
                    (
                        "slice filter concat reverse toReversed sort toSorted splice toSpliced fill copyWithin with",
                        Ty::arr(elem),
                    ),
                    ("forEach", Ty::Undefined),
                    (
                        "map flatMap reduce reduceRight flat entries keys values",
                        Ty::Any,
                    ),
                ],
            )
        }
        Ty::Int | Ty::Number => lookup_method(
            prop,
            &[
                (
                    "toFixed toExponential toPrecision toString toLocaleString",
                    Ty::String,
                ),
                ("valueOf", Ty::Number),
            ],
        ),
        Ty::Bool => lookup_method(prop, &[("toString", Ty::String), ("valueOf", Ty::Bool)]),
        _ => None,
    }
}

impl Ty {
    fn arr(inner: Self) -> Self {
        Self::Array(Box::new(inner))
    }

    fn promise(inner: Self) -> Self {
        Self::Promise(Box::new(inner))
    }

    fn elem_ty(&self) -> Option<Self> {
        match self {
            Self::Array(e) => Some(e.as_ref().clone()),
            Self::Tuple(es) => Some(Self::union(es.to_vec())),
            _ => None,
        }
    }

    fn any_func() -> Self {
        Self::func_ret(Self::Any)
    }

    fn func_ret(ret: Self) -> Self {
        Self::Func(Vec::new(), Box::new(ret))
    }

    fn from_schema(schema: &CompiledSchema, is_output: bool, depth: u32) -> Self {
        if depth >= MAX_DEPTH {
            return Self::Any;
        }
        let sub = |s| Self::from_schema(s, is_output, depth + 1);
        let branches = if !schema.any_of.is_empty() {
            &schema.any_of[..]
        } else {
            &schema.one_of[..]
        };
        if !branches.is_empty() {
            return Self::union(branches.iter().map(sub).collect());
        }
        if let Some(val) = &schema.const_value {
            return Self::from_json(val);
        }
        if let Some(allowed) = &schema.enum_values {
            return Self::union(allowed.iter().map(Self::from_json).collect());
        }
        let mask = schema.types;
        let explicit = !mask.is_any();
        let has_add = !matches!(
            schema.additional,
            AdditionalProps::Allow | AdditionalProps::Implicit
        );
        if !explicit
            && schema.properties.is_empty()
            && schema.items.is_none()
            && schema.prefix_items.is_empty()
            && !has_add
        {
            return Self::Any;
        }
        let mut arms = Vec::new();
        if explicit {
            for (bit, ty) in [
                (TypeMask::NULL, Self::Null),
                (TypeMask::BOOL, Self::Bool),
                (TypeMask::STR, Self::String),
            ] {
                if mask.allows(bit) {
                    arms.push(ty);
                }
            }
            if mask.allows(TypeMask::NUM) {
                arms.push(Self::Number);
            } else if mask.allows(TypeMask::INT) {
                arms.push(Self::Int);
            }
        }
        if (explicit && mask.allows(TypeMask::ARR))
            || schema.items.is_some()
            || !schema.prefix_items.is_empty()
        {
            arms.push(if !schema.prefix_items.is_empty() {
                Self::Tuple(schema.prefix_items.iter().map(sub).collect())
            } else {
                Self::arr(schema.items.as_deref().map_or(Self::Any, sub))
            });
        }
        if (explicit && mask.allows(TypeMask::OBJ)) || !schema.properties.is_empty() || has_add {
            let props: Vec<_> = schema
                .properties
                .iter()
                .map(|(k, v)| PropTy(k.clone(), sub(v), !schema.required.iter().any(|r| r == k)))
                .collect();
            let (additional, closed) = match &schema.additional {
                AdditionalProps::Deny => (AdditionalTy::Deny, true),
                AdditionalProps::Implicit if is_output && !props.is_empty() => {
                    (AdditionalTy::Deny, true)
                }
                AdditionalProps::Allow | AdditionalProps::Implicit => {
                    (AdditionalTy::AllowAny, false)
                }
                AdditionalProps::Schema(s) => (AdditionalTy::Typed(Box::new(sub(s))), false),
            };
            arms.push(Self::Object(ObjTy {
                props,
                additional,
                closed,
            }));
        }
        Self::union(arms)
    }

    fn from_json(v: &Value) -> Self {
        match v {
            Value::Null => Self::Null,
            Value::Bool(_) => Self::Bool,
            Value::Number(n) if n.is_i64() || n.is_u64() => Self::Int,
            Value::Number(_) => Self::Number,
            Value::String(s) => Self::StrLit(s.as_str().into()),
            Value::Array(_) => Self::arr(Self::Any),
            Value::Object(_) => Self::Object(ObjTy {
                props: Vec::new(),
                additional: AdditionalTy::AllowAny,
                closed: false,
            }),
        }
    }

    fn union(items: Vec<Self>) -> Self {
        let mut flat = Vec::new();
        for item in items {
            let mut push = |t: Self| {
                if !flat.contains(&t) {
                    flat.push(t);
                }
            };
            match item {
                Self::Union(inner) => inner.into_vec().into_iter().for_each(push),
                other => push(other),
            }
        }
        match flat.len() {
            0 => Self::Any,
            1 => flat.pop().unwrap_or(Self::Any),
            _ => Self::Union(flat.into_boxed_slice()),
        }
    }

    fn unwrap_promise(&self) -> Self {
        match self {
            Self::Promise(inner) => inner.as_ref().clone(),
            Self::Union(arms) => Self::union(arms.iter().map(Self::unwrap_promise).collect()),
            other => other.clone(),
        }
    }

    fn strip_nullish(&self) -> Self {
        let Self::Union(arms) = self else {
            return self.clone();
        };
        let kept: Vec<_> = arms
            .iter()
            .filter(|t| !matches!(t, Self::Null | Self::Undefined))
            .cloned()
            .collect();
        if kept.is_empty() {
            Self::Undefined
        } else {
            Self::union(kept)
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Any => "any".into(),
            Self::Null => "null".into(),
            Self::Undefined => "undefined".into(),
            Self::Bool => "boolean".into(),
            Self::Int => "integer".into(),
            Self::Number => "number".into(),
            Self::String => "string".into(),
            Self::StrLit(s) => format!("\"{s}\""),
            Self::Array(e) => format!("{}[]", e.describe()),
            Self::Tuple(es) => format!(
                "[{}]",
                es.iter().map(Self::describe).collect::<Vec<_>>().join(", ")
            ),
            Self::Promise(i) => format!("Promise<{}>", i.describe()),
            Self::Object(obj) if obj.props.is_empty() => "object".into(),
            Self::Object(obj) => {
                let lim = obj.props.len().min(8);
                let mut parts: Vec<_> = obj.props[..lim]
                    .iter()
                    .map(|p| format!("{}{}", p.0, if p.2 { "?" } else { "" }))
                    .collect();
                if obj.props.len() > lim {
                    parts.push(format!("... +{} more", obj.props.len() - lim));
                }
                format!("{{ {} }}", parts.join(", "))
            }
            Self::Union(arms) => arms
                .iter()
                .map(Self::describe)
                .collect::<Vec<_>>()
                .join(" | "),
            Self::Func(..) => "function".into(),
        }
    }

    fn is_assignable_to(&self, target: &Self, depth: u32) -> bool {
        if depth >= MAX_DEPTH || matches!(self, Self::Any) || matches!(target, Self::Any) {
            return true;
        }
        let d = depth + 1;
        if let Self::Union(src) = self {
            return src.iter().all(|a| a.is_assignable_to(target, d));
        }
        if let Self::Union(dst) = target {
            return dst.iter().any(|a| self.is_assignable_to(a, d));
        }
        match (self, target) {
            (Self::Null, Self::Null)
            | (Self::Undefined, Self::Undefined)
            | (Self::Bool, Self::Bool)
            | (Self::Int | Self::Number, Self::Int | Self::Number)
            | (Self::String | Self::StrLit(_), Self::String)
            | (Self::Func(..), Self::Func(..)) => true,
            (Self::StrLit(a), Self::StrLit(b)) => a == b,
            (Self::Array(a), Self::Array(b)) | (Self::Promise(a), Self::Promise(b)) => {
                a.is_assignable_to(b, d)
            }
            (Self::Tuple(es), Self::Array(b)) => es.iter().all(|e| e.is_assignable_to(b, d)),
            (Self::Tuple(a), Self::Tuple(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.is_assignable_to(y, d))
            }
            (Self::Object(src), Self::Object(dst)) => dst.props.iter().all(|req| {
                src.props
                    .iter()
                    .find(|p| p.0 == req.0)
                    .map_or(req.2 || !src.closed, |f| f.1.is_assignable_to(&req.1, d))
            }),
            _ => false,
        }
    }

    fn check_against_schema(
        &self,
        schema: &CompiledSchema,
        is_root: bool,
        depth: u32,
    ) -> Result<(), String> {
        if depth >= MAX_DEPTH || matches!(self, Self::Any) {
            return Ok(());
        }
        if let Self::Union(arms) = self {
            return arms
                .iter()
                .try_for_each(|a| a.check_against_schema(schema, is_root, depth + 1));
        }
        for branches in [&schema.any_of[..], &schema.one_of[..]] {
            if !branches.is_empty() {
                return branches
                    .iter()
                    .any(|s| self.check_against_schema(s, is_root, depth + 1).is_ok())
                    .then_some(())
                    .ok_or_else(|| {
                        format!(
                            "type '{}' does not match any allowed variant",
                            self.describe()
                        )
                    });
            }
        }
        let mask = schema.types;
        if !mask.is_any() {
            let ok = match self {
                Self::Any => true,
                Self::Null => mask.allows(TypeMask::NULL),
                Self::Bool => mask.allows(TypeMask::BOOL),
                Self::Int | Self::Number => mask.allows(TypeMask::INT | TypeMask::NUM),
                Self::String | Self::StrLit(_) => mask.allows(TypeMask::STR),
                Self::Array(_) | Self::Tuple(_) => mask.allows(TypeMask::ARR),
                Self::Object(_) => mask.allows(TypeMask::OBJ),
                _ => false,
            };
            if !ok {
                return Err(format!(
                    "expected {}, got {}",
                    mask.describe(),
                    self.describe()
                ));
            }
        }
        if let Self::StrLit(s) = self {
            if let Some(Value::String(exp)) = &schema.const_value
                && s.as_ref() != exp
            {
                return Err(format!("expected \"{exp}\", got \"{s}\""));
            }
            if let Some(allowed) = &schema.enum_values
                && !allowed.iter().any(|v| v.as_str() == Some(s.as_ref()))
            {
                return Err(format!("\"{s}\" is not an allowed enum value"));
            }
        }
        let check = |ty: &Self, s: &CompiledSchema| ty.check_against_schema(s, false, depth + 1);
        if let Self::Object(obj) = self {
            if obj.closed {
                for req in &schema.required {
                    if !obj.props.iter().any(|p| p.0.as_ref() == req.as_ref()) {
                        return Err(format!("missing required property '{req}'"));
                    }
                }
            }
            for p in &obj.props {
                match schema.property_rule(&p.0, is_root) {
                    PropRule::Schema(sub) => {
                        check(&p.1, sub).map_err(|e| format!("{}: {e}", p.0))?
                    }
                    PropRule::HandRouting
                        if !matches!(p.1, Self::Any | Self::String | Self::StrLit(_)) =>
                    {
                        return Err("hand: expected string for hand routing".into());
                    }
                    PropRule::Deny => return Err(format!("unknown property '{}'", p.0)),
                    _ => {}
                }
            }
        }
        if let Some(item_schema) = &schema.items {
            match self {
                Self::Array(e) => check(e, item_schema).map_err(|e| format!("[]: {e}"))?,
                Self::Tuple(es) => {
                    for (idx, e) in es.iter().enumerate() {
                        check(e, item_schema).map_err(|e| format!("[{idx}]: {e}"))?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn property(&self, prop: &str, opt: bool, line: u32) -> Result<Self, String> {
        let is_proto = has_word(
            "toString valueOf hasOwnProperty isPrototypeOf propertyIsEnumerable toLocaleString constructor",
            prop,
        );
        match self {
            Self::Any => Ok(Self::Any),
            Self::Promise(_) if matches!(prop, "then" | "catch" | "finally") => {
                Ok(Self::any_func())
            }
            Self::Promise(_) => Err(format!(
                "TypeError at line {line}: property '{prop}' does not exist on {} (did you forget 'await'?)",
                self.describe()
            )),
            Self::Null | Self::Undefined if opt => Ok(Self::Undefined),
            Self::Null | Self::Undefined => Err(format!(
                "TypeError at line {line}: cannot read property '{prop}' of {}",
                self.describe()
            )),
            Self::Object(obj) => {
                if let Some(found) = obj.props.iter().find(|p| p.0.as_ref() == prop) {
                    return Ok(found.1.clone());
                }
                if is_proto {
                    return Ok(Self::any_func());
                }
                match &obj.additional {
                    AdditionalTy::AllowAny => Ok(Self::Any),
                    AdditionalTy::Typed(t) => Ok(t.as_ref().clone()),
                    AdditionalTy::Deny => Err(missing_prop(line, prop, &self.describe())),
                }
            }
            Self::Func(..) => Ok(match prop {
                "name" => Self::String,
                "length" => Self::Number,
                "call" | "apply" | "bind" | "toString" => Self::any_func(),
                _ => Self::Any,
            }),
            Self::Union(arms) => {
                if arms.iter().any(|a| matches!(a, Self::Any)) {
                    return Ok(Self::Any);
                }
                let (mut found, mut first_err) = (Vec::new(), None);
                for arm in arms
                    .iter()
                    .filter(|a| !matches!(a, Self::Null | Self::Undefined))
                {
                    match arm.property(prop, opt, line) {
                        Ok(ty) => found.push(ty),
                        Err(err) if first_err.is_none() => first_err = Some(err),
                        Err(_) => {}
                    }
                }
                if !found.is_empty() {
                    Ok(Self::union(found))
                } else if opt {
                    Ok(Self::Undefined)
                } else {
                    Err(first_err.unwrap_or_else(|| missing_prop(line, prop, &self.describe())))
                }
            }
            _ => {
                if let Some(ty) = prim_prop(self, prop) {
                    Ok(ty)
                } else if is_proto {
                    Ok(Self::any_func())
                } else {
                    let desc = match self {
                        Self::String | Self::StrLit(_) => "string".into(),
                        Self::Int | Self::Number => "number".into(),
                        Self::Bool => "boolean".into(),
                        Self::Tuple(es) => format!("{}[]", Self::union(es.to_vec()).describe()),
                        _ => self.describe(),
                    };
                    Err(missing_prop(line, prop, &desc))
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TokKind {
    Ident(Box<str>),
    Str(Box<str>),
    Int(i64),
    Float(f64),
    Punct(u8),
    OptDot,
    Spread,
    Nullish,
    Arrow,
    EqEq,
    BangEq,
    Cmp,
    AmpAmp,
    PipePipe,
    IncDec,
    MulOp,
    AssignOp,
    Template(Vec<Vec<Tok>>),
    Regex,
    Eof,
}

use TokKind::*;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Tok {
    pub(crate) kind: TokKind,
    pub(crate) line: u32,
}

pub(crate) fn lex(src: &str) -> Vec<Tok> {
    let mut lexer = Lexer {
        bytes: src.as_bytes(),
        pos: 0,
        line: 1,
    };
    let mut out = Vec::with_capacity(src.len() / 4 + 8);
    lexer.lex_until(&mut out, false);
    out.push(Tok {
        kind: Eof,
        line: lexer.line,
    });
    out
}

struct Lexer<'a> {
    bytes: &'a [u8],
    pos: usize,
    line: u32,
}

impl<'a> Lexer<'a> {
    fn peek_at(&self, off: usize) -> Option<u8> {
        self.bytes.get(self.pos.saturating_add(off)).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek_at(0)?;
        self.pos += 1;
        self.line += u32::from(b == b'\n');
        Some(b)
    }

    fn eat(&mut self, expected: u8) -> bool {
        (self.peek_at(0) == Some(expected))
            .then(|| self.bump())
            .is_some()
    }

    fn pick(&mut self, ch: u8, yes: TokKind, no: TokKind) -> TokKind {
        if self.eat(ch) { yes } else { no }
    }

    fn bump_while(&mut self, pred: impl Fn(u8) -> bool) {
        while self.peek_at(0).is_some_and(&pred) {
            self.bump();
        }
    }

    fn lex_until(&mut self, out: &mut Vec<Tok>, stop_at_rbrace: bool) {
        let (mut brace_depth, mut regex_ok) = (0u32, true);
        while let Some(b) = self.peek_at(0) {
            let line = self.line;
            let kind = match b {
                b' ' | b'\t' | b'\r' | b'\n' => {
                    self.bump();
                    continue;
                }
                b'/' if self.peek_at(1) == Some(b'/') => {
                    while self.bump().is_some_and(|c| c != b'\n') {}
                    continue;
                }
                b'/' if self.peek_at(1) == Some(b'*') => {
                    self.pos += 2;
                    while let Some(c) = self.bump() {
                        if c == b'*' && self.eat(b'/') {
                            break;
                        }
                    }
                    continue;
                }
                b'/' if regex_ok => {
                    self.bump();
                    let mut in_class = false;
                    while let Some(c) = self.bump() {
                        match c {
                            b'\\' => {
                                self.bump();
                            }
                            b'[' | b']' => in_class = c == b'[',
                            b'\n' => break,
                            b'/' if !in_class => break,
                            _ => {}
                        }
                    }
                    self.bump_while(|c| c.is_ascii_alphabetic());
                    Regex
                }
                b'\'' | b'"' => {
                    self.bump();
                    let mut s = String::new();
                    while let Some(c) = self.bump() {
                        if c == b {
                            break;
                        }
                        match c {
                            b'\\' => match self.bump() {
                                Some(b'n') => s.push('\n'),
                                Some(b'r') => s.push('\r'),
                                Some(b't') => s.push('\t'),
                                Some(o) => s.push(o as char),
                                None => break,
                            },
                            _ => s.push(c as char),
                        }
                    }
                    Str(s.into_boxed_str())
                }
                b'`' => {
                    self.bump();
                    let mut exprs = Vec::new();
                    while let Some(c) = self.bump() {
                        match c {
                            b'`' => break,
                            b'\\' => {
                                self.bump();
                            }
                            b'$' if self.eat(b'{') => {
                                let mut inner = Vec::new();
                                self.lex_until(&mut inner, true);
                                inner.push(Tok {
                                    kind: Eof,
                                    line: self.line,
                                });
                                exprs.push(inner);
                            }
                            _ => {}
                        }
                    }
                    Template(exprs)
                }
                b'0'..=b'9' => self.scan_number(),
                c if c.is_ascii_alphabetic() || c == b'_' || c == b'$' => {
                    let start = self.pos;
                    self.bump_while(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'$');
                    Ident(
                        std::str::from_utf8(&self.bytes[start..self.pos])
                            .unwrap_or("")
                            .into(),
                    )
                }
                b'{' => {
                    self.bump();
                    brace_depth += 1;
                    Punct(b'{')
                }
                b'}' => {
                    self.bump();
                    if stop_at_rbrace && brace_depth == 0 {
                        return;
                    }
                    brace_depth = brace_depth.saturating_sub(1);
                    Punct(b'}')
                }
                _ => self.scan_punct(),
            };
            regex_ok = match &kind {
                Ident(s) => has_word(
                    "return throw case typeof void delete in of instanceof new await yield else",
                    s,
                ),
                Str(_) | Template(_) | Int(_) | Float(_) | Regex | Punct(b')' | b']') => false,
                _ => true,
            };
            out.push(Tok { kind, line });
        }
    }

    fn scan_number(&mut self) -> TokKind {
        let (start, is_digit) = (self.pos, |c: u8| c.is_ascii_digit() || c == b'_');
        if self.peek_at(0) == Some(b'0')
            && matches!(
                self.peek_at(1),
                Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
            )
        {
            self.pos += 2;
            self.bump_while(|c| c.is_ascii_hexdigit() || c == b'_');
            self.eat(b'n');
            return Int(0);
        }
        self.bump_while(is_digit);
        if self.peek_at(0) == Some(b'.') && self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) {
            self.bump();
            self.bump_while(is_digit);
        }
        if matches!(self.peek_at(0), Some(b'e' | b'E')) {
            self.bump();
            let _ = self.eat(b'+') || self.eat(b'-');
            self.bump_while(is_digit);
        }
        if self.eat(b'n') {
            return Int(0);
        }
        let clean = std::str::from_utf8(&self.bytes[start..self.pos])
            .unwrap_or("0")
            .replace('_', "");
        if clean.contains(['.', 'e', 'E']) {
            Float(clean.parse().unwrap_or(0.0))
        } else {
            Int(clean.parse().unwrap_or(0))
        }
    }

    fn scan_punct(&mut self) -> TokKind {
        let Some(b) = self.bump() else { return Eof };
        match b {
            b'(' | b')' | b'[' | b']' | b',' | b':' | b';' => Punct(b),
            b'.' if self.peek_at(0) == Some(b'.') && self.peek_at(1) == Some(b'.') => {
                self.pos += 2;
                Spread
            }
            b'?' if self.peek_at(0) == Some(b'.')
                && !self.peek_at(1).is_some_and(|c| c.is_ascii_digit()) =>
            {
                self.bump();
                OptDot
            }
            b'?' if self.eat(b'?') => self.pick(b'=', AssignOp, Nullish),
            b'=' if self.eat(b'>') => Arrow,
            b'=' | b'!' if self.eat(b'=') => {
                self.eat(b'=');
                if b == b'=' { EqEq } else { BangEq }
            }
            b'<' if self.eat(b'=') => Cmp,
            b'<' if self.eat(b'<') => self.pick(b'=', AssignOp, Punct(b'<')),
            b'>' => self.pick(b'=', Cmp, Punct(b'>')),
            b'&' | b'|' => {
                let tok = if self.eat(b) {
                    if b == b'&' { AmpAmp } else { PipePipe }
                } else {
                    Punct(b)
                };
                self.pick(b'=', AssignOp, tok)
            }
            b'+' | b'-' if self.eat(b'=') => AssignOp,
            b'+' | b'-' => self.pick(b, IncDec, Punct(b)),
            b'*' | b'/' | b'%' => {
                if b == b'*' {
                    self.eat(b'*');
                }
                self.pick(b'=', AssignOp, MulOp)
            }
            b'.' | b'?' | b'=' | b'!' | b'<' => Punct(b),
            _ => MulOp,
        }
    }
}

#[derive(Clone)]
struct Binding {
    name: Box<str>,
    ty: Ty,
    explicit: bool,
}

type GuardPair = (Vec<(Box<str>, Ty)>, Vec<(Box<str>, Ty)>);

struct Checker<'a> {
    toks: Vec<Tok>,
    pos: usize,
    depth: u32,
    tools: &'a CellTools,
    scopes: Vec<Vec<Binding>>,
    type_aliases: Vec<(Box<str>, Ty)>,
    return_stack: Vec<Option<Ty>>,
}

impl<'a> Checker<'a> {
    fn new(toks: Vec<Tok>, tools: &'a CellTools) -> Self {
        let mut root = vec![Binding {
            name: "ALL_TOOLS".into(),
            ty: Ty::arr(closed_obj(vec![
                PropTy("name".into(), Ty::String, false),
                PropTy("description".into(), Ty::String, false),
            ])),
            explicit: true,
        }];
        root.extend(
            "text image audio generatedImage store load copy notify exit yield_control setTimeout clearTimeout require fetch structuredClone"
                .split_whitespace()
                .map(|n| Binding { name: n.into(), ty: Ty::any_func(), explicit: false }),
        );
        Self {
            toks,
            pos: 0,
            depth: 0,
            tools,
            scopes: vec![root],
            type_aliases: Vec::new(),
            return_stack: Vec::new(),
        }
    }

    fn peek(&self) -> &TokKind {
        self.peek_at(0)
    }

    fn peek_at(&self, off: usize) -> &TokKind {
        self.toks
            .get(self.pos.saturating_add(off))
            .map_or(&Eof, |t| &t.kind)
    }

    fn line(&self) -> u32 {
        self.toks.get(self.pos).map_or(1, |t| t.line)
    }

    fn at(&self, b: u8) -> bool {
        self.peek() == &Punct(b)
    }

    fn is_eof(&self) -> bool {
        matches!(self.peek(), Eof)
    }

    fn bump(&mut self) -> Tok {
        let tok = self.toks.get(self.pos).cloned().unwrap_or(Tok {
            kind: Eof,
            line: self.line(),
        });
        self.pos = (self.pos + 1).min(self.toks.len());
        tok
    }

    fn bump_ident(&mut self) -> Option<Box<str>> {
        matches!(self.peek(), Ident(_)).then(|| match self.bump().kind {
            Ident(s) => s,
            _ => unreachable!(),
        })
    }

    fn bump_key(&mut self, allow_int: bool) -> Option<Box<str>> {
        match self.peek().clone() {
            Ident(s) | Str(s) => {
                self.bump();
                Some(s)
            }
            Int(n) if allow_int => {
                self.bump();
                Some(n.to_string().into_boxed_str())
            }
            _ => None,
        }
    }

    fn is_ident(&self, expected: &str) -> bool {
        matches!(self.peek(), Ident(s) if s.as_ref() == expected)
    }

    fn eat_id(&mut self, expected: &str) -> bool {
        self.is_ident(expected).then(|| self.bump()).is_some()
    }

    fn eat(&mut self, kind: &TokKind) -> bool {
        (self.peek() == kind).then(|| self.bump()).is_some()
    }

    fn eat_p(&mut self, b: u8) -> bool {
        self.eat(&Punct(b))
    }

    fn eat_type_ann(&mut self) -> Option<Ty> {
        self.eat_p(b':').then(|| self.parse_type_expr())
    }

    fn check_paren(&mut self) -> Result<(), String> {
        if self.eat_p(b'(') {
            self.check_expr()?;
            self.eat_p(b')');
        }
        Ok(())
    }

    fn parse_list<T>(
        &mut self,
        open: u8,
        close: u8,
        allow_semi: bool,
        mut item: impl FnMut(&mut Self) -> Result<Option<T>, String>,
    ) -> Result<Vec<T>, String> {
        self.eat_p(open);
        let mut out = Vec::new();
        while !self.is_eof() && !self.at(close) {
            let start = self.pos;
            if let Some(v) = item(self)? {
                out.push(v);
            }
            let sep = self.eat_p(b',') || (allow_semi && self.eat_p(b';'));
            if self.pos == start {
                self.bump();
            } else if !sep && !allow_semi {
                break;
            }
        }
        self.eat_p(close);
        Ok(out)
    }

    fn push_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn pop_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.scopes.pop();
        }
    }

    fn with_guards<T>(
        &mut self,
        guards: &[(Box<str>, Ty)],
        f: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        if guards.is_empty() {
            return f(self);
        }
        self.push_scope();
        for (n, ty) in guards {
            self.define(n, ty.clone(), true);
        }
        let r = f(self);
        self.pop_scope();
        r
    }

    fn define(&mut self, name: &str, ty: Ty, explicit: bool) {
        if let Some(scope) = self.scopes.last_mut() {
            if let Some(ex) = scope.iter_mut().find(|b| b.name.as_ref() == name) {
                (ex.ty, ex.explicit) = (ty, explicit);
            } else {
                scope.push(Binding {
                    name: name.into(),
                    ty,
                    explicit,
                });
            }
        }
    }

    fn lookup(&self, name: &str) -> Option<&Binding> {
        self.scopes
            .iter()
            .rev()
            .find_map(|s| s.iter().find(|b| b.name.as_ref() == name))
    }

    fn check_stmts(&mut self, stop_rbrace: bool) -> Result<(), String> {
        while !self.is_eof() && !(stop_rbrace && self.at(b'}')) {
            let start = self.pos;
            self.check_stmt()?;
            if self.pos == start {
                self.bump();
            }
        }
        Ok(())
    }

    fn check_stmt(&mut self) -> Result<(), String> {
        if self.depth >= MAX_DEPTH {
            self.bump();
            return Ok(());
        }
        self.depth += 1;
        let res = self.check_stmt_inner();
        self.depth -= 1;
        res
    }

    fn check_stmt_inner(&mut self) -> Result<(), String> {
        match self.peek() {
            Punct(b';') => {
                self.bump();
            }
            Punct(b'{') => self.check_block()?,
            Ident(kw) => match kw.as_ref() {
                "export" => {
                    self.bump();
                    self.eat_id("default");
                    self.check_stmt()?;
                }
                "import" | "enum" | "declare" | "namespace" | "class" => self.skip_decl_or_block(),
                "type" | "interface" if matches!(self.peek_at(1), Ident(_)) => {
                    let is_iface = kw.as_ref() == "interface";
                    self.bump();
                    if let Some(name) = self.bump_ident() {
                        self.skip_delimited(b'<', b'>');
                        let ty = if is_iface {
                            while !self.at(b'{') && !self.is_eof() {
                                self.bump();
                            }
                            Some(self.parse_object_type())
                        } else {
                            self.eat_p(b'=').then(|| self.parse_type_expr())
                        };
                        if let Some(ty) = ty {
                            self.type_aliases.push((name, ty));
                        }
                    }
                }
                "const" | "let" | "var" => self.check_var_decl()?,
                "async" if matches!(self.peek_at(1), Ident(s) if s.as_ref() == "function") => {
                    self.bump();
                    self.check_fn_decl(true)?;
                }
                "function" => self.check_fn_decl(false)?,
                "if" => {
                    self.bump();
                    let mut guards = (Vec::new(), Vec::new());
                    if self.eat_p(b'(') {
                        let start = self.pos;
                        self.check_expr()?;
                        guards = self.extract_type_guards(start, self.pos);
                        self.eat_p(b')');
                    }
                    self.with_guards(&guards.0, Self::check_stmt)?;
                    if self.eat_id("else") {
                        self.with_guards(&guards.1, Self::check_stmt)?;
                    }
                }
                "for" => self.check_for()?,
                "while" => {
                    self.bump();
                    self.check_paren()?;
                    self.check_stmt()?;
                }
                "do" => {
                    self.bump();
                    self.check_stmt()?;
                    if self.eat_id("while") {
                        self.check_paren()?;
                    }
                }
                "try" => {
                    self.bump();
                    self.check_block()?;
                    if self.eat_id("catch") {
                        self.push_scope();
                        if self.eat_p(b'(') {
                            if let Some(err) = self.bump_ident() {
                                self.define(&err, Ty::Any, false);
                            }
                            self.eat_type_ann();
                            self.eat_p(b')');
                        }
                        self.check_block()?;
                        self.pop_scope();
                    }
                    if self.eat_id("finally") {
                        self.check_block()?;
                    }
                }
                "switch" => {
                    self.bump();
                    self.check_paren()?;
                    if self.at(b'{') {
                        self.check_block()?;
                    }
                }
                "case" => {
                    self.bump();
                    self.check_expr()?;
                    self.eat_p(b':');
                }
                "default" if self.peek_at(1) == &Punct(b':') => self.pos += 2,
                "return" => {
                    let line = self.line();
                    self.bump();
                    if !matches!(self.peek(), Punct(b';' | b'}') | Eof) {
                        let val = self.check_expr()?;
                        if let Some(Some(exp)) = self.return_stack.last()
                            && !val.is_assignable_to(exp, 0)
                        {
                            return Err(format!(
                                "TypeError at line {line}: return type '{}' is not assignable to '{}'",
                                val.describe(),
                                exp.describe()
                            ));
                        }
                    }
                }
                "throw" => {
                    self.bump();
                    self.check_expr()?;
                }
                "break" | "continue" => {
                    self.bump();
                    self.bump_ident();
                }
                _ if self.peek_at(1) == &Punct(b':') => {
                    self.pos += 2;
                    self.check_stmt()?;
                }
                _ => {
                    self.check_expr()?;
                }
            },
            _ => {
                self.check_expr()?;
            }
        }
        self.eat_p(b';');
        Ok(())
    }

    fn check_block(&mut self) -> Result<(), String> {
        self.eat_p(b'{');
        self.push_scope();
        self.check_stmts(true)?;
        self.eat_p(b'}');
        self.pop_scope();
        Ok(())
    }

    fn check_var_decl(&mut self) -> Result<(), String> {
        self.bump();
        loop {
            let line = self.line();
            let rhs = |this: &mut Self| -> Result<(Option<Ty>, Option<Ty>), String> {
                Ok((
                    this.eat_type_ann(),
                    if this.eat_p(b'=') {
                        Some(this.check_expr()?)
                    } else {
                        None
                    },
                ))
            };
            match self.peek() {
                Punct(b'{') => {
                    let bindings = self.parse_object_pattern();
                    let (ann, init) = rhs(self)?;
                    let src = ann.or(init).unwrap_or(Ty::Any);
                    for (k, local) in bindings {
                        let ty = src.property(&k, false, line)?;
                        self.define(&local, ty, false);
                    }
                }
                Punct(b'[') => {
                    let names = self.parse_array_pattern();
                    let (ann, init) = rhs(self)?;
                    let src = ann.or(init).unwrap_or(Ty::Any);
                    for (idx, local) in names.into_iter().enumerate() {
                        if let Some(local) = local {
                            let ty = match &src {
                                Ty::Tuple(es) => es.get(idx).cloned().unwrap_or(Ty::Any),
                                Ty::Array(e) => e.as_ref().clone(),
                                _ => Ty::Any,
                            };
                            self.define(&local, ty, false);
                        }
                    }
                }
                Ident(_) => {
                    let Some(name) = self.bump_ident() else { break };
                    let (ann, init) = rhs(self)?;
                    if let (Some(exp), Some(act)) = (&ann, &init)
                        && !act.is_assignable_to(exp, 0)
                    {
                        return Err(format!(
                            "TypeError at line {line}: type '{}' is not assignable to type '{}'",
                            act.describe(),
                            exp.describe()
                        ));
                    }
                    let explicit = ann.is_some();
                    self.define(&name, ann.or(init).unwrap_or(Ty::Any), explicit);
                }
                _ => break,
            }
            if !self.eat_p(b',') {
                break;
            }
        }
        Ok(())
    }

    fn parse_object_pattern(&mut self) -> Vec<(Box<str>, Box<str>)> {
        self.parse_list(b'{', b'}', false, |this| {
            if this.eat(&Spread) {
                if let Some(rest) = this.bump_ident() {
                    this.define(&rest, Ty::Any, false);
                }
                return Ok(None);
            }
            let Some(key) = this.bump_key(false) else {
                this.bump();
                return Ok(None);
            };
            let local = if this.eat_p(b':') {
                this.bump_ident().unwrap_or_else(|| {
                    this.skip_balanced();
                    key.clone()
                })
            } else {
                key.clone()
            };
            if this.eat_p(b'=') {
                this.skip_default_expr();
            }
            Ok(Some((key, local)))
        })
        .unwrap_or_default()
    }

    fn parse_array_pattern(&mut self) -> Vec<Option<Box<str>>> {
        let mut out = Vec::new();
        self.eat_p(b'[');
        while !self.at(b']') && !self.is_eof() {
            if self.eat_p(b',') {
                out.push(None);
                continue;
            }
            if self.eat(&Spread) {
                if let Some(rest) = self.bump_ident() {
                    self.define(&rest, Ty::arr(Ty::Any), false);
                }
            } else if let Some(s) = self.bump_ident() {
                if self.eat_p(b'=') {
                    self.skip_default_expr();
                }
                out.push(Some(s));
            } else if matches!(self.peek(), Punct(b'{' | b'[')) {
                self.skip_balanced();
                if self.eat_p(b'=') {
                    self.skip_default_expr();
                }
                out.push(None);
            } else {
                self.bump();
            }
            self.eat_p(b',');
        }
        self.eat_p(b']');
        out
    }

    fn check_fn_body(
        &mut self,
        params: Vec<(Box<str>, Ty)>,
        ret: Option<Ty>,
        block_only: bool,
    ) -> Result<Ty, String> {
        self.push_scope();
        for (name, ty) in params {
            let explicit = !matches!(ty, Ty::Any);
            self.define(&name, ty, explicit);
        }
        let res = if self.at(b'{') {
            self.return_stack.push(ret);
            let r = self.check_block();
            self.return_stack.pop();
            r.map(|()| Ty::Any)
        } else if block_only {
            Ok(Ty::Any)
        } else {
            self.check_expr()
        };
        self.pop_scope();
        res
    }

    fn check_fn_decl(&mut self, is_async: bool) -> Result<(), String> {
        self.bump();
        let name = self.bump_ident();
        self.skip_delimited(b'<', b'>');
        let params = self.parse_fn_params();
        let ret_ann = self.eat_type_ann();
        let fn_ret = ret_ann.clone().unwrap_or_else(|| {
            if is_async {
                Ty::promise(Ty::Any)
            } else {
                Ty::Any
            }
        });
        if let Some(fn_name) = name {
            self.define(&fn_name, Ty::Func(params.clone(), Box::new(fn_ret)), true);
        }
        let expected = ret_ann.map(|r| if is_async { r.unwrap_promise() } else { r });
        self.check_fn_body(params, expected, true).map(drop)
    }

    fn parse_fn_params(&mut self) -> Vec<(Box<str>, Ty)> {
        self.parse_list(b'(', b')', false, |this| {
            this.eat(&Spread);
            let name = if let Some(s) = this.bump_ident() {
                s
            } else if matches!(this.peek(), Punct(b'{' | b'[')) {
                this.skip_balanced();
                "_".into()
            } else {
                this.bump();
                return Ok(None);
            };
            this.eat_p(b'?');
            let ty = this.eat_type_ann().unwrap_or(Ty::Any);
            if this.eat_p(b'=') {
                this.skip_default_expr();
            }
            Ok(Some((name, ty)))
        })
        .unwrap_or_default()
    }

    fn extract_type_guards(&self, start: usize, end: usize) -> GuardPair {
        let slice = strip_outer_parens(self.toks.get(start..end).unwrap_or(&[]));
        if slice.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let (mut parts, mut delims, mut at) = (Vec::new(), [0u32; 3], 0);
        for (i, tok) in slice.iter().enumerate() {
            if matches!(tok.kind, AmpAmp) && delims == [0, 0, 0] {
                parts.push(&slice[at..i]);
                at = i + 1;
            } else {
                step_delims(&tok.kind, &mut delims);
            }
        }
        parts.push(&slice[at..]);
        if parts.len() > 1 {
            return (
                parts
                    .into_iter()
                    .flat_map(|p| self.extract_single_guard(strip_outer_parens(p)).0)
                    .collect(),
                Vec::new(),
            );
        }
        self.extract_single_guard(slice)
    }

    fn extract_single_guard(&self, slice: &[Tok]) -> GuardPair {
        let make = |name: &str, narrowed: Ty, excluded: Option<Ty>, neg: bool| {
            let mut t = vec![(Box::<str>::from(name), narrowed)];
            let mut e = excluded
                .map(|ty| vec![(Box::<str>::from(name), ty)])
                .unwrap_or_default();
            if neg {
                std::mem::swap(&mut t, &mut e);
            }
            (t, e)
        };
        if let [t0, t1, t2, t3] = slice {
            let parsed = match (&t0.kind, &t1.kind, &t2.kind, &t3.kind) {
                (Ident(t), Ident(n), op, Str(tag)) | (Str(tag), op, Ident(t), Ident(n))
                    if t.as_ref() == "typeof" && matches!(op, EqEq | BangEq) =>
                {
                    Some((n.as_ref(), tag.as_ref(), matches!(op, BangEq)))
                }
                _ => None,
            };
            if let Some((name, tag, neg)) = parsed {
                let existing = self.lookup(name).map(|b| &b.ty);
                let (obj_narrow, excluded) =
                    split_union(existing, |t| matches_typeof_tag(t, tag), Ty::Any);
                let narrowed = match tag {
                    "string" => Some(Ty::String),
                    "number" => Some(Ty::Number),
                    "boolean" => Some(Ty::Bool),
                    "undefined" => Some(Ty::Undefined),
                    "function" | "symbol" | "bigint" => Some(Ty::Any),
                    "object" => Some(if matches!(existing, Some(Ty::Null)) {
                        Ty::Any
                    } else {
                        obj_narrow
                    }),
                    _ => None,
                };
                return narrowed.map_or((Vec::new(), Vec::new()), |n| make(name, n, excluded, neg));
            }
        }
        let (neg, rest) = if matches!(slice.first().map(|t| &t.kind), Some(Punct(b'!'))) {
            (true, strip_outer_parens(&slice[1..]))
        } else {
            (false, slice)
        };
        if let [a, b, c, d, e, f] = rest
            && matches!(
                (&a.kind, &b.kind, &c.kind, &d.kind, &e.kind, &f.kind),
                (Ident(a), Punct(b'.'), Ident(c), Punct(b'('), Ident(_), Punct(b')'))
                    if a.as_ref() == "Array" && c.as_ref() == "isArray"
            )
            && let Ident(name) = &e.kind
        {
            let existing = self.lookup(name).map(|b| &b.ty);
            let (n, ex) = split_union(
                existing,
                |t| matches!(t, Ty::Array(_) | Ty::Tuple(_)),
                Ty::arr(Ty::Any),
            );
            return make(name, n, ex, neg);
        }
        (Vec::new(), Vec::new())
    }

    fn check_for(&mut self) -> Result<(), String> {
        self.bump();
        self.eat_id("await");
        self.push_scope();
        if self.eat_p(b'(') {
            let (mut loop_var, mut init_done) = (None, false);
            if matches!(self.peek(), Ident(k) if matches!(k.as_ref(), "const" | "let" | "var")) {
                self.bump();
                if let Ident(name) = self.peek().clone() {
                    if matches!(self.peek_at(1), Ident(kw) if matches!(kw.as_ref(), "of" | "in")) {
                        self.bump();
                        loop_var = Some(name);
                    } else {
                        self.pos -= 1;
                        self.check_var_decl()?;
                        init_done = true;
                    }
                } else {
                    while !matches!(self.peek(), Punct(b';' | b')') | Eof)
                        && !self.is_ident("of")
                        && !self.is_ident("in")
                    {
                        self.bump();
                    }
                }
            }
            let is_of = self.eat_id("of");
            if is_of || self.eat_id("in") {
                let iter_ty = self.check_expr()?;
                if let Some(var) = loop_var {
                    let elem = if !is_of || matches!(iter_ty, Ty::String | Ty::StrLit(_)) {
                        Ty::String
                    } else {
                        iter_ty.elem_ty().unwrap_or(Ty::Any)
                    };
                    self.define(&var, elem, false);
                }
            } else {
                for clause in usize::from(init_done)..3 {
                    if !matches!(self.peek(), Punct(b';' | b')')) {
                        self.check_expr()?;
                    }
                    if clause < 2 {
                        self.eat_p(b';');
                    }
                }
            }
            self.eat_p(b')');
        }
        let res = self.check_stmt();
        self.pop_scope();
        res
    }

    fn check_expr(&mut self) -> Result<Ty, String> {
        if self.depth >= MAX_DEPTH {
            return Ok(Ty::Any);
        }
        self.depth += 1;
        let res = self.check_expr_inner();
        self.depth -= 1;
        res
    }

    fn check_expr_inner(&mut self) -> Result<Ty, String> {
        let (start, line) = (self.pos, self.line());
        let lhs = self.check_ternary()?;
        let len = self.pos.saturating_sub(start);
        if self.eat_p(b'=') {
            let rhs = self.check_expr()?;
            let k = |o: usize| self.toks.get(start + o).map(|t| &t.kind);
            if len == 1
                && let Some(Ident(name)) = k(0)
                && let Some(b) = self.lookup(name)
                && b.explicit
                && !rhs.is_assignable_to(&b.ty, 0)
            {
                return Err(format!(
                    "TypeError at line {line}: type '{}' is not assignable to '{}' (variable '{name}')",
                    rhs.describe(),
                    b.ty.describe()
                ));
            }
            let target_prop = match (len, k(0), k(1), k(2), k(3)) {
                (3, Some(Ident(n)), Some(Punct(b'.')), Some(Ident(p)), _)
                | (4, Some(Ident(n)), Some(Punct(b'[')), Some(Str(p)), Some(Punct(b']'))) => {
                    Some((n.clone(), p.clone()))
                }
                _ => None,
            };
            if let Some((name, key)) = target_prop
                && let Some(b) = self
                    .scopes
                    .iter_mut()
                    .rev()
                    .find_map(|s| s.iter_mut().find(|b| b.name == name))
                && !b.explicit
                && let Ty::Object(obj) = &mut b.ty
            {
                if let Some(ex) = obj.props.iter_mut().find(|p| p.0 == key) {
                    ex.1 = Ty::union(vec![ex.1.clone(), rhs.clone()]);
                } else {
                    obj.props.push(PropTy(key, rhs.clone(), true));
                }
            }
            return Ok(rhs);
        }
        if self.eat(&AssignOp) {
            self.check_expr()?;
        }
        Ok(lhs)
    }

    fn check_ternary(&mut self) -> Result<Ty, String> {
        let start = self.pos;
        let cond = self.check_binary(0)?;
        let end = self.pos;
        if !self.eat_p(b'?') {
            return Ok(cond);
        }
        let (then_g, else_g) = self.extract_type_guards(start, end);
        let then_ty = self.with_guards(&then_g, Self::check_expr)?;
        if self.eat_p(b':') {
            let else_ty = self.with_guards(&else_g, Self::check_expr)?;
            return Ok(Ty::union(vec![then_ty, else_ty]));
        }
        Ok(then_ty)
    }

    fn check_binary(&mut self, min_prec: u8) -> Result<Ty, String> {
        if self.depth >= MAX_DEPTH {
            return Ok(Ty::Any);
        }
        let lhs_start = self.pos;
        let mut lhs = self.check_unary()?;
        loop {
            if min_prec <= 12 && self.eat_id("as") {
                if !self.eat_id("const") {
                    lhs = self.parse_type_expr();
                }
                continue;
            }
            if min_prec <= 12 && self.is_ident("satisfies") {
                let line = self.line();
                self.bump();
                let target = self.parse_type_expr();
                if !lhs.is_assignable_to(&target, 0) {
                    return Err(format!(
                        "TypeError at line {line}: type '{}' does not satisfy '{}'",
                        lhs.describe(),
                        target.describe()
                    ));
                }
                continue;
            }
            let Some((prec, kind)) = binary_prec(self.peek()) else {
                break;
            };
            if prec < min_prec {
                break;
            }
            let op_pos = self.pos;
            self.bump();
            let rhs = if matches!(kind, BinOp::And) {
                let (then_g, _) = self.extract_type_guards(lhs_start, op_pos);
                self.with_guards(&then_g, |this| this.check_binary(prec + 1))?
            } else {
                self.check_binary(prec + 1)?
            };
            lhs = match kind {
                BinOp::OrNullish => Ty::union(vec![lhs.strip_nullish(), rhs]),
                BinOp::And => rhs,
                BinOp::Cmp => Ty::Bool,
                BinOp::Add => match (&lhs, &rhs) {
                    (Ty::String | Ty::StrLit(_), _) | (_, Ty::String | Ty::StrLit(_)) => Ty::String,
                    (Ty::Int, Ty::Int) => Ty::Int,
                    (Ty::Number | Ty::Int, Ty::Number | Ty::Int) => Ty::Number,
                    _ => Ty::Any,
                },
                BinOp::Arith => Ty::Number,
            };
        }
        Ok(lhs)
    }

    fn check_unary(&mut self) -> Result<Ty, String> {
        if self.depth >= MAX_DEPTH {
            return Ok(Ty::Any);
        }
        match self.peek() {
            Ident(kw) if kw.as_ref() == "await" => {
                self.bump();
                Ok(self.check_unary()?.unwrap_promise())
            }
            Ident(kw) if matches!(kw.as_ref(), "typeof" | "void" | "delete") => {
                let ret = match kw.as_ref() {
                    "typeof" => Ty::String,
                    "void" => Ty::Undefined,
                    _ => Ty::Bool,
                };
                self.bump();
                self.check_unary()?;
                Ok(ret)
            }
            Ident(kw) if kw.as_ref() == "new" => {
                self.bump();
                self.check_postfix()?;
                Ok(Ty::Any)
            }
            Punct(b'!') => {
                self.bump();
                self.check_unary()?;
                Ok(Ty::Bool)
            }
            Punct(b'+' | b'-') | IncDec => {
                self.bump();
                let t = self.check_unary()?;
                Ok(if matches!(t, Ty::Int) {
                    Ty::Int
                } else {
                    Ty::Number
                })
            }
            _ => self.check_postfix(),
        }
    }

    fn check_postfix(&mut self) -> Result<Ty, String> {
        let base = if self.peek_at(1) == &Punct(b'.')
            && let Ident(method) = self.peek_at(2).clone()
            && self.peek_at(3) == &Punct(b'(')
            && ((self.is_ident("tools") && self.lookup("tools").is_none())
                || (self.is_ident("Promise") && matches!(method.as_ref(), "all" | "allSettled")))
        {
            let (is_tools, line) = (self.is_ident("tools"), self.line());
            self.pos += 3;
            let arg = self.check_call_args()?.into_iter().next();
            if is_tools {
                self.check_tool_call(&method, arg, line)?
            } else {
                check_promise_all(method.as_ref() == "all", arg)
            }
        } else {
            self.check_primary()?
        };
        self.check_postfix_tail(base)
    }

    fn check_tool_call(&self, method: &str, arg: Option<Ty>, line: u32) -> Result<Ty, String> {
        if let Some((schema, is_fn)) = self.tools.schema_for(method) {
            let (ty, suf) = match arg {
                Some(t) => (t, "..."),
                None => (
                    if is_fn {
                        closed_obj(Vec::new())
                    } else {
                        Ty::Null
                    },
                    "",
                ),
            };
            ty.check_against_schema(schema, true, 0).map_err(|e| {
                format!("Invalid arguments for tools.{method}({suf}) at line {line}: {e}")
            })?;
        }
        Ok(Ty::promise(
            self.tools
                .output_schema_for(method)
                .map_or(Ty::Any, |s| Ty::from_schema(s, true, 0)),
        ))
    }

    fn check_postfix_tail(&mut self, mut ty: Ty) -> Result<Ty, String> {
        loop {
            match self.peek() {
                Punct(b'.') | OptDot => {
                    let (opt, line) = (matches!(self.peek(), OptDot), self.line());
                    self.bump();
                    let Some(member) = self.bump_ident() else {
                        self.bump();
                        ty = Ty::Any;
                        continue;
                    };
                    if self.at(b'(')
                        && has_word("map flatMap filter find forEach some every", &member)
                        && let Some(elem) = ty.elem_ty()
                    {
                        ty = self.check_array_cb(&member, elem)?;
                    } else if !opt && self.at(b'=') && matches!(ty, Ty::Object(_)) {
                        ty = Ty::Any;
                    } else {
                        ty = ty.property(&member, opt, line)?;
                    }
                }
                Punct(b'[') => {
                    let line = self.line();
                    self.bump();
                    let key_tok = self.peek().clone();
                    self.check_expr()?;
                    self.eat_p(b']');
                    ty = match (&ty, &key_tok) {
                        (Ty::Tuple(es), Int(i)) if *i >= 0 => {
                            es.get(*i as usize).cloned().unwrap_or(Ty::Undefined)
                        }
                        (Ty::Array(_) | Ty::Tuple(_), _) => ty.elem_ty().unwrap_or(Ty::Any),
                        (Ty::Object(_), Str(k)) if !self.at(b'=') => ty.property(k, false, line)?,
                        (Ty::String | Ty::StrLit(_), _) => Ty::String,
                        _ => Ty::Any,
                    };
                }
                Punct(b'(') => {
                    let line = self.line();
                    let args = self.check_call_args()?;
                    ty = match ty {
                        Ty::Func(params, ret) => {
                            for (arg, (p_name, p_ty)) in args.iter().zip(&params) {
                                if !arg.is_assignable_to(p_ty, 0) {
                                    return Err(format!(
                                        "TypeError at line {line}: argument for '{p_name}' of type '{}' is not assignable to '{}'",
                                        arg.describe(),
                                        p_ty.describe()
                                    ));
                                }
                            }
                            *ret
                        }
                        _ => Ty::Any,
                    };
                }
                Punct(b'!') if !matches!(self.peek_at(1), Punct(b'=') | EqEq) => {
                    self.bump();
                    ty = ty.strip_nullish();
                }
                IncDec => {
                    self.bump();
                    ty = if matches!(ty, Ty::Int) {
                        Ty::Int
                    } else {
                        Ty::Number
                    };
                }
                _ => break,
            }
        }
        Ok(ty)
    }

    fn check_array_cb(&mut self, method: &str, elem: Ty) -> Result<Ty, String> {
        let (mut first, mut cb_ret) = (true, Ty::Any);
        self.parse_list(b'(', b')', false, |this| {
            if std::mem::take(&mut first)
                && let Some(ret) = this.try_check_arrow(Some(elem.clone()))?
            {
                cb_ret = ret;
            } else {
                this.check_expr()?;
            }
            Ok(Some(()))
        })?;
        Ok(match method {
            "map" => Ty::arr(cb_ret),
            "flatMap" => match cb_ret {
                Ty::Array(i) => Ty::Array(i),
                other => Ty::arr(other),
            },
            "filter" => Ty::arr(elem),
            "find" => Ty::union(vec![elem, Ty::Undefined]),
            "some" | "every" => Ty::Bool,
            "forEach" => Ty::Undefined,
            _ => Ty::Any,
        })
    }

    fn check_call_args(&mut self) -> Result<Vec<Ty>, String> {
        self.parse_list(b'(', b')', false, |this| {
            this.eat(&Spread);
            this.check_expr().map(Some)
        })
    }

    fn check_primary(&mut self) -> Result<Ty, String> {
        if let Some(ret) = self.try_check_arrow(None)? {
            return Ok(Ty::func_ret(ret));
        }
        match self.peek().clone() {
            Punct(b'(') => {
                self.bump();
                let inner = self.check_expr()?;
                self.eat_p(b')');
                Ok(inner)
            }
            Punct(b'[') => {
                let (mut elems, mut spread) = (Vec::new(), false);
                self.parse_list(b'[', b']', false, |this| {
                    if this.eat(&Spread) {
                        spread = true;
                        match this.check_expr()? {
                            Ty::Array(e) => elems.push(*e),
                            Ty::Tuple(ts) => elems.extend(ts.into_vec()),
                            _ => elems.push(Ty::Any),
                        }
                    } else {
                        elems.push(this.check_expr()?);
                    }
                    Ok(Some(()))
                })?;
                Ok(if !spread && elems.len() <= 16 {
                    Ty::Tuple(elems.into_boxed_slice())
                } else {
                    Ty::arr(Ty::union(elems))
                })
            }
            Punct(b'{') => self.check_object_lit(),
            Ident(ref name)
                if name.as_ref() == "async"
                    && matches!(self.peek_at(1), Ident(s) if s.as_ref() == "function") =>
            {
                self.bump();
                self.check_fn_decl(true)?;
                Ok(Ty::any_func())
            }
            Ident(ref name) if name.as_ref() == "function" => {
                self.check_fn_decl(false)?;
                Ok(Ty::any_func())
            }
            Ident(ref name) if name.as_ref() == "class" => {
                self.skip_decl_or_block();
                Ok(Ty::Any)
            }
            tok => {
                self.bump();
                Ok(match tok {
                    Int(_) => Ty::Int,
                    Float(_) => Ty::Number,
                    Str(s) => Ty::StrLit(s),
                    Template(exprs) => {
                        for toks in exprs {
                            let saved = (
                                std::mem::replace(&mut self.toks, toks),
                                std::mem::replace(&mut self.pos, 0),
                            );
                            let res = self.check_expr();
                            (self.toks, self.pos) = saved;
                            res?;
                        }
                        Ty::String
                    }
                    Ident(name) => match name.as_ref() {
                        "true" | "false" => Ty::Bool,
                        "null" => Ty::Null,
                        "undefined" => Ty::Undefined,
                        other => self.lookup(other).map_or(Ty::Any, |b| b.ty.clone()),
                    },
                    _ => Ty::Any,
                })
            }
        }
    }

    fn try_check_arrow(&mut self, inferred_first: Option<Ty>) -> Result<Option<Ty>, String> {
        let save = self.pos;
        let is_async = self.eat_id("async");
        let params = if let Ident(name) = self.peek().clone()
            && matches!(self.peek_at(1), Arrow)
        {
            self.pos += 2;
            vec![(name, inferred_first.unwrap_or(Ty::Any))]
        } else if self.at(b'(') {
            let mut parsed = self.parse_fn_params();
            let closed = self
                .toks
                .get(self.pos.saturating_sub(1))
                .is_some_and(|t| t.kind == Punct(b')'));
            if closed {
                self.eat_type_ann();
            }
            if !closed || !self.eat(&Arrow) {
                self.pos = save;
                return Ok(None);
            }
            if let (Some((_, ty)), Some(inf)) = (parsed.first_mut(), inferred_first)
                && matches!(ty, Ty::Any)
            {
                *ty = inf;
            }
            parsed
        } else {
            self.pos = save;
            return Ok(None);
        };
        let body = self.check_fn_body(params, None, false)?;
        Ok(Some(if is_async { Ty::promise(body) } else { body }))
    }

    fn check_object_lit(&mut self) -> Result<Ty, String> {
        let (mut props, mut closed) = (Vec::new(), true);
        self.parse_list(b'{', b'}', false, |this| {
            if this.eat(&Spread) {
                if let Ty::Object(spread) = this.check_expr()? {
                    spread
                        .props
                        .into_iter()
                        .for_each(|p| merge_prop(&mut props, p));
                    closed &= spread.closed;
                } else {
                    closed = false;
                }
            } else if this.eat_p(b'[') {
                closed = false;
                this.check_expr()?;
                this.eat_p(b']');
                if this.eat_p(b':') {
                    this.check_expr()?;
                }
            } else if let Some(key) = this.bump_key(true) {
                let val_ty = if this.eat_p(b':') {
                    this.check_expr()?
                } else if this.at(b'(') {
                    this.parse_fn_params();
                    if this.at(b'{') {
                        this.check_block()?;
                    }
                    Ty::any_func()
                } else {
                    this.lookup(&key).map_or(Ty::Any, |b| b.ty.clone())
                };
                props.push(PropTy(key, val_ty, false));
            } else {
                this.bump();
            }
            Ok(Some(()))
        })?;
        closed &= !props.is_empty();
        Ok(Ty::Object(ObjTy {
            props,
            additional: if closed {
                AdditionalTy::Deny
            } else {
                AdditionalTy::AllowAny
            },
            closed,
        }))
    }

    fn parse_type_expr(&mut self) -> Ty {
        if self.depth >= MAX_DEPTH {
            return Ty::Any;
        }
        self.depth += 1;
        self.eat_p(b'|');
        let mut arms = vec![self.parse_type_intersection()];
        while self.eat_p(b'|') {
            arms.push(self.parse_type_intersection());
        }
        self.depth -= 1;
        Ty::union(arms)
    }

    fn parse_type_intersection(&mut self) -> Ty {
        let mut ty = self.parse_type_postfix();
        while self.eat_p(b'&') {
            ty = match (ty, self.parse_type_postfix()) {
                (Ty::Object(mut a), Ty::Object(b)) => {
                    b.props
                        .into_iter()
                        .for_each(|p| merge_prop(&mut a.props, p));
                    a.closed &= b.closed;
                    Ty::Object(a)
                }
                _ => Ty::Any,
            };
        }
        ty
    }

    fn parse_type_postfix(&mut self) -> Ty {
        let mut ty = self.parse_type_primary();
        while self.at(b'[') && self.peek_at(1) == &Punct(b']') {
            self.pos += 2;
            ty = Ty::arr(ty);
        }
        ty
    }

    fn type_arg(&mut self, idx: usize) -> Ty {
        if !self.at(b'<') {
            return Ty::Any;
        }
        self.parse_list(b'<', b'>', false, |this| Ok(Some(this.parse_type_expr())))
            .unwrap_or_default()
            .into_iter()
            .nth(idx)
            .unwrap_or(Ty::Any)
    }

    fn parse_type_primary(&mut self) -> Ty {
        match self.peek().clone() {
            Punct(b'{') => self.parse_object_type(),
            Punct(b'[') => Ty::Tuple(
                self.parse_list(b'[', b']', false, |this| Ok(Some(this.parse_type_expr())))
                    .unwrap_or_default()
                    .into_boxed_slice(),
            ),
            Punct(b'(') => {
                self.bump();
                let inner = self.parse_type_expr();
                self.eat_p(b')');
                if self.eat(&Arrow) {
                    Ty::func_ret(self.parse_type_expr())
                } else {
                    inner
                }
            }
            tok => {
                self.bump();
                match tok {
                    Str(s) => Ty::StrLit(s),
                    Int(_) => Ty::Int,
                    Float(_) => Ty::Number,
                    Ident(name) => match name.as_ref() {
                        "any" | "unknown" | "never" | "object" => Ty::Any,
                        "null" => Ty::Null,
                        "undefined" | "void" => Ty::Undefined,
                        "boolean" | "true" | "false" => Ty::Bool,
                        "number" => Ty::Number,
                        "string" => Ty::String,
                        "Array" | "ReadonlyArray" => Ty::arr(self.type_arg(0)),
                        "Promise" => Ty::promise(self.type_arg(0)),
                        "Record" => Ty::Object(ObjTy {
                            props: Vec::new(),
                            additional: AdditionalTy::Typed(Box::new(self.type_arg(1))),
                            closed: false,
                        }),
                        "readonly" => self.parse_type_postfix(),
                        "keyof" | "typeof" => {
                            self.bump();
                            Ty::Any
                        }
                        other => {
                            let _ = self.type_arg(0);
                            self.type_aliases
                                .iter()
                                .rev()
                                .find(|(n, _)| n.as_ref() == other)
                                .map_or(Ty::Any, |(_, t)| t.clone())
                        }
                    },
                    _ => Ty::Any,
                }
            }
        }
    }

    fn parse_object_type(&mut self) -> Ty {
        let (mut props, mut additional, mut closed) = (Vec::new(), AdditionalTy::Deny, true);
        let _ = self.parse_list(b'{', b'}', true, |this| {
            this.eat_id("readonly");
            if this.at(b'[') {
                this.skip_balanced();
                if let Some(val) = this.eat_type_ann() {
                    additional = if matches!(val, Ty::Any) {
                        AdditionalTy::AllowAny
                    } else {
                        AdditionalTy::Typed(Box::new(val))
                    };
                    closed = false;
                }
            } else if let Some(key) = this.bump_key(false) {
                let opt = this.eat_p(b'?');
                let ty = if let Some(ty) = this.eat_type_ann() {
                    ty
                } else if this.at(b'(') {
                    this.parse_fn_params();
                    Ty::func_ret(this.eat_type_ann().unwrap_or(Ty::Any))
                } else {
                    Ty::Any
                };
                props.push(PropTy(key, ty, opt));
            } else {
                this.bump();
            }
            Ok(Some(()))
        });
        Ty::Object(ObjTy {
            props,
            additional,
            closed,
        })
    }

    fn skip_delimited(&mut self, open: u8, close: u8) {
        if !self.at(open) {
            return;
        }
        let mut depth = 0u32;
        while !self.is_eof() {
            match self.bump().kind {
                Punct(b) if b == open => depth += 1,
                Punct(b) if b == close => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
    }

    fn skip_balanced(&mut self) {
        match self.peek() {
            Punct(b'{') => self.skip_delimited(b'{', b'}'),
            Punct(b'[') => self.skip_delimited(b'[', b']'),
            Punct(b'(') => self.skip_delimited(b'(', b')'),
            _ => {}
        }
    }

    fn skip_default_expr(&mut self) {
        let mut delims = [0u32; 3];
        while !self.is_eof() {
            if matches!(self.peek(), Punct(b',' | b')' | b'}' | b']')) && delims == [0, 0, 0] {
                break;
            }
            let kind = self.bump().kind;
            step_delims(&kind, &mut delims);
        }
    }

    fn skip_decl_or_block(&mut self) {
        while !matches!(self.peek(), Punct(b'{' | b';') | Eof) {
            self.bump();
        }
        if self.at(b'{') {
            self.skip_balanced();
        } else {
            self.eat_p(b';');
        }
    }
}

fn check_promise_all(is_all: bool, arg: Option<Ty>) -> Ty {
    let wrap = |inner: Ty| {
        if is_all {
            inner
        } else {
            closed_obj(vec![
                PropTy(
                    "status".into(),
                    Ty::union(vec![
                        Ty::StrLit("fulfilled".into()),
                        Ty::StrLit("rejected".into()),
                    ]),
                    false,
                ),
                PropTy("value".into(), inner, true),
                PropTy("reason".into(), Ty::Any, true),
            ])
        }
    };
    Ty::promise(match arg.unwrap_or(Ty::Any) {
        Ty::Tuple(es) => Ty::Tuple(es.iter().map(|e| wrap(e.unwrap_promise())).collect()),
        Ty::Array(e) => Ty::arr(wrap(e.unwrap_promise())),
        _ => Ty::arr(wrap(Ty::Any)),
    })
}

pub(crate) fn step_delims(kind: &TokKind, delims: &mut [u32; 3]) {
    match kind {
        Punct(b'(') => delims[0] += 1,
        Punct(b')') => delims[0] = delims[0].saturating_sub(1),
        Punct(b'{') => delims[1] += 1,
        Punct(b'}') => delims[1] = delims[1].saturating_sub(1),
        Punct(b'[') => delims[2] += 1,
        Punct(b']') => delims[2] = delims[2].saturating_sub(1),
        _ => {}
    }
}

enum BinOp {
    OrNullish,
    And,
    Cmp,
    Add,
    Arith,
}

fn binary_prec(kind: &TokKind) -> Option<(u8, BinOp)> {
    match kind {
        Nullish => Some((1, BinOp::OrNullish)),
        PipePipe => Some((2, BinOp::OrNullish)),
        AmpAmp => Some((3, BinOp::And)),
        EqEq | BangEq => Some((6, BinOp::Cmp)),
        Punct(b'<' | b'>') | Cmp => Some((7, BinOp::Cmp)),
        Ident(s) if matches!(s.as_ref(), "in" | "instanceof") => Some((7, BinOp::Cmp)),
        Punct(b'+') => Some((9, BinOp::Add)),
        Punct(b'-') => Some((9, BinOp::Arith)),
        MulOp => Some((10, BinOp::Arith)),
        _ => None,
    }
}

pub fn typecheck_source(source: &str, tools: &CellTools) -> Result<(), String> {
    Checker::new(lex(source), tools).check_stmts(false)
}

fn strip_outer_parens(mut slice: &[Tok]) -> &[Tok] {
    while matches!(slice.first().map(|t| &t.kind), Some(Punct(b'(')))
        && matches!(slice.last().map(|t| &t.kind), Some(Punct(b')')))
    {
        let (mut depth, mut wraps) = (0i32, true);
        for (i, tok) in slice.iter().enumerate() {
            match tok.kind {
                Punct(b'(') => depth += 1,
                Punct(b')') => {
                    depth -= 1;
                    if depth == 0 && i + 1 < slice.len() {
                        wraps = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if wraps && depth == 0 {
            slice = &slice[1..slice.len() - 1];
        } else {
            break;
        }
    }
    slice
}

fn matches_typeof_tag(ty: &Ty, tag: &str) -> bool {
    match tag {
        "string" => matches!(ty, Ty::String | Ty::StrLit(_)),
        "number" => matches!(ty, Ty::Number | Ty::Int),
        "boolean" => matches!(ty, Ty::Bool),
        "undefined" => matches!(ty, Ty::Undefined),
        "function" => matches!(ty, Ty::Func(..)),
        "object" => matches!(ty, Ty::Object(_) | Ty::Array(_) | Ty::Tuple(_) | Ty::Null),
        _ => false,
    }
}

fn split_union(
    existing: Option<&Ty>,
    pred: impl Fn(&Ty) -> bool,
    fallback: Ty,
) -> (Ty, Option<Ty>) {
    match existing {
        Some(Ty::Union(arms)) => {
            let (mut yes, mut no) = (Vec::new(), Vec::new());
            for a in arms {
                if pred(a) {
                    yes.push(a.clone());
                } else {
                    no.push(a.clone());
                }
            }
            let narrow = if yes.is_empty() {
                fallback
            } else {
                Ty::union(yes)
            };
            let excl = (!no.is_empty() && no.len() < arms.len()).then(|| Ty::union(no));
            (narrow, excl)
        }
        Some(other) if pred(other) => (other.clone(), None),
        _ => (fallback, None),
    }
}
