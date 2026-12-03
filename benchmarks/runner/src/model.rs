//! Engine metadata, workload identifiers, JS baseline I/O, and diff rendering.

use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineId {
    Pgsql,
    Sqlserver,
    Sqlite,
    Turso,
    Surql,
}

impl EngineId {
    pub const ALL: [Self; 5] = [
        Self::Pgsql,
        Self::Sqlserver,
        Self::Sqlite,
        Self::Turso,
        Self::Surql,
    ];

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pgsql" | "postgres" | "postgresql" => Ok(Self::Pgsql),
            "sqlserver" | "mssql" => Ok(Self::Sqlserver),
            "sqlite" => Ok(Self::Sqlite),
            "turso" => Ok(Self::Turso),
            "surql" | "surreal" | "surrealql" | "surrealdb" => Ok(Self::Surql),
            other => Err(format!(
                "unknown engine `{other}` (expected one of: pgsql, sqlserver, sqlite, turso, surql, all)"
            )),
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Pgsql => "pgsql",
            Self::Sqlserver => "sqlserver",
            Self::Sqlite => "sqlite",
            Self::Turso => "turso",
            Self::Surql => "surql",
        }
    }

    pub fn meta(self) -> EngineMeta {
        match self {
            Self::Pgsql => EngineMeta {
                name: "PostgreSQL 19",
                short_name: "PostgreSQL",
                driver: "axion-postgres",
                color: "#38bdf8",
            },
            Self::Sqlserver => EngineMeta {
                name: "SQL Server 2025",
                short_name: "SQL Server",
                driver: "axion-mssql",
                color: "#fb923c",
            },
            Self::Sqlite => EngineMeta {
                name: "SQLite 3.54",
                short_name: "SQLite",
                driver: "axion-sqlite",
                color: "#34d399",
            },
            Self::Turso => EngineMeta {
                name: "Turso 0.8.4",
                short_name: "Turso",
                driver: "axion-turso",
                color: "#f472b6",
            },
            Self::Surql => EngineMeta {
                name: "SurrealDB 4.0.1 (ws, pool=8)",
                short_name: "SurrealDB",
                driver: "axion-surrealql",
                color: "#facc15",
            },
        }
    }
}

pub struct EngineMeta {
    pub name: &'static str,
    pub short_name: &'static str,
    pub driver: &'static str,
    pub color: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkloadId {
    Ping,
    Openapi,
    Schemas,
    PkLookup,
    RoomFull,
    RoomProj,
    CourseDecimal,
    ExpandD1,
    ExpandD2,
    ViewCurrent,
    RoutineCredits,
    RefreshLoad,
}

impl WorkloadId {
    pub const ALL: [Self; 12] = [
        Self::Ping,
        Self::Openapi,
        Self::Schemas,
        Self::PkLookup,
        Self::RoomFull,
        Self::RoomProj,
        Self::CourseDecimal,
        Self::ExpandD1,
        Self::ExpandD2,
        Self::ViewCurrent,
        Self::RoutineCredits,
        Self::RefreshLoad,
    ];

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "ping" => Ok(Self::Ping),
            "openapi" => Ok(Self::Openapi),
            "schemas" => Ok(Self::Schemas),
            "pk_lookup" | "course_pk" => Ok(Self::PkLookup),
            "room_full" | "room_144_full" => Ok(Self::RoomFull),
            "room_proj" | "room_144_proj3" => Ok(Self::RoomProj),
            "course_decimal" | "course_123_dec" => Ok(Self::CourseDecimal),
            "expand_d1" => Ok(Self::ExpandD1),
            "expand_d2" => Ok(Self::ExpandD2),
            "view_current" | "view_current_term" => Ok(Self::ViewCurrent),
            "routine_credits" | "fn_credits" => Ok(Self::RoutineCredits),
            "refresh_load" | "refresh_under_load" => Ok(Self::RefreshLoad),
            other => Err(format!(
                "unknown workload `{other}` (supported: ping, openapi, schemas, pk_lookup, room_full, room_proj, course_decimal, expand_d1, expand_d2, view_current, routine_credits, refresh_load)"
            )),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ping => "ping",
            Self::Openapi => "openapi",
            Self::Schemas => "schemas",
            Self::PkLookup => "pk_lookup",
            Self::RoomFull => "room_full",
            Self::RoomProj => "room_proj",
            Self::CourseDecimal => "course_decimal",
            Self::ExpandD1 => "expand_d1",
            Self::ExpandD2 => "expand_d2",
            Self::ViewCurrent => "view_current",
            Self::RoutineCredits => "routine_credits",
            Self::RefreshLoad => "refresh_load",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricSample {
    pub rps: f64,
    pub p50: f64,
    pub p99: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kb: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub errs: Option<u64>,
    /// `(max - min) / median` of throughput across rounds, in percent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StaticRps {
    pub ping: Option<MetricSample>,
    pub openapi: Option<MetricSample>,
    pub schemas: Option<MetricSample>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Workloads {
    pub pk_lookup: Option<MetricSample>,
    pub room_full: Option<MetricSample>,
    pub room_proj: Option<MetricSample>,
    pub course_decimal: Option<MetricSample>,
    pub expand_d1: Option<MetricSample>,
    pub expand_d2: Option<MetricSample>,
    pub view_current: Option<MetricSample>,
    pub routine_credits: Option<MetricSample>,
    pub refresh_load: Option<MetricSample>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineBenchData {
    pub id: String,
    pub name: String,
    #[serde(rename = "shortName")]
    pub short_name: String,
    pub driver: String,
    pub color: String,
    #[serde(rename = "isRef")]
    pub is_ref: bool,
    #[serde(rename = "bootMs")]
    pub boot_ms: u64,
    #[serde(rename = "rssWarmupMib")]
    pub rss_warmup_mib: f64,
    #[serde(rename = "rssPeakMib")]
    pub rss_peak_mib: f64,
    #[serde(rename = "staticRps")]
    pub static_rps: StaticRps,
    pub workloads: Workloads,
}

impl EngineBenchData {
    pub fn empty_for(engine: EngineId) -> Self {
        let meta = engine.meta();
        Self {
            id: engine.id().to_owned(),
            name: meta.name.to_owned(),
            short_name: meta.short_name.to_owned(),
            driver: meta.driver.to_owned(),
            color: meta.color.to_owned(),
            is_ref: false,
            boot_ms: 0,
            rss_warmup_mib: 0.0,
            rss_peak_mib: 0.0,
            static_rps: StaticRps::default(),
            workloads: Workloads::default(),
        }
    }

    pub fn set_workload(&mut self, id: WorkloadId, sample: Option<MetricSample>) {
        match id {
            WorkloadId::Ping => self.static_rps.ping = sample,
            WorkloadId::Openapi => self.static_rps.openapi = sample,
            WorkloadId::Schemas => self.static_rps.schemas = sample,
            WorkloadId::PkLookup => self.workloads.pk_lookup = sample,
            WorkloadId::RoomFull => self.workloads.room_full = sample,
            WorkloadId::RoomProj => self.workloads.room_proj = sample,
            WorkloadId::CourseDecimal => self.workloads.course_decimal = sample,
            WorkloadId::ExpandD1 => self.workloads.expand_d1 = sample,
            WorkloadId::ExpandD2 => self.workloads.expand_d2 = sample,
            WorkloadId::ViewCurrent => self.workloads.view_current = sample,
            WorkloadId::RoutineCredits => self.workloads.routine_credits = sample,
            WorkloadId::RefreshLoad => self.workloads.refresh_load = sample,
        }
    }

    pub fn get_workload(&self, id: WorkloadId) -> Option<&MetricSample> {
        match id {
            WorkloadId::Ping => self.static_rps.ping.as_ref(),
            WorkloadId::Openapi => self.static_rps.openapi.as_ref(),
            WorkloadId::Schemas => self.static_rps.schemas.as_ref(),
            WorkloadId::PkLookup => self.workloads.pk_lookup.as_ref(),
            WorkloadId::RoomFull => self.workloads.room_full.as_ref(),
            WorkloadId::RoomProj => self.workloads.room_proj.as_ref(),
            WorkloadId::CourseDecimal => self.workloads.course_decimal.as_ref(),
            WorkloadId::ExpandD1 => self.workloads.expand_d1.as_ref(),
            WorkloadId::ExpandD2 => self.workloads.expand_d2.as_ref(),
            WorkloadId::ViewCurrent => self.workloads.view_current.as_ref(),
            WorkloadId::RoutineCredits => self.workloads.routine_credits.as_ref(),
            WorkloadId::RefreshLoad => self.workloads.refresh_load.as_ref(),
        }
    }
}

/// Load an existing `benchmarks/data/<engine>.js` file if present.
///
/// Supports both strict JSON objects and JS object literals with unquoted keys and trailing commas
/// as written in `benchmarks/data/*.js`.
pub fn load_baseline_js(path: &Path) -> Result<Option<EngineBenchData>, String> {
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("failed to read `{}`: {err}", path.display())),
    };
    let parsed = parse_register_js(&raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", path.display()))?;
    Ok(Some(parsed))
}

/// Write `benchmarks/data/<engine>.js` in `window.AXION_BENCH.register(...)` format.
pub fn write_engine_js(path: &Path, data: &EngineBenchData) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create `{}`: {err}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(data)
        .map_err(|err| format!("failed to serialize benchmark data: {err}"))?;
    let content = format!("window.AXION_BENCH.register({json});\n");
    fs::write(path, content).map_err(|err| format!("failed to write `{}`: {err}", path.display()))
}

pub fn parse_register_js(raw: &str) -> Result<EngineBenchData, String> {
    let start = raw
        .find('{')
        .ok_or_else(|| "missing opening `{` in register file".to_owned())?;
    let end = raw
        .rfind('}')
        .ok_or_else(|| "missing closing `}` in register file".to_owned())?;
    if end < start {
        return Err("malformed object braces in register file".to_owned());
    }
    let body = &raw[start..=end];
    if let Ok(parsed) = serde_json::from_str::<EngineBenchData>(body) {
        return Ok(parsed);
    }
    let normalized = js_object_to_json(body);
    serde_json::from_str::<EngineBenchData>(&normalized).map_err(|err| err.to_string())
}

/// Convert simple unquoted-key / trailing-comma JS object literals into strict JSON.
fn js_object_to_json(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 64);
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;

    while i < chars.len() {
        let ch = chars[i];
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        // Strip trailing commas before `}` or `]`.
        if ch == ',' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && matches!(chars[j], '}' | ']') {
                i += 1;
                continue;
            }
            out.push(ch);
            i += 1;
            continue;
        }
        // Quote bare identifier keys followed by `:`.
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            let mut j = i;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && chars[j] == ':' {
                out.push('"');
                out.push_str(&ident);
                out.push('"');
            } else {
                out.push_str(&ident);
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Print a crisp terminal summary table (with optional `%` deltas against `baseline`).
pub fn print_summary(
    engine: EngineId,
    current: &EngineBenchData,
    baseline: Option<&EngineBenchData>,
    workloads: &[WorkloadId],
    show_diff: bool,
) {
    println!("\n=== {} ({}) ===", current.name, engine.id());
    println!(
        "Boot: {} ms | RSS: {:.1} MiB (peak {:.1} MiB)",
        current.boot_ms, current.rss_warmup_mib, current.rss_peak_mib
    );
    if show_diff {
        println!(
            "{:<16} {:>10} {:>10} {:>10} {:>12}",
            "Workload", "RPS", "p50 (ms)", "p99 (ms)", "RPS Delta"
        );
        println!("{}", "-".repeat(62));
    } else {
        println!(
            "{:<16} {:>10} {:>10} {:>10}",
            "Workload", "RPS", "p50 (ms)", "p99 (ms)"
        );
        println!("{}", "-".repeat(49));
    }

    for &wl in workloads {
        let Some(sample) = current.get_workload(wl) else {
            continue;
        };
        let p99 = sample
            .p99
            .map(|v| format!("{v:.2}"))
            .unwrap_or_else(|| "—".to_owned());
        if show_diff {
            let delta = baseline
                .and_then(|b| b.get_workload(wl))
                .filter(|prev| prev.rps > 0.0)
                .map(|prev| {
                    let pct = ((sample.rps - prev.rps) / prev.rps) * 100.0;
                    format!("{pct:+.1}%")
                })
                .unwrap_or_else(|| "new".to_owned());
            println!(
                "{:<16} {:>10.0} {:>10.2} {:>10} {:>12}",
                wl.label(),
                sample.rps,
                sample.p50,
                p99,
                delta
            );
        } else {
            println!(
                "{:<16} {:>10.0} {:>10.2} {:>10}",
                wl.label(),
                sample.rps,
                sample.p50,
                p99
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn parses_js_object_literal_with_unquoted_keys_and_trailing_commas() {
        let js = r##"window.AXION_BENCH.register({
  id: "sqlite",
  name: "SQLite 3.54",
  shortName: "SQLite",
  driver: "axion-sqlite",
  color: "#34d399",
  isRef: false,
  bootMs: 89,
  rssWarmupMib: 80.2,
  rssPeakMib: 84.0,
  staticRps: {
    ping: { rps: 249037, p50: 0.05, p99: 0.20 },
    openapi: null,
    schemas: null,
  },
  workloads: {
    pk_lookup: { rps: 86117, p50: 0.17, p99: 0.46 },
    room_full: { rps: 3002, p50: 5.26, p99: 7.87, kb: 21.7 },
    room_proj: null,
    course_decimal: null,
    expand_d1: null,
    expand_d2: null,
    view_current: null,
    routine_credits: null,
    refresh_load: { rps: 3037, p50: 5.26, p99: 7.00, errs: 0 },
  },
});"##;
        let parsed = parse_register_js(js).unwrap();
        assert_eq!(parsed.id, "sqlite");
        assert_eq!(parsed.boot_ms, 89);
        assert_eq!(parsed.workloads.pk_lookup.as_ref().unwrap().rps, 86117.0);
        assert_eq!(parsed.workloads.room_full.as_ref().unwrap().kb, Some(21.7));
        assert_eq!(
            parsed.workloads.refresh_load.as_ref().unwrap().errs,
            Some(0)
        );
    }
}
