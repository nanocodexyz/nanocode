use crate::de::{FieldWithAliases, Parameters, define_visitor};
use crate::internals::ast::{Style, Variant};
use crate::internals::attr;
use crate::private;
use crate::support::{Fragment, Stmts};
use nanocode_macro_support::{Ident, Literal, Span, ToTokens, Tokens, quote};

pub(super) fn deserialize_custom(
    params: &Parameters,
    variants: &[Variant],
    cattrs: &attr::Container,
) -> Fragment {
    let is_variant = match cattrs.identifier {
        attr::Identifier::Variant => true,
        attr::Identifier::Field => false,
        attr::Identifier::No => unreachable!(),
    };

    let this_value = params.this_value.to_token_stream();
    let (ordinary, fallthrough, fallthrough_borrowed) = match variants.last() {
        Some(last) if last.attrs.other => {
            let last_ident = &last.ident;
            (
                &variants[..variants.len() - 1],
                Some(quote!(_serde::#private::Ok(#this_value::#last_ident))),
                None,
            )
        }
        Some(last) if matches!(last.style, Style::Newtype) => {
            let last_ident = &last.ident;
            let wrap = |value: Tokens| {
                quote! {
                    _serde::#private::Result::map(
                        _serde::Deserialize::deserialize(
                            _serde::#private::de::IdentifierDeserializer::from(#value)
                        ),
                        #this_value::#last_ident)
                }
            };
            (
                &variants[..variants.len() - 1],
                Some(wrap(quote!(__value))),
                Some(wrap(quote!(_serde::#private::de::Borrowed(__value)))),
            )
        }
        _ => (variants, None, None),
    };

    let idents_aliases: Vec<_> = ordinary
        .iter()
        .map(|v| FieldWithAliases {
            ident: v.ident.clone(),
            aliases: &v.attrs.name.deserialize_aliases,
        })
        .collect();

    let names_const = fallthrough.is_none().then(|| {
        let names = idents_aliases.iter().flat_map(|v| v.aliases);
        let const_ident = Ident::new(
            if is_variant { "VARIANTS" } else { "FIELDS" },
            Span::call_site(),
        );
        quote! {
            #[doc(hidden)]
            const #const_ident: &'static [&'static str] = &[ #(#names),* ];
        }
    });

    let visitor_impl = Stmts(deserialize_identifier(
        &this_value,
        &idents_aliases,
        is_variant,
        fallthrough,
        fallthrough_borrowed,
        false,
        cattrs.expecting.as_deref(),
    ));
    let (visitor_def, visitor_expr) =
        define_visitor(params, "__FieldVisitor", None, quote!(#visitor_impl));

    quote_block! {
        #names_const
        #visitor_def
        let __visitor = #visitor_expr;
        _serde::Deserializer::deserialize_identifier(__deserializer, __visitor)
    }
}

pub(super) fn deserialize_generated(
    deserialized_fields: &[FieldWithAliases],
    has_flatten: bool,
    is_variant: bool,
    ignore_variant: Option<Tokens>,
    fallthrough: Option<Tokens>,
) -> Fragment {
    let this_value = quote!(__Field);
    let field_idents = deserialized_fields.iter().map(|f| &f.ident);
    let collect_other = !is_variant && has_flatten;
    let visitor_impl = Stmts(deserialize_identifier(
        &this_value,
        deserialized_fields,
        is_variant,
        fallthrough,
        None,
        collect_other,
        None,
    ));
    let lifetime = collect_other.then(|| quote!(<'de>));

    quote_block! {
        #[allow(non_camel_case_types)]
        #[doc(hidden)]
        enum __Field #lifetime {
            #(#field_idents,)*
            #ignore_variant
        }

        #[doc(hidden)]
        struct __FieldVisitor;

        #[automatically_derived]
        impl<'de> _serde::de::Visitor<'de> for __FieldVisitor {
            type Value = __Field #lifetime;
            #visitor_impl
        }

        #[automatically_derived]
        impl<'de> _serde::Deserialize<'de> for __Field #lifetime {
            #[inline]
            fn deserialize<__D>(__deserializer: __D) -> _serde::#private::Result<Self, __D::Error>
            where
                __D: _serde::Deserializer<'de>,
            {
                _serde::Deserializer::deserialize_identifier(__deserializer, __FieldVisitor)
            }
        }
    }
}

fn visit_ident_method(
    name: &str,
    arg_ty: Tokens,
    mapping: &[Tokens],
    pre: Tokens,
    fallthrough: &Tokens,
) -> Tokens {
    let fn_ident = Ident::new(name, Span::call_site());
    quote! {
        fn #fn_ident<__E>(self, __value: #arg_ty) -> _serde::#private::Result<Self::Value, __E>
        where
            __E: _serde::de::Error,
        {
            match __value {
                #(#mapping)*
                _ => {
                    #pre
                    #fallthrough
                }
            }
        }
    }
}

fn deserialize_identifier(
    this_value: &Tokens,
    deserialized_fields: &[FieldWithAliases],
    is_variant: bool,
    fallthrough: Option<Tokens>,
    fallthrough_borrowed: Option<Tokens>,
    collect_other_fields: bool,
    expecting: Option<&str>,
) -> Fragment {
    let str_mapping: Vec<_> = deserialized_fields
        .iter()
        .map(|field| {
            let ident = &field.ident;
            let aliases = field.aliases;
            let private2 = private;
            quote! { #(#aliases => _serde::#private2::Ok(#this_value::#ident),)* }
        })
        .collect();
    let bytes_mapping: Vec<_> = deserialized_fields
        .iter()
        .map(|field| {
            let ident = &field.ident;
            let aliases = field
                .aliases
                .iter()
                .map(|a| Literal::byte_string(a.value.as_bytes()));
            let private2 = private;
            quote! { #(#aliases => _serde::#private2::Ok(#this_value::#ident),)* }
        })
        .collect();

    let expecting = expecting.unwrap_or(if is_variant {
        "variant identifier"
    } else {
        "field identifier"
    });

    let bytes_to_str = (!(fallthrough.is_some() || collect_other_fields)).then(|| {
        quote! { let __value = &_serde::#private::from_utf8_lossy(__value); }
    });

    let fallthrough_arm = fallthrough.unwrap_or_else(|| {
        if is_variant {
            quote!(_serde::#private::Err(_serde::de::Error::unknown_variant(__value, VARIANTS)))
        } else {
            quote!(_serde::#private::Err(_serde::de::Error::unknown_field(__value, FIELDS)))
        }
    });

    let visit_other = collect_other_fields.then(|| {
        let primitives = [
            ("visit_bool", "bool", "Bool"),
            ("visit_i8", "i8", "I8"),
            ("visit_i16", "i16", "I16"),
            ("visit_i32", "i32", "I32"),
            ("visit_i64", "i64", "I64"),
            ("visit_u8", "u8", "U8"),
            ("visit_u16", "u16", "U16"),
            ("visit_u32", "u32", "U32"),
            ("visit_u64", "u64", "U64"),
            ("visit_f32", "f32", "F32"),
            ("visit_f64", "f64", "F64"),
            ("visit_char", "char", "Char"),
        ]
        .into_iter()
        .map(|(method, ty, variant)| {
            let method = Ident::new(method, Span::call_site());
            let ty = Ident::new(ty, Span::call_site());
            let variant = Ident::new(variant, Span::call_site());
            quote! {
                fn #method<__E>(self, __value: #ty) -> _serde::#private::Result<Self::Value, __E>
                where
                    __E: _serde::de::Error,
                {
                    _serde::#private::Ok(__Field::__other(_serde::#private::de::Content::#variant(__value)))
                }
            }
        });
        quote! {
            #(#primitives)*
            fn visit_unit<__E>(self) -> _serde::#private::Result<Self::Value, __E>
            where
                __E: _serde::de::Error,
            {
                _serde::#private::Ok(__Field::__other(_serde::#private::de::Content::Unit))
            }
        }
    });

    let str_pre = if collect_other_fields {
        quote! { let __value = _serde::#private::de::Content::String(_serde::#private::ToString::to_string(__value)); }
    } else {
        quote!()
    };
    let visit_str = visit_ident_method(
        "visit_str",
        quote!(&str),
        &str_mapping,
        str_pre,
        &fallthrough_arm,
    );

    let visit_bytes = collect_other_fields.then(|| {
        let pre = quote! {
            #bytes_to_str
            let __value = _serde::#private::de::Content::ByteBuf(__value.to_vec());
        };
        visit_ident_method(
            "visit_bytes",
            quote!(&[u8]),
            &bytes_mapping,
            pre,
            &fallthrough_arm,
        )
    });

    let visit_borrowed = (fallthrough_borrowed.is_some() || collect_other_fields).then(|| {
        let arm = fallthrough_borrowed.as_ref().unwrap_or(&fallthrough_arm);
        let (str_pre, bytes_pre) = if collect_other_fields {
            (
                quote! { let __value = _serde::#private::de::Content::Str(__value); },
                quote! { #bytes_to_str let __value = _serde::#private::de::Content::Bytes(__value); },
            )
        } else {
            (quote!(), quote! { #bytes_to_str })
        };
        let bstr = visit_ident_method("visit_borrowed_str", quote!(&'de str), &str_mapping, str_pre, arm);
        let bbytes = visit_ident_method("visit_borrowed_bytes", quote!(&'de [u8]), &bytes_mapping, bytes_pre, arm);
        quote! { #bstr #bbytes }
    });

    quote_block! {
        fn expecting(&self, __formatter: &mut _serde::#private::Formatter) -> _serde::#private::fmt::Result {
            _serde::#private::Formatter::write_str(__formatter, #expecting)
        }
        #visit_other
        #visit_str
        #visit_bytes
        #visit_borrowed
    }
}
