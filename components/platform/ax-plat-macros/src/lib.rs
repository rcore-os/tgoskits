//! Route platform assembly and CPU entry to the macros that own their contracts.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as Tokens;
use quote::quote;
use syn::{ItemFn, ItemImpl, Path, Result, parse_macro_input};

mod availability;
mod entry;

/// Export the interfaces selected by a concrete `Platform` implementation.
///
/// The trait path may be imported or re-exported (for example, through
/// `use arceos::platform`). This attribute does not accept parameters.
#[proc_macro_attribute]
pub fn export(args: TokenStream, input: TokenStream) -> TokenStream {
    let args = proc_macro2::TokenStream::from(args);
    if !args.is_empty() {
        return syn::Error::new_spanned(args, "platform::export does not accept arguments")
            .into_compile_error()
            .into();
    }
    expand_export(parse_macro_input!(input as ItemImpl))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn expand_export(input: ItemImpl) -> Result<Tokens> {
    input.modifiers.require_empty()?;
    let Some((interface, _)) = &input.trait_ else {
        return Err(syn::Error::new_spanned(
            &input.self_ty,
            "platform::export requires a Platform trait implementation",
        ));
    };
    if !input.generics.params.is_empty() || input.generics.where_clause.is_some() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "platform::export requires one concrete machine, without impl generics or a where \
             clause",
        ));
    }
    if interface
        .segments
        .iter()
        .any(|segment| !segment.arguments.is_empty())
    {
        return Err(syn::Error::new_spanned(
            interface,
            "the Platform trait does not take generic arguments",
        ));
    }
    let machine = &input.self_ty;
    let cfg = availability::attributes(&input.attrs)?;
    // The trait and its binding macro share the path, even after a re-export.
    Ok(quote! {
        #input
        #(#cfg)*
        #interface!(@export #machine);
    })
}

/// Mark the dynamic platform's primary Rust callback.
///
/// The platform checks its signature and owns the boot ABI. If the dependency
/// is renamed, pass `crate = ::renamed_dependency`.
#[proc_macro_attribute]
pub fn primary_cpu(args: TokenStream, input: TokenStream) -> TokenStream {
    let entry::Platform(path) = parse_macro_input!(args as entry::Platform);
    expand_entry(
        path,
        parse_macro_input!(input as ItemFn),
        entry::Cpu::Primary,
    )
}

/// Mark the dynamic platform's secondary Rust callback.
///
/// The platform discards the entire item when it does not enable SMP.
/// If the dependency is renamed, pass `crate = ::renamed_dependency`.
#[proc_macro_attribute]
pub fn secondary_cpu(args: TokenStream, input: TokenStream) -> TokenStream {
    let entry::Platform(path) = parse_macro_input!(args as entry::Platform);
    expand_entry(
        path,
        parse_macro_input!(input as ItemFn),
        entry::Cpu::Secondary,
    )
}

fn expand_entry(path: Path, input: ItemFn, cpu: entry::Cpu) -> TokenStream {
    entry::expand(path, input, cpu)
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
