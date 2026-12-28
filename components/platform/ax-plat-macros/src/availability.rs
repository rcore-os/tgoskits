//! Keep generated bindings under the same conditions as the selected item.

use proc_macro2::TokenStream;
use quote::quote;
use syn::{Attribute, Meta, Result, Token, punctuated::Punctuated};

pub fn attributes(attributes: &[Attribute]) -> Result<Vec<TokenStream>> {
    let mut cfg = Vec::new();
    for attribute in attributes {
        if let Some(meta) = availability(&attribute.meta)? {
            cfg.push(quote!(#[#meta]));
        }
    }
    Ok(cfg)
}

fn availability(meta: &Meta) -> Result<Option<TokenStream>> {
    if meta.path().is_ident("cfg") {
        return Ok(Some(quote!(#meta)));
    }
    if !meta.path().is_ident("cfg_attr") {
        return Ok(None);
    }
    let mut parts = meta
        .require_list()?
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?
        .into_iter();
    let predicate = parts
        .next()
        .ok_or_else(|| syn::Error::new_spanned(meta, "cfg_attr requires a predicate"))?;
    let conditions = parts
        .map(|part| availability(&part))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    Ok((!conditions.is_empty()).then(|| quote!(cfg_attr(#predicate, #(#conditions),*))))
}
