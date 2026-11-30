use crate::util::expand_request_hook;
use proc_macro2::TokenStream;
use syn::Result;

pub(crate) fn expand(args: TokenStream, item: TokenStream) -> Result<TokenStream> {
    expand_request_hook(args, item, "Authorizer")
}

#[cfg(test)]
mod tests {
    use super::expand;
    use quote::quote;

    #[test]
    fn expands_stateless_authorizer() {
        let out = expand(
            quote! {},
            quote! {
                pub async fn require_bearer(parts: &Parts) -> Result<(), Response> {
                    let _ = parts;
                    Ok(())
                }
            },
        )
        .expect("should expand");
        let parsed: syn::ItemFn = syn::parse2(out).expect("must be valid fn");
        assert_eq!(parsed.sig.ident, "require_bearer");
        assert!(parsed.sig.asyncness.is_none());
        assert!(parsed.sig.inputs.is_empty());
    }

    #[test]
    fn expands_stateful_authorizer_with_custom_crate() {
        let out = expand(
            quote! { crate = "my_axion" },
            quote! {
                async fn require_jwt(secret: Arc<String>, parts: &Parts) -> Result<(), Response> {
                    let _ = (secret, parts);
                    Ok(())
                }
            },
        )
        .expect("should expand");
        let text = out.to_string();
        assert!(text.contains("my_axion :: __private :: Authorizer"));
        assert!(text.contains("my_axion :: __private :: Clone :: clone"));
        let parsed: syn::ItemFn = syn::parse2(out).expect("must be valid fn");
        assert_eq!(parsed.sig.inputs.len(), 1);
    }

    #[test]
    fn rejects_non_async_fn() {
        let err = expand(
            quote! {},
            quote! {
                fn sync_check(parts: &Parts) -> Result<(), Response> {
                    let _ = parts;
                    Ok(())
                }
            },
        )
        .expect_err("sync fn must fail");
        assert!(err.to_string().contains("expected an `async fn`"));
    }

    #[test]
    fn rejects_missing_parts_param() {
        let err = expand(
            quote! {},
            quote! {
                async fn empty() -> Result<(), Response> {
                    Ok(())
                }
            },
        )
        .expect_err("empty params must fail");
        assert!(err.to_string().contains("at least one parameter"));
    }

    #[test]
    fn rejects_explicit_lifetime_param() {
        let err = expand(
            quote! {},
            quote! {
                async fn bad<'a>(parts: &'a Parts) -> Result<(), Response> {
                    let _ = parts;
                    Ok(())
                }
            },
        )
        .expect_err("explicit lifetime must fail");
        assert!(err.to_string().contains("elide the lifetime"));
    }
}
