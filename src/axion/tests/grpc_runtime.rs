//! End-to-end integration tests for `axion-grpc`:
//! - Layer 1 (`axion.v1.EngineService`): CRUD, cursor paging, `StreamList`, dynamic `Query` with
//!   `expand` + `projection`, `Invoke`, and canonical `axion-error-code` metadata.
//! - Layer 2 (`axion.generated.<Schema>Service`): real `prost`-compiled typed binary Protobuf
//!   unary + server-streaming RPCs against the zero-codegen runtime.
//! - `grpc.health.v1.Health`, `grpc.reflection.v1.ServerReflection`, and bearer authorization.

#![cfg(all(feature = "grpc", feature = "sqlite"))]

use axion::{
    grpc::{
        ERROR_CODE_HEADER, EngineServiceClient, GrpcOptions, GrpcServer, HealthCheckRequest,
        HealthClient, ServingStatus,
        engine_service::{
            CreateRequest, DeleteRequest, GetGraphRequest, GetRequest, ListRequest, QueryRequest,
            UpdateRequest,
        },
        reflection::{
            MessageRequest, MessageResponse, ServerReflectionRequest, ServerReflectionResponse,
        },
    },
    prelude::*,
};
use bytes::Bytes;
use futures::StreamExt as _;
use prost::Message as _;
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::{net::TcpListener, sync::oneshot};
use tonic::{Code, Request, transport::Channel};
use tonic_prost::ProstCodec;

async fn spawn_grpc(server: GrpcServer) -> (Channel, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = server
            .serve_with_shutdown(listener, async move {
                let _ = rx.await;
            })
            .await;
    });
    let endpoint = format!("http://{addr}");
    let channel = Channel::from_shared(endpoint)
        .unwrap()
        .connect()
        .await
        .unwrap();
    (channel, tx)
}

async fn blog_engine() -> Engine {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE authors (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             name TEXT NOT NULL,
             bio TEXT
         );
         CREATE TABLE posts (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             author_id INTEGER NOT NULL REFERENCES authors(id),
             title TEXT NOT NULL,
             views INTEGER NOT NULL DEFAULT 0
         );",
    )
    .execute(&pool)
    .await
    .unwrap();
    Engine::sqlite(pool, vec![]).await.unwrap()
}

#[tokio::test]
async fn layer1_engine_service_crud_stream_and_dynamic_expand_query() {
    let engine = blog_engine().await;
    let server = GrpcServer::new(engine).unwrap();
    let (channel, shutdown) = spawn_grpc(server).await;
    let mut client = EngineServiceClient::new(channel);

    // 1. GetGraph
    let graph_resp = client.get_graph(GetGraphRequest {}).await.unwrap().into_inner();
    assert!(!graph_resp.revision.is_empty());
    let wire: Value = serde_json::from_slice(&graph_resp.graph_json).unwrap();
    assert_eq!(wire["contract_version"], "1.1");

    let rel_id = wire["relationships"][0]["id"].as_str().unwrap();

    // 2. Create author & two posts
    let created = client
        .create(CreateRequest {
            namespace: "main".into(),
            resource: "authors".into(),
            values_json: Bytes::from(serde_json::to_vec(&json!({"name": "Ada", "bio": "Math"})).unwrap()),
        })
        .await
        .unwrap()
        .into_inner();
    let ada: Value = serde_json::from_slice(&created.record_json).unwrap();
    assert_eq!(ada["id"], 1);
    assert_eq!(ada["name"], "Ada");

    for (title, views) in [("Analytical Engine", 42), ("Notes on Menabrea", 100)] {
        client
            .create(CreateRequest {
                namespace: "main".into(),
                resource: "posts".into(),
                values_json: Bytes::from(
                    serde_json::to_vec(&json!({"author_id": 1, "title": title, "views": views}))
                        .unwrap(),
                ),
            })
            .await
            .unwrap();
    }

    // 3. Dynamic `Query` with nested `expand` + sparse `projection` (the Layer 1 power feature!)
    let query_spec = json!({
        "projection": ["id", "name"],
        "expand": [{
            "alias": "written_posts",
            "relationship": rel_id,
            "direction": "in",
            "query": {
                "projection": ["title", "views"],
                "sort": [{"field": "views", "descending": true}]
            }
        }]
    });
    let query_resp = client
        .query(QueryRequest {
            namespace: "main".into(),
            resource: "authors".into(),
            query_spec_json: Bytes::from(serde_json::to_vec(&query_spec).unwrap()),
        })
        .await
        .unwrap()
        .into_inner();
    let expanded: Value = serde_json::from_slice(&query_resp.result_json).unwrap();
    assert_eq!(expanded[0]["name"], "Ada");
    assert!(expanded[0].get("bio").is_none(), "sparse projection excluded bio");
    assert_eq!(expanded[0]["written_posts"][0]["title"], "Notes on Menabrea");
    assert_eq!(expanded[0]["written_posts"][1]["title"], "Analytical Engine");

    // 4. Server-streaming `StreamList`
    let mut stream = client
        .stream_list(ListRequest {
            namespace: "main".into(),
            resource: "posts".into(),
            limit: Some(10),
            offset: None,
            sort: Some("id".into()),
            filters: HashMap::new(),
            cursor: None,
        })
        .await
        .unwrap()
        .into_inner();
    let mut streamed_titles = Vec::new();
    while let Some(chunk) = stream.next().await {
        let row: Value = serde_json::from_slice(&chunk.unwrap().record_json).unwrap();
        streamed_titles.push(row["title"].as_str().unwrap().to_owned());
    }
    assert_eq!(streamed_titles, vec!["Analytical Engine", "Notes on Menabrea"]);

    // 5. Update, Delete, and canonical NotFound + `axion-error-code` metadata
    let updated = client
        .update(UpdateRequest {
            namespace: "main".into(),
            resource: "authors".into(),
            identity_json: Bytes::from_static(b"1"),
            values_json: Bytes::from_static(br#"{"bio":"Pioneer"}"#),
            unset: vec![],
        })
        .await
        .unwrap()
        .into_inner();
    let updated_row: Value = serde_json::from_slice(&updated.record_json).unwrap();
    assert_eq!(updated_row["bio"], "Pioneer");

    // Delete posts then author, verify Get returns NotFound with `axion-error-code: not_found`
    for post_id in [b"1".as_slice(), b"2".as_slice()] {
        client
            .delete(DeleteRequest {
                namespace: "main".into(),
                resource: "posts".into(),
                identity_json: Bytes::copy_from_slice(post_id),
            })
            .await
            .unwrap();
    }
    let del = client
        .delete(DeleteRequest {
            namespace: "main".into(),
            resource: "authors".into(),
            identity_json: Bytes::from_static(b"1"),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(del.deleted, 1);

    let err = client
        .get(GetRequest {
            namespace: "main".into(),
            resource: "authors".into(),
            identity_json: Bytes::from_static(b"1"),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);
    assert_eq!(
        err.metadata().get(ERROR_CODE_HEADER).and_then(|v| v.to_str().ok()),
        Some("not_found")
    );

    let _ = shutdown.send(());
}

// Compiled `prost::Message` counterparts matching `axion generate --target proto` for `main.authors`.
#[derive(Clone, PartialEq, prost::Message)]
struct MainAuthors {
    #[prost(int64, tag = "1")]
    id: i64,
    #[prost(string, tag = "2")]
    name: String,
    #[prost(string, optional, tag = "3")]
    bio: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MainAuthorsCreate {
    #[prost(int64, optional, tag = "1")]
    id: Option<i64>,
    #[prost(string, tag = "2")]
    name: String,
    #[prost(string, optional, tag = "3")]
    bio: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MainAuthorsIdentity {
    #[prost(int64, tag = "1")]
    id: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MainAuthorsUpdate {
    #[prost(message, optional, tag = "1")]
    identity: Option<MainAuthorsIdentity>,
    #[prost(string, optional, tag = "2")]
    name: Option<String>,
    #[prost(string, optional, tag = "3")]
    bio: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct AxionListQuery {
    #[prost(uint64, optional, tag = "1")]
    limit: Option<u64>,
    #[prost(uint64, optional, tag = "2")]
    offset: Option<u64>,
    #[prost(string, optional, tag = "3")]
    sort: Option<String>,
    #[prost(map = "string, string", tag = "4")]
    filters: HashMap<String, String>,
    #[prost(string, optional, tag = "5")]
    cursor: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct MainAuthorsListResponse {
    #[prost(message, repeated, tag = "1")]
    rows: Vec<MainAuthors>,
    #[prost(string, optional, tag = "2")]
    next_cursor: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct AxionDeleteResponse {
    #[prost(uint64, tag = "1")]
    deleted: u64,
}

#[tokio::test]
async fn layer2_typed_protobuf_service_health_reflection_and_auth() {
    let engine = blog_engine().await;
    let server = GrpcServer::with_options(
        engine,
        GrpcOptions::new().require_bearer_secret("s3cr3t"),
    )
    .unwrap();
    let proto_text = server.render_proto();
    assert!(proto_text.contains("service MainService {"));
    assert!(proto_text.contains("rpc CreateAuthors(MainAuthorsCreate) returns (MainAuthors);"));
    assert!(proto_text.contains("rpc StreamListAuthors(AxionListQuery) returns (stream MainAuthors);"));

    let (channel, shutdown) = spawn_grpc(server).await;

    // 1. Health service works for server & generated service
    let mut health = HealthClient::new(channel.clone());
    let status = health
        .check(HealthCheckRequest {
            service: "axion.generated.MainService".into(),
        })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(status.status, ServingStatus::Serving as i32);

    // 2. Unauthenticated Layer 2 call is rejected with `UNAUTHENTICATED` + `axion-error-code`
    let mut grpc = tonic::client::Grpc::new(channel.clone());
    grpc.ready().await.unwrap();
    let unauth = grpc
        .unary::<_, MainAuthors, _>(
            Request::new(MainAuthorsCreate {
                id: None,
                name: "Grace".into(),
                bio: None,
            }),
            http::uri::PathAndQuery::from_static("/axion.generated.MainService/CreateAuthors"),
            ProstCodec::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(unauth.code(), Code::Unauthenticated);
    assert_eq!(
        unauth.metadata().get(ERROR_CODE_HEADER).and_then(|v| v.to_str().ok()),
        Some("unauthenticated")
    );

    fn authed<T>(msg: T) -> Request<T> {
        let mut req = Request::new(msg);
        req.metadata_mut()
            .insert("authorization", "Bearer s3cr3t".parse().unwrap());
        req
    }

    // 3. Layer 2 typed binary CreateAuthors, UpdateAuthors, GetAuthors, ListAuthors, StreamListAuthors, DeleteAuthors
    grpc.ready().await.unwrap();
    let grace: MainAuthors = grpc
        .unary(
            authed(MainAuthorsCreate {
                id: None,
                name: "Grace Hopper".into(),
                bio: Some("COBOL".into()),
            }),
            http::uri::PathAndQuery::from_static("/axion.generated.MainService/CreateAuthors"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(grace.id, 1);
    assert_eq!(grace.name, "Grace Hopper");
    assert_eq!(grace.bio.as_deref(), Some("COBOL"));

    grpc.ready().await.unwrap();
    let updated: MainAuthors = grpc
        .unary(
            authed(MainAuthorsUpdate {
                identity: Some(MainAuthorsIdentity { id: 1 }),
                name: None,
                bio: Some("Compiler pioneer".into()),
            }),
            http::uri::PathAndQuery::from_static("/axion.generated.MainService/UpdateAuthors"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(updated.bio.as_deref(), Some("Compiler pioneer"));

    grpc.ready().await.unwrap();
    let fetched: MainAuthors = grpc
        .unary(
            authed(MainAuthorsIdentity { id: 1 }),
            http::uri::PathAndQuery::from_static("/axion.generated.MainService/GetAuthors"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(fetched, updated);

    grpc.ready().await.unwrap();
    let listed: MainAuthorsListResponse = grpc
        .unary(
            authed(AxionListQuery {
                limit: Some(5),
                offset: None,
                sort: None,
                filters: HashMap::from([("name".into(), "Grace Hopper".into())]),
                cursor: None,
            }),
            http::uri::PathAndQuery::from_static("/axion.generated.MainService/ListAuthors"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(listed.rows.len(), 1);
    assert_eq!(listed.rows[0].name, "Grace Hopper");

    grpc.ready().await.unwrap();
    let mut stream = grpc
        .server_streaming::<_, MainAuthors, _>(
            authed(AxionListQuery::default()),
            http::uri::PathAndQuery::from_static("/axion.generated.MainService/StreamListAuthors"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first.name, "Grace Hopper");
    assert!(stream.next().await.is_none());

    grpc.ready().await.unwrap();
    let deleted: AxionDeleteResponse = grpc
        .unary(
            authed(MainAuthorsIdentity { id: 1 }),
            http::uri::PathAndQuery::from_static("/axion.generated.MainService/DeleteAuthors"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(deleted.deleted, 1);

    // 4. Server Reflection (`grpc.reflection.v1.ServerReflection`)
    let mut refl_req = Request::new(futures::stream::iter(vec![
        ServerReflectionRequest {
            host: String::new(),
            message_request: Some(MessageRequest::ListServices(String::new())),
        },
        ServerReflectionRequest {
            host: String::new(),
            message_request: Some(MessageRequest::FileContainingSymbol(
                "axion.generated.MainService".into(),
            )),
        },
    ]));
    refl_req
        .metadata_mut()
        .insert("authorization", "Bearer s3cr3t".parse().unwrap());
    grpc.ready().await.unwrap();
    let mut refl_stream = grpc
        .streaming::<_, ServerReflectionRequest, ServerReflectionResponse, _>(
            refl_req,
            http::uri::PathAndQuery::from_static(
                "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo",
            ),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();

    let list_msg = refl_stream.next().await.unwrap().unwrap();
    let Some(MessageResponse::ListServicesResponse(svcs)) = list_msg.message_response else {
        panic!("expected ListServicesResponse");
    };
    let svc_names: Vec<_> = svcs.service.iter().map(|s| s.name.as_str()).collect();
    assert!(svc_names.contains(&"axion.v1.EngineService"));
    assert!(svc_names.contains(&"axion.generated.MainService"));

    let fd_msg = refl_stream.next().await.unwrap().unwrap();
    let Some(MessageResponse::FileDescriptorResponse(fds)) = fd_msg.message_response else {
        panic!("expected FileDescriptorResponse");
    };
    let decoded_fd =
        prost_types::FileDescriptorProto::decode(fds.file_descriptor_proto[0].as_slice()).unwrap();
    assert_eq!(decoded_fd.package.as_deref(), Some("axion.generated"));
    assert!(decoded_fd.service.iter().any(|s| s.name.as_deref() == Some("MainService")));

    let _ = shutdown.send(());
}

#[derive(Clone, PartialEq, prost::Message)]
struct GreetArgs {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(int64, optional, tag = "2")]
    times: Option<i64>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct GreetResult {
    #[prost(string, tag = "1")]
    value: String,
}

#[tokio::test]
async fn routines_work_over_both_layer1_and_layer2_grpc() {
    use async_trait::async_trait;
    use axion::{
        contract::{Capabilities, LogicalType, Operation, Resource, Routine, RoutineParameter},
        engine::{BackendAdapter, BackendResult, BackendTransaction, EngineError},
        grpc::engine_service::InvokeRequest,
    };
    use std::sync::Arc;

    struct RoutineAdapter;
    struct RoutineTx;

    #[async_trait]
    impl BackendTransaction for RoutineTx {
        async fn execute(
            &mut self,
            _resource: &Resource,
            _operation: &Operation,
        ) -> Result<BackendResult, EngineError> {
            Err(EngineError::Missing)
        }
        async fn invoke(
            &mut self,
            routine: &Routine,
            arguments: Value,
        ) -> Result<Value, EngineError> {
            let name = arguments["name"].as_str().unwrap_or("");
            let times = arguments["times"].as_i64().unwrap_or(1).max(0) as usize;
            Ok(json!(format!("hi {name} ({})", routine.name).repeat(times)))
        }
        async fn commit(self: Box<Self>) -> Result<(), EngineError> {
            Ok(())
        }
        async fn rollback(self: Box<Self>) -> Result<(), EngineError> {
            Ok(())
        }
    }

    #[async_trait]
    impl BackendAdapter for RoutineAdapter {
        async fn discover(
            &self,
            _namespaces: &[String],
            source: &str,
        ) -> Result<SchemaGraph, EngineError> {
            let str_ty = LogicalType {
                kind: "string".into(),
                nullable: false,
                ..Default::default()
            };
            let opt_int = LogicalType {
                kind: "integer".into(),
                nullable: true,
                ..Default::default()
            };
            Ok(SchemaGraph {
                source: source.to_owned(),
                namespaces: vec!["app".into()],
                routines: vec![
                    Routine {
                        schema: "app".into(),
                        name: "greet".into(),
                        signature_id: "s1".into(),
                        identity_arguments: "string, option<int>".into(),
                        parameters: vec![
                            RoutineParameter {
                                name: "name".into(),
                                r#type: "string".into(),
                                logical_type: str_ty.clone(),
                                ..Default::default()
                            },
                            RoutineParameter {
                                name: "times".into(),
                                r#type: "option<int>".into(),
                                has_default: true,
                                logical_type: opt_int,
                                ..Default::default()
                            },
                        ],
                        return_type: Some("string".into()),
                        result_type: str_ty.clone(),
                        supported: true,
                        ..Default::default()
                    },
                    Routine {
                        schema: "app".into(),
                        name: "internal_secret".into(),
                        signature_id: "s2".into(),
                        return_type: Some("string".into()),
                        result_type: str_ty,
                        supported: true,
                        permissions: Some("none".into()),
                        ..Default::default()
                    },
                ],
                capabilities: Capabilities {
                    operations: vec!["invoke".into()],
                    ..Default::default()
                },
                ..Default::default()
            })
        }
        async fn begin(&self) -> Result<Box<dyn BackendTransaction>, EngineError> {
            Ok(Box::new(RoutineTx))
        }
        async fn ping(&self) -> bool {
            true
        }
        fn fork(&self) -> Result<Arc<dyn BackendAdapter>, EngineError> {
            Ok(Arc::new(RoutineAdapter))
        }
    }

    let engine = Engine::discover(Arc::new(RoutineAdapter), vec![], "default")
        .await
        .unwrap();
    let server = GrpcServer::new(engine).unwrap();
    let (channel, shutdown) = spawn_grpc(server).await;

    // 1. Layer 1 Invoke works for public routine and hides `PERMISSIONS NONE` routine by default
    let mut client = EngineServiceClient::new(channel.clone());
    let resp = client
        .invoke(InvokeRequest {
            namespace: "app".into(),
            routine: "greet".into(),
            object_type: None,
            signature_id: None,
            arguments_json: Bytes::from_static(br#"{"name":"Ada"}"#),
        })
        .await
        .unwrap()
        .into_inner();
    let val: Value = serde_json::from_slice(&resp.result_json).unwrap();
    assert_eq!(val, json!("hi Ada (greet)"));

    let hidden = client
        .invoke(InvokeRequest {
            namespace: "app".into(),
            routine: "internal_secret".into(),
            object_type: None,
            signature_id: None,
            arguments_json: Bytes::new(),
        })
        .await
        .unwrap_err();
    assert_eq!(hidden.code(), Code::NotFound);

    // 2. Layer 2 binary Protobuf `CallFnGreet` works end-to-end
    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await.unwrap();
    let typed_out: GreetResult = grpc
        .unary(
            Request::new(GreetArgs {
                name: "Ada".into(),
                times: Some(2),
            }),
            http::uri::PathAndQuery::from_static("/axion.generated.AppService/CallFnGreet"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    assert_eq!(typed_out.value, "hi Ada (greet)hi Ada (greet)");

    let _ = shutdown.send(());
}

#[tokio::test]
async fn notin_filter_and_http_grpc_graph_parity() {
    use tower::ServiceExt as _;

    let engine = blog_engine().await;

    // Identical exposure settings on HTTP and gRPC must publish the exact same graph & revision.
    let http = GeneratedApi::with_options(
        engine.clone(),
        GeneratedOptions::new().exclude_resources(["posts"]),
    )
    .unwrap();
    let grpc_server = GrpcServer::with_options(
        engine,
        GrpcOptions::new().exclude_resources(["posts"]),
    )
    .unwrap();

    let http_resp = http
        .router()
        .oneshot(
            axum::http::Request::builder()
                .uri("/dt/graph")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let http_bytes = axum::body::to_bytes(http_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let http_graph: Value = serde_json::from_slice(&http_bytes).unwrap();

    let (channel, shutdown) = spawn_grpc(grpc_server).await;
    let mut client = EngineServiceClient::new(channel);

    let grpc_graph_resp = client.get_graph(GetGraphRequest {}).await.unwrap().into_inner();
    let grpc_graph: Value = serde_json::from_slice(&grpc_graph_resp.graph_json).unwrap();
    assert_eq!(http_graph, grpc_graph);
    assert_eq!(http_graph["revision"], grpc_graph_resp.revision);

    // Regression: `name__notin` comma-separated membership filter works cleanly over gRPC.
    for name in ["Ada", "Grace", "Alan"] {
        client
            .create(CreateRequest {
                namespace: "main".into(),
                resource: "authors".into(),
                values_json: Bytes::from(serde_json::to_vec(&json!({"name": name})).unwrap()),
            })
            .await
            .unwrap();
    }
    let filtered = client
        .list(ListRequest {
            namespace: "main".into(),
            resource: "authors".into(),
            limit: Some(10),
            offset: None,
            sort: Some("id".into()),
            filters: HashMap::from([("name__notin".into(), "Ada,Alan".into())]),
            cursor: None,
        })
        .await
        .unwrap()
        .into_inner();
    let rows: Value = serde_json::from_slice(&filtered.rows_json).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["name"], "Grace");

    let _ = shutdown.send(());
}

#[tokio::test]
async fn reload_cache_preserves_proto_lock_history_across_migrations() {
    use axion::grpc::engine_service::ReloadCacheRequest;

    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE notes (id INTEGER PRIMARY KEY, title TEXT NOT NULL, legacy TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    let engine = Engine::sqlite(pool.clone(), vec![]).await.unwrap();
    let server = GrpcServer::new(engine).unwrap();

    let (_, lock0) = server.proto_plan();
    assert_eq!(lock0.messages["MainNotes"].fields["legacy"], 3);

    let (channel, shutdown) = spawn_grpc(server.clone()).await;
    let mut client = EngineServiceClient::new(channel);

    // Reload 1: drop `legacy` (tag 3 must become reserved).
    sqlx::query("ALTER TABLE notes DROP COLUMN legacy")
        .execute(&pool)
        .await
        .unwrap();
    client.reload_cache(ReloadCacheRequest {}).await.unwrap();
    let (_, lock1) = server.proto_plan();
    assert_eq!(lock1.messages["MainNotes"].reserved_tags, vec![3]);

    // Reload 2: add `summary` (must get tag 4, NEVER reusing reserved tag 3).
    sqlx::query("ALTER TABLE notes ADD COLUMN summary TEXT")
        .execute(&pool)
        .await
        .unwrap();
    client.reload_cache(ReloadCacheRequest {}).await.unwrap();
    let (_, lock2) = server.proto_plan();
    assert_eq!(lock2.messages["MainNotes"].fields["summary"], 4);
    assert_eq!(lock2.messages["MainNotes"].reserved_tags, vec![3]);

    let _ = shutdown.send(());
}

#[tokio::test]
async fn health_watch_emits_status_transitions() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    sqlx::query("CREATE TABLE ping_items (id INTEGER PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let engine = Engine::sqlite(pool.clone(), vec![]).await.unwrap();
    let server = GrpcServer::with_options(engine, GrpcOptions::new().ready_cache_ms(0)).unwrap();
    let (channel, shutdown) = spawn_grpc(server).await;

    let mut grpc = tonic::client::Grpc::new(channel);
    grpc.ready().await.unwrap();
    let mut stream = grpc
        .server_streaming::<_, axion::grpc::HealthCheckResponse, _>(
            Request::new(HealthCheckRequest {
                service: String::new(),
            }),
            http::uri::PathAndQuery::from_static("/grpc.health.v1.Health/Watch"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();

    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first.status, ServingStatus::Serving as i32);

    // Closing the SQLite pool should cause Watch to emit NotServing on its next tick.
    pool.close().await;
    let second = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
        .await
        .expect("expected NotServing transition")
        .unwrap()
        .unwrap();
    assert_eq!(second.status, ServingStatus::NotServing as i32);

    let _ = shutdown.send(());
}

#[tokio::test]
async fn health_watch_unknown_service_and_admin_auth_and_context_isolation() {
    use axion::grpc::engine_service::ReloadCacheRequest;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tonic::Status;

    let engine = blog_engine().await;
    let ctx_calls = Arc::new(AtomicUsize::new(0));
    let ctx_calls_hook = ctx_calls.clone();

    let server = GrpcServer::with_options(
        engine,
        GrpcOptions::new()
            .with_reflection(false)
            .require_bearer_secret("user-token")
            .authorize_admin(Arc::new(|metadata| {
                let ok = metadata
                    .get("x-admin")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v == "yes");
                Box::pin(async move {
                    if ok {
                        Ok(())
                    } else {
                        Err(Status::permission_denied("admin required"))
                    }
                })
            }))
            .context_extractor(Arc::new(move |_| {
                ctx_calls_hook.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Err(Status::invalid_argument("tenant header missing")) })
            })),
    )
    .unwrap();

    let (channel, shutdown) = spawn_grpc(server).await;

    // 1. With reflection disabled, Health/Check reports NOT_FOUND for ServerReflection,
    //    while Health/Watch emits SERVICE_UNKNOWN on the stream per grpc.health.v1.
    let mut health = HealthClient::new(channel.clone());
    let err = health
        .check(HealthCheckRequest {
            service: "grpc.reflection.v1.ServerReflection".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err.code(), Code::NotFound);

    let mut raw_grpc = tonic::client::Grpc::new(channel.clone());
    raw_grpc.ready().await.unwrap();
    let mut watch = raw_grpc
        .server_streaming::<_, axion::grpc::HealthCheckResponse, _>(
            Request::new(HealthCheckRequest {
                service: "nonexistent.Service".into(),
            }),
            http::uri::PathAndQuery::from_static("/grpc.health.v1.Health/Watch"),
            ProstCodec::default(),
        )
        .await
        .unwrap()
        .into_inner();
    let msg = watch.next().await.unwrap().unwrap();
    assert_eq!(msg.status, ServingStatus::ServiceUnknown as i32);

    // 2. ReloadCache must run BOTH authorize AND authorize_admin (cannot bypass authorize with x-admin alone).
    let mut client = EngineServiceClient::new(channel);
    let mut admin_only = Request::new(ReloadCacheRequest {});
    admin_only
        .metadata_mut()
        .insert("x-admin", "yes".parse().unwrap());
    let err = client.reload_cache(admin_only).await.unwrap_err();
    assert_eq!(err.code(), Code::Unauthenticated);

    // 3. GetGraph and ReloadCache must NOT invoke context_extractor.
    let mut graph_req = Request::new(GetGraphRequest {});
    graph_req
        .metadata_mut()
        .insert("authorization", "Bearer user-token".parse().unwrap());
    client.get_graph(graph_req).await.unwrap();

    let mut reload_req = Request::new(ReloadCacheRequest {});
    reload_req
        .metadata_mut()
        .insert("authorization", "Bearer user-token".parse().unwrap());
    reload_req
        .metadata_mut()
        .insert("x-admin", "yes".parse().unwrap());
    client.reload_cache(reload_req).await.unwrap();
    assert_eq!(ctx_calls.load(Ordering::SeqCst), 0);

    let _ = shutdown.send(());
}
