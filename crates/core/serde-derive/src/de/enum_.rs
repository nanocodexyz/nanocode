use crate::de::{
    FieldWithAliases, Parameters, StructForm, TupleForm, define_visitor, effective_style,
    expecting_expr, expr_is_missing, identifier, struct_, tuple, unwrap_to_variant_closure,
    wrap_deserialize_field_with, wrap_deserialize_with,
};
use crate::internals::ast::{Field, Style, Variant};
use crate::internals::attr;
use crate::private;
use crate::support::{Expr, Fragment, Match, Stmts, field_i};
use nanocode_macro_support as syntax;
use syntax::{Ident, Spanned, Tokens, quote, quote_spanned};

pub(super) fn deserialize(
    params: &Parameters,
    variants: &[Variant],
    cattrs: &attr::Container,
) -> Fragment {
    match variants.iter().position(|var| var.attrs.untagged) {
        Some(variant_idx) => {
            let (tagged, untagged) = variants.split_at(variant_idx);
            let tagged_frag = Expr(deserialize_homogeneous_enum(params, tagged, cattrs));
            let first_attempt = quote! {
                if let _serde::#private::Result::<_, __D::Error>::Ok(__ok) = (|| #tagged_frag)() {
                    return _serde::#private::Ok(__ok);
                }
            };
            deserialize_untagged(params, untagged, cattrs, Some(first_attempt))
        }
        None => deserialize_homogeneous_enum(params, variants, cattrs),
    }
}

fn deserialize_homogeneous_enum(
    params: &Parameters,
    variants: &[Variant],
    cattrs: &attr::Container,
) -> Fragment {
    match &cattrs.tag {
        attr::TagType::External => deserialize_externally_tagged(params, variants, cattrs),
        attr::TagType::Internal { tag } => {
            deserialize_internally_tagged(params, variants, cattrs, tag)
        }
        attr::TagType::Adjacent { tag, content } => {
            deserialize_adjacently_tagged(params, variants, cattrs, tag, content)
        }
        attr::TagType::None => deserialize_untagged(params, variants, cattrs, None),
    }
}

fn prepare_enum_variant_enum(variants: &[Variant]) -> (Tokens, Stmts) {
    let deserialized = variants
        .iter()
        .enumerate()
        .filter(|&(_, v)| !v.attrs.skip_deserializing);

    let fallthrough = deserialized
        .clone()
        .find(|(_, v)| v.attrs.other)
        .map(|(i, _)| {
            let ignore_variant = field_i(i);
            quote!(_serde::#private::Ok(__Field::#ignore_variant))
        });

    let variant_names = deserialized
        .clone()
        .flat_map(|(_, v)| &v.attrs.name.deserialize_aliases);
    let variants_stmt = quote! {
        #[doc(hidden)]
        const VARIANTS: &'static [&'static str] = &[ #(#variant_names),* ];
    };

    let deserialized_variants: Vec<_> = deserialized
        .map(|(i, v)| FieldWithAliases {
            ident: field_i(i),
            aliases: &v.attrs.name.deserialize_aliases,
        })
        .collect();

    let variant_visitor = Stmts(identifier::deserialize_generated(
        &deserialized_variants,
        false,
        true,
        None,
        fallthrough,
    ));

    (variants_stmt, variant_visitor)
}

fn deserialize_externally_tagged(
    params: &Parameters,
    variants: &[Variant],
    cattrs: &attr::Container,
) -> Fragment {
    let delife = params.borrowed.de_lifetime();
    let type_name = &cattrs.name.deserialize;
    let default_expecting = format!("enum {}", params.type_name());
    let expecting = expecting_expr(cattrs.expecting.as_deref(), &default_expecting, "enum");
    let (variants_stmt, variant_visitor) = prepare_enum_variant_enum(variants);

    let variant_arms: Vec<_> = variants
        .iter()
        .enumerate()
        .filter(|&(_, v)| !v.attrs.skip_deserializing)
        .map(|(i, variant)| {
            let variant_name = field_i(i);
            let block = Match(deserialize_externally_tagged_variant(
                params, variant, cattrs,
            ));
            quote! { (__Field::#variant_name, __variant) => #block }
        })
        .collect();

    let match_variant = if variant_arms.is_empty() {
        quote! {
            _serde::#private::Result::map(
                _serde::de::EnumAccess::variant::<__Field>(__data),
                |(__impossible, _)| match __impossible {})
        }
    } else {
        quote! {
            match _serde::de::EnumAccess::variant(__data)? {
                #(#variant_arms)*
            }
        }
    };

    let (visitor_def, visitor_expr) = define_visitor(
        params,
        "__Visitor",
        Some(&expecting),
        quote! {
            fn visit_enum<__A>(self, __data: __A) -> _serde::#private::Result<Self::Value, __A::Error>
            where
                __A: _serde::de::EnumAccess<#delife>,
            {
                #match_variant
            }
        },
    );

    quote_block! {
        #variant_visitor
        #visitor_def
        #variants_stmt
        _serde::Deserializer::deserialize_enum(__deserializer, #type_name, VARIANTS, #visitor_expr)
    }
}

fn deserialize_externally_tagged_variant(
    params: &Parameters,
    variant: &Variant,
    cattrs: &attr::Container,
) -> Fragment {
    if let Some(path) = variant.attrs.deserialize_with.as_ref() {
        let field_tys = variant.fields.iter().map(|f| f.ty);
        let (wrapper, wrapper_ty) = wrap_deserialize_with(params, &quote!((#(#field_tys),*)), path);
        let unwrap_fn = unwrap_to_variant_closure(params, variant, true);
        return quote_block! {
            #wrapper
            _serde::#private::Result::map(
                _serde::de::VariantAccess::newtype_variant::<#wrapper_ty>(__variant), #unwrap_fn)
        };
    }

    let variant_ident = &variant.ident;
    let this_value = &params.this_value;

    match variant.style {
        Style::Unit => quote_block! {
            _serde::de::VariantAccess::unit_variant(__variant)?;
            _serde::#private::Ok(#this_value::#variant_ident)
        },
        Style::Newtype => {
            let field = &variant.fields[0];
            if field.attrs.skip_deserializing {
                let default = Expr(expr_is_missing(field, cattrs));
                return quote_block! {
                    _serde::de::VariantAccess::unit_variant(__variant)?;
                    _serde::#private::Ok(#this_value::#variant_ident(#default))
                };
            }
            match field.attrs.deserialize_with.as_ref() {
                None => {
                    let field_ty = field.ty;
                    let span = field.original.span();
                    let func = quote_spanned!(span=> _serde::de::VariantAccess::newtype_variant::<#field_ty>);
                    quote_expr! {
                        _serde::#private::Result::map(#func(__variant), #this_value::#variant_ident)
                    }
                }
                Some(path) => {
                    let (wrapper, wrapper_ty) = wrap_deserialize_field_with(params, field.ty, path);
                    quote_block! {
                        #wrapper
                        _serde::#private::Result::map(
                            _serde::de::VariantAccess::newtype_variant::<#wrapper_ty>(__variant),
                            |__wrapper| #this_value::#variant_ident(__wrapper.value))
                    }
                }
            }
        }
        Style::Tuple => tuple::deserialize(
            params,
            &variant.fields,
            cattrs,
            TupleForm::ExternallyTagged(variant_ident),
        ),
        Style::Struct => struct_::deserialize(
            params,
            &variant.fields,
            cattrs,
            StructForm::ExternallyTagged(variant_ident),
        ),
    }
}

fn deserialize_internally_tagged(
    params: &Parameters,
    variants: &[Variant],
    cattrs: &attr::Container,
    tag: &str,
) -> Fragment {
    let (variants_stmt, variant_visitor) = prepare_enum_variant_enum(variants);
    let variant_arms = variants
        .iter()
        .enumerate()
        .filter(|&(_, v)| !v.attrs.skip_deserializing)
        .map(|(i, variant)| {
            let variant_name = field_i(i);
            let block = Match(deserialize_content_variant(params, variant, cattrs, true));
            quote! { __Field::#variant_name => #block }
        });

    let default_expecting = format!("internally tagged enum {}", params.type_name());
    let expecting = expecting_expr(cattrs.expecting.as_deref(), &default_expecting, "enum");

    quote_block! {
        #variant_visitor
        #variants_stmt
        let (__tag, __content) = _serde::Deserializer::deserialize_any(
            __deserializer,
            _serde::#private::de::TaggedContentVisitor::<__Field>::new(#tag, #expecting))?;
        let __deserializer = _serde::#private::de::ContentDeserializer::<__D::Error>::new(__content);
        match __tag {
            #(#variant_arms)*
        }
    }
}

fn deserialize_adjacently_tagged(
    params: &Parameters,
    variants: &[Variant],
    cattrs: &attr::Container,
    tag: &str,
    content: &str,
) -> Fragment {
    let this_type = &params.this_type;
    let this_value = &params.this_value;
    let (de_impl_generics, de_ty_generics, ty_generics, where_clause) =
        params.generics_with_de_lifetime();
    let delife = params.borrowed.de_lifetime();
    let (variants_stmt, variant_visitor) = prepare_enum_variant_enum(variants);

    let variant_arms: Vec<_> = variants
        .iter()
        .enumerate()
        .filter(|&(_, v)| !v.attrs.skip_deserializing)
        .map(|(i, variant)| {
            let variant_index = field_i(i);
            let block = Match(deserialize_content_variant(params, variant, cattrs, false));
            quote! { __Field::#variant_index => #block }
        })
        .collect();

    let rust_name = params.type_name();
    let default_expecting = format!("adjacently tagged enum {}", rust_name);
    let expecting = expecting_expr(cattrs.expecting.as_deref(), &default_expecting, "enum");
    let type_name = &cattrs.name.deserialize;
    let deny_unknown_fields = cattrs.deny_unknown_fields;

    let field_visitor_ty = if deny_unknown_fields {
        quote!(_serde::#private::de::TagOrContentFieldVisitor)
    } else {
        quote!(_serde::#private::de::TagContentOtherFieldVisitor)
    };

    let dup_tag =
        quote!(_serde::#private::Err(<__A::Error as _serde::de::Error>::duplicate_field(#tag)));
    let dup_content =
        quote!(_serde::#private::Err(<__A::Error as _serde::de::Error>::duplicate_field(#content)));
    let missing_tag =
        quote!(_serde::#private::Err(<__A::Error as _serde::de::Error>::missing_field(#tag)));
    let mut missing_content =
        quote!(_serde::#private::Err(<__A::Error as _serde::de::Error>::missing_field(#content)));

    let mut missing_content_fallthrough = quote!();
    let missing_content_arms: Vec<_> = variants
        .iter()
        .enumerate()
        .filter(|&(_, v)| !v.attrs.skip_deserializing)
        .filter_map(|(i, variant)| {
            let variant_index = field_i(i);
            let variant_ident = &variant.ident;
            let arm = match variant.style {
                Style::Unit => quote!(_serde::#private::Ok(#this_value::#variant_ident)),
                Style::Newtype if variant.attrs.deserialize_with.as_ref().is_none() => {
                    let span = variant.original.span();
                    let func = quote_spanned!(span=> _serde::#private::de::missing_field);
                    quote!(#func(#content).map(#this_value::#variant_ident))
                }
                _ => {
                    missing_content_fallthrough = quote!(_ => #missing_content);
                    return None;
                }
            };
            Some(quote! { __Field::#variant_index => #arm, })
        })
        .collect();
    if !missing_content_arms.is_empty() {
        missing_content = quote! {
            match __field {
                #(#missing_content_arms)*
                #missing_content_fallthrough
            }
        };
    }

    let next_key = quote! {
        _serde::de::MapAccess::next_key_seed(&mut __map, #field_visitor_ty {
            tag: #tag,
            content: #content,
        })?
    };
    let variant_from_map = quote! {
        _serde::de::MapAccess::next_value_seed(&mut __map, _serde::#private::de::AdjacentlyTaggedEnumVariantSeed::<__Field> {
            enum_name: #rust_name,
            variants: VARIANTS,
            fields_enum: _serde::#private::PhantomData
        })?
    };
    let next_relevant_key = if deny_unknown_fields {
        next_key
    } else {
        quote!({
            let mut __rk : _serde::#private::Option<_serde::#private::de::TagOrContentField> = _serde::#private::None;
            while let _serde::#private::Some(__k) = #next_key {
                match __k {
                    _serde::#private::de::TagContentOtherField::Other => {
                        let _ = _serde::de::MapAccess::next_value::<_serde::de::IgnoredAny>(&mut __map)?;
                        continue;
                    },
                    _serde::#private::de::TagContentOtherField::Tag => {
                        __rk = _serde::#private::Some(_serde::#private::de::TagOrContentField::Tag);
                        break;
                    }
                    _serde::#private::de::TagContentOtherField::Content => {
                        __rk = _serde::#private::Some(_serde::#private::de::TagOrContentField::Content);
                        break;
                    }
                }
            }
            __rk
        })
    };

    let visit_remaining_keys = quote! {
        match #next_relevant_key {
            _serde::#private::Some(_serde::#private::de::TagOrContentField::Tag) => #dup_tag,
            _serde::#private::Some(_serde::#private::de::TagOrContentField::Content) => #dup_content,
            _serde::#private::None => _serde::#private::Ok(__ret),
        }
    };

    let finish_content_then_tag = if variant_arms.is_empty() {
        quote! { match #variant_from_map {} }
    } else {
        quote! {
            let __seed = __Seed {
                variant: #variant_from_map,
                marker: _serde::#private::PhantomData,
                lifetime: _serde::#private::PhantomData,
            };
            let __deserializer = _serde::#private::de::ContentDeserializer::<__A::Error>::new(__content);
            let __ret = _serde::de::DeserializeSeed::deserialize(__seed, __deserializer)?;
            #visit_remaining_keys
        }
    };

    let (visitor_def, visitor_expr) = define_visitor(
        params,
        "__Visitor",
        Some(&expecting),
        quote! {
            fn visit_map<__A>(self, mut __map: __A) -> _serde::#private::Result<Self::Value, __A::Error>
            where
                __A: _serde::de::MapAccess<#delife>,
            {
                match #next_relevant_key {
                    _serde::#private::Some(_serde::#private::de::TagOrContentField::Tag) => {
                        let __field = #variant_from_map;
                        match #next_relevant_key {
                            _serde::#private::Some(_serde::#private::de::TagOrContentField::Tag) => #dup_tag,
                            _serde::#private::Some(_serde::#private::de::TagOrContentField::Content) => {
                                let __ret = _serde::de::MapAccess::next_value_seed(&mut __map, __Seed {
                                    variant: __field,
                                    marker: _serde::#private::PhantomData,
                                    lifetime: _serde::#private::PhantomData,
                                })?;
                                #visit_remaining_keys
                            }
                            _serde::#private::None => #missing_content
                        }
                    }
                    _serde::#private::Some(_serde::#private::de::TagOrContentField::Content) => {
                        let __content = _serde::de::MapAccess::next_value_seed(&mut __map, _serde::#private::de::ContentVisitor::new())?;
                        match #next_relevant_key {
                            _serde::#private::Some(_serde::#private::de::TagOrContentField::Tag) => {
                                #finish_content_then_tag
                            }
                            _serde::#private::Some(_serde::#private::de::TagOrContentField::Content) => #dup_content,
                            _serde::#private::None => #missing_tag,
                        }
                    }
                    _serde::#private::None => #missing_tag,
                }
            }
        },
    );

    quote_block! {
        #variant_visitor
        #variants_stmt

        #[doc(hidden)]
        struct __Seed #de_impl_generics #where_clause {
            variant: __Field,
            marker: _serde::#private::PhantomData<#this_type #ty_generics>,
            lifetime: _serde::#private::PhantomData<&#delife ()>,
        }

        #[automatically_derived]
        impl #de_impl_generics _serde::de::DeserializeSeed<#delife> for __Seed #de_ty_generics #where_clause {
            type Value = #this_type #ty_generics;

            fn deserialize<__D>(self, __deserializer: __D) -> _serde::#private::Result<Self::Value, __D::Error>
            where
                __D: _serde::Deserializer<#delife>,
            {
                match self.variant {
                    #(#variant_arms)*
                }
            }
        }

        #visitor_def

        #[doc(hidden)]
        const FIELDS: &'static [&'static str] = &[#tag, #content];
        _serde::Deserializer::deserialize_struct(__deserializer, #type_name, FIELDS, #visitor_expr)
    }
}

fn deserialize_untagged(
    params: &Parameters,
    variants: &[Variant],
    cattrs: &attr::Container,
    first_attempt: Option<Tokens>,
) -> Fragment {
    let attempts = variants
        .iter()
        .filter(|v| !v.attrs.skip_deserializing)
        .map(|v| Expr(deserialize_content_variant(params, v, cattrs, false)));

    let default_fallthrough = format!(
        "data did not match any variant of untagged enum {}",
        params.type_name()
    );
    let fallthrough_msg = expecting_expr(cattrs.expecting.as_deref(), &default_fallthrough, "enum");
    let private2 = private;

    quote_block! {
        let __content = _serde::de::DeserializeSeed::deserialize(_serde::#private::de::ContentVisitor::new(), __deserializer)?;
        let __deserializer = _serde::#private::de::ContentRefDeserializer::<__D::Error>::new(&__content);
        #first_attempt
        #(
            if let _serde::#private2::Ok(__ok) = #attempts {
                return _serde::#private2::Ok(__ok);
            }
        )*
        _serde::#private::Err(_serde::de::Error::custom(#fallthrough_msg))
    }
}

fn deserialize_content_variant(
    params: &Parameters,
    variant: &Variant,
    cattrs: &attr::Container,
    internally_tagged: bool,
) -> Fragment {
    if let Some(path) = variant.attrs.deserialize_with.as_ref() {
        let unwrap_fn = unwrap_to_variant_closure(params, variant, false);
        return quote_block! {
            _serde::#private::Result::map(#path(__deserializer), #unwrap_fn)
        };
    }

    let variant_ident = &variant.ident;
    match effective_style(variant) {
        Style::Unit => {
            let this_value = &params.this_value;
            let type_name = params.type_name();
            let variant_name = variant.ident.to_string();
            let default = variant.fields.first().map(|field| {
                let default = Expr(expr_is_missing(field, cattrs));
                quote!((#default))
            });
            if internally_tagged {
                quote_block! {
                    _serde::Deserializer::deserialize_any(
                        __deserializer,
                        _serde::#private::de::InternallyTaggedUnitVisitor::new(#type_name, #variant_name))?;
                    _serde::#private::Ok(#this_value::#variant_ident #default)
                }
            } else {
                quote_expr! {
                    match _serde::Deserializer::deserialize_any(
                        __deserializer,
                        _serde::#private::de::UntaggedUnitVisitor::new(#type_name, #variant_name)
                    ) {
                        _serde::#private::Ok(()) => _serde::#private::Ok(#this_value::#variant_ident #default),
                        _serde::#private::Err(__err) => _serde::#private::Err(__err),
                    }
                }
            }
        }
        Style::Newtype => deserialize_newtype_variant(variant_ident, params, &variant.fields[0]),
        Style::Tuple => {
            if internally_tagged {
                unreachable!("checked in serde_derive_internals")
            }
            tuple::deserialize(
                params,
                &variant.fields,
                cattrs,
                TupleForm::Untagged(variant_ident),
            )
        }
        Style::Struct => struct_::deserialize(
            params,
            &variant.fields,
            cattrs,
            if internally_tagged {
                StructForm::InternallyTagged(variant_ident)
            } else {
                StructForm::Untagged(variant_ident)
            },
        ),
    }
}

fn deserialize_newtype_variant(
    variant_ident: &Ident,
    params: &Parameters,
    field: &Field,
) -> Fragment {
    let this_value = &params.this_value;
    let field_ty = field.ty;
    match field.attrs.deserialize_with.as_ref() {
        None => {
            let span = field.original.span();
            let func = quote_spanned!(span=> <#field_ty as _serde::Deserialize>::deserialize);
            quote_expr! {
                _serde::#private::Result::map(#func(__deserializer), #this_value::#variant_ident)
            }
        }
        Some(path) => quote_block! {
            let __value: _serde::#private::Result<#field_ty, _> = #path(__deserializer);
            _serde::#private::Result::map(__value, #this_value::#variant_ident)
        },
    }
}
