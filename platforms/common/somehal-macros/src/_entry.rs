use proc_macro::TokenStream;
use quote::{format_ident, quote};
use syn::{ItemFn, ReturnType, Type, Visibility, parse, parse_macro_input, spanned::Spanned};

/// Entry 宏参数解析结构
///
/// 必须指定内核类型参数，如 `#[entry(Kernel)]`
struct EntryArgs {
    kernel_type: syn::Ident,
}

impl syn::parse::Parse for EntryArgs {
    fn parse(input: syn::parse::ParseStream) -> syn::Result<Self> {
        // 空参数列表时报错
        if input.is_empty() {
            return Err(syn::Error::new(
                input.span(),
                "this attribute requires a kernel type argument, e.g., `#[entry(Kernel)]`",
            ));
        }

        // 解析类型标识符（如 Kernel）
        let kernel_type = input.parse::<syn::Ident>()?;

        // 确保没有额外参数
        if !input.is_empty() {
            return Err(syn::Error::new(
                input.span(),
                "expected a single type identifier argument",
            ));
        }

        Ok(EntryArgs { kernel_type })
    }
}

pub fn entry(args: TokenStream, input: TokenStream, name: &str) -> TokenStream {
    let f = parse_macro_input!(input as ItemFn);

    let returns_never = matches!(
        &f.sig.output,
        ReturnType::Type(_, ty) if matches!(ty.as_ref(), Type::Never(_))
    );
    if !valid_entry_signature(&f) || !returns_never {
        return parse::Error::new(
            f.span(),
            "`#[entry]` function must have signature `[unsafe] fn() -> !`",
        )
        .to_compile_error()
        .into();
    }

    // 解析宏参数
    let entry_args = match syn::parse::<EntryArgs>(args) {
        Ok(args) => args,
        Err(e) => return e.to_compile_error().into(),
    };

    // XXX should we blacklist other attributes?
    let attrs = f.attrs;
    let stmts = f.block.stmts;
    let name = format_ident!("{}", name);
    let kernel_type = entry_args.kernel_type;

    // 生成代码：自动插入 somehal::init() 调用
    quote!(
        #[allow(non_snake_case)]
        #[unsafe(no_mangle)]
        /// # Safety
        /// Enter once on the primary CPU, on its final mapped stack, with
        /// local IRQs masked and before starting any secondary CPU.
        #(#attrs)*
        pub unsafe extern "C" fn #name() -> ! {
            // SAFETY: the entry caller guarantees the primary boot context.
            unsafe { somehal::initialize_primary_runtime() };
            somehal::init(&#kernel_type);
            #(#stmts)*
        }
    )
    .into()
}

pub fn entry_secondary(_args: TokenStream, input: TokenStream, is_someboot: bool) -> TokenStream {
    let f = parse_macro_input!(input as ItemFn);

    let (name, crate_name, safety) = if is_someboot {
        (
            "__someboot_secondary",
            quote!(someboot),
            "Enter once on the target secondary CPU after enabling paging and switching to its \
             mapped boot stack, with local IRQs masked. `meta` must be this CPU's finalized boot \
             record.",
        )
    } else {
        (
            "__somehal_secondary",
            quote!(somehal),
            "Enter once on the target secondary CPU after release, CPU-local binding, and setup \
             of its runtime page table and boot IRQs. Keep local IRQs masked and pass this CPU's \
             finalized boot record.",
        )
    };

    let valid_return = match &f.sig.output {
        ReturnType::Default => true,
        ReturnType::Type(_, ty) => match ty.as_ref() {
            Type::Never(_) => true,
            Type::Tuple(unit) => unit.elems.is_empty(),
            _ => false,
        },
    };
    if !valid_entry_signature(&f) || !valid_return {
        return parse::Error::new(
            f.span(),
            "`#[secondary_entry]` function must take no parameters and return `()` or `!`",
        )
        .to_compile_error()
        .into();
    }

    // XXX should we blacklist other attributes?
    let attrs = f.attrs;
    let return_type = match &f.sig.output {
        ReturnType::Default => quote!(()),
        ReturnType::Type(_, ty) => quote!(#ty),
    };
    let body = f.block;
    let name = format_ident!("{}", name);

    quote!(
        #[allow(non_snake_case)]
        #[allow(unused_variables)]
        #[unsafe(no_mangle)]
        /// # Safety
        #[doc = #safety]
        #(#attrs)*
        pub unsafe extern "C" fn #name(meta: &#crate_name::smp::PerCpuMeta) {
            let entry_body = || -> #return_type #body;
            entry_body();
        }
    )
    .into()
}

fn valid_entry_signature(entry: &ItemFn) -> bool {
    let signature = &entry.sig;
    entry.vis == Visibility::Inherited
        && signature.constness.is_none()
        && signature.asyncness.is_none()
        && signature.abi.is_none()
        && signature.generics.params.is_empty()
        && signature.generics.where_clause.is_none()
        && signature.variadic.is_none()
        && signature.inputs.is_empty()
}
