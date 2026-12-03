use crate::util::{ErrorAccumulator, default_crate_path};
use proc_macro2::TokenStream;
use quote::{format_ident, quote};
use syn::{
    Error, FnArg, Ident, ItemFn, LitStr, Pat, Path, Result, ReturnType, Safety, parse::Parser,
    spanned::Spanned,
};

struct RoutineConfig {
    schema: String,
    name: Option<String>,
    crate_path: Path,
}

fn parse_routine_args(args: TokenStream) -> Result<RoutineConfig> {
    let mut schema: Option<String> = None;
    let mut name: Option<String> = None;
    let mut crate_path: Option<Path> = None;

    if !args.is_empty() {
        let parser = syn::meta::parser(|meta| {
            if meta.path.is_ident("schema") {
                if schema.is_some() {
                    return Err(meta.error("duplicate `schema` attribute"));
                }
                let lit: LitStr = meta.value()?.parse()?;
                schema = Some(lit.value());
                Ok(())
            } else if meta.path.is_ident("name") {
                if name.is_some() {
                    return Err(meta.error("duplicate `name` attribute"));
                }
                let lit: LitStr = meta.value()?.parse()?;
                name = Some(lit.value());
                Ok(())
            } else if meta.path.is_ident("crate") {
                if crate_path.is_some() {
                    return Err(meta.error("duplicate `crate` attribute"));
                }
                let lit: LitStr = meta.value()?.parse()?;
                crate_path = Some(lit.parse()?);
                Ok(())
            } else {
                Err(meta.error(
                    "unsupported `#[axion_routine(...)]` argument; expected `schema`, `name`, or `crate`",
                ))
            }
        });
        parser.parse2(args)?;
    }

    Ok(RoutineConfig {
        schema: schema.unwrap_or_else(|| "public".to_owned()),
        name,
        crate_path: crate_path.unwrap_or_else(default_crate_path),
    })
}

/// Expand `#[axion_routine(schema = "...", name = "...")]` on an `async fn` stub into
/// two typed async functions:
/// - `<vis> async fn <fn_name>(engine: &Engine, <params...>) -> Result<Ret, EngineError>`
/// - `<vis> async fn <fn_name>_with_context(engine: &Engine, ctx: &ExecutionContext, <params...>) -> Result<Ret, EngineError>`
pub(crate) fn expand(args: TokenStream, item: TokenStream) -> Result<TokenStream> {
    let config = parse_routine_args(args)?;
    let func: ItemFn = syn::parse2(item)?;
    func.modifiers.require_empty()?;

    let mut errors = ErrorAccumulator::default();
    let sig = &func.sig;

    if sig.asyncness.is_none() {
        errors.push(Error::new_spanned(
            sig.fn_token,
            "`#[axion_routine]` requires an `async fn`",
        ));
    }
    if let Some(constness) = &sig.constness {
        errors.push(Error::new_spanned(
            constness,
            "routine wrapper cannot be `const`",
        ));
    }
    if !matches!(sig.safety, Safety::Default) {
        errors.push(Error::new_spanned(
            sig.fn_token,
            "routine wrapper cannot be `unsafe` or explicitly `safe`",
        ));
    }
    if let Some(abi) = &sig.abi {
        errors.push(Error::new_spanned(
            abi,
            "routine wrapper cannot specify an ABI",
        ));
    }
    if let Some(variadic) = &sig.variadic {
        errors.push(Error::new_spanned(
            variadic,
            "routine wrapper cannot be variadic",
        ));
    }
    if !func.block.stmts.is_empty() {
        errors.push(Error::new_spanned(
            &func.block,
            "`#[axion_routine]` expects an empty body `{}` (the call is generated automatically)",
        ));
    }

    let mut param_idents: Vec<Ident> = Vec::new();
    let mut param_names: Vec<String> = Vec::new();
    let mut param_decls: Vec<TokenStream> = Vec::new();

    for input in &sig.inputs {
        match input {
            FnArg::Receiver(recv) => {
                errors.push(Error::new_spanned(
                    recv,
                    "`#[axion_routine]` cannot take a `self` receiver",
                ));
            }
            FnArg::Typed(pat_ty) => match pat_ty.pat.as_ref() {
                Pat::Ident(pat_ident) => {
                    let ident = pat_ident.ident.clone();
                    let raw = ident.to_string();
                    let sql_name = raw.strip_prefix("r#").unwrap_or(&raw).to_owned();
                    let ty = &pat_ty.ty;
                    param_idents.push(ident.clone());
                    param_names.push(sql_name);
                    param_decls.push(quote!(#ident: #ty));
                }
                other => {
                    errors.push(Error::new(
                        other.span(),
                        "`#[axion_routine]` parameters must be simple identifiers",
                    ));
                }
            },
        }
    }

    errors.finish()?;

    let vis = &func.vis;
    let attrs = &func.attrs;
    let fn_ident = &sig.ident;
    let fn_with_ctx_ident = format_ident!("{}_with_context", fn_ident);
    let generics = &sig.generics;
    let where_clause = &sig.generics.where_clause;
    let crate_path = &config.crate_path;
    let schema_lit = &config.schema;
    let routine_name = config.name.unwrap_or_else(|| {
        let raw = fn_ident.to_string();
        raw.strip_prefix("r#").unwrap_or(&raw).to_owned()
    });
    let ret_ty: TokenStream = match &sig.output {
        ReturnType::Default => quote!(()),
        ReturnType::Type(_, ty) => quote!(#ty),
    };

    let map_inserts: Vec<TokenStream> = param_idents
        .iter()
        .zip(&param_names)
        .map(|(ident, sql_name)| {
            quote! {
                __axion_args.insert(
                    ::std::string::String::from(#sql_name),
                    #crate_path::__private::serde_json::to_value(#ident)
                        .map_err(#crate_path::__private::EngineError::backend)?,
                );
            }
        })
        .collect();

    Ok(quote! {
        #(#attrs)*
        #vis async fn #fn_ident #generics (
            __axion_engine: &#crate_path::__private::Engine,
            #(#param_decls),*
        ) -> ::core::result::Result<#ret_ty, #crate_path::__private::EngineError>
        #where_clause
        {
            #fn_with_ctx_ident(
                __axion_engine,
                &#crate_path::__private::ExecutionContext::default(),
                #(#param_idents),*
            )
            .await
        }

        #(#attrs)*
        #vis async fn #fn_with_ctx_ident #generics (
            __axion_engine: &#crate_path::__private::Engine,
            __axion_ctx: &#crate_path::__private::ExecutionContext,
            #(#param_decls),*
        ) -> ::core::result::Result<#ret_ty, #crate_path::__private::EngineError>
        #where_clause
        {
            let mut __axion_args = #crate_path::__private::serde_json::Map::new();
            #(#map_inserts)*
            __axion_engine
                .invoke_named_typed(
                    #schema_lit,
                    #routine_name,
                    #crate_path::__private::serde_json::Value::Object(__axion_args),
                    __axion_ctx,
                )
                .await
        }
    })
}

#[cfg(test)]
mod tests {
    use super::expand;
    use quote::quote;

    #[test]
    fn expands_typed_routine_and_context_companion() {
        let out = expand(
            quote!(
                schema = "academic",
                name = "calculate_program_credits",
                crate = "my_axion"
            ),
            quote! {
                pub async fn calc_credits(program_id: String) -> i64 {}
            },
        )
        .expect("should expand");
        let text = out.to_string();
        assert!(text.contains("pub async fn calc_credits"));
        assert!(text.contains("pub async fn calc_credits_with_context"));
        assert!(text.contains("invoke_named_typed"));
        assert!(text.contains("\"academic\""));
        assert!(text.contains("\"calculate_program_credits\""));
        assert!(text.contains("\"program_id\""));
        let _: syn::File = syn::parse2(out).expect("must be valid Rust items");
    }

    #[test]
    fn rejects_non_empty_body_and_non_async() {
        let err = expand(
            quote!(schema = "public"),
            quote! {
                fn bad(x: i32) -> i32 { x }
            },
        )
        .expect_err("should fail");
        let msgs: Vec<String> = err.into_iter().map(|e| e.to_string()).collect();
        assert!(msgs.iter().any(|m| m.contains("requires an `async fn`")));
        assert!(msgs.iter().any(|m| m.contains("empty body")));
    }
}
