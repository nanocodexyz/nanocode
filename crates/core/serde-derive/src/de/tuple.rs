use crate::de::{
    Parameters, TupleForm, define_visitor, deserialize_seq, expecting_expr, has_flatten,
};
use crate::internals::ast::Field;
use crate::internals::attr;
use crate::private;
use crate::support::{Fragment, Stmts};
use nanocode_macro_support as syntax;
use syntax::{Spanned, Tokens, quote, quote_spanned};

pub(super) fn deserialize(
    params: &Parameters,
    fields: &[Field],
    cattrs: &attr::Container,
    form: TupleForm,
) -> Fragment {
    assert!(
        !has_flatten(fields),
        "tuples and tuple variants cannot have flatten fields"
    );

    let field_count = fields
        .iter()
        .filter(|field| !field.attrs.skip_deserializing)
        .count();
    let delife = params.borrowed.de_lifetime();
    let construct = params.construct_path();
    let (type_path, default_expecting) = match form {
        TupleForm::Tuple => (construct, format!("tuple struct {}", params.type_name())),
        TupleForm::ExternallyTagged(v) | TupleForm::Untagged(v) => (
            quote!(#construct::#v),
            format!("tuple variant {}::{}", params.type_name(), v),
        ),
    };
    let expecting = cattrs.expecting.as_deref().unwrap_or(&default_expecting);
    let expecting_expr = expecting_expr(cattrs.expecting.as_deref(), &default_expecting, "tuple");

    let nfields = fields.len();
    let visit_newtype_struct = matches!(form, TupleForm::Tuple if nfields == 1)
        .then(|| deserialize_newtype_struct(&type_path, params, &fields[0]));
    let visit_seq = Stmts(deserialize_seq(
        &type_path, params, fields, cattrs, expecting,
    ));
    let visitor_var = if field_count == 0 {
        quote!(_)
    } else {
        quote!(mut __seq)
    };

    let (visitor_def, visitor_expr) = define_visitor(
        params,
        "__Visitor",
        Some(&expecting_expr),
        quote! {
            #visit_newtype_struct

            #[inline]
            fn visit_seq<__A>(self, #visitor_var: __A) -> _serde::#private::Result<Self::Value, __A::Error>
            where
                __A: _serde::de::SeqAccess<#delife>,
            {
                #visit_seq
            }
        },
    );

    let dispatch = match form {
        TupleForm::Tuple if nfields == 1 => {
            let type_name = &cattrs.name.deserialize;
            quote!(_serde::Deserializer::deserialize_newtype_struct(__deserializer, #type_name, #visitor_expr))
        }
        TupleForm::Tuple => {
            let type_name = &cattrs.name.deserialize;
            quote!(_serde::Deserializer::deserialize_tuple_struct(__deserializer, #type_name, #field_count, #visitor_expr))
        }
        TupleForm::ExternallyTagged(_) => {
            quote!(_serde::de::VariantAccess::tuple_variant(__variant, #field_count, #visitor_expr))
        }
        TupleForm::Untagged(_) => {
            quote!(_serde::Deserializer::deserialize_tuple(__deserializer, #field_count, #visitor_expr))
        }
    };

    quote_block! {
        #visitor_def
        #dispatch
    }
}

fn deserialize_newtype_struct(type_path: &Tokens, params: &Parameters, field: &Field) -> Tokens {
    let delife = params.borrowed.de_lifetime();
    let field_ty = field.ty;
    let value = match field.attrs.deserialize_with.as_ref() {
        None => {
            let span = field.original.span();
            let func = quote_spanned!(span=> <#field_ty as _serde::Deserialize>::deserialize);
            quote!(#func(__e)?)
        }
        Some(path) => quote_spanned!(path.span()=> #path(__e)?),
    };
    let result = params.wrap_getter(quote!(#type_path(__field0)));
    quote! {
        #[inline]
        fn visit_newtype_struct<__E>(self, __e: __E) -> _serde::#private::Result<Self::Value, __E::Error>
        where
            __E: _serde::Deserializer<#delife>,
        {
            let __field0: #field_ty = #value;
            _serde::#private::Ok(#result)
        }
    }
}
