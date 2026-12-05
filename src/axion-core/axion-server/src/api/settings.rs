//! The plain-data subset of [`GeneratedOptions`], declared once.
//!
//! `axion serve` reads it from the `[api]` section of its config file, and the option types of
//! other languages are generated from its JSON Schema. A setting that is absent changes nothing,
//! so defaults are written only in [`GeneratedOptions::default`].

use super::{DocsConfig, GeneratedOptions};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Declare the settings once.
///
/// - `mapped`: copied into the named [`GeneratedOptions`] field.
/// - `custom`: handled by a function `fn(GeneratedOptions, &T) -> GeneratedOptions`.
/// - `rust_only`: fields deliberately left out.
///
/// Every `GeneratedOptions` field must appear under `mapped` or `rust_only`, or this fails to
/// compile.
macro_rules! settings {
    (
        mapped { $($(#[$meta:meta])* $name:ident: $ty:ty => $field:ident,)* }
        custom { $($(#[$custom_meta:meta])* $custom:ident: $custom_ty:ty => $apply:path,)* }
        rust_only { $($skipped:ident,)* }
    ) => {
        /// Server settings that can be written in a config file or sent from another language.
        #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
        #[serde(default, deny_unknown_fields)]
        pub struct ServerSettings {
            $(
                $(#[$meta])*
                #[serde(skip_serializing_if = "Option::is_none")]
                pub $name: Option<$ty>,
            )*
            $(
                $(#[$custom_meta])*
                #[serde(skip_serializing_if = "Option::is_none")]
                pub $custom: Option<$custom_ty>,
            )*
        }

        impl ServerSettings {
            /// Change only what these settings mention.
            pub fn apply(&self, mut options: GeneratedOptions) -> GeneratedOptions {
                $(
                    if let Some(value) = self.$name.clone() {
                        options.$field = value.into();
                    }
                )*
                $(
                    if let Some(value) = &self.$custom {
                        options = $apply(options, value);
                    }
                )*
                options
            }
        }

        const _: fn(GeneratedOptions) = |options| {
            let GeneratedOptions { $($field: _,)* $($skipped: _,)* } = options;
        };
    };
}

settings! {
    mapped {
        /// Title shown in the OpenAPI document and the docs pages.
        title: String => title,
        /// API version shown in the OpenAPI document.
        version: String => version,
        /// Description shown in the OpenAPI document.
        description: String => description,
        /// Page size when a request does not ask for one.
        default_limit: u64 => default_limit,
        /// Largest page a request may ask for.
        max_limit: u64 => max_limit,
        /// Largest accepted request body, in bytes.
        max_body_bytes: usize => max_body_bytes,
        /// Which documentation endpoints are served.
        docs: DocsConfig => docs,
        /// Serve the schema metadata under `/dt`.
        metadata: bool => enable_metadata,
        /// Serve the endpoints under `/health`.
        health: bool => enable_health,
        /// Serve the `$query`, `$lookup` and `$record` routes.
        query_routes: bool => enable_query_routes,
        /// Send CORS headers: for any origin, or only for `cors_origins` when set.
        cors: bool => enable_cors,
        /// Compress responses.
        compression: bool => enable_compression,
        /// Tag single records with `ETag` and honor conditional requests.
        etag: bool => enable_etag,
        /// Serve Prometheus metrics at `/metrics`.
        metrics: bool => enable_metrics,
        /// List every column and route in the startup report, however many resources there are.
        full_report: bool => full_report,
        /// How long readiness reuses its last database check, in milliseconds; 0 checks on
        /// every request.
        ready_cache_ms: u64 => ready_cache_ms,
        /// Publish the routines a database extension owns (PostgreSQL's pgcrypto, pg_trgm, ...).
        extension_routines: bool => include_extension_routines,
        /// Publish routines marked restricted by the database (e.g. SurrealDB `PERMISSIONS NONE`).
        restricted_routines: bool => include_restricted_routines,
    }
    custom {
        /// Origins CORS allows, such as `https://app.example.com` (scheme, host and port; no path
        /// or trailing slash). Listing any turns CORS on; empty or absent allows any origin.
        cors_origins: Vec<String> => apply_cors_origins,
        /// Disable every write, including routines.
        read_only: bool => apply_read_only,
        /// Schemas to leave unpublished.
        exclude_schemas: Vec<String> => apply_exclude_schemas,
        /// Resources to leave unpublished, as `name` or `schema.name`.
        exclude_resources: Vec<String> => apply_exclude_resources,
    }
    rust_only {
        cors_origins,
        exposure,
        authorize,
        authorize_admin,
        context_extractor,
        reserved_routes,
        relationships,
        contact,
        license,
        security_schemes,
    }
}

fn apply_read_only(options: GeneratedOptions, read_only: &bool) -> GeneratedOptions {
    if *read_only {
        options.read_only()
    } else {
        options
    }
}

fn apply_cors_origins(options: GeneratedOptions, origins: &[String]) -> GeneratedOptions {
    if origins.is_empty() {
        options
    } else {
        options.cors_origins(origins.iter().cloned())
    }
}

fn apply_exclude_schemas(options: GeneratedOptions, schemas: &[String]) -> GeneratedOptions {
    options.exclude_schemas(schemas.iter().cloned())
}

fn apply_exclude_resources(options: GeneratedOptions, names: &[String]) -> GeneratedOptions {
    options.exclude_resources(names.iter().cloned())
}

impl ServerSettings {
    /// JSON Schema of these settings: the contract other languages are generated from.
    pub fn json_schema() -> serde_json::Value {
        schemars::schema_for!(ServerSettings).to_value()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: serde_json::Value) -> ServerSettings {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn absent_settings_keep_the_defaults() {
        let defaults = GeneratedOptions::default();
        let options = parse(json!({})).apply(GeneratedOptions::default());
        assert_eq!(options.title, defaults.title);
        assert_eq!(options.docs, defaults.docs);
        assert_eq!(options.enable_health, defaults.enable_health);
        assert_eq!(options.max_limit, defaults.max_limit);
        assert_eq!(options.description, defaults.description);
    }

    #[test]
    fn every_mapped_setting_reaches_its_option() {
        let options = parse(json!({
            "title": "T", "version": "9", "description": "D",
            "default_limit": 5, "max_limit": 7, "max_body_bytes": 11,
            "docs": {"openapi": true, "swagger": false},
            "metadata": false, "health": false, "query_routes": false,
            "cors": true, "compression": true, "etag": true, "metrics": true, "full_report": true,
            "extension_routines": true, "restricted_routines": true
        }))
        .apply(GeneratedOptions::default());
        assert_eq!(options.title, "T");
        assert_eq!(options.version, "9");
        assert_eq!(options.description.as_deref(), Some("D"));
        assert_eq!(
            (
                options.default_limit,
                options.max_limit,
                options.max_body_bytes
            ),
            (5, 7, 11)
        );
        assert!(!options.docs.swagger && options.docs.scalar);
        assert!(!options.enable_metadata && !options.enable_health);
        assert!(!options.enable_query_routes);
        assert!(options.enable_cors && options.enable_compression);
        assert!(options.enable_etag && options.enable_metrics && options.full_report);
        assert!(options.include_extension_routines && options.include_restricted_routines);
    }

    #[test]
    fn unknown_settings_are_rejected() {
        assert!(serde_json::from_value::<ServerSettings>(json!({"titel": "x"})).is_err());
    }

    #[test]
    fn schema_describes_every_setting() {
        let schema = ServerSettings::json_schema();
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties.len(), 22);
        assert!(properties.values().all(|p| p["description"].is_string()));
    }
}
