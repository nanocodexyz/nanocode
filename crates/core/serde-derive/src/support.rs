use crate::internals::ast::{Container, Data, Style};
use crate::private;
use nanocode_macro_support as syntax;
use syntax::{Delimiter, Ident, Span, ToTokens, Tokens, format_ident, quote};

fn braced(out: &mut Tokens, block: &Tokens) {
    syntax::__private::push_group(out, Span::call_site(), Delimiter::Brace, block.clone());
}

pub enum Fragment {
    Expr(Tokens),
    Block(Tokens),
}

macro_rules! quote_expr {
    ($($tt:tt)*) => {
        $crate::support::Fragment::Expr(quote!($($tt)*))
    };
}

macro_rules! quote_block {
    ($($tt:tt)*) => {
        $crate::support::Fragment::Block(quote!($($tt)*))
    };
}

pub struct Expr(pub Fragment);
impl ToTokens for Expr {
    fn to_tokens(&self, out: &mut Tokens) {
        match &self.0 {
            Fragment::Expr(expr) => expr.to_tokens(out),
            Fragment::Block(block) => braced(out, block),
        }
    }
}

pub struct Stmts(pub Fragment);
impl ToTokens for Stmts {
    fn to_tokens(&self, out: &mut Tokens) {
        match &self.0 {
            Fragment::Expr(expr) | Fragment::Block(expr) => expr.to_tokens(out),
        }
    }
}

pub struct Match(pub Fragment);
impl ToTokens for Match {
    fn to_tokens(&self, out: &mut Tokens) {
        match &self.0 {
            Fragment::Expr(expr) => {
                expr.to_tokens(out);
                <syntax::token::Comma>::default().to_tokens(out);
            }
            Fragment::Block(block) => braced(out, block),
        }
    }
}

impl AsRef<Tokens> for Fragment {
    fn as_ref(&self) -> &Tokens {
        match self {
            Self::Expr(tokens) | Self::Block(tokens) => tokens,
        }
    }
}

pub fn field_i(i: usize) -> Ident {
    Ident::new(&format!("__field{}", i), Span::call_site())
}

pub fn mut_if(is_mut: bool) -> Option<Tokens> {
    is_mut.then(|| quote!(mut))
}

pub fn wrap_in_const(serde_path: Option<&syntax::Path>, code: Tokens) -> Tokens {
    let use_serde = match serde_path {
        Some(path) => quote! { use #path as _serde; },
        None => quote! {
            #[allow(unused_extern_crates, clippy::useless_attribute)]
            extern crate serde as _serde;
        },
    };
    quote! {
        #[doc(hidden)]
        #[allow(
            non_upper_case_globals,
            unused_attributes,
            unused_qualifications,
            clippy::absolute_paths,
        )]
        const _: () = {
            #use_serde
            _serde::__require_serde_not_serde_core!();
            #code
        };
    }
}

pub fn allow_deprecated(input: &syntax::DeriveInput) -> Option<Tokens> {
    let has_dep = contains_deprecated(&input.attrs)
        || matches!(
            &input.data,
            syntax::Data::Enum(e) if e.variants.iter().any(|v| contains_deprecated(&v.attrs))
        );
    has_dep.then(|| quote! { #[allow(deprecated)] })
}

fn contains_deprecated(attrs: &[syntax::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if attr.path().is_ident("deprecated") {
            return true;
        }
        let syntax::Meta::List(meta_list) = &attr.meta else {
            return false;
        };
        if !meta_list.path.is_ident("allow") {
            return false;
        }
        let mut found = false;
        let _ = meta_list.parse_nested_meta(|meta| {
            found |= meta.path.is_ident("deprecated");
            Ok(())
        });
        found
    })
}

fn this_path(cont: &Container, as_value: bool) -> syntax::Path {
    let Some(remote) = cont.attrs.remote.as_ref() else {
        return syntax::Path::from(cont.ident.clone());
    };
    let mut this = remote.clone();
    for segment in &mut this.segments {
        if let syntax::PathArguments::AngleBracketed(args) = &mut segment.arguments {
            args.colon2_token = if as_value {
                args.colon2_token.or(Some(syntax::token::PathSep {
                    span: args.lt_token.span,
                }))
            } else {
                None
            };
        }
    }
    this
}

pub fn this_type(cont: &Container) -> syntax::Path {
    this_path(cont, false)
}

pub fn this_value(cont: &Container) -> syntax::Path {
    this_path(cont, true)
}

pub fn pretend_used(cont: &Container, is_packed: bool) -> Tokens {
    let type_ident = &cont.ident;
    let (_, ty_generics, _) = cont.generics.split_for_impl();
    let private2 = private;

    match &cont.data {
        Data::Struct(Style::Unit, _) => quote!(),
        Data::Struct(_, fields) if is_packed => {
            let members: Vec<_> = fields.iter().map(|f| &f.member).collect();
            quote! {
                match _serde::#private::None::<&#type_ident #ty_generics> {
                    _serde::#private::Some(__v @ #type_ident { #(#members: _),* }) => {
                        #(let _ = _serde::#private2::ptr::addr_of!(__v.#members);)*
                    }
                    _ => {}
                }
            }
        }
        Data::Struct(_, fields) => {
            let members = fields.iter().map(|f| &f.member);
            let placeholders = (0usize..).map(|i| format_ident!("__v{}", i));
            quote! {
                match _serde::#private::None::<&#type_ident #ty_generics> {
                    _serde::#private::Some(#type_ident { #(#members: #placeholders),* }) => {}
                    _ => {}
                }
            }
        }
        Data::Enum(variants) => {
            let patterns: Vec<_> = variants
                .iter()
                .filter(|v| !matches!(v.style, Style::Unit))
                .map(|v| {
                    let variant_ident = &v.ident;
                    let members = v.fields.iter().map(|f| &f.member);
                    let placeholders = (0usize..).map(|i| format_ident!("__v{}", i));
                    quote!(#type_ident::#variant_ident { #(#members: #placeholders),* })
                })
                .collect();
            let turbofish = ty_generics.as_turbofish();
            let cases = variants.iter().map(|v| {
                let variant_ident = &v.ident;
                let placeholders: Vec<_> = (0..v.fields.len())
                    .map(|i| format_ident!("__v{}", i))
                    .collect();
                let pat = match v.style {
                    Style::Struct => {
                        let members = v.fields.iter().map(|f| &f.member);
                        quote!({ #(#members: #placeholders),* })
                    }
                    Style::Tuple | Style::Newtype => quote!(( #(#placeholders),* )),
                    Style::Unit => quote!(),
                };
                quote! {
                    match _serde::#private::None {
                        _serde::#private::Some((#(#placeholders,)*)) => {
                            let _ = #type_ident::#variant_ident #turbofish #pat;
                        }
                        _ => {}
                    }
                }
            });
            quote! {
                match _serde::#private::None::<&#type_ident #ty_generics> {
                    #(_serde::#private2::Some(#patterns) => {})*
                    _ => {}
                }
                #(#cases)*
            }
        }
    }
}
