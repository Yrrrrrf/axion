//! Pretty terminal formatting for [`SchemaGraph`] (matching `prism-py` / `ModelManager` output).
use crate::contract::{Column, EnumInfo, LogicalType, Resource, Routine, SchemaGraph};
use comfy_table::{Attribute, Cell, CellAlignment, Color, Table};
use owo_colors::OwoColorize;
use std::collections::BTreeSet;

/// Maps a [`LogicalType`] (with optional SQL type hint and enum name) to its Rust equivalent.
pub fn rust_type_name(ty: &LogicalType, sql_hint: Option<&str>, enum_name: Option<&str>) -> String {
    let base = if let Some(name) = enum_name {
        name.to_owned()
    } else {
        let sql = sql_hint
            .or(ty.native.as_deref())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match ty.kind.as_str() {
            "integer" => match sql.as_str() {
                "smallint" | "int2" | "smallserial" => "i16".into(),
                "integer" | "int" | "int4" | "serial" => "i32".into(),
                _ => "i64".into(),
            },
            "number" => match sql.as_str() {
                "real" | "float4" => "f32".into(),
                _ => "f64".into(),
            },
            "decimal" => "Decimal".into(),
            "boolean" => "bool".into(),
            "string" => "String".into(),
            "uuid" => "Uuid".into(),
            "date" => "NaiveDate".into(),
            "time" => "NaiveTime".into(),
            "datetime" => {
                if sql.contains("without time zone") {
                    "NaiveDateTime".into()
                } else {
                    "DateTime<Utc>".into()
                }
            }
            "duration" => "PgInterval".into(),
            "binary" => "Vec<u8>".into(),
            "json" | "object" => "serde_json::Value".into(),
            "enum" => ty
                .native
                .as_deref()
                .map(|s| s.rsplit('.').next().unwrap_or(s).to_owned())
                .unwrap_or_else(|| "Enum".into()),
            "array" => {
                let inner = ty
                    .element
                    .as_deref()
                    .map(|el| rust_type_name(el, None, None))
                    .unwrap_or_else(|| "serde_json::Value".into());
                format!("Vec<{inner}>")
            }
            _ => "serde_json::Value".into(),
        }
    };

    if ty.nullable {
        format!("Option<{base}>")
    } else {
        base
    }
}

fn column_rust_type(col: &Column) -> String {
    let mut ty = col.logical_type.clone();
    ty.nullable = col.is_nullable;
    rust_type_name(
        &ty,
        Some(col.sql_type.as_str()),
        col.enum_info.as_ref().map(|e| e.name.as_str()),
    )
}

impl SchemaGraph {
    /// Prints a colorized per-schema summary table of tables, views, enums, routines, and triggers.
    pub fn display_summary(&self) {
        let mut schemas: BTreeSet<&str> = self.namespaces.iter().map(String::as_str).collect();
        for resource in &self.resources {
            schemas.insert(resource.schema.as_str());
        }
        for en in &self.enums {
            schemas.insert(en.schema.as_str());
        }
        for routine in &self.routines {
            schemas.insert(routine.schema.as_str());
        }
        for trigger in &self.triggers {
            schemas.insert(trigger.schema.as_str());
        }

        let mut table = Table::new();
        table
            .load_preset(comfy_table::presets::UTF8_BORDERS_ONLY)
            .set_header(vec![
                Cell::new("Schema").add_attribute(Attribute::Bold),
                Cell::new("Tables").add_attribute(Attribute::Bold),
                Cell::new("Views").add_attribute(Attribute::Bold),
                Cell::new("Enums").add_attribute(Attribute::Bold),
                Cell::new("Functions").add_attribute(Attribute::Bold),
                Cell::new("Procedures").add_attribute(Attribute::Bold),
                Cell::new("Triggers").add_attribute(Attribute::Bold),
                Cell::new("Total").add_attribute(Attribute::Bold),
            ]);

        let mut total_tables = 0usize;
        let mut total_views = 0usize;
        let mut total_enums = 0usize;
        let mut total_functions = 0usize;
        let mut total_procedures = 0usize;
        let mut total_triggers = 0usize;

        for schema in schemas {
            let tables_count = self
                .resources
                .iter()
                .filter(|r| r.schema == schema && !r.is_view)
                .count();
            let views_count = self
                .resources
                .iter()
                .filter(|r| r.schema == schema && r.is_view)
                .count();
            let enums_count = self.enums.iter().filter(|e| e.schema == schema).count();
            let functions_count = self
                .routines
                .iter()
                .filter(|r| r.schema == schema && r.object_type == "function")
                .count();
            let procedures_count = self
                .routines
                .iter()
                .filter(|r| r.schema == schema && r.object_type == "procedure")
                .count();
            let triggers_count = self.triggers.iter().filter(|t| t.schema == schema).count();

            let row_total = tables_count
                + views_count
                + enums_count
                + functions_count
                + procedures_count
                + triggers_count;

            total_tables += tables_count;
            total_views += views_count;
            total_enums += enums_count;
            total_functions += functions_count;
            total_procedures += procedures_count;
            total_triggers += triggers_count;

            table.add_row(vec![
                Cell::new(schema).fg(Color::Cyan),
                Cell::new(tables_count)
                    .set_alignment(CellAlignment::Right)
                    .fg(Color::Blue),
                Cell::new(views_count)
                    .set_alignment(CellAlignment::Right)
                    .fg(Color::Green),
                Cell::new(enums_count)
                    .set_alignment(CellAlignment::Right)
                    .fg(Color::Magenta),
                Cell::new(functions_count)
                    .set_alignment(CellAlignment::Right)
                    .fg(Color::Red),
                Cell::new(procedures_count)
                    .set_alignment(CellAlignment::Right)
                    .fg(Color::Yellow),
                Cell::new(triggers_count)
                    .set_alignment(CellAlignment::Right)
                    .fg(Color::DarkYellow),
                Cell::new(row_total)
                    .set_alignment(CellAlignment::Right)
                    .add_attribute(Attribute::Bold),
            ]);
        }

        let grand_total = total_tables
            + total_views
            + total_enums
            + total_functions
            + total_procedures
            + total_triggers;

        table.add_row(vec![
            Cell::new("TOTAL").add_attribute(Attribute::Bold),
            Cell::new(total_tables)
                .set_alignment(CellAlignment::Right)
                .fg(Color::Blue)
                .add_attribute(Attribute::Bold),
            Cell::new(total_views)
                .set_alignment(CellAlignment::Right)
                .fg(Color::Green)
                .add_attribute(Attribute::Bold),
            Cell::new(total_enums)
                .set_alignment(CellAlignment::Right)
                .fg(Color::Magenta)
                .add_attribute(Attribute::Bold),
            Cell::new(total_functions)
                .set_alignment(CellAlignment::Right)
                .fg(Color::Red)
                .add_attribute(Attribute::Bold),
            Cell::new(total_procedures)
                .set_alignment(CellAlignment::Right)
                .fg(Color::Yellow)
                .add_attribute(Attribute::Bold),
            Cell::new(total_triggers)
                .set_alignment(CellAlignment::Right)
                .fg(Color::DarkYellow)
                .add_attribute(Attribute::Bold),
            Cell::new(grand_total)
                .set_alignment(CellAlignment::Right)
                .add_attribute(Attribute::Bold),
        ]);

        println!();
        println!(
            "{} {} structs, {} relationships",
            "Prism schema ready:".green().bold(),
            self.resources.len(),
            self.relationships.len()
        );
        println!("{table}");
    }

    /// Prints discovered PostgreSQL enums for the selected schemas (empty = all).
    pub fn display_enums(&self, schemas: &[&str]) {
        let mut enums: Vec<&EnumInfo> = self
            .enums
            .iter()
            .filter(|e| schemas.is_empty() || schemas.contains(&e.schema.as_str()))
            .collect();
        enums.sort_by(|a, b| a.schema.cmp(&b.schema).then(a.name.cmp(&b.name)));

        for en in enums {
            println!(
                "  {}.{} {}",
                en.schema.cyan(),
                en.name.yellow().bold(),
                format!("({})", en.values.join(", ")).dimmed()
            );
        }
        if !self.enums.is_empty() {
            println!();
        }
    }

    /// Prints detailed table and view column definitions (SQL type + Rust type + PK/FK/enum flags).
    pub fn display_resources(&self, schemas: &[&str]) {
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

        for resource in resources {
            let kind = if resource.is_view { "VIEW" } else { "TABLE" };
            println!(
                "  {}.{} {}",
                resource.schema.cyan(),
                resource.name.cyan().bold(),
                format!("({kind})").dimmed()
            );
            for col in &resource.columns {
                let nullable = if col.is_nullable {
                    " ".to_string()
                } else {
                    "*".red().to_string()
                };
                let rust_ty = column_rust_type(col);
                let mut flags = Vec::new();
                if col.is_pk {
                    flags.push("PK".green().bold().to_string());
                }
                if let Some(fk) = &col.foreign_key {
                    flags.push(
                        format!("FK -> {}.{}", fk.schema, fk.table)
                            .cyan()
                            .to_string(),
                    );
                }
                if let Some(en) = &col.enum_info {
                    flags.push(format!("({})", en.values.join(", ")).yellow().to_string());
                }
                println!(
                    "    {:<24}{} {:<24} {:<24} {}",
                    col.name,
                    nullable,
                    col.sql_type.dimmed(),
                    rust_ty.magenta(),
                    flags.join(" ")
                );
            }
            println!();
        }
    }

    /// Prints discovered functions and procedures (with SQL + Rust parameter/return types).
    pub fn display_routines(&self, schemas: &[&str]) {
        let mut routines: Vec<&Routine> = self
            .routines
            .iter()
            .filter(|r| schemas.is_empty() || schemas.contains(&r.schema.as_str()))
            .collect();
        routines.sort_by(|a, b| a.schema.cmp(&b.schema).then(a.name.cmp(&b.name)));

        for routine in routines {
            let params: Vec<String> = routine
                .parameters
                .iter()
                .map(|p| {
                    let rs = rust_type_name(&p.logical_type, Some(&p.r#type), None);
                    if p.has_default {
                        format!("{}: {} ({}) = ...", p.name, p.r#type, rs)
                    } else {
                        format!("{}: {} ({})", p.name, p.r#type, rs)
                    }
                })
                .collect();
            let sql_ret = routine.return_type.as_deref().unwrap_or("void");
            let rs_ret = if sql_ret == "void" {
                "()".to_owned()
            } else {
                rust_type_name(&routine.result_type, Some(sql_ret), None)
            };
            println!(
                "  {}.{}({}) -> {} {} {}",
                routine.schema.cyan(),
                routine.name.yellow().bold(),
                params.join(", ").dimmed(),
                sql_ret.dimmed(),
                rs_ret.magenta(),
                format!("[{}]", routine.object_type).dimmed()
            );
        }
    }
}
