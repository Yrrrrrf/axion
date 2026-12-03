//! The type-name contract (`axion::naming`) on a real database, and the report that prints it.
#![cfg(all(feature = "sqlite", feature = "display"))]

use axion::{
    Language,
    api::{GeneratedApi, GeneratedOptions},
    engine::Engine,
    naming::{RESOURCE_SUFFIXES, TypeNames},
    prelude::SqliteEngineExt,
};
use std::collections::HashSet;

/// An in-memory database with the given statements, discovered.
async fn engine(statements: &[&str]) -> Engine {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    for statement in statements {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    Engine::sqlite(pool, vec![]).await.unwrap()
}

const SCHEMA: &[&str] = &[
    "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
    // Its row name is the create type `items` reserves.
    "CREATE TABLE items_create (id INTEGER PRIMARY KEY)",
    "CREATE TABLE \"order-lines\" (id INTEGER PRIMARY KEY)",
    "CREATE VIEW item_names AS SELECT name FROM items",
];

fn row(names: &TypeNames, engine: &Engine, name: &str) -> String {
    let graph = engine.graph();
    let resource = graph.resources.iter().find(|r| r.name == name).unwrap();
    names
        .resource(&resource.resource_id(&graph.source))
        .unwrap()
        .row
        .clone()
}

#[tokio::test]
async fn names_follow_the_contract() {
    let engine = engine(SCHEMA).await;
    let names = TypeNames::for_graph(engine.graph());

    assert_eq!(row(&names, &engine, "items"), "MainItems");
    assert_eq!(row(&names, &engine, "order-lines"), "MainOrderLines");
    // A view reserves the same names as a table, though it is never written.
    assert_eq!(row(&names, &engine, "item_names"), "MainItemNames");

    // Taken by `items`, so it gets the stable tag of its own key.
    let clashing = row(&names, &engine, "items_create");
    assert!(
        clashing.starts_with("MainItemsCreate_") && clashing.len() == "MainItemsCreate_".len() + 8,
        "{clashing}"
    );

    let items = names
        .resources()
        .find(|(id, _)| id.name == "items")
        .unwrap()
        .1;
    assert_eq!(items.create, "MainItemsCreate");
    assert_eq!(items.update, "MainItemsUpdate");
    assert_eq!(items.identity, "MainItemsIdentity");
    assert_eq!(items.client, "MainItemsResource");
    assert_eq!(names.namespace("main"), Some("MainSchema"));

    // No two declared names are the same.
    let mut seen = HashSet::new();
    for (_, entry) in names.resources() {
        for suffix in RESOURCE_SUFFIXES {
            assert!(
                seen.insert(format!("{}{suffix}", entry.row)),
                "{}{suffix}",
                entry.row
            );
        }
    }
}

#[tokio::test]
async fn names_do_not_depend_on_creation_order() {
    let mut reversed = SCHEMA.to_vec();
    reversed.swap(0, 1);
    let (first, second) = (engine(SCHEMA).await, engine(&reversed).await);
    let (a, b) = (
        TypeNames::for_graph(first.graph()),
        TypeNames::for_graph(second.graph()),
    );
    for name in ["items", "items_create", "order-lines", "item_names"] {
        assert_eq!(row(&a, &first, name), row(&b, &second, name), "{name}");
    }
}

#[tokio::test]
async fn names_do_not_depend_on_enabled_operations() {
    let engine = engine(SCHEMA).await;
    let all = TypeNames::for_graph(engine.graph());
    let mut graph = engine.graph().clone();
    for resource in &mut graph.resources {
        resource.supported_operations.retain(|op| op == "read");
    }
    assert_eq!(TypeNames::for_graph(&graph), all);
}

#[tokio::test]
async fn route_tree_prints_the_contract_names() {
    let engine = engine(SCHEMA).await;
    let names = TypeNames::for_graph(engine.graph());
    let api = GeneratedApi::with_options(engine.clone(), GeneratedOptions::default()).unwrap();
    let report = |language| {
        let mut out = Vec::new();
        api.write_routes_as(&mut out, language).unwrap();
        plain(&String::from_utf8(out).unwrap())
    };

    let csharp = report(Language::CSharp);
    let items = row(&names, &engine, "items");
    for expected in [
        format!("GET /main/items 200 {items}[]"),
        format!("POST /main/items 201 {items}"),
        format!("GET /main/items/{{id}} 200 {items} 404"),
        "DELETE /main/items/{id} 204 404".to_owned(),
    ] {
        assert!(
            csharp.contains(&expected),
            "missing `{expected}` in:\n{csharp}"
        );
    }
    let clashing = row(&names, &engine, "items_create");
    assert!(csharp.contains(&format!("200 {clashing}[]")), "{csharp}");
    // A view answers reads only.
    let view = row(&names, &engine, "item_names");
    assert!(csharp.contains(&format!("200 {view}[]")), "{csharp}");
    assert!(!csharp.contains(&format!("201 {view}")), "{csharp}");

    // Rust generates no row types, so it names none.
    let rust = report(Language::Rust);
    assert!(rust.contains("200 row[]"), "{rust}");
    assert!(!rust.contains("MainItems"), "{rust}");
    assert_eq!(report(Language::TypeScript), csharp);
}

/// The text without colors, each run of spaces as one.
fn plain(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            chars.by_ref().find(|c| c.is_ascii_alphabetic());
        } else if c != ' ' || !out.ends_with(' ') {
            out.push(c);
        }
    }
    out
}
