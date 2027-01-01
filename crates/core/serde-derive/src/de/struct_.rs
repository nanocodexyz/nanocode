use crate::de::{
    FieldWithAliases, Parameters, StructForm, define_visitor, expecting_expr, expr_is_missing,
    has_flatten, identifier, let_default, wrap_deserialize_field_with,
};
use crate::internals::ast::Field;
use crate::internals::attr;
use crate::private;
use crate::support::{Expr, Fragment, Match, Stmts, field_i};
use nanocode_macro_support as syntax;
use syntax::{Spanned, Tokens, quote, quote_spanned};

pub(super) fn deserialize(
    params: &Parameters,
    fields: &[Field],
    cattrs: &attr::Container,
    form: StructForm,
) -> Fragment {
    let this_type = &params.this_type;
    let (de_impl_generics, de_ty_generics, ty_generics, where_clause) =
        params.generics_with_de_lifetime();
    let delife = params.borrowed.de_lifetime();

    let construct = params.construct_path();
    let (type_path, default_expecting) = match form {
        StructForm::Struct => (construct, format!("struct {}", params.type_name())),
        StructForm::ExternallyTagged(v)
        | StructForm::InternallyTagged(v)
        | StructForm::Untagged(v) => (
            quote!(#construct::#v),
            format!("struct variant {}::{}", params.type_name(), v),
        ),
    };
    let expecting = expecting_expr(cattrs.expecting.as_deref(), &default_expecting, "struct");

    let deserialized_fields: Vec<_> = fields
        .iter()
        .enumerate()
        .filter(|&(_, f)| !f.attrs.skip_deserializing && !f.attrs.flatten)
        .map(|(i, f)| FieldWithAliases {
            ident: field_i(i),
            aliases: &f.attrs.name.deserialize_aliases,
        })
        .collect();

    let has_flatten = has_flatten(fields);
    let (ignore_variant, fallthrough) = if has_flatten {
        (
            Some(quote!(__other(_serde::#private::de::Content<'de>),)),
            Some(quote!(_serde::#private::Ok(__Field::__other(__value)))),
        )
    } else if cattrs.deny_unknown_fields {
        (None, None)
    } else {
        (
            Some(quote!(__ignore,)),
            Some(quote!(_serde::#private::Ok(__Field::__ignore))),
        )
    };
    let field_visitor = Stmts(identifier::deserialize_generated(
        &deserialized_fields,
        has_flatten,
        false,
        ignore_variant,
        fallthrough,
    ));

    let visit_map = Stmts(deserialize_map(
        &type_path,
        params,
        fields,
        cattrs,
        has_flatten,
    ));

    let visitor_seed = matches!(form, StructForm::ExternallyTagged(..) if has_flatten).then(|| {
        quote! {
            #[automatically_derived]
            impl #de_impl_generics _serde::de::DeserializeSeed<#delife> for __Visitor #de_ty_generics #where_clause {
                type Value = #this_type #ty_generics;

                fn deserialize<__D>(self, __deserializer: __D) -> _serde::#private::Result<Self::Value, __D::Error>
                where
                    __D: _serde::Deserializer<#delife>,
                {
                    _serde::Deserializer::deserialize_map(__deserializer, self)
                }
            }
        }
    });

    let fields_stmt = (!has_flatten).then(|| {
        let field_names = deserialized_fields.iter().flat_map(|f| f.aliases);
        quote! {
            #[doc(hidden)]
            const FIELDS: &'static [&'static str] = &[ #(#field_names),* ];
        }
    });
    let fields_arg = if !has_flatten {
        quote!(FIELDS)
    } else {
        quote!(&[])
    };

    let (visitor_def, visitor_expr) = define_visitor(
        params,
        "__Visitor",
        Some(&expecting),
        quote! {
            #[inline]
            fn visit_map<__A>(self, mut __map: __A) -> _serde::#private::Result<Self::Value, __A::Error>
            where
                __A: _serde::de::MapAccess<#delife>,
            {
                #visit_map
            }
        },
    );

    let dispatch = match form {
        StructForm::Struct if has_flatten => {
            quote!(_serde::Deserializer::deserialize_map(__deserializer, #visitor_expr))
        }
        StructForm::Struct => {
            let type_name = &cattrs.name.deserialize;
            quote!(_serde::Deserializer::deserialize_struct(__deserializer, #type_name, #fields_arg, #visitor_expr))
        }
        StructForm::ExternallyTagged(_) if has_flatten => {
            quote!(_serde::de::VariantAccess::newtype_variant_seed(__variant, #visitor_expr))
        }
        StructForm::ExternallyTagged(_) => {
            quote!(_serde::de::VariantAccess::struct_variant(__variant, #fields_arg, #visitor_expr))
        }
        StructForm::InternallyTagged(_) | StructForm::Untagged(_) => {
            quote!(_serde::Deserializer::deserialize_any(__deserializer, #visitor_expr))
        }
    };

    quote_block! {
        #field_visitor
        #visitor_def
        #visitor_seed
        #fields_stmt
        #dispatch
    }
}

fn deserialize_map(
    struct_path: &Tokens,
    params: &Parameters,
    fields: &[Field],
    cattrs: &attr::Container,
    has_flatten: bool,
) -> Fragment {
    let fields_names: Vec<_> = fields
        .iter()
        .enumerate()
        .map(|(i, field)| (field, field_i(i)))
        .collect();

    let normal_fields = || {
        fields_names
            .iter()
            .filter(|&&(f, _)| !f.attrs.skip_deserializing && !f.attrs.flatten)
    };

    let let_values = normal_fields().map(|(field, name)| {
        let field_ty = field.ty;
        quote! { let mut #name: _serde::#private::Option<#field_ty> = _serde::#private::None; }
    });

    let let_collect = has_flatten.then(|| {
        quote! {
            let mut __collect = _serde::#private::Vec::<_serde::#private::Option<(
                _serde::#private::de::Content,
                _serde::#private::de::Content
            )>>::new();
        }
    });

    let value_arms = normal_fields().map(|(field, name)| {
        let deser_name = &field.attrs.name.deserialize;
        let visit = match field.attrs.deserialize_with.as_ref() {
            None => {
                let field_ty = field.ty;
                let span = field.original.span();
                let func = quote_spanned!(span=> _serde::de::MapAccess::next_value::<#field_ty>);
                quote! { #func(&mut __map)? }
            }
            Some(path) => {
                let (wrapper, wrapper_ty) = wrap_deserialize_field_with(params, field.ty, path);
                quote!({
                    #wrapper
                    match _serde::de::MapAccess::next_value::<#wrapper_ty>(&mut __map) {
                        _serde::#private::Ok(__wrapper) => __wrapper.value,
                        _serde::#private::Err(__err) => return _serde::#private::Err(__err),
                    }
                })
            }
        };
        quote! {
            __Field::#name => {
                if _serde::#private::Option::is_some(&#name) {
                    return _serde::#private::Err(<__A::Error as _serde::de::Error>::duplicate_field(#deser_name));
                }
                #name = _serde::#private::Some(#visit);
            }
        }
    });

    let ignored_arm = if has_flatten {
        Some(quote! {
            __Field::__other(__name) => {
                __collect.push(_serde::#private::Some((
                    __name,
                    _serde::de::MapAccess::next_value_seed(&mut __map, _serde::#private::de::ContentVisitor::new())?)));
            }
        })
    } else if cattrs.deny_unknown_fields {
        None
    } else {
        Some(quote! {
            _ => { let _ = _serde::de::MapAccess::next_value::<_serde::de::IgnoredAny>(&mut __map)?; }
        })
    };

    let all_skipped = fields.iter().all(|f| f.attrs.skip_deserializing);
    let match_keys = if cattrs.deny_unknown_fields && all_skipped {
        quote! {
            _serde::#private::Option::map(
                _serde::de::MapAccess::next_key::<__Field>(&mut __map)?,
                |__impossible| match __impossible {});
        }
    } else {
        quote! {
            while let _serde::#private::Some(__key) = _serde::de::MapAccess::next_key::<__Field>(&mut __map)? {
                match __key {
                    #(#value_arms)*
                    #ignored_arm
                }
            }
        }
    };

    let extract_values = normal_fields().map(|(field, name)| {
        let missing_expr = Match(expr_is_missing(field, cattrs));
        quote! {
            let #name = match #name {
                _serde::#private::Some(#name) => #name,
                _serde::#private::None => #missing_expr
            };
        }
    });

    let extract_collected = fields_names
        .iter()
        .filter(|&&(f, _)| f.attrs.flatten && !f.attrs.skip_deserializing)
        .map(|(field, name)| {
            let field_ty = field.ty;
            let func = match field.attrs.deserialize_with.as_ref() {
                None => {
                    let span = field.original.span();
                    quote_spanned!(span=> _serde::de::Deserialize::deserialize)
                }
                Some(path) => quote!(#path),
            };
            quote! {
                let #name: #field_ty = #func(
                    _serde::#private::de::FlatMapDeserializer(
                        &mut __collect,
                        _serde::#private::PhantomData))?;
            }
        });

    let collected_deny_unknown_fields = (has_flatten && cattrs.deny_unknown_fields).then(|| {
        quote! {
            if let _serde::#private::Some(_serde::#private::Some((__key, _))) =
                __collect.into_iter().filter(_serde::#private::Option::is_some).next()
            {
                if let _serde::#private::Some(__key) = _serde::#private::de::content_as_str(&__key) {
                    return _serde::#private::Err(
                        _serde::de::Error::custom(format_args!("unknown field `{}`", &__key)));
                } else {
                    return _serde::#private::Err(
                        _serde::de::Error::custom(format_args!("unexpected map key")));
                }
            }
        }
    });

    let result_fields = fields_names.iter().map(|(field, name)| {
        let member = &field.member;
        if field.attrs.skip_deserializing {
            let value = Expr(expr_is_missing(field, cattrs));
            quote!(#member: #value)
        } else {
            quote!(#member: #name)
        }
    });

    let let_default = let_default(cattrs);
    let result = params.wrap_getter(quote!(#struct_path { #(#result_fields),* }));

    quote_block! {
        #(#let_values)*
        #let_collect
        #match_keys
        #let_default
        #(#extract_values)*
        #(#extract_collected)*
        #collected_deny_unknown_fields
        _serde::#private::Ok(#result)
    }
}
