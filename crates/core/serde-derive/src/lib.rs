extern crate proc_macro;

mod internals;

use nanocode_macro_support::{DeriveInput, Ident, Result, Span, ToTokens, Tokens, parse_stream};
use proc_macro::TokenStream;

#[macro_use]
mod support;
mod bound;
mod de;
mod ser;

#[allow(non_camel_case_types)]
struct private;

impl private {
    fn ident(&self) -> Ident {
        Ident::new(
            concat!("__private", env!("CARGO_PKG_VERSION_PATCH")),
            Span::call_site(),
        )
    }
}

impl ToTokens for private {
    fn to_tokens(&self, tokens: &mut Tokens) {
        self.ident().to_tokens(tokens);
    }
}

fn expand(input: TokenStream, f: fn(&mut DeriveInput) -> Result<Tokens>) -> TokenStream {
    let mut input: DeriveInput = match parse_stream(input) {
        Ok(input) => input,
        Err(error) => return error.into_compile_error().into_stream(),
    };
    f(&mut input)
        .unwrap_or_else(nanocode_macro_support::Error::into_compile_error)
        .into_stream()
}

#[proc_macro_derive(Serialize, attributes(serde))]
pub fn derive_serialize(input: TokenStream) -> TokenStream {
    expand(input, ser::expand_derive_serialize)
}

#[proc_macro_derive(Deserialize, attributes(serde))]
pub fn derive_deserialize(input: TokenStream) -> TokenStream {
    expand(input, de::expand_derive_deserialize)
}
