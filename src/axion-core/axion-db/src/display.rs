//! Terminal report of a [`SchemaGraph`]: enums, tables and views, routines, triggers and counts.
//!
//! Styling follows one scheme everywhere: names cyan, types magenta, SQL and kinds dim, keys
//! green, references and notes italic. Colors are dropped when not writing to a terminal or
//! when `NO_COLOR` is set; `CLICOLOR_FORCE` keeps them, for a launcher that forwards the output.

use crate::{
    Language,
    contract::{Column, EnumInfo, Resource, Routine, RoutineParameter, SchemaGraph},
    naming::TypeNames,
};
use comfy_table::{Attribute, Cell, CellAlignment, Color, Table};
use owo_colors::{OwoColorize, Style};
use std::{
    collections::BTreeSet,
    fmt::Display,
    io::{IsTerminal, Write},
    sync::OnceLock,
};

/// Signatures longer than this put each parameter on its own line.
const WRAP_AT: usize = 100;
/// Enum values shown before the rest are counted instead.
const ENUM_VALUES_SHOWN: usize = 8;

/// Whether the report is styled.
pub fn color_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let var = |name| std::env::var(name).unwrap_or_default();
        if !var("CLICOLOR_FORCE").is_empty() && var("CLICOLOR_FORCE") != "0" {
            true
        } else if !var("NO_COLOR").is_empty() {
            false
        } else {
            std::io::stdout().is_terminal() || std::io::stderr().is_terminal()
        }
    })
}

/// Apply a style when the report is styled.
pub trait Paint {
    fn paint(&self, style: Style) -> String;
}

impl<T: Display> Paint for T {
    fn paint(&self, style: Style) -> String {
        if color_enabled() {
            self.style(style).to_string()
        } else {
            self.to_string()
        }
    }
}

/// The styles of the report, shared with the route tree.
pub mod styles {
    use owo_colors::Style;

    pub fn heading() -> Style {
        Style::new().bold()
    }
    pub fn note() -> Style {
        Style::new().dimmed().italic()
    }
    pub fn schema() -> Style {
        Style::new().cyan()
    }
    pub fn name() -> Style {
        Style::new().cyan().bold()
    }
    pub fn kind() -> Style {
        Style::new().dimmed()
    }
    pub fn sql() -> Style {
        Style::new().dimmed()
    }
    pub fn native() -> Style {
        Style::new().magenta()
    }
    pub fn generated() -> Style {
        Style::new().magenta().bold()
    }
    pub fn key() -> Style {
        Style::new().green().bold()
    }
    pub fn reference() -> Style {
        Style::new().blue().italic()
    }
    pub fn routine() -> Style {
        Style::new().yellow().bold()
    }
    pub fn values() -> Style {
        Style::new().yellow().italic()
    }
    pub fn required() -> Style {
        Style::new().red()
    }
}

/// A section heading: `Title  note`.
pub fn heading(title: &str, note: &str) -> String {
    let note = if note.is_empty() {
        String::new()
    } else {
        format!("  {}", note.paint(styles::note()))
    };
    format!("{}{note}", title.paint(styles::heading().underline()))
}

/// `text` padded to `width` visible characters, then styled.
fn padded(text: &str, width: usize, style: Style) -> String {
    format!("{text:<width$}").paint(style)
}

fn width<'a>(items: impl Iterator<Item = &'a str>, cap: usize) -> usize {
    items.map(|s| s.chars().count()).max().unwrap_or(0).min(cap)
}

impl SchemaGraph {
    /// Prints the per-schema counts of tables, views, enums, routines and triggers.
    pub fn display_summary(&self) {
        let _ = self.write_summary_table(&mut std::io::stdout());
    }

    /// Like [`Self::display_summary`], to any writer.
    pub fn write_summary_table<W: Write + ?Sized>(&self, out: &mut W) -> std::io::Result<()> {
        let mut schemas: BTreeSet<&str> = self.namespaces.iter().map(String::as_str).collect();
        schemas.extend(self.resources.iter().map(|r| r.schema.as_str()));
        schemas.extend(self.enums.iter().map(|e| e.schema.as_str()));
        schemas.extend(self.routines.iter().map(|r| r.schema.as_str()));
        schemas.extend(self.triggers.iter().map(|t| t.schema.as_str()));

        let mut table = Table::new();
        if color_enabled() {
            table.enforce_styling();
        } else {
            table.force_no_tty();
        }
        let columns = [
            ("Tables", Color::Blue),
            ("Views", Color::Green),
            ("Enums", Color::Magenta),
            ("Functions", Color::Red),
            ("Procedures", Color::Yellow),
            ("Triggers", Color::DarkYellow),
        ];
        let mut header = vec![Cell::new("Schema").add_attribute(Attribute::Bold)];
        header.extend(
            columns
                .iter()
                .map(|(label, _)| Cell::new(label).add_attribute(Attribute::Bold)),
        );
        header.push(Cell::new("Total").add_attribute(Attribute::Bold));
        table
            .load_preset(comfy_table::presets::UTF8_BORDERS_ONLY)
            .set_header(header);

        let count = |schema: &str| {
            [
                self.resources
                    .iter()
                    .filter(|r| r.schema == schema && !r.is_view)
                    .count(),
                self.resources
                    .iter()
                    .filter(|r| r.schema == schema && r.is_view)
                    .count(),
                self.enums.iter().filter(|e| e.schema == schema).count(),
                self.routines
                    .iter()
                    .filter(|r| r.schema == schema && r.object_type == "function")
                    .count(),
                self.routines
                    .iter()
                    .filter(|r| r.schema == schema && r.object_type == "procedure")
                    .count(),
                self.triggers.iter().filter(|t| t.schema == schema).count(),
            ]
        };
        let row = |label: &str, counts: [usize; 6], total_row: bool| {
            let total: usize = counts.iter().sum();
            let empty = total == 0;
            let mut cells = vec![if empty {
                Cell::new(label).fg(Color::DarkGrey)
            } else if total_row {
                Cell::new(label).add_attribute(Attribute::Bold)
            } else {
                Cell::new(label).fg(Color::Cyan)
            }];
            for (n, (_, color)) in counts.iter().zip(columns) {
                // A zero is there to keep the grid, not to be read.
                let cell = Cell::new(n).set_alignment(CellAlignment::Right);
                let cell = if *n == 0 {
                    cell.fg(Color::DarkGrey)
                } else {
                    cell.fg(color)
                };
                cells.push(if total_row {
                    cell.add_attribute(Attribute::Bold)
                } else {
                    cell
                });
            }
            let total = Cell::new(total).set_alignment(CellAlignment::Right);
            cells.push(if empty {
                total.fg(Color::DarkGrey)
            } else {
                total.add_attribute(Attribute::Bold)
            });
            cells
        };

        let mut totals = [0usize; 6];
        for schema in schemas {
            let counts = count(schema);
            for (total, n) in totals.iter_mut().zip(counts) {
                *total += n;
            }
            table.add_row(row(schema, counts, false));
        }
        table.add_row(row("TOTAL", totals, true));

        writeln!(out)?;
        writeln!(
            out,
            "{}  {}",
            heading("Schema", ""),
            format!(
                "{} resources · {} relationships",
                self.resources.len(),
                self.relationships.len()
            )
            .paint(styles::note())
        )?;
        writeln!(out, "{table}")
    }

    /// Prints discovered enums for the selected schemas (empty = all).
    pub fn display_enums(&self, schemas: &[&str]) {
        let mut enums: Vec<&EnumInfo> = self
            .enums
            .iter()
            .filter(|e| schemas.is_empty() || schemas.contains(&e.schema.as_str()))
            .collect();
        enums.sort_by(|a, b| a.schema.cmp(&b.schema).then(a.name.cmp(&b.name)));
        let qualified: Vec<String> = enums
            .iter()
            .map(|e| format!("{}.{}", e.schema, e.name))
            .collect();
        let name_width = width(qualified.iter().map(String::as_str), 40);
        for (en, full) in enums.into_iter().zip(&qualified) {
            let mut values = en
                .values
                .iter()
                .take(ENUM_VALUES_SHOWN)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(" · ");
            if en.values.len() > ENUM_VALUES_SHOWN {
                values.push_str(&format!(" … +{}", en.values.len() - ENUM_VALUES_SHOWN));
            }
            let pad = " ".repeat(name_width.saturating_sub(full.chars().count()));
            println!(
                "  {}{}{}{pad}  {}",
                en.schema.paint(styles::schema()),
                ".".paint(styles::kind()),
                en.name.paint(styles::routine()),
                values.paint(styles::values())
            );
        }
        if !self.enums.is_empty() {
            println!();
        }
    }

    /// Prints every column of the tables and views, with Rust types.
    pub fn display_resources(&self, schemas: &[&str]) {
        self.display_resources_as(schemas, Language::Rust);
    }

    /// [`Self::display_resources`] with the types of another language. Other languages also
    /// show the row type their generator declares.
    pub fn display_resources_as(&self, schemas: &[&str], language: Language) {
        let names = (language != Language::Rust).then(|| TypeNames::for_graph(self));
        for resource in self.sorted_resources(schemas) {
            println!(
                "  {}{}{}  {}{}",
                resource.schema.paint(styles::schema()),
                ".".paint(styles::kind()),
                resource.name.paint(styles::name()),
                kind(resource).paint(styles::kind()),
                self.row_name(names.as_ref(), resource)
            );
            let columns = &resource.columns;
            let name_width = width(columns.iter().map(|c| c.name.as_str()), 28);
            let sql_width = width(columns.iter().map(|c| c.sql_type.as_str()), 24);
            let types: Vec<String> = columns
                .iter()
                .map(|c| short_union(language.column_type_name(c)))
                .collect();
            let type_width = width(types.iter().map(String::as_str), 28);
            for (col, ty) in columns.iter().zip(&types) {
                let required = if col.is_nullable {
                    " ".to_owned()
                } else {
                    "*".paint(styles::required())
                };
                println!(
                    "    {} {required} {}  {}  {}",
                    padded(&col.name, name_width, Style::new()),
                    padded(&col.sql_type, sql_width, styles::sql()),
                    padded(ty, type_width, styles::native()),
                    column_flags(col)
                );
            }
            println!();
        }
    }

    /// One line per table or view, for schemas too large to list every column.
    pub fn display_resource_list_as(&self, schemas: &[&str], language: Language) {
        let names = (language != Language::Rust).then(|| TypeNames::for_graph(self));
        let resources = self.sorted_resources(schemas);
        let name_width = width(resources.iter().map(|r| r.name.as_str()), 40);
        let rows: Vec<Option<&str>> = resources
            .iter()
            .map(|r| {
                names
                    .as_ref()
                    .and_then(|names| names.resource(&r.resource_id(&self.source)))
                    .map(|names| names.row.as_str())
            })
            .collect();
        let row_width = width(rows.iter().flatten().copied(), 48);
        let mut schema = "";
        for (resource, row) in resources.into_iter().zip(rows) {
            if resource.schema != schema {
                schema = &resource.schema;
                println!("  {}", schema.paint(styles::schema().bold()));
            }
            let keys: Vec<&str> = resource
                .identity_spec
                .components
                .iter()
                .map(|c| c.name.as_str())
                .collect();
            let refs: BTreeSet<&str> = resource
                .columns
                .iter()
                .filter_map(|c| c.foreign_key.as_ref())
                .map(|fk| fk.table.as_str())
                .collect();
            let mut details = vec![format!("{} columns", resource.columns.len())];
            if !keys.is_empty() {
                details.push(format!("key {}", keys.join(", ")));
            }
            let refs = if refs.is_empty() {
                String::new()
            } else {
                format!(
                    "  {}",
                    format!("→ {}", refs.into_iter().collect::<Vec<_>>().join(", "))
                        .paint(styles::reference())
                )
            };
            println!(
                "    {} {}{}  {}{refs}",
                padded(&resource.name, name_width, styles::name()),
                padded(kind(resource), 5, styles::kind()),
                row.map(|row| format!(
                    " {} {}",
                    "→".paint(styles::kind()),
                    padded(row, row_width, styles::generated())
                ))
                .unwrap_or_default(),
                details.join(" · ").paint(styles::note()),
            );
        }
        println!();
    }

    /// Prints the functions and procedures that can be called, with Rust types.
    pub fn display_routines(&self, schemas: &[&str]) {
        self.display_routines_as(schemas, Language::Rust);
    }

    /// [`Self::display_routines`] with the types of another language. Trigger functions are
    /// listed with their triggers instead: they cannot be called.
    pub fn display_routines_as(&self, schemas: &[&str], language: Language) {
        let mut routines: Vec<&Routine> = self
            .routines
            .iter()
            .filter(|r| r.object_type != "trigger")
            .filter(|r| schemas.is_empty() || schemas.contains(&r.schema.as_str()))
            .collect();
        routines.sort_by(|a, b| a.schema.cmp(&b.schema).then(a.name.cmp(&b.name)));

        for routine in routines {
            let params: Vec<(String, String)> = routine
                .parameters
                .iter()
                .filter(|p| is_input(p))
                .map(|p| parameter(p, language))
                .collect();
            let result = routine_result(routine, language);
            let mut notes = vec![routine.object_type.clone()];
            if routine.returns_set {
                notes.push("returns rows".into());
            }
            if !routine.supported {
                notes.push("not served".into());
            }
            let plain_len = routine.schema.len()
                + routine.name.len()
                + params
                    .iter()
                    .map(|(name, ty)| name.len() + ty.len() + 4)
                    .sum::<usize>()
                + result.len()
                + 8;
            let head = format!(
                "  {}{}{}",
                routine.schema.paint(styles::schema()),
                ".".paint(styles::kind()),
                routine.name.paint(styles::routine())
            );
            let rendered: Vec<String> = params
                .iter()
                .map(|(name, ty)| format!("{name}: {}", ty.paint(styles::native())))
                .collect();
            let tail = format!(
                " → {}  {}",
                result.paint(styles::native()),
                notes.join(" · ").paint(styles::note())
            );
            if plain_len <= WRAP_AT || rendered.len() < 2 {
                println!("{head}({}){tail}", rendered.join(", "));
            } else {
                println!("{head}(");
                for param in &rendered {
                    println!("      {param},");
                }
                println!("  ){tail}");
            }
        }
    }

    /// Prints each trigger with the table it watches, when it fires, and its function.
    pub fn display_triggers(&self, schemas: &[&str]) {
        let triggers: Vec<_> = self
            .triggers
            .iter()
            .filter(|t| schemas.is_empty() || schemas.contains(&t.schema.as_str()))
            .collect();
        let targets: Vec<String> = triggers
            .iter()
            .map(|t| format!("{}.{}", t.schema, t.resource))
            .collect();
        let target_width = width(targets.iter().map(String::as_str), 40);
        // A trigger runs its routine where it has one (PostgreSQL), else its own body.
        let functions: Vec<&str> = triggers
            .iter()
            .map(|trigger| {
                self.routines
                    .iter()
                    .find(|r| r.native_id == Some(trigger.routine_id))
                    .map_or(trigger.name.as_str(), |r| r.name.as_str())
            })
            .collect();
        let function_width = width(functions.iter().copied(), 40);
        for (trigger, function) in triggers.into_iter().zip(functions) {
            let target = format!("{}.{}", trigger.schema, trigger.resource);
            let disabled = if matches!(trigger.enabled.as_str(), "D" | "disabled") {
                format!("  {}", "disabled".paint(styles::note()))
            } else {
                String::new()
            };
            println!(
                "  {}  {} {}  {}{disabled}",
                padded(&target, target_width, styles::name()),
                "←".paint(styles::kind()),
                padded(function, function_width, styles::routine()),
                timing(&trigger.native).paint(styles::note())
            );
        }
        if !self.triggers.is_empty() {
            println!();
        }
    }

    fn sorted_resources(&self, schemas: &[&str]) -> Vec<&Resource> {
        let mut resources: Vec<&Resource> = self
            .resources
            .iter()
            .filter(|r| schemas.is_empty() || schemas.contains(&r.schema.as_str()))
            .collect();
        resources.sort_by(|a, b| {
            a.schema
                .cmp(&b.schema)
                .then(a.is_view.cmp(&b.is_view))
                .then(a.name.cmp(&b.name))
        });
        resources
    }

    fn row_name(&self, names: Option<&TypeNames>, resource: &Resource) -> String {
        names
            .and_then(|names| names.resource(&resource.resource_id(&self.source)))
            .map(|names| {
                format!(
                    " {} {}",
                    "→".paint(styles::kind()),
                    names.row.paint(styles::generated())
                )
            })
            .unwrap_or_default()
    }
}

fn kind(resource: &Resource) -> &'static str {
    if resource.is_view { "VIEW" } else { "TABLE" }
}

fn column_flags(col: &Column) -> String {
    let mut flags = Vec::new();
    if col.is_pk {
        flags.push("PK".paint(styles::key()));
    }
    if let Some(fk) = &col.foreign_key {
        flags.push(format!("→ {}.{}", fk.schema, fk.table).paint(styles::reference()));
    }
    if let Some(en) = &col.enum_info {
        flags.push(format!("enum {}", en.name).paint(styles::values()));
    }
    if col.generated {
        flags.push("generated".paint(styles::note()));
    }
    flags.join(" ")
}

fn is_input(p: &RoutineParameter) -> bool {
    !matches!(p.mode.to_ascii_uppercase().as_str(), "OUT" | "TABLE")
}

fn parameter(p: &RoutineParameter, language: Language) -> (String, String) {
    let mut ty = short_union(language.type_name(&p.logical_type, Some(&p.r#type), None));
    if p.has_default {
        ty.push_str(" = …");
    }
    (p.name.clone(), ty)
}

/// What a routine returns: a type, `()`/`void`, or the columns of the rows it returns.
pub fn routine_result(routine: &Routine, language: Language) -> String {
    let mut outputs: Vec<&str> = Vec::new();
    for field in routine
        .parameters
        .iter()
        .filter(|p| !is_input(p))
        .chain(&routine.output_fields)
    {
        if !outputs.contains(&field.name.as_str()) {
            outputs.push(&field.name);
        }
    }
    if !outputs.is_empty() {
        const SHOWN: usize = 3;
        let mut columns = outputs[..outputs.len().min(SHOWN)].join(", ");
        if outputs.len() > SHOWN {
            columns.push_str(&format!(", +{}", outputs.len() - SHOWN));
        }
        let what = if routine.returns_set { "rows" } else { "row" };
        return format!("{what}({columns})");
    }
    match routine.return_type.as_deref() {
        None | Some("void") => if language == Language::Rust {
            "()"
        } else {
            "void"
        }
        .to_owned(),
        Some(sql) => short_union(language.type_name(&routine.result_type, Some(sql), None)),
    }
}

/// A TypeScript union of more than three literals, shortened for the report:
/// `"a" | "b" | … +9 | null`. The enums block lists every value.
fn short_union(ty: String) -> String {
    const SHOWN: usize = 2;
    let parts: Vec<&str> = ty.split(" | ").collect();
    let (literals, rest): (Vec<&str>, Vec<&str>) =
        parts.into_iter().partition(|p| p.starts_with('"'));
    if literals.len() <= SHOWN + 1 {
        return ty;
    }
    let more = format!("… +{}", literals.len() - SHOWN);
    literals[..SHOWN]
        .iter()
        .copied()
        .chain(std::iter::once(more.as_str()))
        .chain(rest)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// `BEFORE UPDATE` from `CREATE TRIGGER name BEFORE UPDATE ON table ...`.
fn timing(native: &str) -> String {
    let upper = native.to_ascii_uppercase();
    let start = ["BEFORE ", "AFTER ", "INSTEAD OF "]
        .iter()
        .filter_map(|word| upper.find(&format!(" {word}")).map(|i| i + 1))
        .min();
    let end = upper.find(" ON ");
    match (start, end) {
        (Some(start), Some(end)) if start < end => native[start..end].to_owned(),
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::short_union;

    #[test]
    fn long_unions_are_shortened_for_the_report() {
        let long = r#""a" | "b" | "c" | "d" | "e" | null"#.to_owned();
        assert_eq!(short_union(long), r#""a" | "b" | … +3 | null"#);
        let three = r#""a" | "b" | "c""#.to_owned();
        assert_eq!(short_union(three.clone()), three);
        assert_eq!(short_union("string | null".to_owned()), "string | null");
    }
}
