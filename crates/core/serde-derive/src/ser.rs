use crate::internals::Name;
use crate::internals::ast::{Container, Data, Field, Style, Variant};
use crate::internals::{Ctxt, Derive, attr, replace_receiver};
use crate::support::{
    Fragment, Match, Stmts, allow_deprecated, field_i, mut_if, pretend_used, this_type, this_value,
    wrap_in_const,
};
use crate::{bound, private};
use nanocode_macro_support as syntax;
use syntax::{Ident, Index, Member, Span, Spanned, Tokens, parse_quote, quote, quote_spanned};

pub fn expand_derive_serialize(input: &mut syntax::DeriveInput) -> syntax::Result<Tokens> {
    replace_receiver(input);

    let ctxt = Ctxt::new();
    let Some(cont) = Container::from_ast(&ctxt, input, Derive::Serialize, &private.ident()) else {
        return Err(ctxt.check().unwrap_err());
    };
    match cont.attrs.identifier {
        attr::Identifier::No => {}
        attr::Identifier::Field => {
            ctxt.error_spanned_by(cont.original, "field identifiers cannot be serialized");
        }
        attr::Identifier::Variant => {
            ctxt.error_spanned_by(cont.original, "variant identifiers cannot be serialized");
        }
    }
    ctxt.check()?;

    let ident = &cont.ident;
    let params = Parameters::new(&cont);
    let (impl_generics, ty_generics, where_clause) = params.generics.split_for_impl();
    let body = Stmts(serialize_body(&cont, &params));
    let allow_deprecated = allow_deprecated(input);

    let (header, sig_vis, self_param, used) = if let Some(remote) = cont.attrs.remote.as_ref() {
        let vis = &input.vis;
        (
            quote!(impl #impl_generics #ident #ty_generics #where_clause),
            quote!(#vis),
            quote!(__self: &#remote #ty_generics),
            Some(pretend_used(&cont, params.is_packed)),
        )
    } else {
        (
            quote!(impl #impl_generics _serde::Serialize for #ident #ty_generics #where_clause),
            quote!(),
            quote!(&self),
            None,
        )
    };

    let impl_block = quote! {
        #[automatically_derived]
        #allow_deprecated
        #header {
            #sig_vis fn serialize<__S>(#self_param, __serializer: __S) -> _serde::#private::Result<__S::Ok, __S::Error>
            where
                __S: _serde::Serializer,
            {
                #used
                #body
            }
        }
    };

    Ok(wrap_in_const(cont.attrs.serde_path.as_ref(), impl_block))
}

struct Parameters {
    self_var: Ident,
    this_type: syntax::Path,
    this_value: syntax::Path,
    generics: syntax::Generics,
    is_remote: bool,
    is_packed: bool,
}

impl Parameters {
    fn new(cont: &Container) -> Self {
        let is_remote = cont.attrs.remote.is_some();
        Self {
            self_var: Ident::new(if is_remote { "__self" } else { "self" }, Span::call_site()),
            this_type: this_type(cont),
            this_value: this_value(cont),
            generics: build_generics(cont),
            is_remote,
            is_packed: cont.attrs.is_packed,
        }
    }

    fn type_name(&self) -> String {
        self.this_type.segments.last().unwrap().ident.to_string()
    }
}

fn build_generics(cont: &Container) -> syntax::Generics {
    let generics =
        bound::base_generics(cont, |f| f.ser_bound.as_deref(), |v| v.ser_bound.as_deref());
    match cont.attrs.ser_bound.as_deref() {
        Some(predicates) => bound::with_where_predicates(&generics, predicates),
        None => bound::with_bound(
            cont,
            &generics,
            needs_serialize_bound,
            &parse_quote!(_serde::Serialize),
        ),
    }
}

fn needs_serialize_bound(field: &attr::Field, variant: Option<&attr::Variant>) -> bool {
    !field.skip_serializing
        && field.serialize_with.is_none()
        && field.ser_bound.is_none()
        && variant.is_none_or(|v| {
            !v.skip_serializing && v.serialize_with.is_none() && v.ser_bound.is_none()
        })
}

fn serialize_body(cont: &Container, params: &Parameters) -> Fragment {
    if cont.attrs.transparent {
        let Data::Struct(_, fields) = &cont.data else {
            unreachable!();
        };
        let field = fields.iter().find(|f| f.attrs.transparent).unwrap();
        let self_var = &params.self_var;
        let member = &field.member;
        let path = match &field.attrs.serialize_with {
            Some(path) => quote!(#path),
            None => {
                let span = field.original.span();
                quote_spanned!(span=> _serde::Serialize::serialize)
            }
        };
        return quote_block! { #path(&#self_var.#member, __serializer) };
    }
    if let Some(type_into) = &cont.attrs.type_into {
        let self_var = &params.self_var;
        return quote_block! {
            _serde::Serialize::serialize(
                &_serde::#private::Into::<#type_into>::into(_serde::#private::Clone::clone(#self_var)),
                __serializer)
        };
    }
    match &cont.data {
        Data::Enum(variants) => serialize_enum(params, variants, &cont.attrs),
        Data::Struct(Style::Struct, fields) => serialize_struct(params, fields, &cont.attrs),
        Data::Struct(Style::Tuple, fields) => serialize_tuple_struct(params, fields, &cont.attrs),
        Data::Struct(Style::Newtype, fields) => {
            let field = &fields[0];
            let type_name = &cont.attrs.name.serialize;
            let member = Member::Unnamed(Index {
                index: 0,
                span: Span::call_site(),
            });
            let field_expr =
                maybe_wrap_serialize_field(params, field, get_member(params, field, &member));
            let span = field.original.span();
            let func = quote_spanned!(span=> _serde::Serializer::serialize_newtype_struct);
            quote_expr! { #func(__serializer, #type_name, #field_expr) }
        }
        Data::Struct(Style::Unit, _) => {
            let type_name = &cont.attrs.name.serialize;
            quote_expr! { _serde::Serializer::serialize_unit_struct(__serializer, #type_name) }
        }
    }
}

fn serialize_tuple_struct(
    params: &Parameters,
    fields: &[Field],
    cattrs: &attr::Container,
) -> Fragment {
    let serialize_stmts =
        serialize_tuple_visitor(fields, params, false, TupleTrait::SerializeTupleStruct);
    let type_name = &cattrs.name.serialize;
    let (any, len) = serialized_len(fields, quote!(0), |i, field| {
        get_member(
            params,
            field,
            &Member::Unnamed(Index {
                index: i as u32,
                span: Span::call_site(),
            }),
        )
    });
    let let_mut = mut_if(any);
    quote_block! {
        let #let_mut __serde_state = _serde::Serializer::serialize_tuple_struct(__serializer, #type_name, #len)?;
        #(#serialize_stmts)*
        _serde::ser::SerializeTupleStruct::end(__serde_state)
    }
}

fn serialize_struct(params: &Parameters, fields: &[Field], cattrs: &attr::Container) -> Fragment {
    assert!(
        fields.len() as u64 <= u64::from(u32::MAX),
        "too many fields in {}: {}, maximum supported count is {}",
        cattrs.name.serialize,
        fields.len(),
        u32::MAX,
    );

    let as_map = fields
        .iter()
        .any(|f| f.attrs.flatten && !f.attrs.skip_serializing);
    let struct_trait = if as_map {
        StructTrait::SerializeMap
    } else {
        StructTrait::SerializeStruct
    };
    let serialize_fields = serialize_struct_visitor(fields, params, false, struct_trait);
    let tag_field = match &cattrs.tag {
        attr::TagType::Internal { tag } => {
            let type_name = &cattrs.name.serialize;
            let func = struct_trait.serialize_field(Span::call_site());
            quote! { #func(&mut __serde_state, #tag, #type_name)?; }
        }
        _ => quote! {},
    };
    let has_tag = !tag_field.is_empty();

    if as_map {
        let let_mut = mut_if(fields.iter().any(|f| !f.attrs.skip_serializing) || has_tag);
        quote_block! {
            let #let_mut __serde_state = _serde::Serializer::serialize_map(__serializer, _serde::#private::None)?;
            #tag_field
            #(#serialize_fields)*
            _serde::ser::SerializeMap::end(__serde_state)
        }
    } else {
        let type_name = &cattrs.name.serialize;
        let (any, len) = serialized_len(fields, quote!(#has_tag as usize), |_, field| {
            get_member(params, field, &field.member)
        });
        let let_mut = mut_if(any || has_tag);
        quote_block! {
            let #let_mut __serde_state = _serde::Serializer::serialize_struct(__serializer, #type_name, #len)?;
            #tag_field
            #(#serialize_fields)*
            _serde::ser::SerializeStruct::end(__serde_state)
        }
    }
}

fn serialize_enum(params: &Parameters, variants: &[Variant], cattrs: &attr::Container) -> Fragment {
    assert!(variants.len() as u64 <= u64::from(u32::MAX));
    let self_var = &params.self_var;
    let mut arms: Vec<_> = variants
        .iter()
        .enumerate()
        .map(|(i, v)| serialize_variant(params, v, i as u32, cattrs))
        .collect();
    if cattrs.remote.is_some() && cattrs.non_exhaustive {
        arms.push(quote! {
            ref unrecognized => _serde::#private::Err(_serde::ser::Error::custom(_serde::#private::ser::CannotSerializeVariant(unrecognized))),
        });
    }
    quote_expr! { match *#self_var { #(#arms)* } }
}

fn serialize_variant(
    params: &Parameters,
    variant: &Variant,
    variant_index: u32,
    cattrs: &attr::Container,
) -> Tokens {
    let this_value = &params.this_value;
    let variant_ident = &variant.ident;

    if variant.attrs.skip_serializing {
        let msg = format!(
            "the enum variant {}::{} cannot be serialized",
            params.type_name(),
            variant_ident
        );
        let pat = match variant.style {
            Style::Unit => quote!(),
            Style::Newtype | Style::Tuple => quote!((..)),
            Style::Struct => quote!({ .. }),
        };
        return quote! {
            #this_value::#variant_ident #pat => _serde::#private::Err(_serde::ser::Error::custom(#msg)),
        };
    }

    let case = match variant.style {
        Style::Unit => quote!(#this_value::#variant_ident),
        Style::Newtype => quote!(#this_value::#variant_ident(ref __field0)),
        Style::Tuple => {
            let names = (0..variant.fields.len()).map(field_i);
            quote!(#this_value::#variant_ident(#(ref #names),*))
        }
        Style::Struct => {
            let members = variant.fields.iter().map(|f| &f.member);
            quote!(#this_value::#variant_ident { #(ref #members),* })
        }
    };

    let body = Match(match (&cattrs.tag, variant.attrs.untagged) {
        (attr::TagType::External, false) => {
            serialize_externally_tagged_variant(params, variant, variant_index, cattrs)
        }
        (attr::TagType::Internal { tag }, false) => {
            serialize_internally_tagged_variant(params, variant, cattrs, tag)
        }
        (attr::TagType::Adjacent { tag, content }, false) => serialize_adjacently_tagged_variant(
            params,
            variant,
            cattrs,
            variant_index,
            tag,
            content,
        ),
        (attr::TagType::None, _) | (_, true) => serialize_untagged_variant(params, variant, cattrs),
    });

    quote! { #case => #body }
}

fn serialize_externally_tagged_variant(
    params: &Parameters,
    variant: &Variant,
    variant_index: u32,
    cattrs: &attr::Container,
) -> Fragment {
    let type_name = &cattrs.name.serialize;
    let variant_name = &variant.attrs.name.serialize;

    if let Some(path) = &variant.attrs.serialize_with {
        let ser = wrap_serialize_variant_with(params, path, variant);
        return quote_expr! {
            _serde::Serializer::serialize_newtype_variant(__serializer, #type_name, #variant_index, #variant_name, #ser)
        };
    }

    match effective_style(variant) {
        Style::Unit => quote_expr! {
            _serde::Serializer::serialize_unit_variant(__serializer, #type_name, #variant_index, #variant_name)
        },
        Style::Newtype => {
            let (field_expr, span) = newtype_variant_field(params, &variant.fields[0]);
            let func = quote_spanned!(span=> _serde::Serializer::serialize_newtype_variant);
            quote_expr! { #func(__serializer, #type_name, #variant_index, #variant_name, #field_expr) }
        }
        Style::Tuple => serialize_tuple_variant(
            Some((type_name, variant_index, variant_name)),
            params,
            &variant.fields,
        ),
        Style::Struct => serialize_struct_variant(
            StructVariant::ExternallyTagged {
                variant_index,
                variant_name,
            },
            params,
            &variant.fields,
            type_name,
        ),
    }
}

fn serialize_internally_tagged_variant(
    params: &Parameters,
    variant: &Variant,
    cattrs: &attr::Container,
    tag: &str,
) -> Fragment {
    let type_name = &cattrs.name.serialize;
    let variant_name = &variant.attrs.name.serialize;
    let enum_ident = params.type_name();
    let variant_ident = variant.ident.to_string();

    if let Some(path) = &variant.attrs.serialize_with {
        let ser = wrap_serialize_variant_with(params, path, variant);
        return quote_expr! {
            _serde::#private::ser::serialize_tagged_newtype(
                __serializer, #enum_ident, #variant_ident, #tag, #variant_name, #ser,
            )
        };
    }

    match effective_style(variant) {
        Style::Unit => quote_block! {
            let mut __struct = _serde::Serializer::serialize_struct(__serializer, #type_name, 1)?;
            _serde::ser::SerializeStruct::serialize_field(&mut __struct, #tag, #variant_name)?;
            _serde::ser::SerializeStruct::end(__struct)
        },
        Style::Newtype => {
            let (field_expr, span) = newtype_variant_field(params, &variant.fields[0]);
            let func = quote_spanned!(span=> _serde::#private::ser::serialize_tagged_newtype);
            quote_expr! {
                #func(__serializer, #enum_ident, #variant_ident, #tag, #variant_name, #field_expr)
            }
        }
        Style::Struct => serialize_struct_variant(
            StructVariant::InternallyTagged { tag, variant_name },
            params,
            &variant.fields,
            type_name,
        ),
        Style::Tuple => unreachable!("checked in serde_derive_internals"),
    }
}

fn serialize_adjacently_tagged_variant(
    params: &Parameters,
    variant: &Variant,
    cattrs: &attr::Container,
    variant_index: u32,
    tag: &str,
    content: &str,
) -> Fragment {
    let type_name = &cattrs.name.serialize;
    let variant_name = &variant.attrs.name.serialize;
    let serialize_variant = quote! {
        &_serde::#private::ser::AdjacentlyTaggedEnumVariant {
            enum_name: #type_name,
            variant_index: #variant_index,
            variant_name: #variant_name,
        }
    };

    let inner = Stmts(if let Some(path) = &variant.attrs.serialize_with {
        let ser = wrap_serialize_variant_with(params, path, variant);
        quote_expr! { _serde::Serialize::serialize(#ser, __serializer) }
    } else {
        match effective_style(variant) {
            Style::Unit => {
                return quote_block! {
                    let mut __struct = _serde::Serializer::serialize_struct(__serializer, #type_name, 1)?;
                    _serde::ser::SerializeStruct::serialize_field(&mut __struct, #tag, #serialize_variant)?;
                    _serde::ser::SerializeStruct::end(__struct)
                };
            }
            Style::Newtype => {
                let (field_expr, span) = newtype_variant_field(params, &variant.fields[0]);
                let func = quote_spanned!(span=> _serde::ser::SerializeStruct::serialize_field);
                return quote_block! {
                    let mut __struct = _serde::Serializer::serialize_struct(__serializer, #type_name, 2)?;
                    _serde::ser::SerializeStruct::serialize_field(&mut __struct, #tag, #serialize_variant)?;
                    #func(&mut __struct, #content, #field_expr)?;
                    _serde::ser::SerializeStruct::end(__struct)
                };
            }
            Style::Tuple => serialize_tuple_variant(None, params, &variant.fields),
            Style::Struct => serialize_struct_variant(
                StructVariant::Untagged,
                params,
                &variant.fields,
                variant_name,
            ),
        }
    });

    let fields_ty: Vec<_> = variant.fields.iter().map(|f| f.ty).collect();
    let fields_ident: Vec<Tokens> = match variant.style {
        Style::Unit if variant.attrs.serialize_with.is_some() => Vec::new(),
        Style::Unit => unreachable!(),
        Style::Newtype => vec![quote!(__field0)],
        Style::Tuple => (0..variant.fields.len())
            .map(|i| {
                let id = field_i(i);
                quote!(#id)
            })
            .collect(),
        Style::Struct => variant
            .fields
            .iter()
            .map(|f| {
                let m = &f.member;
                quote!(#m)
            })
            .collect(),
    };
    let (def, init) = serialize_wrapper(
        params,
        "__AdjacentlyTagged",
        "data",
        &fields_ty,
        &fields_ident,
        "__serializer",
        quote! {
            #[allow(unused_variables)]
            let (#(#fields_ident,)*) = self.data;
            #inner
        },
    );

    quote_block! {
        #def
        let mut __struct = _serde::Serializer::serialize_struct(__serializer, #type_name, 2)?;
        _serde::ser::SerializeStruct::serialize_field(&mut __struct, #tag, #serialize_variant)?;
        _serde::ser::SerializeStruct::serialize_field(&mut __struct, #content, &#init)?;
        _serde::ser::SerializeStruct::end(__struct)
    }
}

fn serialize_untagged_variant(
    params: &Parameters,
    variant: &Variant,
    cattrs: &attr::Container,
) -> Fragment {
    if let Some(path) = &variant.attrs.serialize_with {
        let ser = wrap_serialize_variant_with(params, path, variant);
        return quote_expr! { _serde::Serialize::serialize(#ser, __serializer) };
    }

    match effective_style(variant) {
        Style::Unit => quote_expr! { _serde::Serializer::serialize_unit(__serializer) },
        Style::Newtype => {
            let (field_expr, span) = newtype_variant_field(params, &variant.fields[0]);
            let func = quote_spanned!(span=> _serde::Serialize::serialize);
            quote_expr! { #func(#field_expr, __serializer) }
        }
        Style::Tuple => serialize_tuple_variant(None, params, &variant.fields),
        Style::Struct => serialize_struct_variant(
            StructVariant::Untagged,
            params,
            &variant.fields,
            &cattrs.name.serialize,
        ),
    }
}

fn serialize_tuple_variant(
    external: Option<(&Name, u32, &Name)>,
    params: &Parameters,
    fields: &[Field],
) -> Fragment {
    let tuple_trait = if external.is_some() {
        TupleTrait::SerializeTupleVariant
    } else {
        TupleTrait::SerializeTuple
    };
    let serialize_stmts = serialize_tuple_visitor(fields, params, true, tuple_trait);
    let (any, len) = serialized_len(fields, quote!(0), |i, _| {
        let id = field_i(i);
        quote!(#id)
    });
    let let_mut = mut_if(any);

    match external {
        Some((type_name, variant_index, variant_name)) => quote_block! {
            let #let_mut __serde_state = _serde::Serializer::serialize_tuple_variant(
                __serializer, #type_name, #variant_index, #variant_name, #len)?;
            #(#serialize_stmts)*
            _serde::ser::SerializeTupleVariant::end(__serde_state)
        },
        None => quote_block! {
            let #let_mut __serde_state = _serde::Serializer::serialize_tuple(__serializer, #len)?;
            #(#serialize_stmts)*
            _serde::ser::SerializeTuple::end(__serde_state)
        },
    }
}

enum StructVariant<'a> {
    ExternallyTagged {
        variant_index: u32,
        variant_name: &'a Name,
    },
    InternallyTagged {
        tag: &'a str,
        variant_name: &'a Name,
    },
    Untagged,
}

fn serialize_struct_variant(
    context: StructVariant,
    params: &Parameters,
    fields: &[Field],
    name: &Name,
) -> Fragment {
    if fields.iter().any(|f| f.attrs.flatten) {
        let serialize_fields =
            serialize_struct_visitor(fields, params, true, StructTrait::SerializeMap);
        let let_mut = mut_if(fields.iter().any(|f| !f.attrs.skip_serializing));
        return match context {
            StructVariant::ExternallyTagged {
                variant_index,
                variant_name,
            } => {
                let fields_ty: Vec<_> = fields.iter().map(|f| f.ty).collect();
                let members: Vec<_> = fields
                    .iter()
                    .map(|f| {
                        let m = &f.member;
                        quote!(#m)
                    })
                    .collect();
                let (def, init) = serialize_wrapper(
                    params,
                    "__EnumFlatten",
                    "data",
                    &fields_ty,
                    &members,
                    "__serializer",
                    quote! {
                        let (#(#members,)*) = self.data;
                        let #let_mut __serde_state = _serde::Serializer::serialize_map(__serializer, _serde::#private::None)?;
                        #(#serialize_fields)*
                        _serde::ser::SerializeMap::end(__serde_state)
                    },
                );
                quote_block! {
                    #def
                    _serde::Serializer::serialize_newtype_variant(
                        __serializer, #name, #variant_index, #variant_name, &#init)
                }
            }
            StructVariant::InternallyTagged { tag, variant_name } => quote_block! {
                let #let_mut __serde_state = _serde::Serializer::serialize_map(__serializer, _serde::#private::None)?;
                _serde::ser::SerializeMap::serialize_entry(&mut __serde_state, #tag, #variant_name)?;
                #(#serialize_fields)*
                _serde::ser::SerializeMap::end(__serde_state)
            },
            StructVariant::Untagged => quote_block! {
                let #let_mut __serde_state = _serde::Serializer::serialize_map(__serializer, _serde::#private::None)?;
                #(#serialize_fields)*
                _serde::ser::SerializeMap::end(__serde_state)
            },
        };
    }

    let struct_trait = match context {
        StructVariant::ExternallyTagged { .. } => StructTrait::SerializeStructVariant,
        StructVariant::InternallyTagged { .. } | StructVariant::Untagged => {
            StructTrait::SerializeStruct
        }
    };
    let serialize_fields = serialize_struct_visitor(fields, params, true, struct_trait);
    let (any, len) = serialized_len(fields, quote!(0), |_, f| {
        let m = &f.member;
        quote!(#m)
    });
    let let_mut = mut_if(any);

    match context {
        StructVariant::ExternallyTagged {
            variant_index,
            variant_name,
        } => quote_block! {
            let #let_mut __serde_state = _serde::Serializer::serialize_struct_variant(
                __serializer, #name, #variant_index, #variant_name, #len)?;
            #(#serialize_fields)*
            _serde::ser::SerializeStructVariant::end(__serde_state)
        },
        StructVariant::InternallyTagged { tag, variant_name } => quote_block! {
            let mut __serde_state = _serde::Serializer::serialize_struct(__serializer, #name, #len + 1)?;
            _serde::ser::SerializeStruct::serialize_field(&mut __serde_state, #tag, #variant_name)?;
            #(#serialize_fields)*
            _serde::ser::SerializeStruct::end(__serde_state)
        },
        StructVariant::Untagged => quote_block! {
            let #let_mut __serde_state = _serde::Serializer::serialize_struct(__serializer, #name, #len)?;
            #(#serialize_fields)*
            _serde::ser::SerializeStruct::end(__serde_state)
        },
    }
}

fn serialized_len(
    fields: &[Field],
    initial: Tokens,
    mut field_expr: impl FnMut(usize, &Field) -> Tokens,
) -> (bool, Tokens) {
    let mut any = false;
    let len = fields
        .iter()
        .enumerate()
        .filter(|(_, field)| !field.attrs.skip_serializing)
        .map(|(i, field)| {
            any = true;
            match &field.attrs.skip_serializing_if {
                None => quote!(1),
                Some(path) => {
                    let expr = field_expr(i, field);
                    quote!(if #path(#expr) { 0 } else { 1 })
                }
            }
        })
        .fold(initial, |sum, expr| quote!(#sum + #expr));
    (any, len)
}

fn serialize_tuple_visitor(
    fields: &[Field],
    params: &Parameters,
    is_enum: bool,
    tuple_trait: TupleTrait,
) -> Vec<Tokens> {
    fields
        .iter()
        .enumerate()
        .filter(|(_, field)| !field.attrs.skip_serializing)
        .map(|(i, field)| {
            let expr = if is_enum {
                let id = field_i(i);
                quote!(#id)
            } else {
                get_member(
                    params,
                    field,
                    &Member::Unnamed(Index {
                        index: i as u32,
                        span: Span::call_site(),
                    }),
                )
            };
            let skip = field
                .attrs
                .skip_serializing_if
                .as_ref()
                .map(|p| quote!(#p(#expr)));
            let expr = maybe_wrap_serialize_field(params, field, expr);
            let func = tuple_trait.serialize_element(field.original.span());
            let ser = quote! { #func(&mut __serde_state, #expr)?; };
            match skip {
                None => ser,
                Some(skip) => quote!(if !#skip { #ser }),
            }
        })
        .collect()
}

fn serialize_struct_visitor(
    fields: &[Field],
    params: &Parameters,
    is_enum: bool,
    struct_trait: StructTrait,
) -> Vec<Tokens> {
    fields
        .iter()
        .filter(|field| !field.attrs.skip_serializing)
        .map(|field| {
            let member = &field.member;
            let expr = if is_enum {
                quote!(#member)
            } else {
                get_member(params, field, member)
            };
            let key = &field.attrs.name.serialize;
            let skip = field.attrs.skip_serializing_if.as_ref().map(|p| quote!(#p(#expr)));
            let expr = maybe_wrap_serialize_field(params, field, expr);
            let span = field.original.span();
            let ser = if field.attrs.flatten {
                let func = quote_spanned!(span=> _serde::Serialize::serialize);
                quote! { #func(&#expr, _serde::#private::ser::FlatMapSerializer(&mut __serde_state))?; }
            } else {
                let func = struct_trait.serialize_field(span);
                quote! { #func(&mut __serde_state, #key, #expr)?; }
            };
            match (skip, struct_trait.skip_field(span)) {
                (None, _) => ser,
                (Some(skip), Some(skip_func)) => quote! {
                    if !#skip { #ser } else { #skip_func(&mut __serde_state, #key)?; }
                },
                (Some(skip), None) => quote! { if !#skip { #ser } },
            }
        })
        .collect()
}

fn newtype_variant_field(params: &Parameters, field: &Field) -> (Tokens, Span) {
    (
        maybe_wrap_serialize_field(params, field, quote!(__field0)),
        field.original.span(),
    )
}

fn maybe_wrap_serialize_field(params: &Parameters, field: &Field, expr: Tokens) -> Tokens {
    match &field.attrs.serialize_with {
        Some(path) => wrap_serialize_with(params, path, &[field.ty], &[expr]),
        None => expr,
    }
}

fn wrap_serialize_variant_with(
    params: &Parameters,
    serialize_with: &syntax::ExprPath,
    variant: &Variant,
) -> Tokens {
    let field_tys: Vec<_> = variant.fields.iter().map(|f| f.ty).collect();
    let field_exprs: Vec<_> = variant
        .fields
        .iter()
        .map(|f| match &f.member {
            Member::Named(ident) => quote!(#ident),
            Member::Unnamed(m) => {
                let id = field_i(m.index as usize);
                quote!(#id)
            }
        })
        .collect();
    wrap_serialize_with(params, serialize_with, &field_tys, &field_exprs)
}

fn serialize_wrapper(
    params: &Parameters,
    name: &str,
    field_name: &str,
    field_tys: &[&syntax::Type],
    field_exprs: &[Tokens],
    serializer_ident: &str,
    body: Tokens,
) -> (Tokens, Tokens) {
    let struct_ident = Ident::new(name, Span::call_site());
    let data_ident = Ident::new(field_name, Span::call_site());
    let serializer = Ident::new(serializer_ident, Span::call_site());
    let this_type = &params.this_type;
    let (_, ty_generics, where_clause) = params.generics.split_for_impl();
    let wrapper_generics = if field_exprs.is_empty() {
        params.generics.clone()
    } else {
        bound::with_lifetime_bound(&params.generics, "'__a")
    };
    let (wrapper_impl_generics, wrapper_ty_generics, _) = wrapper_generics.split_for_impl();
    let def = quote! {
        #[doc(hidden)]
        struct #struct_ident #wrapper_impl_generics #where_clause {
            #data_ident: (#(&'__a #field_tys,)*),
            phantom: _serde::#private::PhantomData<#this_type #ty_generics>,
        }

        #[automatically_derived]
        impl #wrapper_impl_generics _serde::Serialize for #struct_ident #wrapper_ty_generics #where_clause {
            fn serialize<__S>(&self, #serializer: __S) -> _serde::#private::Result<__S::Ok, __S::Error>
            where
                __S: _serde::Serializer,
            {
                #body
            }
        }
    };
    let init = quote! {
        #struct_ident {
            #data_ident: (#(#field_exprs,)*),
            phantom: _serde::#private::PhantomData::<#this_type #ty_generics>,
        }
    };
    (def, init)
}

fn wrap_serialize_with(
    params: &Parameters,
    serialize_with: &syntax::ExprPath,
    field_tys: &[&syntax::Type],
    field_exprs: &[Tokens],
) -> Tokens {
    let field_access = (0..field_exprs.len()).map(|n| {
        Member::Unnamed(Index {
            index: n as u32,
            span: Span::call_site(),
        })
    });
    let body = quote_spanned! {serialize_with.span()=>
        #serialize_with(#(self.values.#field_access,)* __s)
    };
    let (def, init) = serialize_wrapper(
        params,
        "__SerializeWith",
        "values",
        field_tys,
        field_exprs,
        "__s",
        body,
    );
    quote!(&{ #def #init })
}

fn get_member(params: &Parameters, field: &Field, member: &Member) -> Tokens {
    let self_var = &params.self_var;
    if let Some(getter) = &field.attrs.getter {
        assert!(params.is_remote, "getter is only allowed for remote impls");
        let ty = field.ty;
        return quote!(_serde::#private::ser::constrain::<#ty>(&#getter(#self_var)));
    }
    let inner = if params.is_packed {
        quote!(&{#self_var.#member})
    } else {
        quote!(&#self_var.#member)
    };
    if params.is_remote {
        let ty = field.ty;
        quote!(_serde::#private::ser::constrain::<#ty>(#inner))
    } else {
        inner
    }
}

fn effective_style(variant: &Variant) -> Style {
    match variant.style {
        Style::Newtype if variant.fields[0].attrs.skip_serializing => Style::Unit,
        other => other,
    }
}

#[derive(Copy, Clone)]
#[allow(clippy::enum_variant_names)]
enum StructTrait {
    SerializeMap,
    SerializeStruct,
    SerializeStructVariant,
}

impl StructTrait {
    fn serialize_field(self, span: Span) -> Tokens {
        match self {
            Self::SerializeMap => quote_spanned!(span=> _serde::ser::SerializeMap::serialize_entry),
            Self::SerializeStruct => {
                quote_spanned!(span=> _serde::ser::SerializeStruct::serialize_field)
            }
            Self::SerializeStructVariant => {
                quote_spanned!(span=> _serde::ser::SerializeStructVariant::serialize_field)
            }
        }
    }

    fn skip_field(self, span: Span) -> Option<Tokens> {
        match self {
            Self::SerializeMap => None,
            Self::SerializeStruct => {
                Some(quote_spanned!(span=> _serde::ser::SerializeStruct::skip_field))
            }
            Self::SerializeStructVariant => {
                Some(quote_spanned!(span=> _serde::ser::SerializeStructVariant::skip_field))
            }
        }
    }
}

#[derive(Copy, Clone)]
#[allow(clippy::enum_variant_names)]
enum TupleTrait {
    SerializeTuple,
    SerializeTupleStruct,
    SerializeTupleVariant,
}

impl TupleTrait {
    fn serialize_element(self, span: Span) -> Tokens {
        match self {
            Self::SerializeTuple => {
                quote_spanned!(span=> _serde::ser::SerializeTuple::serialize_element)
            }
            Self::SerializeTupleStruct => {
                quote_spanned!(span=> _serde::ser::SerializeTupleStruct::serialize_field)
            }
            Self::SerializeTupleVariant => {
                quote_spanned!(span=> _serde::ser::SerializeTupleVariant::serialize_field)
            }
        }
    }
}
