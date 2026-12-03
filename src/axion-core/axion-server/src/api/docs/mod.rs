//! Modular API documentation providers (OpenAPI 3.1, Scalar, Swagger UI, ReDoc).

pub(crate) mod openapi;
pub(crate) mod redoc;
pub(crate) mod scalar;
pub(crate) mod studio;
pub(crate) mod swagger;

/// Controls which documentation endpoints are mounted by [`crate::api::GeneratedApi`].
///
/// By default all documentation endpoints are enabled. Use [`DocsConfig::none()`],
/// [`DocsConfig::scalar_only()`], or the `.with_*` builders to mount only what you need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "settings",
    derive(serde::Serialize, serde::Deserialize, schemars::JsonSchema),
    serde(default, deny_unknown_fields)
)]
pub struct DocsConfig {
    /// Serve `/openapi.json`. Automatically enabled if any UI (`scalar`, `swagger`, `redoc`) is enabled.
    pub openapi: bool,
    /// Serve Scalar UI at `/scalar`.
    pub scalar: bool,
    /// Serve Swagger UI at `/docs` (and `/docs/oauth2-redirect`).
    pub swagger: bool,
    /// Serve ReDoc UI at `/redoc`.
    pub redoc: bool,
    /// Serve the schema explorer and query playground at `/studio`. It reads `/dt/graph`, so it
    /// is only mounted while metadata is enabled.
    pub studio: bool,
}

impl Default for DocsConfig {
    fn default() -> Self {
        Self::all()
    }
}

impl DocsConfig {
    /// Enable OpenAPI, Scalar, Swagger UI, and ReDoc.
    pub const fn all() -> Self {
        Self {
            openapi: true,
            scalar: true,
            swagger: true,
            redoc: true,
            studio: true,
        }
    }

    /// Disable all documentation endpoints.
    pub const fn none() -> Self {
        Self {
            openapi: false,
            scalar: false,
            swagger: false,
            redoc: false,
            studio: false,
        }
    }

    /// Serve only `/openapi.json` and Scalar at `/scalar`.
    pub const fn scalar_only() -> Self {
        Self {
            openapi: true,
            scalar: true,
            swagger: false,
            redoc: false,
            studio: false,
        }
    }

    /// Serve only `/openapi.json` and Swagger UI at `/docs`.
    pub const fn swagger_only() -> Self {
        Self {
            openapi: true,
            scalar: false,
            swagger: true,
            redoc: false,
            studio: false,
        }
    }

    pub const fn with_openapi(mut self, enabled: bool) -> Self {
        self.openapi = enabled;
        self
    }

    pub const fn with_scalar(mut self, enabled: bool) -> Self {
        self.scalar = enabled;
        self
    }

    pub const fn with_swagger(mut self, enabled: bool) -> Self {
        self.swagger = enabled;
        self
    }

    pub const fn with_redoc(mut self, enabled: bool) -> Self {
        self.redoc = enabled;
        self
    }

    pub const fn with_studio(mut self, enabled: bool) -> Self {
        self.studio = enabled;
        self
    }

    /// Returns `true` if `/openapi.json` should be generated and mounted.
    pub const fn needs_openapi(&self) -> bool {
        self.openapi || self.scalar || self.swagger || self.redoc
    }
}

pub(crate) fn escape_title(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
