use crate::util::{ErrorAccumulator, default_crate_path};
use proc_macro2::{Span, TokenStream};
use quote::{quote, quote_spanned};
use syn::{Data, DeriveInput, Error, Fields, Ident, LitStr, Path, Result, spanned::Spanned};

struct StructConfig {
    schema: String,
    table: String,
    crate_path: Path,
}

struct PkField {
    ident: Ident,
    column: String,
    span: Span,
}

pub(crate) fn expand(input: TokenStream) -> Result<TokenStream> {
    let input: DeriveInput = syn::parse2(input)?;
    let mut errors = ErrorAccumulator::default();

    let named_fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(fields) => Some(&fields.named),
            Fields::Unnamed(_) | Fields::Unit => {
                errors.push(Error::new_spanned(
                    &input.ident,
                    "`AxionResource` requires a struct with named fields",
                ));
                None
            }
        },
        Data::Enum(data) => {
            errors.push(Error::new_spanned(
                data.enum_token,
                "`AxionResource` can only be derived for structs with named fields",
            ));
            None
        }
        Data::Union(data) => {
            errors.push(Error::new_spanned(
                data.union_token,
                "`AxionResource` cannot be derived for unions",
            ));
            None
        }
    };

    let mut schema: Option<String> = None;
    let mut table: Option<String> = None;
    let mut crate_path: Option<Path> = None;

    for attr in &input.attrs {
        if !attr.path().is_ident("axion") {
            continue;
        }
        if let Err(err) = attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("schema") {
                if schema.is_some() {
                    return Err(meta.error("duplicate `schema` attribute"));
                }
                let lit: LitStr = meta.value()?.parse()?;
                schema = Some(lit.value());
                Ok(())
            } else if meta.path.is_ident("table") {
                if table.is_some() {
                    return Err(meta.error("duplicate `table` attribute"));
                }
                let lit: LitStr = meta.value()?.parse()?;
                table = Some(lit.value());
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
                    "unknown `#[axion(...)]` struct attribute; expected `schema`, `table`, or `crate`",
                ))
            }
        }) {
            errors.push(err);
        }
    }

    if table.is_none() && named_fields.is_some() {
        errors.push(Error::new_spanned(
            &input.ident,
            "missing required `#[axion(table = \"...\")]` attribute",
        ));
    }

    let mut pk_fields = Vec::new();
    let mut readonly_cols = Vec::new();
    let mut all_cols = Vec::new();

    if let Some(fields) = named_fields {
        for field in fields {
            if let Err(err) = field.modifiers.require_empty() {
                errors.push(err);
            }
            let Some(field_ident) = field.ident.as_ref() else {
                continue;
            };
            let mut is_pk = false;
            let mut is_readonly = false;
            let mut rename: Option<String> = None;

            for attr in &field.attrs {
                if !attr.path().is_ident("axion") {
                    continue;
                }
                if let Err(err) = attr.parse_nested_meta(|meta| {
                    if meta.path.is_ident("pk") {
                        if is_pk {
                            return Err(meta.error("duplicate `pk` attribute"));
                        }
                        if meta.input.peek(syn::Token![=]) {
                            return Err(meta.error("`pk` does not take a value"));
                        }
                        is_pk = true;
                        Ok(())
                    } else if meta.path.is_ident("readonly") {
                        if is_readonly {
                            return Err(meta.error("duplicate `readonly` attribute"));
                        }
                        if meta.input.peek(syn::Token![=]) {
                            return Err(meta.error("`readonly` does not take a value"));
                        }
                        is_readonly = true;
                        Ok(())
                    } else if meta.path.is_ident("rename") {
                        if rename.is_some() {
                            return Err(meta.error("duplicate `rename` attribute"));
                        }
                        let lit: LitStr = meta.value()?.parse()?;
                        rename = Some(lit.value());
                        Ok(())
                    } else {
                        Err(meta.error(
                            "unknown `#[axion(...)]` field attribute; expected `pk`, `readonly`, or `rename`",
                        ))
                    }
                }) {
                    errors.push(err);
                }
            }

            let column = rename.unwrap_or_else(|| {
                let raw = field_ident.to_string();
                raw.strip_prefix("r#").unwrap_or(&raw).to_owned()
            });

            if is_pk {
                pk_fields.push(PkField {
                    ident: field_ident.clone(),
                    column: column.clone(),
                    span: field.ty.span(),
                });
            }
            if is_readonly {
                readonly_cols.push(column.clone());
            }
            all_cols.push(column);
        }

        if pk_fields.is_empty() {
            errors.push(Error::new_spanned(
                &input.ident,
                "`AxionResource` requires at least one field marked `#[axion(pk)]`",
            ));
        }
    }

    errors.finish()?;

    let config = StructConfig {
        schema: schema.unwrap_or_else(|| "public".to_owned()),
        table: table.unwrap_or_default(),
        crate_path: crate_path.unwrap_or_else(default_crate_path),
    };

    let name = &input.ident;
    let crate_path = &config.crate_path;
    let schema_lit = &config.schema;
    let table_lit = &config.table;

    let mut generics = input.generics.clone();
    {
        let where_clause = generics.make_where_clause();
        where_clause
            .predicates
            .push(syn::parse_quote!(Self: #crate_path::__private::Serialize + #crate_path::__private::DeserializeOwned));
    }
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

    let pk_cols: Vec<&str> = pk_fields.iter().map(|f| f.column.as_str()).collect();
    let pk_pairs: Vec<TokenStream> = pk_fields
        .iter()
        .map(|f| {
            let ident = &f.ident;
            let col = &f.column;
            quote_spanned! {f.span=>
                (
                    ::std::string::String::from(#col),
                    #crate_path::__private::serde_json::to_value(&self.#ident)
                        .map_err(#crate_path::__private::EngineError::backend)?,
                )
            }
        })
        .collect();

    Ok(quote! {
        impl #impl_generics #crate_path::__private::AxionResource for #name #ty_generics
        #where_clause
        {
            const SCHEMA: &'static str = #schema_lit;
            const TABLE: &'static str = #table_lit;
            const PRIMARY_KEY: &'static [&'static str] = &[#(#pk_cols),*];
            const READONLY_FIELDS: &'static [&'static str] = &[#(#readonly_cols),*];
            const COLUMNS: &'static [&'static str] = &[#(#all_cols),*];

            fn record_ref(
                &self,
            ) -> ::core::result::Result<
                #crate_path::__private::RecordRef,
                #crate_path::__private::EngineError,
            > {
                let values = ::std::vec![#(#pk_pairs),*];
                #crate_path::__private::RecordRef::from_values(
                    <Self as #crate_path::__private::AxionResource>::resource_id(),
                    values,
                )
                .map_err(|e| #crate_path::__private::EngineError::Invalid(e.to_string()))
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::expand;
    use quote::quote;

    #[test]
    fn expands_struct_with_composite_pk_rename_and_readonly() {
        let out = expand(quote! {
            #[axion(schema = "main", table = "memberships", crate = "my_axion")]
            struct Membership {
                #[axion(pk)]
                org_id: i64,
                #[axion(pk, rename = "user_id")]
                uid: i64,
                #[axion(readonly)]
                created_at: String,
            }
        })
        .expect("should expand");
        let text = out.to_string();
        assert!(text.contains("my_axion :: __private :: AxionResource"));
        assert!(text.contains("\"main\""));
        assert!(text.contains("\"memberships\""));
        assert!(text.contains("\"org_id\" , \"user_id\""));
        assert!(text.contains("\"created_at\""));
        let _: syn::ItemImpl = syn::parse2(out).expect("must be valid impl");
    }

    #[test]
    fn rejects_union() {
        let err = expand(quote! {
            #[axion(table = "bad")]
            union Bad {
                a: i32,
                b: u32,
            }
        })
        .expect_err("union must fail");
        assert!(err.to_string().contains("cannot be derived for unions"));
    }

    #[test]
    fn accumulates_unknown_attr_and_missing_pk() {
        let err = expand(quote! {
            #[axion(table = "users", bogus = "x")]
            struct User {
                id: i64,
            }
        })
        .expect_err("should fail");
        let msgs: Vec<String> = err.into_iter().map(|e| e.to_string()).collect();
        assert!(msgs.iter().any(|m| m.contains("unknown `#[axion(...)]`")));
        assert!(
            msgs.iter()
                .any(|m| m.contains("at least one field marked `#[axion(pk)]`"))
        );
    }
}
