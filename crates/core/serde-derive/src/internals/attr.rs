use crate::internals::{Ctxt, MultiName, Name, RenameRule, ungroup};
use nanocode_macro_support as syntax;
use std::collections::BTreeSet;
use syntax::{
    Attribute, Delimiter, ExprPath, GenericArgument, Ident, Lifetime, Lit, LitStr, NestedMeta,
    Parse, ParseBuffer, ParseStream, Path, PathArguments, Punctuated, Spacing, Span, Spanned,
    ToTokens, TokenTree, Tokens, Type, TypeArray, TypeGroup, TypeParen, TypePtr, TypeSlice,
    WherePredicate,
};

pub(crate) struct Attr<'c, T> {
    cx: &'c Ctxt,
    name: &'static str,
    tokens: Tokens,
    value: Option<T>,
}

impl<'c, T> Attr<'c, T> {
    const fn none(cx: &'c Ctxt, name: &'static str) -> Self {
        Self {
            cx,
            name,
            tokens: Tokens::new(),
            value: None,
        }
    }

    fn set<A: ToTokens>(&mut self, obj: A, value: T) {
        let tokens = obj.into_token_stream();
        if self.value.is_some() {
            self.cx
                .error_spanned_by(tokens, format!("duplicate serde attribute `{}`", self.name));
        } else {
            self.tokens = tokens;
            self.value = Some(value);
        }
    }

    fn set_opt<A: ToTokens>(&mut self, obj: A, value: Option<T>) {
        if let Some(value) = value {
            self.set(obj, value);
        }
    }

    fn set_if_none(&mut self, value: T) {
        if self.value.is_none() {
            self.value = Some(value);
        }
    }

    pub(crate) fn get(self) -> Option<T> {
        self.value
    }

    fn get_with_tokens(self) -> Option<(Tokens, T)> {
        self.value.map(|v| (self.tokens, v))
    }
}

impl<'c> Attr<'c, ()> {
    fn set_true<A: ToTokens>(&mut self, obj: A) {
        self.set(obj, ());
    }

    const fn get_bool(&self) -> bool {
        self.value.is_some()
    }
}

pub(crate) struct VecAttr<'c, T> {
    cx: &'c Ctxt,
    name: &'static str,
    first_dup_tokens: Tokens,
    values: Vec<T>,
}

impl<'c, T> VecAttr<'c, T> {
    const fn none(cx: &'c Ctxt, name: &'static str) -> Self {
        Self {
            cx,
            name,
            first_dup_tokens: Tokens::new(),
            values: Vec::new(),
        }
    }

    fn insert<A: ToTokens>(&mut self, obj: A, value: T) {
        if self.values.len() == 1 {
            self.first_dup_tokens = obj.into_token_stream();
        }
        self.values.push(value);
    }

    fn at_most_one(mut self) -> Option<T> {
        if self.values.len() > 1 {
            self.cx.error_spanned_by(
                self.first_dup_tokens,
                format!("duplicate serde attribute `{}`", self.name),
            );
            None
        } else {
            self.values.pop()
        }
    }

    pub(crate) fn get(self) -> Vec<T> {
        self.values
    }
}

fn unraw(ident: &Ident) -> Ident {
    Ident::new(ident.to_string().trim_start_matches("r#"), ident.span())
}

#[derive(Copy, Clone)]
pub struct RenameAllRules {
    pub serialize: RenameRule,
    pub deserialize: RenameRule,
}

impl RenameAllRules {
    pub const fn or(self, other: Self) -> Self {
        Self {
            serialize: self.serialize.or(other.serialize),
            deserialize: self.deserialize.or(other.deserialize),
        }
    }
}

pub struct Container {
    pub name: MultiName,
    pub transparent: bool,
    pub deny_unknown_fields: bool,
    pub default: Default,
    pub rename_all_rules: RenameAllRules,
    pub rename_all_fields_rules: RenameAllRules,
    pub ser_bound: Option<Vec<WherePredicate>>,
    pub de_bound: Option<Vec<WherePredicate>>,
    pub tag: TagType,
    pub type_from: Option<Type>,
    pub type_try_from: Option<Type>,
    pub type_into: Option<Type>,
    pub remote: Option<Path>,
    pub identifier: Identifier,
    pub serde_path: Option<Path>,
    pub is_packed: bool,
    pub expecting: Option<String>,
    pub non_exhaustive: bool,
}

pub enum TagType {
    External,
    Internal { tag: String },
    Adjacent { tag: String, content: String },
    None,
}

#[derive(Copy, Clone)]
pub enum Identifier {
    No,
    Field,
    Variant,
}

#[allow(clippy::enum_variant_names)]
pub enum Default {
    None,
    Default,
    Path(ExprPath),
}

impl Default {
    pub const fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }
}

pub struct Variant {
    pub name: MultiName,
    pub rename_all_rules: RenameAllRules,
    pub ser_bound: Option<Vec<WherePredicate>>,
    pub de_bound: Option<Vec<WherePredicate>>,
    pub skip_deserializing: bool,
    pub skip_serializing: bool,
    pub other: bool,
    pub serialize_with: Option<ExprPath>,
    pub deserialize_with: Option<ExprPath>,
    borrow: Option<BorrowAttribute>,
    pub untagged: bool,
}

struct BorrowAttribute {
    path: Path,
    lifetimes: Option<BTreeSet<Lifetime>>,
}

pub struct Field {
    pub name: MultiName,
    pub skip_serializing: bool,
    pub skip_deserializing: bool,
    pub skip_serializing_if: Option<ExprPath>,
    pub default: Default,
    pub serialize_with: Option<ExprPath>,
    pub deserialize_with: Option<ExprPath>,
    pub ser_bound: Option<Vec<WherePredicate>>,
    pub de_bound: Option<Vec<WherePredicate>>,
    pub borrowed_lifetimes: BTreeSet<Lifetime>,
    pub getter: Option<ExprPath>,
    pub flatten: bool,
    pub transparent: bool,
}

struct CommonMemberAttrs<'c> {
    ser_name: Attr<'c, Name>,
    de_name: Attr<'c, Name>,
    de_aliases: VecAttr<'c, Name>,
    skip_serializing: Attr<'c, ()>,
    skip_deserializing: Attr<'c, ()>,
    ser_bound: Attr<'c, Vec<WherePredicate>>,
    de_bound: Attr<'c, Vec<WherePredicate>>,
    serialize_with: Attr<'c, ExprPath>,
    deserialize_with: Attr<'c, ExprPath>,
}

impl<'c> CommonMemberAttrs<'c> {
    const fn new(cx: &'c Ctxt) -> Self {
        Self {
            ser_name: Attr::none(cx, "rename"),
            de_name: Attr::none(cx, "rename"),
            de_aliases: VecAttr::none(cx, "rename"),
            skip_serializing: Attr::none(cx, "skip_serializing"),
            skip_deserializing: Attr::none(cx, "skip_deserializing"),
            ser_bound: Attr::none(cx, "bound"),
            de_bound: Attr::none(cx, "bound"),
            serialize_with: Attr::none(cx, "serialize_with"),
            deserialize_with: Attr::none(cx, "deserialize_with"),
        }
    }

    fn try_parse(
        &mut self,
        cx: &Ctxt,
        name: Option<&str>,
        meta: &NestedMeta<'_>,
    ) -> syntax::Result<bool> {
        match name {
            Some("rename") => {
                let (ser, de) = get_ser_and_de::<LitStr, _, _>(cx, "rename", meta, get_lit_str2)?;
                self.ser_name
                    .set_opt(&meta.path, ser.at_most_one().as_ref().map(Name::from));
                for v in de.get() {
                    self.de_name.set_if_none(Name::from(&v));
                    self.de_aliases.insert(&meta.path, Name::from(&v));
                }
            }
            Some("alias") => {
                if let Some(s) = get_lit_str(cx, "alias", meta)? {
                    self.de_aliases.insert(&meta.path, Name::from(&s));
                }
            }
            Some("skip") => {
                self.skip_serializing.set_true(&meta.path);
                self.skip_deserializing.set_true(&meta.path);
            }
            Some("skip_serializing") => self.skip_serializing.set_true(&meta.path),
            Some("skip_deserializing") => self.skip_deserializing.set_true(&meta.path),
            Some("bound") => parse_bound(cx, meta, &mut self.ser_bound, &mut self.de_bound)?,
            Some("serialize_with") => {
                self.serialize_with.set_opt(
                    &meta.path,
                    parse_lit::<ExprPath>(cx, "serialize_with", meta, false)?,
                );
            }
            Some("deserialize_with") => {
                self.deserialize_with.set_opt(
                    &meta.path,
                    parse_lit::<ExprPath>(cx, "deserialize_with", meta, false)?,
                );
            }
            Some("with") => {
                if let Some(path) = parse_lit::<ExprPath>(cx, "with", meta, false)? {
                    let mut ser_path = path.clone();
                    ser_path
                        .path
                        .segments
                        .push(Ident::new("serialize", ser_path.span()).into());
                    self.serialize_with.set(&meta.path, ser_path);
                    let mut de_path = path;
                    de_path
                        .path
                        .segments
                        .push(Ident::new("deserialize", de_path.span()).into());
                    self.deserialize_with.set(&meta.path, de_path);
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }
}

fn parse_serde_attrs(
    cx: &Ctxt,
    attrs: &[Attribute],
    mut on_other: impl FnMut(&Attribute),
    mut on_meta: impl FnMut(Option<&str>, NestedMeta<'_>) -> syntax::Result<()>,
) {
    for attr in attrs {
        if !attr.path().is_ident("serde") {
            on_other(attr);
            continue;
        }
        if let syntax::Meta::List(meta) = &attr.meta
            && meta.tokens.is_empty()
        {
            continue;
        }
        if let Err(err) = attr.parse_nested_meta(|meta| {
            let ident = meta.path.get_ident().map(ToString::to_string);
            on_meta(ident.as_deref(), meta)
        }) {
            cx.syn_error(err);
        }
    }
}

fn unknown_attr(meta: &NestedMeta<'_>, kind: &str) -> syntax::Error {
    let path = meta.path.to_token_stream().to_string().replace(' ', "");
    meta.error(format_args!("unknown serde {} attribute `{}`", kind, path))
}

fn parse_rename_all(
    cx: &Ctxt,
    attr_name: &'static str,
    meta: &NestedMeta<'_>,
    ser_rule: &mut Attr<RenameRule>,
    de_rule: &mut Attr<RenameRule>,
) -> syntax::Result<()> {
    let one_name = meta.input.peek_punct('=');
    let (ser, de) = get_renames(cx, attr_name, meta)?;
    if let Some(ser) = ser {
        match RenameRule::from_str(&ser.value()) {
            Ok(rule) => ser_rule.set(&meta.path, rule),
            Err(err) => cx.error_spanned_by(ser, err),
        }
    }
    if let Some(de) = de {
        match RenameRule::from_str(&de.value()) {
            Ok(rule) => de_rule.set(&meta.path, rule),
            Err(err) if !one_name => cx.error_spanned_by(de, err),
            Err(_) => {}
        }
    }
    Ok(())
}

fn parse_bound(
    cx: &Ctxt,
    meta: &NestedMeta<'_>,
    ser_bound: &mut Attr<Vec<WherePredicate>>,
    de_bound: &mut Attr<Vec<WherePredicate>>,
) -> syntax::Result<()> {
    let (ser, de) = get_ser_and_de(cx, "bound", meta, parse_lit_into_where)?;
    ser_bound.set_opt(&meta.path, ser.at_most_one());
    de_bound.set_opt(&meta.path, de.at_most_one());
    Ok(())
}

impl Container {
    pub fn from_ast(cx: &Ctxt, item: &syntax::DeriveInput) -> Self {
        let mut ser_name = Attr::none(cx, "rename");
        let mut de_name = Attr::none(cx, "rename");
        let mut transparent = Attr::none(cx, "transparent");
        let mut deny_unknown_fields = Attr::none(cx, "deny_unknown_fields");
        let mut default = Attr::none(cx, "default");
        let mut rename_all_ser = Attr::none(cx, "rename_all");
        let mut rename_all_de = Attr::none(cx, "rename_all");
        let mut rename_all_fields_ser = Attr::none(cx, "rename_all_fields");
        let mut rename_all_fields_de = Attr::none(cx, "rename_all_fields");
        let mut ser_bound = Attr::none(cx, "bound");
        let mut de_bound = Attr::none(cx, "bound");
        let mut untagged = Attr::none(cx, "untagged");
        let mut internal_tag = Attr::none(cx, "tag");
        let mut content = Attr::none(cx, "content");
        let mut type_from = Attr::none(cx, "from");
        let mut type_try_from = Attr::none(cx, "try_from");
        let mut type_into = Attr::none(cx, "into");
        let mut remote = Attr::none(cx, "remote");
        let mut field_identifier = Attr::none(cx, "field_identifier");
        let mut variant_identifier = Attr::none(cx, "variant_identifier");
        let mut serde_path = Attr::none(cx, "crate");
        let mut expecting = Attr::none(cx, "expecting");
        let mut non_exhaustive = false;
        let mut is_packed = false;
        let is_enum = matches!(item.data, syntax::Data::Enum(_));

        parse_serde_attrs(
            cx,
            &item.attrs,
            |attr| {
                non_exhaustive |=
                    matches!(&attr.meta, syntax::Meta::Path(p) if p.is_ident("non_exhaustive"));
                if attr.path().is_ident("repr") {
                    let _ = attr.parse_args_with(|input: ParseStream| {
                        while let Some(tok) = input.next_tree() {
                            if let TokenTree::Ident(id) = tok {
                                is_packed |= id.to_string() == "packed";
                            }
                        }
                        Ok(())
                    });
                }
            },
            |name, meta| {
                match name {
                    Some("rename") => {
                        let (ser, de) = get_renames(cx, "rename", &meta)?;
                        ser_name.set_opt(&meta.path, ser.as_ref().map(Name::from));
                        de_name.set_opt(&meta.path, de.as_ref().map(Name::from));
                    }
                    Some("rename_all") => {
                        parse_rename_all(
                            cx,
                            "rename_all",
                            &meta,
                            &mut rename_all_ser,
                            &mut rename_all_de,
                        )?;
                    }
                    Some("rename_all_fields") if is_enum => {
                        parse_rename_all(
                            cx,
                            "rename_all_fields",
                            &meta,
                            &mut rename_all_fields_ser,
                            &mut rename_all_fields_de,
                        )?;
                    }
                    Some("rename_all_fields") => {
                        let _ = get_renames(cx, "rename_all_fields", &meta)?;
                        cx.syn_error(
                            meta.error("#[serde(rename_all_fields)] can only be used on enums"),
                        );
                    }
                    Some("transparent") => transparent.set_true(meta.path),
                    Some("deny_unknown_fields") => deny_unknown_fields.set_true(meta.path),
                    Some("default") => {
                        let has_eq = meta.input.peek_punct('=');
                        let val = if has_eq {
                            parse_lit::<ExprPath>(cx, "default", &meta, false)?.map(Default::Path)
                        } else {
                            Some(Default::Default)
                        };
                        if let Some(val) = val {
                            match &item.data {
                                syntax::Data::Struct(syntax::DataStruct {
                                    fields: syntax::Fields::Named(_) | syntax::Fields::Unnamed(_),
                                    ..
                                }) => default.set(&meta.path, val),
                                syntax::Data::Struct(syntax::DataStruct { fields, .. })
                                    if has_eq =>
                                {
                                    let _ = fields;
                                    cx.syn_error(meta.error(
                                        "#[serde(default = \"...\")] can only be used on structs that have fields",
                                    ));
                                }
                                syntax::Data::Struct(syntax::DataStruct { fields, .. }) => {
                                    cx.error_spanned_by(
                                        fields,
                                        "#[serde(default)] can only be used on structs that have fields",
                                    );
                                }
                                _ => cx.syn_error(meta.error(if has_eq {
                                    "#[serde(default = \"...\")] can only be used on structs"
                                } else {
                                    "#[serde(default)] can only be used on structs"
                                })),
                            }
                        }
                    }
                    Some("bound") => parse_bound(cx, &meta, &mut ser_bound, &mut de_bound)?,
                    Some("untagged") if is_enum => untagged.set_true(&meta.path),
                    Some("untagged") => {
                        cx.syn_error(meta.error("#[serde(untagged)] can only be used on enums"));
                    }
                    Some("tag") => {
                        if let Some(s) = get_lit_str(cx, "tag", &meta)? {
                            if is_enum
                                || matches!(
                                    &item.data,
                                    syntax::Data::Struct(syntax::DataStruct {
                                        fields: syntax::Fields::Named(_),
                                        ..
                                    })
                                )
                            {
                                internal_tag.set(&meta.path, s.value());
                            } else {
                                cx.syn_error(meta.error(
                                    "#[serde(tag = \"...\")] can only be used on enums and structs with named fields",
                                ));
                            }
                        }
                    }
                    Some("content") => {
                        if let Some(s) = get_lit_str(cx, "content", &meta)? {
                            if is_enum {
                                content.set(&meta.path, s.value());
                            } else {
                                cx.syn_error(meta.error(
                                    "#[serde(content = \"...\")] can only be used on enums",
                                ));
                            }
                        }
                    }
                    Some("from") => {
                        type_from.set_opt(&meta.path, parse_lit::<Type>(cx, "from", &meta, true)?)
                    }
                    Some("try_from") => type_try_from
                        .set_opt(&meta.path, parse_lit::<Type>(cx, "try_from", &meta, true)?),
                    Some("into") => {
                        type_into.set_opt(&meta.path, parse_lit::<Type>(cx, "into", &meta, true)?)
                    }
                    Some("remote") => {
                        if let Some(path) = parse_lit::<Path>(cx, "remote", &meta, false)? {
                            remote.set(
                                &meta.path,
                                if is_primitive_path(&path, "Self") {
                                    item.ident.clone().into()
                                } else {
                                    path
                                },
                            );
                        }
                    }
                    Some("field_identifier") => field_identifier.set_true(&meta.path),
                    Some("variant_identifier") => variant_identifier.set_true(&meta.path),
                    Some("crate") => serde_path
                        .set_opt(&meta.path, parse_lit::<Path>(cx, "crate", &meta, false)?),
                    Some("expecting") => {
                        expecting.set_opt(
                            &meta.path,
                            get_lit_str(cx, "expecting", &meta)?.map(|s| s.value()),
                        );
                    }
                    _ => return Err(unknown_attr(&meta, "container")),
                }
                Ok(())
            },
        );

        Self {
            name: MultiName::from_attrs(Name::from(&unraw(&item.ident)), ser_name, de_name, None),
            transparent: transparent.get_bool(),
            deny_unknown_fields: deny_unknown_fields.get_bool(),
            default: default.get().unwrap_or(Default::None),
            rename_all_rules: RenameAllRules {
                serialize: rename_all_ser.get().unwrap_or(RenameRule::None),
                deserialize: rename_all_de.get().unwrap_or(RenameRule::None),
            },
            rename_all_fields_rules: RenameAllRules {
                serialize: rename_all_fields_ser.get().unwrap_or(RenameRule::None),
                deserialize: rename_all_fields_de.get().unwrap_or(RenameRule::None),
            },
            ser_bound: ser_bound.get(),
            de_bound: de_bound.get(),
            tag: decide_tag(cx, item, untagged, internal_tag, content),
            type_from: type_from.get(),
            type_try_from: type_try_from.get(),
            type_into: type_into.get(),
            remote: remote.get(),
            identifier: decide_identifier(cx, item, field_identifier, variant_identifier),
            serde_path: serde_path.get(),
            is_packed,
            expecting: expecting.get(),
            non_exhaustive,
        }
    }
}

fn decide_tag(
    cx: &Ctxt,
    item: &syntax::DeriveInput,
    untagged: Attr<()>,
    internal_tag: Attr<String>,
    content: Attr<String>,
) -> TagType {
    let err_all = |spans: &[Tokens], msg: &str| {
        for s in spans {
            cx.error_spanned_by(s, msg);
        }
        TagType::External
    };
    match (
        untagged.get_with_tokens(),
        internal_tag.get_with_tokens(),
        content.get_with_tokens(),
    ) {
        (None, None, None) => TagType::External,
        (Some(_), None, None) => TagType::None,
        (None, Some((_, tag)), None) => {
            if let syntax::Data::Enum(data) = &item.data {
                if let Some(v) = data.variants.iter().find(
                    |v| matches!(&v.fields, syntax::Fields::Unnamed(f) if f.unnamed.len() != 1),
                ) {
                    cx.error_spanned_by(
                        v,
                        "#[serde(tag = \"...\")] cannot be used with tuple variants",
                    );
                }
            }
            TagType::Internal { tag }
        }
        (None, Some((_, tag)), Some((_, content))) => TagType::Adjacent { tag, content },
        (Some((u, ())), Some((t, _)), None) => err_all(
            &[u, t],
            "enum cannot be both untagged and internally tagged",
        ),
        (None, None, Some((c, _))) => err_all(
            &[c],
            "#[serde(tag = \"...\", content = \"...\")] must be used together",
        ),
        (Some((u, ())), None, Some((c, _))) => err_all(
            &[u, c],
            "untagged enum cannot have #[serde(content = \"...\")]",
        ),
        (Some((u, ())), Some((t, _)), Some((c, _))) => err_all(
            &[u, t, c],
            "untagged enum cannot have #[serde(tag = \"...\", content = \"...\")]",
        ),
    }
}

fn decide_identifier(
    cx: &Ctxt,
    item: &syntax::DeriveInput,
    field_identifier: Attr<()>,
    variant_identifier: Attr<()>,
) -> Identifier {
    match (
        &item.data,
        field_identifier.get_with_tokens(),
        variant_identifier.get_with_tokens(),
    ) {
        (_, None, None) => Identifier::No,
        (_, Some((ft, ())), Some((vt, ()))) => {
            let msg =
                "#[serde(field_identifier)] and #[serde(variant_identifier)] cannot both be set";
            cx.error_spanned_by(ft, msg);
            cx.error_spanned_by(vt, msg);
            Identifier::No
        }
        (syntax::Data::Enum(_), Some(_), None) => Identifier::Field,
        (syntax::Data::Enum(_), None, Some(_)) => Identifier::Variant,
        (data, field_some, _) => {
            let kind = if field_some.is_some() {
                "field_identifier"
            } else {
                "variant_identifier"
            };
            let msg = format!("#[serde({})] can only be used on an enum", kind);
            match data {
                syntax::Data::Struct(s) => cx.error_spanned_by(&s.struct_token, msg),
                syntax::Data::Union(u) => cx.error_spanned_by(&u.union_token, msg),
                syntax::Data::Enum(_) => unreachable!(),
            }
            Identifier::No
        }
    }
}

impl Variant {
    pub fn from_ast(cx: &Ctxt, variant: &syntax::Variant) -> Self {
        let mut common = CommonMemberAttrs::new(cx);
        let mut rename_all_ser = Attr::none(cx, "rename_all");
        let mut rename_all_de = Attr::none(cx, "rename_all");
        let mut other = Attr::none(cx, "other");
        let mut borrow = Attr::none(cx, "borrow");
        let mut untagged = Attr::none(cx, "untagged");

        parse_serde_attrs(
            cx,
            &variant.attrs,
            |_| {},
            |name, meta| {
                if common.try_parse(cx, name, &meta)? {
                    return Ok(());
                }
                match name {
                    Some("rename_all") => {
                        parse_rename_all(
                            cx,
                            "rename_all",
                            &meta,
                            &mut rename_all_ser,
                            &mut rename_all_de,
                        )?;
                    }
                    Some("other") => other.set_true(&meta.path),
                    Some("untagged") => untagged.set_true(&meta.path),
                    Some("borrow") => {
                        let lifetimes = if meta.input.peek_punct('=') {
                            Some(parse_lit_into_lifetimes(cx, &meta)?)
                        } else {
                            None
                        };
                        if matches!(&variant.fields, syntax::Fields::Unnamed(f) if f.unnamed.len() == 1)
                        {
                            borrow.set(
                                &meta.path,
                                BorrowAttribute {
                                    path: meta.path.clone(),
                                    lifetimes,
                                },
                            );
                        } else {
                            cx.error_spanned_by(
                                variant,
                                "#[serde(borrow)] may only be used on newtype variants",
                            );
                        }
                    }
                    _ => return Err(unknown_attr(&meta, "variant")),
                }
                Ok(())
            },
        );

        Self {
            name: MultiName::from_attrs(
                Name::from(&unraw(&variant.ident)),
                common.ser_name,
                common.de_name,
                Some(common.de_aliases),
            ),
            rename_all_rules: RenameAllRules {
                serialize: rename_all_ser.get().unwrap_or(RenameRule::None),
                deserialize: rename_all_de.get().unwrap_or(RenameRule::None),
            },
            ser_bound: common.ser_bound.get(),
            de_bound: common.de_bound.get(),
            skip_deserializing: common.skip_deserializing.get_bool(),
            skip_serializing: common.skip_serializing.get_bool(),
            other: other.get_bool(),
            serialize_with: common.serialize_with.get(),
            deserialize_with: common.deserialize_with.get(),
            borrow: borrow.get(),
            untagged: untagged.get_bool(),
        }
    }
}

impl Field {
    pub fn from_ast(
        cx: &Ctxt,
        index: usize,
        field: &syntax::Field,
        attrs: Option<&Variant>,
        container_default: &Default,
        private: &Ident,
    ) -> Self {
        let mut common = CommonMemberAttrs::new(cx);
        let mut skip_serializing_if = Attr::none(cx, "skip_serializing_if");
        let mut default = Attr::none(cx, "default");
        let mut borrowed_lifetimes = Attr::none(cx, "borrow");
        let mut getter = Attr::none(cx, "getter");
        let mut flatten = Attr::none(cx, "flatten");

        let ident = match &field.ident {
            Some(ident) => Name::from(&unraw(ident)),
            None => Name {
                value: index.to_string(),
                span: Span::call_site(),
            },
        };

        if let Some(b) = attrs.and_then(|v| v.borrow.as_ref()) {
            apply_borrow_lifetimes(
                cx,
                &ident,
                field,
                &b.path,
                b.lifetimes.clone(),
                &mut borrowed_lifetimes,
            );
        }

        parse_serde_attrs(
            cx,
            &field.attrs,
            |_| {},
            |name, meta| {
                if common.try_parse(cx, name, &meta)? {
                    return Ok(());
                }
                match name {
                    Some("default") => {
                        if meta.input.peek_punct('=') {
                            default.set_opt(
                                &meta.path,
                                parse_lit::<ExprPath>(cx, "default", &meta, false)?
                                    .map(Default::Path),
                            );
                        } else {
                            default.set(&meta.path, Default::Default);
                        }
                    }
                    Some("skip_serializing_if") => {
                        skip_serializing_if.set_opt(
                            &meta.path,
                            parse_lit::<ExprPath>(cx, "skip_serializing_if", &meta, false)?,
                        );
                    }
                    Some("getter") => {
                        getter.set_opt(
                            &meta.path,
                            parse_lit::<ExprPath>(cx, "getter", &meta, false)?,
                        );
                    }
                    Some("flatten") => flatten.set_true(&meta.path),
                    Some("borrow") => {
                        let lifetimes = if meta.input.peek_punct('=') {
                            Some(parse_lit_into_lifetimes(cx, &meta)?)
                        } else {
                            None
                        };
                        apply_borrow_lifetimes(
                            cx,
                            &ident,
                            field,
                            &meta.path,
                            lifetimes,
                            &mut borrowed_lifetimes,
                        );
                    }
                    _ => return Err(unknown_attr(&meta, "field")),
                }
                Ok(())
            },
        );

        if container_default.is_none() && common.skip_deserializing.get_bool() {
            default.set_if_none(Default::Default);
        }

        let mut borrowed_lifetimes = borrowed_lifetimes.get().unwrap_or_default();
        if !borrowed_lifetimes.is_empty() {
            let cow_fn = if is_cow(&field.ty, is_str) {
                Some("borrow_cow_str")
            } else if is_cow(&field.ty, is_slice_u8) {
                Some("borrow_cow_bytes")
            } else {
                None
            };
            if let Some(func) = cow_fn {
                common
                    .deserialize_with
                    .set_if_none(borrow_cow_expr(private, func));
            }
        } else if is_implicitly_borrowed(&field.ty) {
            collect_lifetimes(&field.ty, &mut borrowed_lifetimes);
        }

        Self {
            name: MultiName::from_attrs(
                ident,
                common.ser_name,
                common.de_name,
                Some(common.de_aliases),
            ),
            skip_serializing: common.skip_serializing.get_bool(),
            skip_deserializing: common.skip_deserializing.get_bool(),
            skip_serializing_if: skip_serializing_if.get(),
            default: default.get().unwrap_or(Default::None),
            serialize_with: common.serialize_with.get(),
            deserialize_with: common.deserialize_with.get(),
            ser_bound: common.ser_bound.get(),
            de_bound: common.de_bound.get(),
            borrowed_lifetimes,
            getter: getter.get(),
            flatten: flatten.get_bool(),
            transparent: false,
        }
    }
}

fn apply_borrow_lifetimes(
    cx: &Ctxt,
    ident: &Name,
    field: &syntax::Field,
    path: &Path,
    explicit: Option<BTreeSet<Lifetime>>,
    out: &mut Attr<BTreeSet<Lifetime>>,
) {
    let mut borrowable = BTreeSet::new();
    collect_lifetimes(&field.ty, &mut borrowable);
    if borrowable.is_empty() {
        cx.error_spanned_by(
            field,
            format!("field `{}` has no lifetimes to borrow", ident),
        );
        return;
    }
    match explicit {
        Some(lifetimes) => {
            for l in &lifetimes {
                if !borrowable.contains(l) {
                    cx.error_spanned_by(
                        field,
                        format!("field `{}` does not have lifetime {}", ident, l),
                    );
                }
            }
            out.set(path, lifetimes);
        }
        None => out.set(path, borrowable),
    }
}

fn borrow_cow_expr(private: &Ident, func: &str) -> ExprPath {
    let span = Span::call_site();
    let segments = [
        Ident::new("_serde", span),
        private.clone(),
        Ident::new("de", span),
        Ident::new(func, span),
    ]
    .into_iter()
    .map(syntax::PathSegment::from)
    .collect();
    ExprPath {
        attrs: Vec::new(),
        qself: None,
        path: Path {
            leading_colon: None,
            segments,
        },
    }
}

fn get_ser_and_de<'c, T, F, R>(
    cx: &'c Ctxt,
    attr_name: &'static str,
    meta: &NestedMeta<'_>,
    f: F,
) -> syntax::Result<(VecAttr<'c, T>, VecAttr<'c, T>)>
where
    T: Clone,
    F: Fn(&Ctxt, &'static str, &'static str, &NestedMeta<'_>) -> syntax::Result<R>,
    R: Into<Option<T>>,
{
    let mut ser_meta = VecAttr::none(cx, attr_name);
    let mut de_meta = VecAttr::none(cx, attr_name);
    let lookahead = meta.input.lookahead1();
    if lookahead.peek_punct('=') {
        if let Some(both) = f(cx, attr_name, attr_name, meta)?.into() {
            ser_meta.insert(&meta.path, both.clone());
            de_meta.insert(&meta.path, both);
        }
    } else if lookahead.peek_group(Delimiter::Parenthesis) {
        meta.parse_nested_meta(|meta| {
            if meta.path.is_ident("serialize") {
                if let Some(v) = f(cx, attr_name, "serialize", &meta)?.into() {
                    ser_meta.insert(&meta.path, v);
                }
            } else if meta.path.is_ident("deserialize") {
                if let Some(v) = f(cx, attr_name, "deserialize", &meta)?.into() {
                    de_meta.insert(&meta.path, v);
                }
            } else {
                return Err(meta.error(format_args!(
                    "malformed {0} attribute, expected `{0}(serialize = ..., deserialize = ...)`",
                    attr_name,
                )));
            }
            Ok(())
        })?;
    } else {
        return Err(lookahead.error());
    }
    Ok((ser_meta, de_meta))
}

fn get_renames(
    cx: &Ctxt,
    attr_name: &'static str,
    meta: &NestedMeta<'_>,
) -> syntax::Result<(Option<LitStr>, Option<LitStr>)> {
    let (ser, de) = get_ser_and_de(cx, attr_name, meta, get_lit_str2)?;
    Ok((ser.at_most_one(), de.at_most_one()))
}

fn get_lit_str(
    cx: &Ctxt,
    attr_name: &'static str,
    meta: &NestedMeta<'_>,
) -> syntax::Result<Option<LitStr>> {
    get_lit_str2(cx, attr_name, attr_name, meta)
}

fn get_lit_str2(
    cx: &Ctxt,
    attr_name: &'static str,
    meta_item_name: &'static str,
    meta: &NestedMeta<'_>,
) -> syntax::Result<Option<LitStr>> {
    let expr = meta.value()?.take_until_comma();
    let buffer = ParseBuffer::new(expr.clone());
    match buffer.parse::<Lit>() {
        Ok(Lit::Str(lit)) if buffer.is_empty() => {
            if !lit.suffix().is_empty() {
                cx.error_spanned_by(
                    &lit,
                    format!("unexpected suffix `{}` on string literal", lit.suffix()),
                );
            }
            Ok(Some(lit))
        }
        _ => {
            cx.error_spanned_by(
                expr,
                format!(
                    "expected serde {} attribute to be a string: `{} = \"...\"`",
                    attr_name, meta_item_name
                ),
            );
            Ok(None)
        }
    }
}

fn parse_lit<T: Parse>(
    cx: &Ctxt,
    attr_name: &'static str,
    meta: &NestedMeta<'_>,
    is_type: bool,
) -> syntax::Result<Option<T>> {
    let Some(s) = get_lit_str(cx, attr_name, meta)? else {
        return Ok(None);
    };
    Ok(match s.parse() {
        Ok(val) => Some(val),
        Err(_) => {
            let msg = if is_type {
                format!("failed to parse type: {} = {:?}", attr_name, s.value())
            } else {
                format!("failed to parse path: {:?}", s.value())
            };
            cx.error_spanned_by(&s, msg);
            None
        }
    })
}

fn parse_lit_into_where(
    cx: &Ctxt,
    attr_name: &'static str,
    meta_item_name: &'static str,
    meta: &NestedMeta<'_>,
) -> syntax::Result<Vec<WherePredicate>> {
    let Some(s) = get_lit_str2(cx, attr_name, meta_item_name, meta)? else {
        return Ok(Vec::new());
    };
    Ok(
        match s.parse_with(Punctuated::<WherePredicate, syntax::token::Comma>::parse_terminated) {
            Ok(preds) => Vec::from_iter(preds),
            Err(err) => {
                cx.error_spanned_by(s, err);
                Vec::new()
            }
        },
    )
}

fn parse_lit_into_lifetimes(
    cx: &Ctxt,
    meta: &NestedMeta<'_>,
) -> syntax::Result<BTreeSet<Lifetime>> {
    let Some(s) = get_lit_str(cx, "borrow", meta)? else {
        return Ok(BTreeSet::new());
    };
    if let Ok(lifetimes) = s.parse_with(|input: ParseStream| {
        let mut set = BTreeSet::new();
        while !input.is_empty() {
            let lifetime: Lifetime = input.parse()?;
            if !set.insert(lifetime.clone()) {
                cx.error_spanned_by(&s, format!("duplicate borrowed lifetime `{}`", lifetime));
            }
            if input.is_empty() {
                break;
            }
            input.parse::<syntax::token::Plus>()?;
        }
        Ok(set)
    }) {
        if lifetimes.is_empty() {
            cx.error_spanned_by(s, "at least one lifetime must be borrowed");
        }
        return Ok(lifetimes);
    }
    cx.error_spanned_by(
        &s,
        format!("failed to parse borrowed lifetimes: {:?}", s.value()),
    );
    Ok(BTreeSet::new())
}

fn last_segment_args<'a>(
    ty: &'a Type,
    name: &str,
) -> Option<&'a Punctuated<GenericArgument, syntax::token::Comma>> {
    let Type::Path(ty) = ungroup(ty) else {
        return None;
    };
    let seg = ty.path.segments.last()?;
    let PathArguments::AngleBracketed(bracketed) = &seg.arguments else {
        return None;
    };
    (seg.ident == name).then_some(&bracketed.args)
}

fn is_cow(ty: &Type, elem: fn(&Type) -> bool) -> bool {
    last_segment_args(ty, "Cow").is_some_and(|args| {
        args.len() == 2
            && matches!((&args[0], &args[1]), (GenericArgument::Lifetime(_), GenericArgument::Type(a)) if elem(a))
    })
}

fn is_implicitly_borrowed(ty: &Type) -> bool {
    is_implicitly_borrowed_ref(ty)
        || last_segment_args(ty, "Option").is_some_and(|args| {
            args.len() == 1
                && matches!(&args[0], GenericArgument::Type(a) if is_implicitly_borrowed_ref(a))
        })
}

fn is_implicitly_borrowed_ref(ty: &Type) -> bool {
    matches!(ungroup(ty), Type::Reference(ty) if ty.mutability.is_none() && (is_str(&ty.elem) || is_slice_u8(&ty.elem)))
}

fn is_str(ty: &Type) -> bool {
    is_primitive_type(ty, "str")
}

fn is_slice_u8(ty: &Type) -> bool {
    matches!(ungroup(ty), Type::Slice(ty) if is_primitive_type(&ty.elem, "u8"))
}

fn is_primitive_type(ty: &Type, primitive: &str) -> bool {
    matches!(ungroup(ty), Type::Path(ty) if ty.qself.is_none() && is_primitive_path(&ty.path, primitive))
}

fn is_primitive_path(path: &Path, primitive: &str) -> bool {
    path.leading_colon.is_none()
        && path.segments.len() == 1
        && path.segments[0].ident == primitive
        && path.segments[0].arguments.is_empty()
}

fn collect_lifetimes(ty: &Type, out: &mut BTreeSet<Lifetime>) {
    match ty {
        Type::Slice(TypeSlice { elem, .. })
        | Type::Array(TypeArray { elem, .. })
        | Type::Ptr(TypePtr { elem, .. })
        | Type::Paren(TypeParen { elem, .. })
        | Type::Group(TypeGroup { elem, .. }) => collect_lifetimes(elem, out),
        Type::Reference(ty) => {
            out.extend(ty.lifetime.iter().cloned());
            collect_lifetimes(&ty.elem, out);
        }
        Type::Tuple(ty) => {
            for elem in &ty.elems {
                collect_lifetimes(elem, out);
            }
        }
        Type::Path(ty) => {
            if let Some(qself) = &ty.qself {
                collect_lifetimes(&qself.ty, out);
            }
            for seg in &ty.path.segments {
                if let PathArguments::AngleBracketed(b) = &seg.arguments {
                    for arg in &b.args {
                        match arg {
                            GenericArgument::Lifetime(l) => {
                                out.insert(l.clone());
                            }
                            GenericArgument::Type(t) => collect_lifetimes(t, out),
                            GenericArgument::AssocType(a) => collect_lifetimes(&a.ty, out),
                            _ => {}
                        }
                    }
                }
            }
        }
        Type::Macro(ty) => collect_lifetimes_from_tokens(ty.tokens.clone(), out),
        _ => {}
    }
}

fn collect_lifetimes_from_tokens(tokens: Tokens, out: &mut BTreeSet<Lifetime>) {
    let mut iter = tokens.into_iter();
    while let Some(tt) = iter.next() {
        match &tt {
            TokenTree::Punct(op) if op.as_char() == '\'' && op.spacing() == Spacing::Joint => {
                if let Some(TokenTree::Ident(ident)) = iter.next() {
                    out.insert(Lifetime {
                        apostrophe: op.span(),
                        ident: Ident::from_raw(ident),
                    });
                }
            }
            TokenTree::Group(g) => {
                collect_lifetimes_from_tokens(Tokens::from_stream(g.stream()), out)
            }
            _ => {}
        }
    }
}
