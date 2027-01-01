use crate::internals::Name;
use crate::internals::ast::{Container, Data, Field, Style, Variant};
use crate::internals::{Ctxt, Derive, attr, replace_receiver, ungroup};
use crate::support::{
    Expr, Fragment, Stmts, allow_deprecated, field_i, pretend_used, this_type, this_value,
    wrap_in_const,
};
use crate::{bound, private};
use nanocode_macro_support as syntax;
use std::collections::BTreeSet;
use std::ptr;
use syntax::{
    Ident, Index, Member, Punctuated, Span, Spanned, ToTokens, Tokens, parse_quote, quote,
    quote_spanned,
};

mod enum_;
mod identifier;
mod struct_;
mod tuple;

pub fn expand_derive_deserialize(input: &mut syntax::DeriveInput) -> syntax::Result<Tokens> {
    replace_receiver(input);

    let ctxt = Ctxt::new();
    let Some(cont) = Container::from_ast(&ctxt, input, Derive::Deserialize, &private.ident())
    else {
        return Err(ctxt.check().unwrap_err());
    };
    precondition(&ctxt, &cont);
    ctxt.check()?;

    let ident = &cont.ident;
    let params = Parameters::new(&cont);
    let (de_impl_generics, _, ty_generics, where_clause) = params.generics_with_de_lifetime();
    let body = Stmts(deserialize_body(&cont, &params));
    let delife = params.borrowed.de_lifetime();
    let allow_deprecated = allow_deprecated(input);

    let (header, sig_vis, ret_ty, used) = if let Some(remote) = cont.attrs.remote.as_ref() {
        let vis = &input.vis;
        (
            quote!(impl #de_impl_generics #ident #ty_generics #where_clause),
            quote!(#vis),
            quote!(#remote #ty_generics),
            Some(pretend_used(&cont, params.is_packed)),
        )
    } else {
        (
            quote!(impl #de_impl_generics _serde::Deserialize<#delife> for #ident #ty_generics #where_clause),
            quote!(),
            quote!(Self),
            None,
        )
    };

    let impl_block = quote! {
        #[automatically_derived]
        #allow_deprecated
        #header {
            #sig_vis fn deserialize<__D>(__deserializer: __D) -> _serde::#private::Result<#ret_ty, __D::Error>
            where
                __D: _serde::Deserializer<#delife>,
            {
                #used
                #body
            }
        }
    };

    Ok(wrap_in_const(cont.attrs.serde_path.as_ref(), impl_block))
}

fn precondition(cx: &Ctxt, cont: &Container) {
    if let Data::Struct(_, fields) = &cont.data
        && let Some(last) = fields.last()
        && let syntax::Type::Slice(_) = ungroup(last.ty)
    {
        cx.error_spanned_by(
            cont.original,
            "cannot deserialize a dynamically sized struct",
        );
    }
    if let BorrowedLifetimes::Borrowed(_) = borrowed_lifetimes(cont)
        && let Some(param) = cont
            .generics
            .lifetimes()
            .find(|p| p.lifetime.to_string() == "'de")
    {
        cx.error_spanned_by(
            &param.lifetime,
            "cannot deserialize when there is a lifetime parameter called 'de",
        );
    }
}

struct Parameters {
    local: Ident,
    this_type: syntax::Path,
    this_value: syntax::Path,
    generics: syntax::Generics,
    borrowed: BorrowedLifetimes,
    has_getter: bool,
    is_packed: bool,
}

impl Parameters {
    fn new(cont: &Container) -> Self {
        let borrowed = borrowed_lifetimes(cont);
        let generics = build_generics(cont, &borrowed);
        Self {
            local: cont.ident.clone(),
            this_type: this_type(cont),
            this_value: this_value(cont),
            generics,
            borrowed,
            has_getter: cont.data.has_getter(),
            is_packed: cont.attrs.is_packed,
        }
    }

    fn type_name(&self) -> String {
        self.this_type.segments.last().unwrap().ident.to_string()
    }

    fn construct_path(&self) -> Tokens {
        if self.has_getter {
            let local = &self.local;
            quote!(#local)
        } else {
            let this_value = &self.this_value;
            quote!(#this_value)
        }
    }

    fn wrap_getter(&self, result: Tokens) -> Tokens {
        if self.has_getter {
            let this_type = &self.this_type;
            let (_, ty_generics, _) = self.generics.split_for_impl();
            quote!(_serde::#private::Into::<#this_type #ty_generics>::into(#result))
        } else {
            result
        }
    }

    const fn generics_with_de_lifetime(
        &self,
    ) -> (
        DeImplGenerics<'_>,
        DeTypeGenerics<'_>,
        syntax::TypeGenerics<'_>,
        Option<&syntax::WhereClause>,
    ) {
        let (_, ty_generics, where_clause) = self.generics.split_for_impl();
        (
            DeImplGenerics(self),
            DeTypeGenerics(self),
            ty_generics,
            where_clause,
        )
    }
}

fn build_generics(cont: &Container, borrowed: &BorrowedLifetimes) -> syntax::Generics {
    let generics = bound::base_generics(cont, |f| f.de_bound.as_deref(), |v| v.de_bound.as_deref());
    match cont.attrs.de_bound.as_deref() {
        Some(predicates) => bound::with_where_predicates(&generics, predicates),
        None => {
            let generics = match cont.attrs.default {
                attr::Default::Default => bound::with_self_bound(
                    cont,
                    &generics,
                    &parse_quote!(_serde::#private::Default),
                ),
                attr::Default::None | attr::Default::Path(_) => generics,
            };
            let delife = borrowed.de_lifetime();
            let generics = bound::with_bound(
                cont,
                &generics,
                needs_deserialize_bound,
                &parse_quote!(_serde::Deserialize<#delife>),
            );
            bound::with_bound(
                cont,
                &generics,
                requires_default,
                &parse_quote!(_serde::#private::Default),
            )
        }
    }
}

fn needs_deserialize_bound(field: &attr::Field, variant: Option<&attr::Variant>) -> bool {
    !field.skip_deserializing
        && field.deserialize_with.is_none()
        && field.de_bound.is_none()
        && variant.is_none_or(|v| {
            !v.skip_deserializing && v.deserialize_with.is_none() && v.de_bound.is_none()
        })
}

const fn requires_default(field: &attr::Field, _variant: Option<&attr::Variant>) -> bool {
    matches!(field.default, attr::Default::Default)
}

enum BorrowedLifetimes {
    Borrowed(BTreeSet<syntax::Lifetime>),
    Static,
}

impl BorrowedLifetimes {
    fn de_lifetime(&self) -> syntax::Lifetime {
        let name = match *self {
            Self::Borrowed(_) => "'de",
            Self::Static => "'static",
        };
        syntax::Lifetime::new(name, Span::call_site())
    }

    fn de_lifetime_param(&self) -> Option<syntax::LifetimeParam> {
        match self {
            Self::Borrowed(bounds) => Some(syntax::LifetimeParam {
                attrs: Vec::new(),
                lifetime: syntax::Lifetime::new("'de", Span::call_site()),
                colon_token: None,
                bounds: bounds.iter().cloned().collect(),
            }),
            Self::Static => None,
        }
    }
}

fn borrowed_lifetimes(cont: &Container) -> BorrowedLifetimes {
    let mut lifetimes = BTreeSet::new();
    for field in cont
        .data
        .all_fields()
        .filter(|f| !f.attrs.skip_deserializing)
    {
        lifetimes.extend(field.attrs.borrowed_lifetimes.iter().cloned());
    }
    if lifetimes.iter().any(|b| b.to_string() == "'static") {
        BorrowedLifetimes::Static
    } else {
        BorrowedLifetimes::Borrowed(lifetimes)
    }
}

fn deserialize_body(cont: &Container, params: &Parameters) -> Fragment {
    if cont.attrs.transparent {
        return deserialize_transparent(cont, params);
    }
    if let Some(type_from) = &cont.attrs.type_from {
        return quote_block! {
            _serde::#private::Result::map(
                <#type_from as _serde::Deserialize>::deserialize(__deserializer),
                _serde::#private::From::from)
        };
    }
    if let Some(type_try_from) = &cont.attrs.type_try_from {
        return quote_block! {
            _serde::#private::Result::and_then(
                <#type_try_from as _serde::Deserialize>::deserialize(__deserializer),
                |v| _serde::#private::TryFrom::try_from(v).map_err(_serde::de::Error::custom))
        };
    }
    if !matches!(cont.attrs.identifier, attr::Identifier::No) {
        let Data::Enum(variants) = &cont.data else {
            unreachable!("checked in serde_derive_internals");
        };
        return identifier::deserialize_custom(params, variants, &cont.attrs);
    }
    match &cont.data {
        Data::Enum(variants) => enum_::deserialize(params, variants, &cont.attrs),
        Data::Struct(Style::Struct, fields) => {
            struct_::deserialize(params, fields, &cont.attrs, StructForm::Struct)
        }
        Data::Struct(Style::Tuple | Style::Newtype, fields) => {
            tuple::deserialize(params, fields, &cont.attrs, TupleForm::Tuple)
        }
        Data::Struct(Style::Unit, _) => deserialize_unit(params, &cont.attrs),
    }
}

fn deserialize_unit(params: &Parameters, cattrs: &attr::Container) -> Fragment {
    let this_value = &params.this_value;
    let type_name = &cattrs.name.deserialize;
    let default_expecting = format!("unit struct {}", params.type_name());
    let expecting = expecting_expr(cattrs.expecting.as_deref(), &default_expecting, "unit");
    let (visitor_def, visitor_expr) = define_visitor(
        params,
        "__Visitor",
        Some(&expecting),
        quote! {
            #[inline]
            fn visit_unit<__E>(self) -> _serde::#private::Result<Self::Value, __E>
            where
                __E: _serde::de::Error,
            {
                _serde::#private::Ok(#this_value)
            }
        },
    );
    quote_block! {
        #visitor_def
        _serde::Deserializer::deserialize_unit_struct(__deserializer, #type_name, #visitor_expr)
    }
}

fn deserialize_transparent(cont: &Container, params: &Parameters) -> Fragment {
    let Data::Struct(_, fields) = &cont.data else {
        unreachable!();
    };
    let this_value = &params.this_value;
    let transparent_field = fields.iter().find(|f| f.attrs.transparent).unwrap();
    let path = match &transparent_field.attrs.deserialize_with {
        Some(path) => quote!(#path),
        None => {
            let span = transparent_field.original.span();
            quote_spanned!(span=> _serde::Deserialize::deserialize)
        }
    };
    let assign = fields.iter().map(|field| {
        let member = &field.member;
        if ptr::eq(field, transparent_field) {
            quote!(#member: __transparent)
        } else {
            let value = match &field.attrs.default {
                attr::Default::Default => quote!(_serde::#private::Default::default()),
                attr::Default::Path(path) => quote_spanned!(path.span()=> #path()),
                attr::Default::None => quote!(_serde::#private::PhantomData),
            };
            quote!(#member: #value)
        }
    });
    quote_block! {
        _serde::#private::Result::map(
            #path(__deserializer),
            |__transparent| #this_value { #(#assign),* })
    }
}

fn define_visitor(
    params: &Parameters,
    name: &str,
    expecting: Option<&Tokens>,
    methods: Tokens,
) -> (Tokens, Tokens) {
    let visitor = Ident::new(name, Span::call_site());
    let this_type = &params.this_type;
    let (de_impl_generics, de_ty_generics, ty_generics, where_clause) =
        params.generics_with_de_lifetime();
    let delife = params.borrowed.de_lifetime();
    let expecting_fn = expecting.map(|exp| {
        quote! {
            fn expecting(&self, __formatter: &mut _serde::#private::Formatter) -> _serde::#private::fmt::Result {
                _serde::#private::Formatter::write_str(__formatter, #exp)
            }
        }
    });
    let def = quote! {
        #[doc(hidden)]
        struct #visitor #de_impl_generics #where_clause {
            marker: _serde::#private::PhantomData<#this_type #ty_generics>,
            lifetime: _serde::#private::PhantomData<&#delife ()>,
        }

        #[automatically_derived]
        impl #de_impl_generics _serde::de::Visitor<#delife> for #visitor #de_ty_generics #where_clause {
            type Value = #this_type #ty_generics;
            #expecting_fn
            #methods
        }
    };
    let init = quote! {
        #visitor {
            marker: _serde::#private::PhantomData::<#this_type #ty_generics>,
            lifetime: _serde::#private::PhantomData,
        }
    };
    (def, init)
}

fn let_default(cattrs: &attr::Container) -> Option<Tokens> {
    match &cattrs.default {
        attr::Default::Default => Some(quote!(
            let __default: Self::Value = _serde::#private::Default::default();
        )),
        attr::Default::Path(path) => Some(quote_spanned!(path.span()=>
            let __default: Self::Value = #path();
        )),
        attr::Default::None => None,
    }
}

enum TupleForm<'a> {
    Tuple,
    ExternallyTagged(&'a Ident),
    Untagged(&'a Ident),
}

enum StructForm<'a> {
    Struct,
    ExternallyTagged(&'a Ident),
    InternallyTagged(&'a Ident),
    Untagged(&'a Ident),
}

struct FieldWithAliases<'a> {
    ident: Ident,
    aliases: &'a BTreeSet<Name>,
}

fn deserialize_seq(
    type_path: &Tokens,
    params: &Parameters,
    fields: &[Field],
    cattrs: &attr::Container,
    expecting: &str,
) -> Fragment {
    let vars = (0..fields.len()).map(field_i);
    let count = fields
        .iter()
        .filter(|f| !f.attrs.skip_deserializing)
        .count();
    let expecting = if count == 1 {
        format!("{} with 1 element", expecting)
    } else {
        format!("{} with {} elements", expecting, count)
    };
    let expecting = cattrs.expecting.as_deref().unwrap_or(&expecting);

    let mut index_in_seq = 0_usize;
    let let_values = vars.clone().zip(fields).map(|(var, field)| {
        if field.attrs.skip_deserializing {
            let default = Expr(expr_is_missing(field, cattrs));
            return quote! { let #var = #default; };
        }
        let visit = match &field.attrs.deserialize_with {
            None => {
                let field_ty = field.ty;
                let span = field.original.span();
                let func = quote_spanned!(span=> _serde::de::SeqAccess::next_element::<#field_ty>);
                quote!(#func(&mut __seq)?)
            }
            Some(path) => {
                let (wrapper, wrapper_ty) = wrap_deserialize_field_with(params, field.ty, path);
                quote!({
                    #wrapper
                    _serde::#private::Option::map(
                        _serde::de::SeqAccess::next_element::<#wrapper_ty>(&mut __seq)?,
                        |__wrap| __wrap.value)
                })
            }
        };
        let value_if_none = field_default_expr(field, cattrs).unwrap_or_else(|| {
            quote!(return _serde::#private::Err(_serde::de::Error::invalid_length(#index_in_seq, &#expecting)))
        });
        index_in_seq += 1;
        quote! {
            let #var = match #visit {
                _serde::#private::Some(__value) => __value,
                _serde::#private::None => #value_if_none,
            };
        }
    });

    let result = params.wrap_getter(quote! { #type_path ( #(#vars),* ) });
    let let_default = let_default(cattrs);
    quote_block! {
        #let_default
        #(#let_values)*
        _serde::#private::Ok(#result)
    }
}

fn wrap_deserialize_with(
    params: &Parameters,
    value_ty: &Tokens,
    deserialize_with: &syntax::ExprPath,
) -> (Tokens, Tokens) {
    let this_type = &params.this_type;
    let (de_impl_generics, de_ty_generics, ty_generics, where_clause) =
        params.generics_with_de_lifetime();
    let delife = params.borrowed.de_lifetime();
    let value = quote_spanned! {deserialize_with.span()=>
        #deserialize_with(__deserializer)?
    };
    let wrapper = quote! {
        #[doc(hidden)]
        struct __DeserializeWith #de_impl_generics #where_clause {
            value: #value_ty,
            phantom: _serde::#private::PhantomData<#this_type #ty_generics>,
            lifetime: _serde::#private::PhantomData<&#delife ()>,
        }

        #[automatically_derived]
        impl #de_impl_generics _serde::Deserialize<#delife> for __DeserializeWith #de_ty_generics #where_clause {
            fn deserialize<__D>(__deserializer: __D) -> _serde::#private::Result<Self, __D::Error>
            where
                __D: _serde::Deserializer<#delife>,
            {
                _serde::#private::Ok(__DeserializeWith {
                    value: #value,
                    phantom: _serde::#private::PhantomData,
                    lifetime: _serde::#private::PhantomData,
                })
            }
        }
    };
    (wrapper, quote!(__DeserializeWith #de_ty_generics))
}

fn wrap_deserialize_field_with(
    params: &Parameters,
    field_ty: &syntax::Type,
    deserialize_with: &syntax::ExprPath,
) -> (Tokens, Tokens) {
    wrap_deserialize_with(params, &quote!(#field_ty), deserialize_with)
}

fn unwrap_to_variant_closure(params: &Parameters, variant: &Variant, with_wrapper: bool) -> Tokens {
    let this_value = &params.this_value;
    let variant_ident = &variant.ident;
    let (arg, wrapper) = if with_wrapper {
        (quote!(__wrap), quote!(__wrap.value))
    } else {
        let field_tys = variant.fields.iter().map(|f| f.ty);
        (quote!(__wrap: (#(#field_tys),*)), quote!(__wrap))
    };
    let field_access = (0..variant.fields.len()).map(|n| {
        Member::Unnamed(Index {
            index: n as u32,
            span: Span::call_site(),
        })
    });
    match variant.style {
        Style::Struct if variant.fields.len() == 1 => {
            let member = &variant.fields[0].member;
            quote! { |#arg| #this_value::#variant_ident { #member: #wrapper } }
        }
        Style::Struct => {
            let members = variant.fields.iter().map(|f| &f.member);
            quote! { |#arg| #this_value::#variant_ident { #(#members: #wrapper.#field_access),* } }
        }
        Style::Tuple => quote! { |#arg| #this_value::#variant_ident(#(#wrapper.#field_access),*) },
        Style::Newtype => quote! { |#arg| #this_value::#variant_ident(#wrapper) },
        Style::Unit => quote! { |#arg| #this_value::#variant_ident },
    }
}

fn field_default_expr(field: &Field, cattrs: &attr::Container) -> Option<Tokens> {
    match &field.attrs.default {
        attr::Default::Default => {
            let span = field.original.span();
            let func = quote_spanned!(span=> _serde::#private::Default::default);
            Some(quote!(#func()))
        }
        attr::Default::Path(path) => Some(quote_spanned!(path.span()=> #path())),
        attr::Default::None => match cattrs.default {
            attr::Default::Default | attr::Default::Path(_) => {
                let member = &field.member;
                Some(quote!(__default.#member))
            }
            attr::Default::None => None,
        },
    }
}

fn expr_is_missing(field: &Field, cattrs: &attr::Container) -> Fragment {
    if let Some(expr) = field_default_expr(field, cattrs) {
        return Fragment::Expr(expr);
    }
    let name = &field.attrs.name.deserialize;
    match field.attrs.deserialize_with {
        None if !is_definitely_required(field.ty) => {
            let span = field.original.span();
            let func = quote_spanned!(span=> _serde::#private::de::missing_field);
            quote_expr! { #func(#name)? }
        }
        _ => quote_expr! {
            return _serde::#private::Err(<__A::Error as _serde::de::Error>::missing_field(#name))
        },
    }
}

const REQUIRED_PRIMITIVES: &[&str] = &[
    "bool", "char", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32", "i64", "i128",
    "isize", "f32", "f64", "String",
];

fn is_definitely_required(ty: &syntax::Type) -> bool {
    match ungroup(ty) {
        syntax::Type::Path(ty) if ty.qself.is_none() => {
            if let Some(ident) = ty.path.get_ident() {
                REQUIRED_PRIMITIVES.contains(&ident.to_string().as_str())
            } else {
                ty.path.leading_colon.is_none()
                    && ty.path.segments.len() == 1
                    && matches!(
                        ty.path.segments[0].ident.to_string().as_str(),
                        "Vec" | "HashMap" | "BTreeMap" | "HashSet" | "BTreeSet"
                    )
            }
        }
        syntax::Type::Reference(_) => true,
        _ => false,
    }
}

fn expecting_expr(explicit: Option<&str>, default: &str, wasm_short: &str) -> Tokens {
    match explicit {
        Some(text) => quote!(#text),
        None => quote!({
            #[cfg(target_family = "wasm")]
            { #wasm_short }
            #[cfg(not(target_family = "wasm"))]
            { #default }
        }),
    }
}

fn effective_style(variant: &Variant) -> Style {
    match variant.style {
        Style::Newtype if variant.fields[0].attrs.skip_deserializing => Style::Unit,
        other => other,
    }
}

fn has_flatten(fields: &[Field]) -> bool {
    fields
        .iter()
        .any(|f| f.attrs.flatten && !f.attrs.skip_deserializing)
}

fn generics_with_de(params: &Parameters, include_bounds: bool) -> syntax::Generics {
    let mut generics = params.generics.clone();
    if let Some(mut de_lifetime) = params.borrowed.de_lifetime_param() {
        if !include_bounds {
            de_lifetime.bounds = Punctuated::new();
        }
        generics.params = std::iter::once(syntax::GenericParam::Lifetime(de_lifetime))
            .chain(generics.params)
            .collect();
    }
    generics
}

struct DeImplGenerics<'a>(&'a Parameters);
impl ToTokens for DeImplGenerics<'_> {
    fn to_tokens(&self, tokens: &mut Tokens) {
        generics_with_de(self.0, true)
            .split_for_impl()
            .0
            .to_tokens(tokens);
    }
}

struct DeTypeGenerics<'a>(&'a Parameters);
impl ToTokens for DeTypeGenerics<'_> {
    fn to_tokens(&self, tokens: &mut Tokens) {
        generics_with_de(self.0, false)
            .split_for_impl()
            .1
            .to_tokens(tokens);
    }
}
