//! [`GrpcServer`]: atomic generation publication, readiness cache, routing, and graceful shutdown.

use crate::{
    descriptor::ReflectionIndex,
    dynamic::DynamicTypedRouter,
    engine_service::EngineServiceServer,
    health::HealthService,
    options::GrpcOptions,
    reflection::ReflectionService,
    wire::WireSchema,
};
use arc_swap::ArcSwap;
use axion_db::{
    contract::ResourceId,
    engine::{Engine, EngineError},
    proto::{ProtoLock, ProtoMethod, ProtoPlan},
};
use bytes::Bytes;
use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

/// Upper bound on a database readiness ping (matches `axion-server`).
const PING_TIMEOUT: Duration = Duration::from_secs(2);
use tokio::{net::TcpListener, sync::Mutex};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::service::Routes;

/// Driver-agnostic gRPC server exposing Layer 1 (`EngineService`), Layer 2 (`<Schema>Service`),
/// `grpc.health.v1`, and `grpc.reflection.v1` over an [`Engine`].
#[derive(Clone)]
pub struct GrpcServer {
    state: Arc<GrpcState>,
}

pub(crate) struct GrpcState {
    pub current: ArcSwap<GrpcGeneration>,
    pub refresh: Mutex<()>,
    pub ready_cache: Mutex<Option<(Instant, bool)>>,
    pub options: GrpcOptions,
}

pub(crate) struct GrpcGeneration {
    pub engine: Engine,
    pub revision: String,
    pub graph_bytes: Bytes,
    pub resource_index: HashMap<ResourceId, usize>,
    pub by_ns_name: HashMap<(String, String), usize>,
    pub plan: ProtoPlan,
    pub lock: ProtoLock,
    pub wire: WireSchema,
    pub typed_methods: HashMap<String, ProtoMethod>,
    pub reflection: ReflectionIndex,
}

impl GrpcServer {
    pub fn new(engine: Engine) -> Result<Self, EngineError> {
        Self::with_options(engine, GrpcOptions::default())
    }

    pub fn with_options(engine: Engine, options: GrpcOptions) -> Result<Self, EngineError> {
        if options.default_limit == 0
            || options.default_limit > options.max_limit
            || options.max_message_bytes == 0
        {
            return Err(EngineError::Invalid(
                "Invalid pagination or gRPC message size limits".into(),
            ));
        }
        let disk_lock = match (&options.proto_lock, &options.proto_lock_path) {
            (None, Some(path)) => ProtoLock::load_from_file(path).map_err(EngineError::Invalid)?,
            _ => None,
        };
        let seed_lock = options.proto_lock.as_ref().or(disk_lock.as_ref());
        let generation = GrpcGeneration::build(engine, &options, seed_lock)?;
        if let Some(path) = options.proto_lock_path.as_deref() {
            generation
                .lock
                .save_to_file(path)
                .map_err(EngineError::Invalid)?;
        }
        Ok(Self {
            state: Arc::new(GrpcState {
                current: ArcSwap::from_pointee(generation),
                refresh: Mutex::new(()),
                ready_cache: Mutex::new(None),
                options,
            }),
        })
    }

    /// Connect using any pluggable [`axion_db::driver::Driver`], discover schemas, and build the gRPC server.
    pub async fn connect_driver<D: axion_db::driver::Driver>(
        driver: &D,
        url: &str,
        schemas: Vec<String>,
        options: GrpcOptions,
    ) -> Result<Self, EngineError> {
        let adapter = driver.connect(url).await?;
        let engine = Engine::discover(adapter, schemas, "default").await?;
        Self::with_options(engine, options)
    }

    /// Snapshot of the currently published [`ProtoPlan`] and [`ProtoLock`].
    pub fn proto_plan(&self) -> (ProtoPlan, ProtoLock) {
        let g = self.state.current.load();
        (g.plan.clone(), g.lock.clone())
    }

    /// Render the currently published Layer 2 `.proto` schema text.
    pub fn render_proto(&self) -> String {
        let g = self.state.current.load();
        g.plan.render_proto(&g.revision)
    }

    /// Build a [`tonic::service::Routes`] containing all enabled gRPC services.
    pub fn routes(&self) -> Routes {
        let mut routes = Routes::default();
        if self.state.options.enable_health {
            routes = routes.add_service(HealthService {
                state: self.state.clone(),
            });
        }
        if self.state.options.enable_reflection {
            routes = routes.add_service(ReflectionService {
                state: self.state.clone(),
            });
        }
        if self.state.options.enable_engine_service {
            routes = routes.add_service(EngineServiceServer {
                state: self.state.clone(),
            });
        }
        if self.state.options.enable_typed_services {
            let router = routes.into_axum_router().fallback_service(DynamicTypedRouter {
                state: self.state.clone(),
            });
            routes = Routes::from(router);
        }
        routes.prepare()
    }

    /// Convert into an [`axum::Router`] (for single-port composition or in-process testing).
    pub fn router(&self) -> axum::Router {
        self.routes().into_axum_router()
    }

    /// Bind `addr` (e.g. `"127.0.0.1:50051"`) and serve until `SIGINT` / `SIGTERM`.
    pub async fn serve(&self, addr: impl AsRef<str>) -> Result<(), EngineError> {
        let sock: SocketAddr = addr
            .as_ref()
            .parse()
            .map_err(|e| EngineError::Invalid(format!("Invalid gRPC listen address: {e}")))?;
        let listener = TcpListener::bind(sock)
            .await
            .map_err(EngineError::backend)?;
        self.serve_listener(listener).await
    }

    /// Serve on an already-bound [`TcpListener`] until `SIGINT` / `SIGTERM`.
    pub async fn serve_listener(&self, listener: TcpListener) -> Result<(), EngineError> {
        self.serve_with_shutdown(listener, shutdown_signal()).await
    }

    /// Serve on `listener` until `shutdown` resolves, draining in-flight RPCs cleanly.
    pub async fn serve_with_shutdown(
        &self,
        listener: TcpListener,
        shutdown: impl Future<Output = ()> + Send + 'static,
    ) -> Result<(), EngineError> {
        tonic::transport::Server::builder()
            .add_routes(self.routes())
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), shutdown)
            .await
            .map_err(EngineError::backend)
    }
}

impl GrpcState {
    pub(crate) async fn check_ready(&self) -> bool {
        let ttl = Duration::from_millis(self.options.ready_cache_ms);
        let mut guard = self.ready_cache.lock().await;
        if !ttl.is_zero()
            && let Some((checked_at, ok)) = *guard
            && checked_at.elapsed() < ttl
        {
            return ok;
        }
        let engine = self.current.load().engine.clone();
        let ok = tokio::time::timeout(PING_TIMEOUT, engine.ping())
            .await
            .unwrap_or(false);
        *guard = Some((Instant::now(), ok));
        ok
    }

    pub(crate) async fn reload(&self) -> Result<String, EngineError> {
        let _gate = self.refresh.lock().await;
        let previous = self.current.load_full();
        let fresh_engine = previous.engine.rediscover().await?;
        let next = GrpcGeneration::build(fresh_engine, &self.options, Some(&previous.lock))?;
        if let Some(path) = self.options.proto_lock_path.as_deref() {
            next.lock.save_to_file(path).map_err(EngineError::Invalid)?;
        }
        let revision = next.revision.clone();
        self.current.store(Arc::new(next));
        *self.ready_cache.lock().await = None;
        Ok(revision)
    }
}

impl GrpcGeneration {
    pub(crate) fn resource(
        &self,
        id: &ResourceId,
    ) -> Result<&axion_db::contract::Resource, tonic::Status> {
        self.resource_index
            .get(id)
            .map(|&idx| &self.engine.graph().resources[idx])
            .ok_or_else(|| {
                crate::error::status_from_code(
                    axion_db::contract::ErrorCode::NotFound,
                    "Resource not found",
                )
            })
    }

    fn build(
        engine: Engine,
        options: &GrpcOptions,
        seed_lock: Option<&ProtoLock>,
    ) -> Result<Self, EngineError> {
        let graph = axion_db::exposure::expose_graph(
            engine.graph(),
            &options.relationships,
            &options.exposure,
            options.include_extension_routines,
            options.include_restricted_routines,
        );

        let engine = engine.with_graph(graph)?;
        let graph = engine.graph();
        let revision = graph.revision();
        let graph_bytes = Bytes::from(
            serde_json::to_vec(&graph.to_wire())
                .map_err(|e| EngineError::InvalidRecord(e.to_string()))?,
        );

        let mut resource_index = HashMap::with_capacity(graph.resources.len());
        let mut by_ns_name = HashMap::with_capacity(graph.resources.len());
        for (idx, r) in graph.resources.iter().enumerate() {
            let id = r.resource_id(&graph.source);
            resource_index.insert(id, idx);
            by_ns_name.insert((r.schema.clone(), r.name.clone()), idx);
        }

        let (plan, lock) =
            ProtoPlan::build_with_package(graph, &options.proto_package, seed_lock);
        let wire = WireSchema::from_plan(&plan);

        let mut typed_methods = HashMap::new();
        if options.enable_typed_services {
            for svc in &plan.services {
                let svc_fqn = if plan.package.is_empty() {
                    svc.name.clone()
                } else {
                    format!("{}.{}", plan.package, svc.name)
                };
                for method in &svc.methods {
                    typed_methods.insert(format!("/{svc_fqn}/{}", method.name), method.clone());
                }
            }
        }

        let reflection = ReflectionIndex::build(
            &plan,
            options.enable_engine_service,
            options.enable_typed_services,
            options.enable_health,
            options.enable_reflection,
        );

        Ok(Self {
            engine,
            revision,
            graph_bytes,
            resource_index,
            by_ns_name,
            plan,
            lock,
            wire,
            typed_methods,
            reflection,
        })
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
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
