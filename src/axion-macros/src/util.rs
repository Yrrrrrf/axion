use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote};
use syn::{
    Error, FnArg, Ident, ItemFn, LitStr, Path, Result, Safety, parse::Parser, parse_quote,
    spanned::Spanned,
};

/// Accumulates multiple independent [`syn::Error`] diagnostics using [`syn::Error::combine`].
#[derive(Default)]
pub(crate) struct ErrorAccumulator {
    err: Option<Error>,
}

impl ErrorAccumulator {
    pub(crate) fn push(&mut self, error: Error) {
        match &mut self.err {
            Some(existing) => existing.combine(error),
            None => self.err = Some(error),
        }
    }

    pub(crate) fn finish(self) -> Result<()> {
        match self.err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// Default path to the `axion` facade crate (`::axion`).
pub(crate) fn default_crate_path() -> Path {
    parse_quote!(::axion)
}

/// Parse an optional `crate = "path::to::axion"` attribute argument list.
pub(crate) fn parse_crate_arg(args: TokenStream) -> Result<Path> {
    if args.is_empty() {
        return Ok(default_crate_path());
    }
    let mut crate_path: Option<Path> = None;
    let parser = syn::meta::parser(|meta| {
        if meta.path.is_ident("crate") {
            if crate_path.is_some() {
                return Err(meta.error("duplicate `crate` attribute"));
            }
            let lit: LitStr = meta.value()?.parse()?;
            let parsed: Path = lit.parse()?;
            crate_path = Some(parsed);
            Ok(())
        } else {
            Err(meta.error("unsupported attribute argument; expected `crate = \"...\"`"))
        }
    });
    parser.parse2(args)?;
    Ok(crate_path.unwrap_or_else(default_crate_path))
}

/// Shared expansion for `#[axion_authorizer]` and `#[axion_context]`.
///
/// Transforms:
/// ```ignore
/// async fn check(state: Arc<Config>, parts: &Parts) -> Result<..., Response> { ... }
/// ```
/// into:
/// ```ignore
/// fn check(__axion_state_0: Arc<Config>) -> ::axion::__private::Authorizer { ... }
/// ```
pub(crate) fn expand_request_hook(
    args: TokenStream,
    item: TokenStream,
    hook_type_name: &str,
) -> Result<TokenStream> {
    let crate_path = parse_crate_arg(args)?;
    let func: ItemFn = syn::parse2(item)?;

    func.modifiers.require_empty()?;

    let mut errors = ErrorAccumulator::default();
    let sig = &func.sig;

    if sig.asyncness.is_none() {
        errors.push(Error::new_spanned(sig.fn_token, "expected an `async fn`"));
    }
    if let Some(constness) = &sig.constness {
        errors.push(Error::new_spanned(
            constness,
            "request hook cannot be `const`",
        ));
    }
    if !matches!(sig.safety, Safety::Default) {
        errors.push(Error::new_spanned(
            sig.fn_token,
            "request hook cannot be `unsafe` or explicitly `safe`",
        ));
    }
    if let Some(abi) = &sig.abi {
        errors.push(Error::new_spanned(
            abi,
            "request hook cannot specify an ABI",
        ));
    }
    if let Some(variadic) = &sig.variadic {
        errors.push(Error::new_spanned(
            variadic,
            "request hook cannot be variadic",
        ));
    }
    if sig.inputs.is_empty() {
        errors.push(Error::new_spanned(
            &sig.inputs,
            "expected at least one parameter (`parts: &Parts`)",
        ));
    }
    for param in &sig.generics.params {
        if let syn::GenericParam::Lifetime(lt) = param {
            errors.push(Error::new_spanned(
                lt,
                "elide the lifetime on `parts: &Parts` instead of declaring a lifetime parameter",
            ));
        }
    }

    let mut typed_inputs = Vec::with_capacity(sig.inputs.len());
    for input in &sig.inputs {
        match input {
            FnArg::Receiver(recv) => {
                errors.push(Error::new_spanned(
                    recv,
                    "request hook must be a free function without `self`",
                ));
            }
            FnArg::Typed(pat_ty) => typed_inputs.push(pat_ty.clone()),
        }
    }

    errors.finish()?;

    // Safe: `sig.inputs` was validated non-empty and all inputs are `FnArg::Typed`.
    let parts_param = typed_inputs
        .pop()
        .ok_or_else(|| Error::new(sig.inputs.span(), "expected `parts: &Parts` parameter"))?;
    let state_params = typed_inputs;

    let attrs = &func.attrs;
    let vis = &func.vis;
    let fn_ident = &sig.ident;
    let output = &sig.output;
    let block = &func.block;
    let (impl_generics, ty_generics, where_clause) = sig.generics.split_for_impl();
    let turbofish = ty_generics.as_turbofish();

    let hook_ident = Ident::new(hook_type_name, Span::call_site());
    let state_idents: Vec<Ident> = (0..state_params.len())
        .map(|i| format_ident!("__axion_state_{i}", span = Span::mixed_site()))
        .collect();
    let outer_params: Vec<TokenStream> = state_params
        .iter()
        .zip(&state_idents)
        .map(|(pat_ty, ident)| {
            let ty = &pat_ty.ty;
            quote! { #ident: #ty }
        })
        .collect();

    let inner_params: Vec<&syn::PatType> = state_params
        .iter()
        .chain(std::iter::once(&parts_param))
        .collect();

    let closure = if state_idents.is_empty() {
        quote! {
            #crate_path::__private::Arc::new(|__axion_parts: &#crate_path::__private::Parts| {
                #crate_path::__private::Box::pin(
                    __axion_impl #turbofish (__axion_parts)
                )
            })
        }
    } else {
        quote! {
            #crate_path::__private::Arc::new(move |__axion_parts: &#crate_path::__private::Parts| {
                #(
                    let #state_idents = #crate_path::__private::Clone::clone(&#state_idents);
                )*
                #crate_path::__private::Box::pin(
                    __axion_impl #turbofish (#(#state_idents,)* __axion_parts)
                )
            })
        }
    };

    Ok(quote! {
        #(#attrs)*
        #vis fn #fn_ident #impl_generics (#(#outer_params),*) -> #crate_path::__private::#hook_ident
        #where_clause
        {
            async fn __axion_impl #impl_generics (#(#inner_params),*) #output #where_clause #block
            #closure
        }
    })
}
