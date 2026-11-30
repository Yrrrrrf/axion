use crate::util::expand_request_hook;
use proc_macro2::TokenStream;
use syn::Result;

pub(crate) fn expand(args: TokenStream, item: TokenStream) -> Result<TokenStream> {
    expand_request_hook(args, item, "ContextExtractor")
}

#[cfg(test)]
mod tests {
    use super::expand;
    use quote::quote;

    #[test]
    fn expands_stateless_context_extractor() {
        let out = expand(
            quote! {},
            quote! {
                pub async fn tenant_ctx(parts: &Parts) -> Result<ExecutionContext, Response> {
                    let _ = parts;
                    Ok(ExecutionContext::new())
                }
            },
        )
        .expect("should expand");
        let text = out.to_string();
        assert!(text.contains(":: axion :: __private :: ContextExtractor"));
        let parsed: syn::ItemFn = syn::parse2(out).expect("must be valid fn");
        assert_eq!(parsed.sig.ident, "tenant_ctx");
        assert!(parsed.sig.inputs.is_empty());
    }

    #[test]
    fn expands_stateful_context_extractor() {
        let out = expand(
            quote! {},
            quote! {
                async fn tenant_ctx(header: String, parts: &Parts) -> Result<ExecutionContext, Response> {
                    let _ = (header, parts);
                    Ok(ExecutionContext::new())
                }
            },
        )
        .expect("should expand");
        let parsed: syn::ItemFn = syn::parse2(out).expect("must be valid fn");
        assert_eq!(parsed.sig.inputs.len(), 1);
    }

    #[test]
    fn rejects_non_async_context_fn() {
        let err = expand(
            quote! {},
            quote! {
                fn bad_ctx(parts: &Parts) -> Result<ExecutionContext, Response> {
                    let _ = parts;
                    Ok(ExecutionContext::new())
                }
            },
        )
        .expect_err("sync fn must fail");
        assert!(err.to_string().contains("expected an `async fn`"));
    }
}
