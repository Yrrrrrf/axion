//! The startup report: what was read, what can be called, and how much of each.
//!
//! The route tree is drawn from the mounted routes, so exclusions, read-only mode and disabled
//! features show as they are.

use super::{
    GeneratedApi,
    router::{Action, Route},
};
use axion_db::{Language, contract::ResourceId};
use axum::http::Method;
use owo_colors::OwoColorize;
use std::io::Write;

/// With more resources than this, each gets one line unless every route is asked for.
const LIST_ALL_UP_TO: usize = 10;

impl GeneratedApi {
    /// Print enums, tables and views, routines, and the route tree, with Rust types.
    pub fn print_details(&self) {
        self.print_details_as(Language::Rust);
    }

    /// [`Self::print_details`] with the types of another language.
    pub fn print_details_as(&self, language: Language) {
        let snapshot = self.state.snapshot();
        let graph = snapshot.engine.graph();
        if !graph.enums.is_empty() {
            println!("\n--- Enums ---\n");
            graph.display_enums(&[]);
        }
        println!("--- Tables & Views (SQL -> {}) ---\n", language.label());
        graph.display_resources_as(&[], language);
        if !graph.routines.is_empty() {
            println!("--- Routines ---\n");
            graph.display_routines_as(&[], language);
            println!();
        }
        self.print_routes();
    }

    /// Print the tree of mounted routes.
    pub fn print_routes(&self) {
        let _ = self.write_routes(&mut std::io::stdout());
    }

    /// Write the tree of mounted routes with what each one answers.
    pub fn write_routes<W: Write + ?Sized>(&self, out: &mut W) -> std::io::Result<()> {
        let snapshot = self.state.snapshot();
        let graph = snapshot.engine.graph();

        let mut docs = Vec::new();
        let mut metadata = Vec::new();
        let mut health = Vec::new();
        // Schema, then its entries, both in mount order.
        let mut schemas: Vec<(&str, Vec<Entry<'_>>)> = Vec::new();
        for route in &snapshot.routes {
            match &route.action {
                Action::Docs
                | Action::Redoc
                | Action::Scalar
                | Action::Studio
                | Action::OpenApi => docs.push(route.path.as_str()),
                Action::OAuthRedirect => {}
                Action::Graph | Action::Schemas | Action::Metrics => {
                    metadata.push(route.path.as_str());
                }
                Action::Metadata(_) => {
                    if !metadata.iter().any(|path| path.starts_with("/dt/{")) {
                        metadata.push("/dt/{schema}/…");
                    }
                }
                Action::Health
                | Action::Live
                | Action::Ready
                | Action::Ping
                | Action::Cache
                | Action::Refresh => health.push(route.path.as_str()),
                Action::Collection(id)
                | Action::ItemRead(id)
                | Action::Create(id)
                | Action::Update(id)
                | Action::Delete(id)
                | Action::Query(id)
                | Action::Lookup(id)
                | Action::MutateRef(id)
                | Action::DeleteRef(id) => {
                    let entries = schema_entries(&mut schemas, &id.namespace);
                    match entries.iter_mut().find(|e| e.resource == Some(id)) {
                        Some(entry) => entry.routes.push(route),
                        None => entries.push(Entry {
                            resource: Some(id),
                            routes: vec![route],
                        }),
                    }
                }
                Action::Routine(_) | Action::Overloaded(_) => {
                    let schema = route.path.split('/').nth(1).unwrap_or_default();
                    schema_entries(&mut schemas, schema).push(Entry {
                        resource: None,
                        routes: vec![route],
                    });
                }
            }
        }

        let services: Vec<(&str, Vec<&str>)> =
            [("Docs", docs), ("Metadata", metadata), ("Health", health)]
                .into_iter()
                .filter(|(_, paths)| !paths.is_empty())
                .collect();
        let compact = graph.resources.len() > LIST_ALL_UP_TO && !self.state.options.list_all_routes;
        let width = snapshot
            .routes
            .iter()
            .map(|route| route.path.len())
            .max()
            .unwrap_or_default();

        writeln!(out, "{}", "--- Routes ---".bold())?;
        writeln!(out)?;
        for (n, (label, paths)) in services.iter().enumerate() {
            let last = schemas.is_empty() && n + 1 == services.len();
            writeln!(
                out,
                "{} {:<9} {}",
                branch(last),
                label.bold(),
                paths.join("  ").dimmed()
            )?;
        }
        for (n, (schema, entries)) in schemas.iter().enumerate() {
            let last_schema = n + 1 == schemas.len();
            writeln!(out, "{} {}", branch(last_schema), schema.cyan().bold())?;
            let indent = trunk(last_schema);
            for (m, entry) in entries.iter().enumerate() {
                let last_entry = m + 1 == entries.len();
                let resource = entry.resource.and_then(|id| {
                    graph
                        .resources
                        .iter()
                        .find(|r| r.resource_id(&graph.source) == *id)
                });
                let Some(resource) = resource else {
                    // A routine is a single route.
                    for route in &entry.routes {
                        write_route(out, indent, branch(last_entry), route, width)?;
                    }
                    continue;
                };
                let kind = if resource.is_view { "VIEW" } else { "TABLE" };
                let key: Vec<&str> = resource
                    .identity_spec
                    .components
                    .iter()
                    .map(|part| part.name.as_str())
                    .collect();
                let key = if key.is_empty() {
                    String::new()
                } else {
                    format!("  key: {}", key.join(", "))
                };
                write!(
                    out,
                    "{indent}{} {} {}{}",
                    branch(last_entry),
                    resource.name.cyan(),
                    kind.dimmed(),
                    key.dimmed()
                )?;
                if compact {
                    let mut verbs: Vec<&str> = Vec::new();
                    for route in &entry.routes {
                        let verb = verb(&route.action);
                        if !verbs.contains(&verb) {
                            verbs.push(verb);
                        }
                    }
                    writeln!(out, "  {}", verbs.join(" ").green())?;
                    continue;
                }
                writeln!(out)?;
                let below = format!("{indent}{}", trunk(last_entry));
                for (r, route) in entry.routes.iter().enumerate() {
                    write_route(
                        out,
                        &below,
                        branch(r + 1 == entry.routes.len()),
                        route,
                        width,
                    )?;
                }
            }
        }
        if compact {
            writeln!(
                out,
                "{}",
                "One line per resource; set all_routes to list every route.".dimmed()
            )?;
        }
        writeln!(out)
    }
}

struct Entry<'a> {
    /// `None` for a routine.
    resource: Option<&'a ResourceId>,
    routes: Vec<&'a Route>,
}

fn schema_entries<'s, 'a>(
    schemas: &'s mut Vec<(&'a str, Vec<Entry<'a>>)>,
    name: &'a str,
) -> &'s mut Vec<Entry<'a>> {
    let at = schemas
        .iter()
        .position(|(schema, _)| *schema == name)
        .unwrap_or_else(|| {
            schemas.push((name, Vec::new()));
            schemas.len() - 1
        });
    &mut schemas[at].1
}

fn branch(last: bool) -> &'static str {
    if last { "└──" } else { "├──" }
}

fn trunk(last: bool) -> &'static str {
    if last { "    " } else { "│   " }
}

fn write_route<W: Write + ?Sized>(
    out: &mut W,
    indent: &str,
    branch: &str,
    route: &Route,
    width: usize,
) -> std::io::Result<()> {
    let method = format!("{:<7}", route.method.as_str());
    let method = match route.method {
        Method::GET => method.green().to_string(),
        Method::POST => method.yellow().to_string(),
        Method::DELETE => method.red().to_string(),
        _ => method.blue().to_string(),
    };
    writeln!(
        out,
        "{indent}{branch} {method} {:<width$}  {}",
        route.path,
        answers(&route.action).dimmed()
    )
}

/// Success status and shape, and the status of a missing record.
fn answers(action: &Action) -> &'static str {
    match action {
        Action::Collection(_) => "200 row[]",
        Action::ItemRead(_) | Action::Update(_) | Action::Lookup(_) | Action::MutateRef(_) => {
            "200 row · 404"
        }
        Action::Create(_) => "201 row",
        Action::Delete(_) | Action::DeleteRef(_) => "204 · 404",
        Action::Overloaded(_) => "409 choose a signature",
        _ => "200",
    }
}

fn verb(action: &Action) -> &'static str {
    match action {
        Action::Collection(_) => "list",
        Action::ItemRead(_) => "read",
        Action::Create(_) => "create",
        Action::Update(_) => "update",
        Action::Delete(_) => "delete",
        Action::Query(_) => "query",
        Action::Lookup(_) => "lookup",
        Action::MutateRef(_) => "update-by-ref",
        _ => "delete-by-ref",
    }
}
