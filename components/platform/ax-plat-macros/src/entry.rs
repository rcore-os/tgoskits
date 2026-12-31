//! Delegate CPU entry adaptation to the dynamic platform.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{
    ItemFn, Path, Result, Token,
    parse::{Parse, ParseStream},
    parse_quote,
};

use crate::availability;

pub struct Platform(pub Path);

impl Parse for Platform {
    fn parse(input: ParseStream<'_>) -> Result<Self> {
        if input.is_empty() {
            return Ok(Self(parse_quote!(::axplat_dyn)));
        }
        input.parse::<Token![crate]>()?;
        input.parse::<Token![=]>()?;
        Ok(Self(input.call(Path::parse_mod_style)?))
    }
}

pub enum Cpu {
    Primary,
    Secondary,
}

pub fn expand(platform: Path, input: ItemFn, cpu: Cpu) -> Result<TokenStream> {
    let name = &input.sig.ident;
    let cfg = availability::attributes(&input.attrs)?;
    Ok(match cpu {
        Cpu::Primary => quote! {
            #input
            #(#cfg)*
            #platform::__primary_cpu!(#name);
        },
        Cpu::Secondary => quote! {
            #(#cfg)*
            #platform::__secondary_cpu!(#name, #input);
        },
    })
}
