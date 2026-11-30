//! Driver-agnostic Axum HTTP runtime, radix router, and modular OpenAPI/Scalar/Swagger/ReDoc docs.

pub mod api;

pub use api::{
    Authorizer, ContextExtractor, DocsConfig, ExposurePolicy, GeneratedApi, GeneratedOptions,
    OpenApiContact, OpenApiLicense, OpenApiSecurityScheme,
};
