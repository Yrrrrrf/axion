//! Runtime HTTP bindings. A request sees one atomic graph and route generation.
mod cursor;
mod dispatch;
mod etag;
#[cfg(feature = "metrics")]
mod metrics;
mod options;
#[cfg(feature = "display")]
mod report;
mod router;
mod transport;

pub use options::{
    Authorizer, ContextExtractor, ExposurePolicy, GeneratedOptions, OpenApiContact, OpenApiLicense,
    OpenApiSecurityScheme, OperationPredicate, ResourcePredicate, RoutinePredicate,
};
pub(crate) use router::{Action, Route, key_path_name, scalar_key};

use crate::api::docs;
use arc_swap::ArcSwap;
use axion_db::{
    contract::ResourceId,
    engine::{Engine, EngineError},
};
use axum::Router;
use bytes::Bytes;
use router::{META_LABELS, RouteTable, compile_routes, metadata};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Instant,
};
use tokio::{net::TcpListener, sync::Mutex};
use tower_http::{
    cors::{AllowOrigin, CorsLayer},
    trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer},
};
use tracing::Level;

#[derive(Clone)]
pub struct GeneratedApi {
    state: Arc<Published>,
}

struct Published {
    current: ArcSwap<Generation>,
    refresh: Mutex<()>,
    /// The last readiness check and when it ran; the lock also lets one probe check at a time.
    readiness: Mutex<Option<(Instant, bool)>>,
    started: Instant,
    #[cfg(feature = "metrics")]
    metrics: metrics::Registry,
    options: GeneratedOptions,
}

struct Generation {
    engine: Engine,
    routes: Vec<Route>,
    router: RouteTable,
    /// Parallel to `routes`.
    #[cfg(feature = "metrics")]
    route_stats: Vec<Arc<metrics::RouteStats>>,
    resource_index: HashMap<ResourceId, usize>,
    openapi_bytes: Bytes,
    graph_bytes: Bytes,
    schemas_bytes: Bytes,
    metadata_bytes: HashMap<(String, &'static str), Bytes>,
    revision: String,
}

/// `origin` as an `Origin` header value, if it is one: `http` or `https`, a host, maybe a
/// port, and nothing after. Browsers compare origins as exact strings, so a trailing slash or a
/// path would never match.
fn cors_origin(origin: &str) -> Option<axum::http::HeaderValue> {
    let host = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))?;
    let valid = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
    valid
        .then(|| axum::http::HeaderValue::from_str(origin).ok())
        .flatten()
}

impl GeneratedApi {
    pub fn new(engine: Engine) -> Result<Self, EngineError> {
        Self::with_options(engine, GeneratedOptions::default())
    }

    pub fn with_options(engine: Engine, options: GeneratedOptions) -> Result<Self, EngineError> {
        if options.default_limit == 0
            || options.default_limit > options.max_limit
            || options.max_body_bytes == 0
        {
            return Err(EngineError::Invalid(
                "Invalid pagination or request body limits".into(),
            ));
        }
        if let Some(origin) = options
            .cors_origins
            .iter()
            .find(|origin| cors_origin(origin).is_none())
        {
            return Err(EngineError::Invalid(format!(
                "Invalid CORS origin `{origin}`: write scheme, host and port, like https://app.example.com"
            )));
        }
        if cfg!(not(feature = "compression")) && options.enable_compression
            || cfg!(not(feature = "metrics")) && options.enable_metrics
        {
            return Err(EngineError::Unsupported(
                "Compression and metrics need their axion-server cargo features".into(),
            ));
        }
        #[cfg(feature = "metrics")]
        let registry = metrics::Registry::default();
        let generation = Generation::build(
            engine,
            &options,
            #[cfg(feature = "metrics")]
            &registry,
        )?;
        Ok(Self {
            state: Arc::new(Published {
                current: ArcSwap::from_pointee(generation),
                refresh: Mutex::new(()),
                readiness: Mutex::new(None),
                started: Instant::now(),
                #[cfg(feature = "metrics")]
                metrics: registry,
                options,
            }),
        })
    }

    /// Connect using any pluggable [`axion_db::driver::Driver`], discover schemas, and build the API.
    pub async fn connect_driver<D: axion_db::driver::Driver>(
        driver: &D,
        url: &str,
        schemas: Vec<String>,
        options: GeneratedOptions,
    ) -> Result<Self, EngineError> {
        let adapter = driver.connect(url).await?;
        let engine = Engine::discover(adapter, schemas, "default").await?;
        Self::with_options(engine, options)
    }

    /// Mount at the root or nest under a prefix with Axum.
    pub fn router(&self) -> Router {
        let router = Router::new()
            .fallback(dispatch::dispatch)
            .with_state(self.state.clone());
        #[cfg(feature = "compression")]
        let router = if self.state.options.enable_compression {
            use tower_http::compression::{
                CompressionLayer, DefaultPredicate, Predicate, predicate::SizeAbove,
            };
            // Small bodies grow or barely shrink; they are not worth the CPU.
            let predicate = DefaultPredicate::new().and(SizeAbove::new(1024));
            router.layer(CompressionLayer::new().compress_when(predicate))
        } else {
            router
        };
        let options = &self.state.options;
        if !options.enable_cors {
            router
        } else if options.cors_origins.is_empty() {
            router.layer(CorsLayer::permissive())
        } else {
            // As permissive, but only for the listed origins (checked in `with_options`).
            let origins = options.cors_origins.iter().filter_map(|o| cors_origin(o));
            router.layer(CorsLayer::permissive().allow_origin(AllowOrigin::list(origins)))
        }
    }

    /// Bind to `addr`, print the schema summary, attach HTTP request tracing, and serve until Ctrl+C.
    pub async fn serve(&self, addr: &str) -> std::io::Result<()> {
        let listener = TcpListener::bind(addr).await?;
        self.serve_listener(listener).await
    }

    /// Serve on an already-bound [`TcpListener`] with summary output, HTTP tracing, and graceful `SIGINT`/`SIGTERM` shutdown.
    pub async fn serve_listener(&self, listener: TcpListener) -> std::io::Result<()> {
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        self.print_summary(&base_url);
        self.serve_listener_quiet(listener).await
    }

    /// Serve on an already-bound [`TcpListener`] with HTTP tracing and graceful `SIGINT`/`SIGTERM`
    /// shutdown, without writing a startup banner to stdout.
    pub async fn serve_listener_quiet(&self, listener: TcpListener) -> std::io::Result<()> {
        self.serve_listener_until(listener, std::future::pending())
            .await
    }

    /// Like [`Self::serve_listener_quiet`], and also shut down gracefully once `stop` resolves.
    pub async fn serve_listener_until(
        &self,
        listener: TcpListener,
        stop: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> std::io::Result<()> {
        let addr = listener.local_addr()?;
        let base_url = format!("http://{addr}");
        tracing::info!("Axion API listening on {base_url}");
        let trace = TraceLayer::new_for_http()
            .make_span_with(DefaultMakeSpan::new().level(Level::INFO))
            .on_response(DefaultOnResponse::new().level(Level::INFO));
        let app = self.router().layer(trace);
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                tokio::select! {
                    () = shutdown_signal() => {},
                    () = stop => {},
                }
            })
            .await
    }

    /// A clone of the currently published embedded engine.
    pub fn engine(&self) -> Engine {
        self.state.snapshot().engine.clone()
    }

    /// Total number of mounted routes in the active generation.
    pub fn route_count(&self) -> usize {
        self.state.snapshot().routes.len()
    }

    /// Print the discovered schema summary table and enabled API endpoint links to stdout.
    pub fn print_summary(&self, base_url: &str) {
        let mut out = std::io::stdout();
        let _ = self.write_counts(&mut out);
        let _ = self.write_summary(&mut out, base_url);
    }

    /// Write the per-schema table of what was discovered. Writes nothing without `display`.
    pub fn write_counts<W: std::io::Write + ?Sized>(&self, out: &mut W) -> std::io::Result<()> {
        #[cfg(feature = "display")]
        self.state
            .snapshot()
            .engine
            .graph()
            .write_summary_table(out)?;
        #[cfg(not(feature = "display"))]
        let _ = out;
        Ok(())
    }

    /// Write the enabled API endpoint summary lines to an arbitrary writer (e.g. `stderr`).
    pub fn write_summary<W: std::io::Write + ?Sized>(
        &self,
        out: &mut W,
        base_url: &str,
    ) -> std::io::Result<()> {
        let snapshot = self.state.snapshot();
        let opts = &self.state.options;
        let base = base_url.trim_end_matches('/');
        writeln!(
            out,
            "{} {} at {base} ({} routes mounted)",
            opts.title,
            opts.version,
            snapshot.routes.len()
        )?;
        if opts.docs.scalar {
            writeln!(out, "  Docs (Scalar):  {base}/scalar")?;
        }
        if opts.docs.swagger {
            writeln!(out, "  Docs (Swagger): {base}/docs")?;
        }
        if opts.docs.redoc {
            writeln!(out, "  Docs (ReDoc):   {base}/redoc")?;
        }
        if opts.docs.needs_openapi() {
            writeln!(out, "  OpenAPI spec:   {base}/openapi.json")?;
        }
        if opts.enable_metadata {
            writeln!(out, "  Schemas:        {base}/dt/schemas")?;
            writeln!(out, "  Schema graph:   {base}/dt/graph")?;
        }
        if opts.enable_health {
            writeln!(out, "  Health:         {base}/health/")?;
        }
        Ok(())
    }

    /// Stage and publish a new generation. Failure leaves the previous generation installed.
    pub async fn refresh(&self) -> Result<String, EngineError> {
        self.state.reload().await
    }
}

impl Published {
    fn snapshot(&self) -> Arc<Generation> {
        self.current.load_full()
    }

    async fn reload(&self) -> Result<String, EngineError> {
        let _gate = self.refresh.lock().await;
        let engine = self.snapshot().engine.rediscover().await?;
        let candidate = Arc::new(Generation::build(
            engine,
            &self.options,
            #[cfg(feature = "metrics")]
            &self.metrics,
        )?);
        let revision = candidate.revision.clone();
        self.current.store(candidate);
        Ok(revision)
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
    tracing::info!("Shutdown signal received; draining in-flight requests");
}

fn to_json_bytes(value: &Value) -> Result<Bytes, EngineError> {
    serde_json::to_vec(value)
        .map(Bytes::from)
        .map_err(|e| EngineError::Invalid(format!("Failed to serialize metadata snapshot: {e}")))
}

impl Generation {
    fn build(
        engine: Engine,
        options: &GeneratedOptions,
        #[cfg(feature = "metrics")] registry: &metrics::Registry,
    ) -> Result<Self, EngineError> {
        let mut graph = engine.graph().clone();
        graph
            .relationships
            .extend(options.relationships.iter().cloned());
        let known: BTreeSet<_> = graph
            .resources
            .iter()
            .map(|r| r.resource_id(&graph.source).key())
            .collect();
        graph.resources.retain(|r| (options.exposure.resource)(r));
        for resource in &mut graph.resources {
            let original = resource.clone();
            resource
                .supported_operations
                .retain(|op| (options.exposure.operation)(&original, op));
        }
        graph.routines.retain(|r| {
            (options.include_extension_routines || r.extension.is_none())
                && (options.include_restricted_routines || !r.is_restricted())
                && (options.exposure.routine)(r)
        });
        let exposed: BTreeSet<_> = graph
            .resources
            .iter()
            .map(|r| r.resource_id(&graph.source).key())
            .collect();
        graph.relationships.retain(|r| {
            let target = r.target.key();
            exposed.contains(&r.source.key())
                && (!known.contains(&target) || exposed.contains(&target))
                && r.backing_resource
                    .as_ref()
                    .is_none_or(|id| exposed.contains(&id.key()))
        });
        graph.triggers.retain(|t| {
            graph
                .resources
                .iter()
                .any(|r| r.schema == t.schema && r.name == t.resource)
        });
        let engine = engine.with_graph(graph)?;
        let graph = engine.graph();
        let routes = compile_routes(graph, options)?;
        let router = RouteTable::build(&routes);
        #[cfg(feature = "metrics")]
        let route_stats = routes
            .iter()
            .map(|route| registry.route(route.method.as_str(), &route.path))
            .collect();
        let resource_index: HashMap<ResourceId, usize> = graph
            .resources
            .iter()
            .enumerate()
            .map(|(i, r)| (r.resource_id(&graph.source), i))
            .collect();

        let openapi_bytes = if options.docs.needs_openapi() {
            to_json_bytes(&docs::openapi::document(&routes, graph, options))?
        } else {
            Bytes::new()
        };
        let revision = graph.revision();
        let (graph_bytes, schemas_bytes, metadata_bytes) = if options.enable_metadata {
            let graph_bytes = to_json_bytes(&graph.to_wire())?;
            let mut schema_list = Vec::with_capacity(graph.namespaces.len());
            let mut metadata_bytes =
                HashMap::with_capacity(graph.namespaces.len() * META_LABELS.len());
            for ns in &graph.namespaces {
                let meta = metadata(graph, ns);
                for &label in &META_LABELS {
                    metadata_bytes.insert((ns.clone(), label), to_json_bytes(&meta[label])?);
                }
                schema_list.push(meta);
            }
            let schemas_bytes = to_json_bytes(&Value::Array(schema_list))?;
            (graph_bytes, schemas_bytes, metadata_bytes)
        } else {
            (Bytes::new(), Bytes::new(), HashMap::new())
        };

        Ok(Self {
            engine,
            routes,
            router,
            #[cfg(feature = "metrics")]
            route_stats,
            resource_index,
            openapi_bytes,
            graph_bytes,
            schemas_bytes,
            metadata_bytes,
            revision,
        })
    }
}
