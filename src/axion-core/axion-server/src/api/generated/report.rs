//! The startup report: what was read, what can be called, and how much of each.
//!
//! The route tree is drawn from the mounted routes, so exclusions, read-only mode and disabled
//! features show as they are.

use super::{
    GeneratedApi,
    router::{Action, Route},
};
use axion_db::{
    Language, Paint,
    contract::{ResourceId, Routine, SchemaGraph},
    heading,
    naming::TypeNames,
    routine_result, styles,
};
use axum::http::Method;
use owo_colors::Style;
use std::io::Write;

/// With more resources than this, columns and routes are summarized unless `full_report` is set.
const LIST_ALL_UP_TO: usize = 10;

impl GeneratedApi {
    /// Print enums, tables and views, routines, triggers and the route tree, with Rust types.
    pub fn print_details(&self) {
        self.print_details_as(Language::Rust);
    }

    /// [`Self::print_details`] with the types of another language.
    pub fn print_details_as(&self, language: Language) {
        let snapshot = self.state.snapshot();
        let graph = snapshot.engine.graph();
        let compact = self.compact(graph);
        if !graph.enums.is_empty() {
            println!("\n{}\n", heading("Enums", ""));
            graph.display_enums(&[]);
        }
        let note = format!("SQL → {}", language.label());
        println!("{}\n", heading("Tables & Views", &note));
        if compact {
            graph.display_resource_list_as(&[], language);
        } else {
            graph.display_resources_as(&[], language);
        }
        if graph.routines.iter().any(|r| r.object_type != "trigger") {
            println!("{}\n", heading("Routines", &note));
            graph.display_routines_as(&[], language);
            println!();
        }
        if !graph.triggers.is_empty() {
            println!("{}\n", heading("Triggers", ""));
            graph.display_triggers(&[]);
        }
        let _ = self.write_routes_as(&mut std::io::stdout(), language);
    }

    /// Print the tree of mounted routes.
    pub fn print_routes(&self) {
        let _ = self.write_routes(&mut std::io::stdout());
    }

    /// Write the tree of mounted routes with what each one answers, as `row`.
    pub fn write_routes<W: Write + ?Sized>(&self, out: &mut W) -> std::io::Result<()> {
        self.write_routes_as(out, Language::Rust)
    }

    /// [`Self::write_routes`] naming the types that `language`'s generator declares.
    pub fn write_routes_as<W: Write + ?Sized>(
        &self,
        out: &mut W,
        language: Language,
    ) -> std::io::Result<()> {
        let snapshot = self.state.snapshot();
        let graph = snapshot.engine.graph();
        let names = (language != Language::Rust).then(|| TypeNames::for_graph(graph));
        let tree = Tree::collect(&snapshot.routes);
        let compact = self.compact(graph);
        let ctx = Context {
            compact,
            graph,
            names: names.as_ref(),
            language,
            path_width: snapshot
                .routes
                .iter()
                .map(|route| route.path.len())
                .max()
                .unwrap_or_default()
                .min(56),
        };

        let note = format!("{} mounted", snapshot.routes.len());
        writeln!(out, "{}\n", heading("Routes", &note))?;
        let services: Vec<_> = [
            ("Docs", &tree.docs),
            ("Metadata", &tree.metadata),
            ("Health", &tree.health),
        ]
        .into_iter()
        .filter(|(_, paths)| !paths.is_empty())
        .collect();
        for (n, (label, paths)) in services.iter().enumerate() {
            let last = tree.schemas.is_empty() && n + 1 == services.len();
            writeln!(
                out,
                "{} {} {}",
                branch(last),
                format!("{label:<9}").paint(styles::heading()),
                paths.join("  ").paint(styles::kind())
            )?;
        }
        for (n, schema) in tree.schemas.iter().enumerate() {
            let last_schema = n + 1 == tree.schemas.len();
            writeln!(
                out,
                "{} {}",
                branch(last_schema),
                schema.name.paint(styles::schema().bold())
            )?;
            let indent = trunk(last_schema);
            let entries = schema.resources.len() + schema.routines.len();
            let name_width = schema
                .resources
                .iter()
                .map(|(id, _)| id.name.len())
                .chain(schema.routines.iter().map(|f| f.name.len()))
                .max()
                .unwrap_or_default()
                .min(32);
            let key_width = schema
                .resources
                .iter()
                .filter_map(|(id, _)| {
                    graph
                        .resources
                        .iter()
                        .find(|r| r.resource_id(&graph.source) == **id)
                })
                .map(|r| {
                    let keys: Vec<&str> = r
                        .identity_spec
                        .components
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect();
                    if keys.is_empty() {
                        0
                    } else {
                        4 + keys.join(", ").len()
                    }
                })
                .max()
                .unwrap_or_default();
            for (m, (id, routes)) in schema.resources.iter().enumerate() {
                let last = m + 1 == entries;
                ctx.write_resource(out, (&indent, last), id, routes, (name_width, key_width))?;
            }
            for (m, family) in schema.routines.iter().enumerate() {
                let last = schema.resources.len() + m + 1 == entries;
                ctx.write_family(out, (&indent, last), family, name_width)?;
            }
        }
        if compact {
            writeln!(
                out,
                "\n{}",
                "One line per table and routine · set full_report to list every column and route"
                    .paint(styles::note())
            )?;
        }
        writeln!(out)
    }

    fn compact(&self, graph: &SchemaGraph) -> bool {
        graph.resources.len() > LIST_ALL_UP_TO && !self.state.options.full_report
    }
}

/// The mounted routes, grouped for printing.
#[derive(Default)]
struct Tree<'a> {
    docs: Vec<&'a str>,
    metadata: Vec<&'a str>,
    health: Vec<&'a str>,
    schemas: Vec<SchemaRoutes<'a>>,
}

struct SchemaRoutes<'a> {
    name: &'a str,
    /// In mount order.
    resources: Vec<(&'a ResourceId, Vec<&'a Route>)>,
    routines: Vec<Family<'a>>,
}

/// One routine name: a single route, or an overloaded name and its signatures.
struct Family<'a> {
    name: &'a str,
    prefix: &'a str,
    /// The route that picks a signature, when the name is overloaded.
    chooser: Option<&'a Route>,
    signatures: Vec<(&'a Route, usize)>,
}

impl<'a> Tree<'a> {
    fn collect(routes: &'a [Route]) -> Self {
        let mut tree = Tree::default();
        for route in routes {
            match &route.action {
                Action::Docs
                | Action::Redoc
                | Action::Scalar
                | Action::Studio
                | Action::OpenApi => {
                    tree.docs.push(&route.path);
                }
                Action::OAuthRedirect => {}
                Action::Graph | Action::Schemas | Action::Metrics => {
                    tree.metadata.push(&route.path)
                }
                Action::Metadata(_) => {
                    if !tree.metadata.contains(&"/dt/{schema}/…") {
                        tree.metadata.push("/dt/{schema}/…");
                    }
                }
                Action::Health
                | Action::Live
                | Action::Ready
                | Action::Ping
                | Action::Cache
                | Action::Refresh => tree.health.push(&route.path),
                Action::Collection(id)
                | Action::ItemRead(id)
                | Action::Create(id)
                | Action::Update(id)
                | Action::Delete(id)
                | Action::Query(id)
                | Action::Lookup(id)
                | Action::MutateRef(id)
                | Action::DeleteRef(id) => {
                    let resources = &mut tree.schema(&id.namespace).resources;
                    match resources.iter_mut().find(|(known, _)| *known == id) {
                        Some((_, list)) => list.push(route),
                        None => resources.push((id, vec![route])),
                    }
                }
                Action::Overloaded(_) | Action::Routine(_) => {
                    // `/<schema>/<fn|proc>/<name>[/<signature>]`
                    let mut parts = route.path.split('/').skip(1);
                    let (schema, prefix, name) = (
                        parts.next().unwrap_or_default(),
                        parts.next().unwrap_or_default(),
                        parts.next().unwrap_or_default(),
                    );
                    let families = &mut tree.schema(schema).routines;
                    let at = families
                        .iter()
                        .position(|f| f.name == name && f.prefix == prefix)
                        .unwrap_or_else(|| {
                            families.push(Family {
                                name,
                                prefix,
                                chooser: None,
                                signatures: Vec::new(),
                            });
                            families.len() - 1
                        });
                    match &route.action {
                        Action::Routine(index) => families[at].signatures.push((route, *index)),
                        _ => families[at].chooser = Some(route),
                    }
                }
            }
        }
        tree
    }

    fn schema(&mut self, name: &'a str) -> &mut SchemaRoutes<'a> {
        let at = self
            .schemas
            .iter()
            .position(|s| s.name == name)
            .unwrap_or_else(|| {
                self.schemas.push(SchemaRoutes {
                    name,
                    resources: Vec::new(),
                    routines: Vec::new(),
                });
                self.schemas.len() - 1
            });
        &mut self.schemas[at]
    }
}

struct Context<'a> {
    graph: &'a SchemaGraph,
    names: Option<&'a TypeNames>,
    language: Language,
    path_width: usize,
    compact: bool,
}

impl Context<'_> {
    fn write_resource<W: Write + ?Sized>(
        &self,
        out: &mut W,
        (indent, last): (&str, bool),
        id: &ResourceId,
        routes: &[&Route],
        (name_width, key_width): (usize, usize),
    ) -> std::io::Result<()> {
        let compact = self.compact;
        let resource = self
            .graph
            .resources
            .iter()
            .find(|r| r.resource_id(&self.graph.source) == *id);
        let kind = if resource.is_some_and(|r| r.is_view) {
            "VIEW"
        } else {
            "TABLE"
        };
        let keys = resource
            .map(|r| {
                r.identity_spec
                    .components
                    .iter()
                    .map(|c| c.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let key = if keys.is_empty() {
            String::new()
        } else {
            format!("key {keys}")
        };
        let head = format!(
            "{indent}{} {} {}",
            branch(last),
            format!("{:<name_width$}", id.name).paint(styles::name()),
            format!("{kind:<5}").paint(styles::kind()),
        );
        if compact {
            // What can be done, in a fixed order, colored as the methods that do it.
            let verbs: [Verb; 4] = [
                ("read", Method::GET, |a: &Action| {
                    matches!(a, Action::Collection(_) | Action::ItemRead(_))
                }),
                ("create", Method::POST, |a: &Action| {
                    matches!(a, Action::Create(_))
                }),
                ("update", Method::PATCH, |a: &Action| {
                    matches!(a, Action::Update(_) | Action::MutateRef(_))
                }),
                ("delete", Method::DELETE, |a: &Action| {
                    matches!(a, Action::Delete(_) | Action::DeleteRef(_))
                }),
            ];
            let can: Vec<String> = verbs
                .iter()
                .filter(|(_, _, is)| routes.iter().any(|r| is(&r.action)))
                .map(|(verb, method, _)| verb.paint(method_style(method)))
                .collect();
            return writeln!(
                out,
                "{head} {}  {}  {}",
                format!("{key:<key_width$}").paint(styles::kind()),
                can.join(&" · ".paint(styles::kind())),
                format!("{} routes", routes.len()).paint(styles::note())
            );
        }
        writeln!(out, "{head} {}", key.paint(styles::kind()))?;
        let row = self
            .names
            .and_then(|names| names.resource(id))
            .map_or_else(|| "row".to_owned(), |names| names.row.clone());
        let below = format!("{indent}{}", trunk(last));
        for (n, route) in routes.iter().enumerate() {
            let (status, ty, missing) = answers(&route.action, &row);
            self.write_route(
                out,
                (&below, n + 1 == routes.len()),
                route,
                status,
                &ty,
                missing,
            )?;
        }
        Ok(())
    }

    fn write_family<W: Write + ?Sized>(
        &self,
        out: &mut W,
        (indent, last): (&str, bool),
        family: &Family<'_>,
        name_width: usize,
    ) -> std::io::Result<()> {
        let compact = self.compact;
        let kind = if family.prefix == "proc" {
            "PROC"
        } else {
            "FN"
        };
        if compact {
            let returns = match family.signatures.as_slice() {
                [(_, index)] if family.chooser.is_none() => format!(
                    "→ {}",
                    self.result(&self.graph.routines[*index])
                        .paint(styles::native())
                ),
                signatures => format!("{} overloads", signatures.len()).paint(styles::note()),
            };
            return writeln!(
                out,
                "{indent}{} {} {}  {returns}",
                branch(last),
                format!("{:<name_width$}", family.name).paint(styles::routine()),
                format!("{kind:<5}").paint(styles::kind()),
            );
        }
        match family.chooser {
            None => {
                for (route, index) in &family.signatures {
                    let ty = self.result(&self.graph.routines[*index]);
                    self.write_route(out, (indent, last), route, "200", &ty, false)?;
                }
                Ok(())
            }
            Some(chooser) => {
                self.write_route(
                    out,
                    (indent, last),
                    chooser,
                    "409",
                    &format!("{} overloads, pick one", family.signatures.len()),
                    false,
                )?;
                let below = format!("{indent}{}", trunk(last));
                for (n, (route, index)) in family.signatures.iter().enumerate() {
                    let routine = &self.graph.routines[*index];
                    let ty = format!(
                        "{} {}",
                        self.result(routine),
                        format!("({})", routine.identity_arguments).paint(styles::note())
                    );
                    let last = n + 1 == family.signatures.len();
                    self.write_route(out, (&below, last), route, "200", &ty, false)?;
                }
                Ok(())
            }
        }
    }

    fn result(&self, routine: &Routine) -> String {
        routine_result(routine, self.language)
    }

    fn write_route<W: Write + ?Sized>(
        &self,
        out: &mut W,
        (indent, last): (&str, bool),
        route: &Route,
        status: &str,
        ty: &str,
        missing: bool,
    ) -> std::io::Result<()> {
        let width = self.path_width;
        let status = match status.as_bytes().first() {
            Some(b'2') => status.paint(Style::new().green()),
            Some(b'4') => status.paint(Style::new().yellow()),
            _ => status.to_owned(),
        };
        let missing = if missing {
            format!("  {}", "404".paint(styles::kind()))
        } else {
            String::new()
        };
        let ty = if ty.is_empty() {
            String::new()
        } else {
            format!(" {}", ty.paint(styles::native()))
        };
        writeln!(
            out,
            "{indent}{} {} {}  {status}{ty}{missing}",
            branch(last),
            format!("{:<7}", route.method.as_str()).paint(method_style(&route.method)),
            format!("{:<width$}", route.path).paint(Style::new()),
        )
    }
}

/// A verb of the compact tree, the method that colors it, and the routes that provide it.
type Verb = (&'static str, Method, fn(&Action) -> bool);

fn method_style(method: &Method) -> Style {
    match *method {
        Method::GET => Style::new().green().bold(),
        Method::POST => Style::new().yellow().bold(),
        Method::DELETE => Style::new().red().bold(),
        _ => Style::new().blue().bold(),
    }
}

fn branch(last: bool) -> String {
    if last { "└──" } else { "├──" }.paint(styles::kind())
}

fn trunk(last: bool) -> String {
    if last { "    " } else { "│   " }.paint(styles::kind())
}

/// Success status, type, and whether a missing record answers 404.
fn answers(action: &Action, row: &str) -> (&'static str, String, bool) {
    match action {
        Action::Collection(_) => ("200", format!("{row}[]"), false),
        Action::ItemRead(_) | Action::Update(_) | Action::Lookup(_) | Action::MutateRef(_) => {
            ("200", row.to_owned(), true)
        }
        Action::Create(_) => ("201", row.to_owned(), false),
        Action::Delete(_) | Action::DeleteRef(_) => ("204", String::new(), true),
        _ => ("200", String::new(), false),
    }
}
