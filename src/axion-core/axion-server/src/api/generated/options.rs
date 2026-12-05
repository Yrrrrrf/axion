//! Configuration, exposure policies, and builder helpers for [`super::GeneratedApi`].
use crate::api::docs::DocsConfig;
use axion_db::{
    contract::{Relationship, Resource, Routine},
    engine::ExecutionContext,
};
use axum::{
    http::{Method, request::Parts},
    response::Response,
};
use std::{collections::BTreeSet, future::Future, pin::Pin, sync::Arc};

pub type ResourcePredicate = Arc<dyn Fn(&Resource) -> bool + Send + Sync>;
pub type OperationPredicate = Arc<dyn Fn(&Resource, &str) -> bool + Send + Sync>;
pub type RoutinePredicate = Arc<dyn Fn(&Routine) -> bool + Send + Sync>;

/// Application exposure predicates applied before graph and route publication.
#[derive(Clone)]
pub struct ExposurePolicy {
    pub resource: ResourcePredicate,
    pub operation: OperationPredicate,
    pub routine: RoutinePredicate,
}

impl Default for ExposurePolicy {
    fn default() -> Self {
        Self {
            resource: Arc::new(|_| true),
            operation: Arc::new(|_, _| true),
            routine: Arc::new(|_| true),
        }
    }
}

/// An asynchronous request-parts authorization hook. The hook can return its own denial response.
pub type Authorizer = Arc<
    dyn for<'a> Fn(&'a Parts) -> Pin<Box<dyn Future<Output = Result<(), Response>> + Send + 'a>>
        + Send
        + Sync,
>;

/// An asynchronous request-parts extractor that builds an [`ExecutionContext`] (e.g. Postgres RLS
/// session variables or SurrealDB `$auth` tokens) for each HTTP request.
pub type ContextExtractor = Arc<
    dyn for<'a> Fn(
            &'a Parts,
        )
            -> Pin<Box<dyn Future<Output = Result<ExecutionContext, Response>> + Send + 'a>>
        + Send
        + Sync,
>;

/// OpenAPI contact metadata (populated from `Cargo.toml` by default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenApiContact {
    pub name: Option<String>,
    pub email: Option<String>,
    pub url: Option<String>,
}

/// OpenAPI license metadata (populated from `Cargo.toml` by default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenApiLicense {
    pub name: String,
    pub url: Option<String>,
}

/// OpenAPI 3.1 security scheme emitted into `components.securitySchemes` and top-level `security`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenApiSecurityScheme {
    /// HTTP Bearer authentication (`Authorization: Bearer <token>`).
    Bearer {
        name: String,
        bearer_format: Option<String>,
    },
    /// API key sent in an HTTP header (e.g. `x-api-key`).
    ApiKeyHeader { name: String, header: String },
}

fn default_contact() -> Option<OpenApiContact> {
    let raw = env!("CARGO_PKG_AUTHORS")
        .split(':')
        .next()
        .unwrap_or("")
        .trim();
    let url = option_env!("CARGO_PKG_HOMEPAGE")
        .filter(|s| !s.is_empty())
        .or_else(|| option_env!("CARGO_PKG_REPOSITORY").filter(|s| !s.is_empty()))
        .map(str::to_owned);
    let (name, email) = if let Some((n, rest)) = raw.split_once('<') {
        let n = n.trim();
        let e = rest.trim_end_matches('>').trim();
        (
            (!n.is_empty()).then(|| n.to_owned()),
            (!e.is_empty()).then(|| e.to_owned()),
        )
    } else {
        ((!raw.is_empty()).then(|| raw.to_owned()), None)
    };
    if name.is_none() && email.is_none() && url.is_none() {
        None
    } else {
        Some(OpenApiContact { name, email, url })
    }
}

fn default_license() -> Option<OpenApiLicense> {
    let name = option_env!("CARGO_PKG_LICENSE")
        .filter(|s| !s.is_empty())?
        .to_owned();
    let url = match name.as_str() {
        "MIT" => Some("https://choosealicense.com/licenses/mit/".into()),
        "Apache-2.0" => Some("https://www.apache.org/licenses/LICENSE-2.0".into()),
        _ => None,
    };
    Some(OpenApiLicense { name, url })
}

#[derive(Clone)]
pub struct GeneratedOptions {
    pub title: String,
    pub version: String,
    pub description: Option<String>,
    pub contact: Option<OpenApiContact>,
    pub license: Option<OpenApiLicense>,
    pub default_limit: u64,
    pub max_limit: u64,
    pub max_body_bytes: usize,
    pub exposure: ExposurePolicy,
    pub authorize: Option<Authorizer>,
    pub authorize_admin: Option<Authorizer>,
    pub context_extractor: Option<ContextExtractor>,
    pub relationships: Vec<Relationship>,
    /// The unmounted method/path pairs of host routes which must not be shadowed.
    pub reserved_routes: Vec<(Method, String)>,
    /// Modular documentation endpoints (`/openapi.json`, `/scalar`, `/docs`, `/redoc`).
    pub docs: DocsConfig,
    /// Mount `/dt/schemas`, `/dt/graph`, and `/dt/{schema}/{objects}`.
    pub enable_metadata: bool,
    /// Mount `/health/`, `/health/ping`, `/health/cache`, and `POST /health/clear-cache`.
    pub enable_health: bool,
    /// Mount `/$query`, `/$lookup` and `/$record` under every resource. The `/$prism/…`
    /// paths of earlier versions still answer, marked `Deprecation: true`.
    pub enable_query_routes: bool,
    /// Attach CORS headers to `GeneratedApi::router()`: for any origin, or only for
    /// [`cors_origins`](Self::cors_origins) when that is set.
    pub enable_cors: bool,
    /// Origins allowed by CORS, such as `https://app.example.com`: scheme, host and port, no
    /// path or trailing slash. Empty allows any origin.
    pub cors_origins: Vec<String>,
    /// Compress responses (br, zstd or gzip). Needs the `compression` feature.
    pub enable_compression: bool,
    /// Tag single records with `ETag` and honor `If-None-Match` and `If-Match`.
    pub enable_etag: bool,
    /// Serve Prometheus metrics at `/metrics`. Needs the `metrics` feature.
    pub enable_metrics: bool,
    /// List every column and route in the startup report, however many resources there are.
    pub full_report: bool,
    /// How long `/health/ready` and `/health/` reuse their last database check, in
    /// milliseconds. Frequent probes then answer at once and the database sees one check per
    /// interval; `0` checks on every request.
    pub ready_cache_ms: u64,
    /// Publish the routines a database extension owns (PostgreSQL's pgcrypto, pg_trgm, ...).
    pub include_extension_routines: bool,
    /// Publish routines marked restricted by the database (e.g. SurrealDB `PERMISSIONS NONE`).
    pub include_restricted_routines: bool,
    /// OpenAPI 3.1 `components.securitySchemes` entries (enables the Authorize UI in Scalar/Swagger).
    pub security_schemes: Vec<OpenApiSecurityScheme>,
}

impl Default for GeneratedOptions {
    fn default() -> Self {
        let description = env!("CARGO_PKG_DESCRIPTION");
        Self {
            title: "Axion".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            description: (!description.is_empty()).then(|| description.into()),
            contact: default_contact(),
            license: default_license(),
            default_limit: 100,
            max_limit: 1000,
            max_body_bytes: 2 * 1024 * 1024,
            exposure: ExposurePolicy::default(),
            authorize: None,
            authorize_admin: None,
            context_extractor: None,
            relationships: Vec::new(),
            reserved_routes: Vec::new(),
            docs: DocsConfig::all(),
            enable_metadata: true,
            enable_health: true,
            enable_query_routes: true,
            enable_cors: false,
            cors_origins: Vec::new(),
            enable_compression: false,
            enable_etag: false,
            enable_metrics: false,
            full_report: false,
            ready_cache_ms: 1000,
            include_extension_routines: false,
            include_restricted_routines: false,
            security_schemes: Vec::new(),
        }
    }
}

impl GeneratedOptions {
    /// Create default options populated from `Cargo.toml`.
    pub fn new() -> Self {
        Self::default()
    }
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.version = version.into();
        self
    }
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
    pub fn contact(mut self, contact: OpenApiContact) -> Self {
        self.contact = Some(contact);
        self
    }
    pub fn license(mut self, license: OpenApiLicense) -> Self {
        self.license = Some(license);
        self
    }
    pub fn limits(mut self, default_limit: u64, max_limit: u64) -> Self {
        self.default_limit = default_limit;
        self.max_limit = max_limit;
        self
    }
    pub fn docs(mut self, docs: DocsConfig) -> Self {
        self.docs = docs;
        self
    }
    pub fn without_docs(mut self) -> Self {
        self.docs = DocsConfig::none();
        self
    }
    pub fn scalar_only(mut self) -> Self {
        self.docs = DocsConfig::scalar_only();
        self
    }
    pub fn with_metadata(mut self, enabled: bool) -> Self {
        self.enable_metadata = enabled;
        self
    }
    pub fn with_health(mut self, enabled: bool) -> Self {
        self.enable_health = enabled;
        self
    }
    pub fn with_query_routes(mut self, enabled: bool) -> Self {
        self.enable_query_routes = enabled;
        self
    }
    pub fn with_compression(mut self, enabled: bool) -> Self {
        self.enable_compression = enabled;
        self
    }
    pub fn with_etag(mut self, enabled: bool) -> Self {
        self.enable_etag = enabled;
        self
    }
    pub fn with_metrics(mut self, enabled: bool) -> Self {
        self.enable_metrics = enabled;
        self
    }
    pub fn with_cors(mut self, enabled: bool) -> Self {
        self.enable_cors = enabled;
        self
    }
    /// Publish routines marked restricted by the database (e.g. SurrealDB `PERMISSIONS NONE`).
    pub fn with_restricted_routines(mut self, enabled: bool) -> Self {
        self.include_restricted_routines = enabled;
        self
    }
    /// Turn CORS on for these origins only (see [`cors_origins`](Self::cors_origins)).
    pub fn cors_origins(mut self, origins: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.cors_origins = origins.into_iter().map(Into::into).collect();
        self.enable_cors = true;
        self
    }
    pub fn exposure(mut self, exposure: ExposurePolicy) -> Self {
        self.exposure = exposure;
        self
    }
    /// Expose all resources as read-only: disables create, update and delete routes, and
    /// routines, since a routine may write.
    pub fn read_only(mut self) -> Self {
        self.exposure.routine = Arc::new(|_| false);
        let prev = self.exposure.operation.clone();
        self.exposure.operation = Arc::new(move |r, op| op == "read" && prev(r, op));
        self
    }
    /// Exclude resources by name (matches either `table` or `schema.table`).
    pub fn exclude_resources<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let blocked: BTreeSet<String> = names.into_iter().map(Into::into).collect();
        let prev = self.exposure.resource.clone();
        self.exposure.resource = Arc::new(move |r| {
            let qualified = format!("{}.{}", r.schema, r.name);
            !blocked.contains(&r.name) && !blocked.contains(&qualified) && prev(r)
        });
        self
    }
    /// Exclude entire schemas from resource and routine exposure.
    pub fn exclude_schemas<I, S>(mut self, schemas: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let blocked: BTreeSet<String> = schemas.into_iter().map(Into::into).collect();
        let prev_res = self.exposure.resource.clone();
        let blocked_res = blocked.clone();
        self.exposure.resource = Arc::new(move |r| !blocked_res.contains(&r.schema) && prev_res(r));
        let prev_rt = self.exposure.routine.clone();
        self.exposure.routine = Arc::new(move |r| !blocked.contains(&r.schema) && prev_rt(r));
        self
    }
    pub fn authorize(mut self, hook: Authorizer) -> Self {
        self.authorize = Some(hook);
        self
    }
    pub fn authorize_admin(mut self, hook: Authorizer) -> Self {
        self.authorize_admin = Some(hook);
        self
    }
    pub fn context_extractor(mut self, extractor: ContextExtractor) -> Self {
        self.context_extractor = Some(extractor);
        self
    }
    /// Advertise HTTP Bearer (`Authorization: Bearer <token>`) in OpenAPI `components.securitySchemes`.
    pub fn with_bearer_auth(mut self) -> Self {
        self.security_schemes.push(OpenApiSecurityScheme::Bearer {
            name: "bearerAuth".into(),
            bearer_format: Some("JWT".into()),
        });
        self
    }
    /// Advertise an API-key header (e.g. `"x-api-key"`) in OpenAPI `components.securitySchemes`.
    pub fn with_api_key_header(mut self, header: impl Into<String>) -> Self {
        self.security_schemes
            .push(OpenApiSecurityScheme::ApiKeyHeader {
                name: "apiKeyAuth".into(),
                header: header.into(),
            });
        self
    }
    /// Register a custom [`OpenApiSecurityScheme`] in OpenAPI `components.securitySchemes`.
    pub fn with_security_scheme(mut self, scheme: OpenApiSecurityScheme) -> Self {
        self.security_schemes.push(scheme);
        self
    }
}
