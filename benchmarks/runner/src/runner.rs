//! Engine lifecycle, Hurl parity gate, `oha` load generation, and RSS sampling.

use crate::model::{EngineBenchData, EngineId, MetricSample, WorkloadId};
use reqwest::blocking::Client;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const BASE_URL: &str = "http://127.0.0.1:8000";

/// Configuration for a single benchmark invocation.
pub struct RunOptions {
    pub duration: String,
    pub warmup: String,
    pub rounds: usize,
    pub db_options: Vec<String>,
    pub concurrency: usize,
    pub cores: Option<usize>,
    pub workloads: Vec<WorkloadId>,
    pub is_partial: bool,
    pub skip_hurl: bool,
    pub ahub_dir: PathBuf,
    pub oha_bin: PathBuf,
    pub axion_bin: PathBuf,
}

/// RAII child-process guard so `axion serve` is always terminated on exit or error.
struct ServerGuard {
    child: Child,
}

impl ServerGuard {
    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Load key=value pairs from `ahub-test-server/.env` without printing secrets.
pub fn load_ahub_env(ahub_dir: &Path) -> Result<HashMap<String, String>, String> {
    let env_path = ahub_dir.join(".env");
    let raw = fs::read_to_string(&env_path)
        .map_err(|err| format!("failed to read `{}`: {err}", env_path.display()))?;
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let key = k.trim().to_owned();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
            map.insert(key, val);
        }
    }
    Ok(map)
}

/// Stop all `ahub-test-server` containers to guarantee sequential engine isolation.
pub fn stop_all_containers(ahub_dir: &Path) {
    let _ = Command::new("just")
        .args(["stop", "all"])
        .current_dir(ahub_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Execute Stage 1 (optional Hurl gate) + Stage 2 (`oha` suite) for one engine.
pub fn run_engine(
    engine: EngineId,
    opts: &RunOptions,
    env_map: &HashMap<String, String>,
    baseline: Option<&EngineBenchData>,
) -> Result<EngineBenchData, String> {
    println!("\n==> Preparing engine `{}`...", engine.id());
    stop_all_containers(&opts.ahub_dir);

    let tmp = TempDir::new().map_err(|err| format!("failed to create temp dir: {err}"))?;
    let cfg_path = tmp.path().join(format!("{}.toml", engine.id()));
    let mut toml_content = prepare_engine_and_config(engine, opts, env_map, tmp.path())?;
    if !opts.db_options.is_empty() {
        let extra = opts.db_options.join("\n");
        toml_content = toml_content.replacen("[database]\n", &format!("[database]\n{extra}\n"), 1);
    }
    fs::write(&cfg_path, toml_content)
        .map_err(|err| format!("failed to write `{}`: {err}", cfg_path.display()))?;

    // Launch `axion serve` and measure cold boot ms until `/health/ping` returns 200 OK.
    let err_log = tmp.path().join("axion_stderr.log");
    let err_file =
        fs::File::create(&err_log).map_err(|err| format!("failed to create stderr log: {err}"))?;

    let t0 = Instant::now();
    let mut cmd = build_server_command(&opts.axion_bin, &cfg_path, opts.cores);
    cmd.env("RUST_LOG", "error")
        .stdout(Stdio::null())
        .stderr(Stdio::from(err_file));
    let mut guard = ServerGuard {
        child: cmd
            .spawn()
            .map_err(|err| format!("failed to spawn `{}`: {err}", opts.axion_bin.display()))?,
    };

    let http = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|err| format!("failed to build HTTP client: {err}"))?;

    let mut ready = false;
    for _ in 0..500 {
        if let Ok(Some(status)) = guard.child.try_wait() {
            let log = fs::read_to_string(&err_log).unwrap_or_default();
            return Err(format!(
                "`axion serve` exited early ({status}) for `{}`:\n{log}",
                engine.id()
            ));
        }
        if http
            .get(format!("{BASE_URL}/health/ping"))
            .send()
            .is_ok_and(|r| r.status().is_success())
        {
            ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    if !ready {
        let log = fs::read_to_string(&err_log).unwrap_or_default();
        return Err(format!(
            "timed out waiting for `/health/ping` on `{}`:\n{log}",
            engine.id()
        ));
    }
    let boot_ms = t0.elapsed().as_millis() as u64;
    println!("    Ready in {boot_ms} ms.");

    // Optional Stage 1 Hurl parity gate.
    if !opts.skip_hurl {
        println!("    Running Stage 1 Hurl parity gate...");
        let status = Command::new("just")
            .args(["test-api", engine.id(), BASE_URL])
            .current_dir(&opts.ahub_dir)
            .status()
            .map_err(|err| format!("failed to invoke `just test-api`: {err}"))?;
        if !status.success() {
            println!(
                "    [warn] Hurl gate reported failures (continuing; use `--skip-hurl` for fast iteration)."
            );
        } else {
            println!("    Hurl gate passed.");
        }
    }

    // Discover dynamic IDs and relationship IDs from `/dt/graph`.
    let targets = discover_targets(engine, &http)?;

    // Start from existing baseline when `--only` is set (non-destructive merge),
    // otherwise start from a clean record for this engine.
    let mut data = if opts.is_partial {
        baseline
            .cloned()
            .unwrap_or_else(|| EngineBenchData::empty_for(engine))
    } else {
        EngineBenchData::empty_for(engine)
    };
    let meta = engine.meta();
    data.name = meta.name.to_owned();
    data.short_name = meta.short_name.to_owned();
    data.driver = meta.driver.to_owned();
    data.color = meta.color.to_owned();
    data.boot_ms = boot_ms;

    for &wl in &opts.workloads {
        let sample = execute_workload(engine, wl, &targets, opts, &http)?;
        if let Some(ref s) = sample {
            println!(
                "    {:<16} {:>9.0} req/s  (p50 {:>6.2} ms | p99 {:>6.2} ms | spread {:>5.1}%)",
                wl.label(),
                s.rps,
                s.p50,
                s.p99.unwrap_or(0.0),
                s.spread.unwrap_or(0.0)
            );
        } else {
            println!(
                "    {:<16} skipped (not applicable / unavailable)",
                wl.label()
            );
        }
        data.set_workload(wl, sample);
    }

    if let Some((rss, hwm)) = read_proc_rss_mib(guard.pid()) {
        data.rss_warmup_mib = rss;
        data.rss_peak_mib = hwm;
    }

    drop(guard);
    stop_all_containers(&opts.ahub_dir);
    Ok(data)
}

fn prepare_engine_and_config(
    engine: EngineId,
    opts: &RunOptions,
    env_map: &HashMap<String, String>,
    tmp_dir: &Path,
) -> Result<String, String> {
    let get = |k: &str, default: &str| {
        env_map
            .get(k)
            .cloned()
            .unwrap_or_else(|| default.to_owned())
    };
    let db = get("AHUB_DATABASE", "a_hub");

    match engine {
        EngineId::Pgsql => {
            start_podman_container(&get("AHUB_PG_CONTAINER", "a-hub-db-pg19"))?;
            let user = get("POSTGRES_USER", "a_hub_admin");
            let pass = get("POSTGRES_PASSWORD", "");
            let port = get("AHUB_PG_PORT", "5433");
            Ok(format!(
                "[server]\nbind = \"127.0.0.1:8000\"\n[database]\ndriver = \"postgres\"\nurl = \"postgresql://{user}:{pass}@127.0.0.1:{port}/{db}\"\n[api]\ntitle = \"Axion PG\"\nmetadata = true\nhealth = true\n"
            ))
        }
        EngineId::Sqlserver => {
            start_podman_container(&get("AHUB_SQLSERVER_CONTAINER", "a-hub-sqlserver"))?;
            let pass = get("MSSQL_SA_PASSWORD", "");
            let port = get("AHUB_SQLSERVER_PORT", "1434");
            // Wait until SQL Server's TCP listener is actually ready before starting the cold-boot clock.
            wait_for_tcp(&format!("127.0.0.1:{port}"), Duration::from_secs(15));
            thread::sleep(Duration::from_secs(2));
            Ok(format!(
                "[server]\nbind = \"127.0.0.1:8000\"\n[database]\ndriver = \"mssql\"\nurl = \"Server=127.0.0.1,{port};Database={db};User Id=sa;Password={pass};TrustServerCertificate=true\"\n[api]\ntitle = \"Axion MSSQL\"\nmetadata = true\nhealth = true\n"
            ))
        }
        EngineId::Sqlite => {
            let src = opts
                .ahub_dir
                .join(get("AHUB_SQLITE_DATA_DIR", "dbs/sqlite/data"))
                .join(format!("{db}.db"));
            let dst = tmp_dir.join("sqlite_bench.db");
            fs::copy(&src, &dst)
                .map_err(|err| format!("failed to copy `{}`: {err}", src.display()))?;
            Ok(format!(
                "[server]\nbind = \"127.0.0.1:8000\"\n[database]\ndriver = \"sqlite\"\nurl = \"sqlite://{}\"\n[api]\ntitle = \"Axion SQLite\"\nmetadata = true\nhealth = true\n",
                dst.display()
            ))
        }
        EngineId::Turso => {
            let src = opts
                .ahub_dir
                .join(get("AHUB_TURSO_DATA_DIR", "dbs/turso/data"))
                .join(format!("{db}.db"));
            let dst = tmp_dir.join("turso_bench.db");
            fs::copy(&src, &dst)
                .map_err(|err| format!("failed to copy `{}`: {err}", src.display()))?;
            Ok(format!(
                "[server]\nbind = \"127.0.0.1:8000\"\n[database]\ndriver = \"turso\"\nurl = \"{}\"\n[api]\ntitle = \"Axion Turso\"\nmetadata = true\nhealth = true\n",
                dst.display()
            ))
        }
        EngineId::Surql => {
            start_podman_container(&get("AHUB_SURREAL_CONTAINER", "a-hub-surql"))?;
            let user = get("SURREAL_USER", "root");
            let pass = get("SURREAL_PASS", "");
            let port = get("AHUB_SURREAL_PORT", "8001");
            let ns = get("SURREAL_NAMESPACE", "a_hub");
            Ok(format!(
                "[server]\nbind = \"127.0.0.1:8000\"\n[database]\ndriver = \"surrealql\"\nurl = \"ws://{user}:{pass}@127.0.0.1:{port}\"\nnamespace = \"{ns}\"\ndatabase = \"{db}\"\n[api]\ntitle = \"Axion SurrealQL\"\nmetadata = true\nhealth = true\n"
            ))
        }
    }
}

fn start_podman_container(name: &str) -> Result<(), String> {
    let status = Command::new("podman")
        .args(["start", name])
        .stdout(Stdio::null())
        .status()
        .map_err(|err| format!("failed to start container `{name}` via podman: {err}"))?;
    if !status.success() {
        return Err(format!(
            "container `{name}` failed to start; run `just prepare` inside `ahub-test-server` first"
        ));
    }
    thread::sleep(Duration::from_secs(2));
    Ok(())
}

fn wait_for_tcp(addr: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if std::net::TcpStream::connect(addr).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn build_server_command(axion_bin: &Path, cfg_path: &Path, cores: Option<usize>) -> Command {
    if let Some(n) = cores.filter(|&n| n > 0)
        && has_command("taskset")
    {
        let mut cmd = Command::new("taskset");
        cmd.args(["-c", &format!("0-{}", n - 1)])
            .arg(axion_bin)
            .args(["serve", "--config"])
            .arg(cfg_path)
            .env("TOKIO_WORKER_THREADS", n.to_string());
        cmd
    } else {
        let mut cmd = Command::new(axion_bin);
        cmd.args(["serve", "--config"]).arg(cfg_path);
        if let Some(n) = cores.filter(|&n| n > 0) {
            cmd.env("TOKIO_WORKER_THREADS", n.to_string());
        }
        cmd
    }
}

fn build_oha_command(oha_bin: &Path, cores: Option<usize>) -> Command {
    if let Some(n) = cores.filter(|&n| n > 0)
        && has_command("taskset")
    {
        let total = thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(n + 1);
        if n < total {
            let mut cmd = Command::new("taskset");
            cmd.args(["-c", &format!("{n}-{}", total - 1)]).arg(oha_bin);
            return cmd;
        }
    }
    Command::new(oha_bin)
}

fn has_command(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

struct DiscoveredTargets {
    ns_academic: String,
    ns_infrastruct: String,
    ns_course_offer: String,
    tbl_course: String,
    tbl_program: String,
    tbl_building: String,
    tbl_room: String,
    view_current_term: String,
    course_id: String,
    program_id: Option<String>,
    rel_room_building: Option<String>,
    rel_pc_program: Option<String>,
    rel_pc_course: Option<String>,
    has_view_current_term: bool,
}

fn discover_targets(engine: EngineId, http: &Client) -> Result<DiscoveredTargets, String> {
    let graph_bytes = http
        .get(format!("{BASE_URL}/dt/graph"))
        .send()
        .map_err(|err| format!("failed to fetch `/dt/graph`: {err}"))?
        .bytes()
        .map_err(|err| format!("failed to read `/dt/graph`: {err}"))?;
    let graph: Value = serde_json::from_slice(&graph_bytes)
        .map_err(|err| format!("failed to parse `/dt/graph`: {err}"))?;

    let (
        ns_academic,
        ns_infrastruct,
        ns_course_offer,
        tbl_course,
        tbl_program,
        tbl_building,
        tbl_room,
        tbl_pc,
        view_current_term,
    ) = match engine {
        EngineId::Pgsql | EngineId::Sqlserver => (
            "academic".to_owned(),
            "infrastruct".to_owned(),
            "course_offer".to_owned(),
            "course".to_owned(),
            "program".to_owned(),
            "building".to_owned(),
            "room".to_owned(),
            "program_course".to_owned(),
            "current_term_courses".to_owned(),
        ),
        EngineId::Sqlite | EngineId::Turso => (
            "main".to_owned(),
            "main".to_owned(),
            "main".to_owned(),
            "academic__course".to_owned(),
            "academic__program".to_owned(),
            "infrastruct__building".to_owned(),
            "infrastruct__room".to_owned(),
            "academic__program_course".to_owned(),
            "course_offer__current_term_courses".to_owned(),
        ),
        EngineId::Surql => {
            let ns = graph["namespaces"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or("a_hub")
                .to_owned();
            (
                ns.clone(),
                ns.clone(),
                ns,
                "academic__course".to_owned(),
                "academic__program".to_owned(),
                "infrastruct__building".to_owned(),
                "infrastruct__room".to_owned(),
                "academic__program_course".to_owned(),
                "course_offer__current_term_courses".to_owned(),
            )
        }
    };

    let course_bytes = http
        .get(format!(
            "{BASE_URL}/{ns_academic}/{tbl_course}?code=ICO-07-04"
        ))
        .send()
        .map_err(|err| format!("failed to query course ICO-07-04: {err}"))?
        .bytes()
        .map_err(|err| format!("failed to read course ICO-07-04: {err}"))?;
    let course_rows: Value = serde_json::from_slice(&course_bytes)
        .map_err(|err| format!("failed to decode course ICO-07-04: {err}"))?;
    let raw_course_id = course_rows[0]["id"]
        .as_str()
        .ok_or_else(|| "missing `id` on seeded course ICO-07-04".to_owned())?;
    let course_id = if engine == EngineId::Surql {
        extract_surreal_uuid(raw_course_id).unwrap_or_else(|| raw_course_id.to_owned())
    } else {
        raw_course_id.to_owned()
    };

    let program_id = http
        .get(format!("{BASE_URL}/{ns_academic}/{tbl_program}?code=ICO"))
        .send()
        .ok()
        .and_then(|r| r.bytes().ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v[0]["id"].as_str().map(str::to_owned));

    let find_rel = |src: &str, tgt: &str| -> Option<String> {
        graph["relationships"]
            .as_array()?
            .iter()
            .find(|r| {
                r["source"]["name"].as_str() == Some(src)
                    && r["target"]["name"].as_str() == Some(tgt)
            })
            .and_then(|r| r["id"].as_str())
            .map(str::to_owned)
    };

    let rel_room_building = find_rel(&tbl_room, &tbl_building);
    let rel_pc_program = find_rel(&tbl_pc, &tbl_program);
    let rel_pc_course = find_rel(&tbl_pc, &tbl_course);

    let has_view_current_term = graph["resources"].as_array().is_some_and(|arr| {
        arr.iter()
            .any(|r| r["name"].as_str() == Some(&view_current_term))
    });

    Ok(DiscoveredTargets {
        ns_academic,
        ns_infrastruct,
        ns_course_offer,
        tbl_course,
        tbl_program,
        tbl_building,
        tbl_room,
        view_current_term,
        course_id,
        program_id,
        rel_room_building,
        rel_pc_program,
        rel_pc_course,
        has_view_current_term,
    })
}

fn extract_surreal_uuid(raw: &str) -> Option<String> {
    let start = raw.find("u'")? + 2;
    let rest = &raw[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_owned())
}

fn execute_workload(
    engine: EngineId,
    wl: WorkloadId,
    t: &DiscoveredTargets,
    opts: &RunOptions,
    http: &Client,
) -> Result<Option<MetricSample>, String> {
    match wl {
        WorkloadId::Ping => Ok(Some(run_oha(
            opts,
            &[],
            &format!("{BASE_URL}/health/ping"),
            None,
        )?)),
        WorkloadId::Openapi => Ok(Some(run_oha(
            opts,
            &[],
            &format!("{BASE_URL}/openapi.json"),
            None,
        )?)),
        WorkloadId::Schemas => Ok(Some(run_oha(
            opts,
            &[],
            &format!("{BASE_URL}/dt/schemas"),
            None,
        )?)),
        WorkloadId::PkLookup => {
            let url = format!(
                "{BASE_URL}/{}/{}/{}",
                t.ns_academic, t.tbl_course, t.course_id
            );
            Ok(Some(run_oha(opts, &[], &url, None)?))
        }
        WorkloadId::RoomFull => {
            let url = format!("{BASE_URL}/{}/{}?limit=144", t.ns_infrastruct, t.tbl_room);
            let kb = fetch_payload_kb(http, &url, None);
            Ok(Some(run_oha(opts, &[], &url, kb)?))
        }
        WorkloadId::RoomProj => {
            let url = format!(
                "{BASE_URL}/{}/{}/$prism/query",
                t.ns_infrastruct, t.tbl_room
            );
            let body = r#"{"limit":144,"projection":["id","name","capacity"]}"#;
            let kb = fetch_payload_kb(http, &url, Some(body));
            Ok(Some(run_oha(
                opts,
                &[
                    "-m",
                    "POST",
                    "-H",
                    "content-type: application/json",
                    "-d",
                    body,
                ],
                &url,
                kb,
            )?))
        }
        WorkloadId::CourseDecimal => {
            let url = format!("{BASE_URL}/{}/{}?limit=123", t.ns_academic, t.tbl_course);
            Ok(Some(run_oha(opts, &[], &url, None)?))
        }
        WorkloadId::ExpandD1 => {
            let Some(ref rel) = t.rel_room_building else {
                return Ok(None);
            };
            let url = format!(
                "{BASE_URL}/{}/{}/$prism/query",
                t.ns_infrastruct, t.tbl_building
            );
            let body = format!(
                r#"{{"limit":11,"expand":[{{"alias":"rooms","relationship":"{rel}","direction":"in","query":{{"limit":5}}}}]}}"#
            );
            Ok(Some(run_oha(
                opts,
                &[
                    "-m",
                    "POST",
                    "-H",
                    "content-type: application/json",
                    "-d",
                    &body,
                ],
                &url,
                None,
            )?))
        }
        WorkloadId::ExpandD2 => {
            let (Some(rel_pp), Some(rel_pc)) = (&t.rel_pc_program, &t.rel_pc_course) else {
                return Ok(None);
            };
            let url = format!(
                "{BASE_URL}/{}/{}/$prism/query",
                t.ns_academic, t.tbl_program
            );
            let body = format!(
                r#"{{"limit":2,"expand":[{{"alias":"program_courses","relationship":"{rel_pp}","direction":"in","query":{{"limit":100,"expand":[{{"alias":"course","relationship":"{rel_pc}","direction":"out","query":{{"limit":1}}}}]}}}}]}}"#
            );
            Ok(Some(run_oha(
                opts,
                &[
                    "-m",
                    "POST",
                    "-H",
                    "content-type: application/json",
                    "-d",
                    &body,
                ],
                &url,
                None,
            )?))
        }
        WorkloadId::ViewCurrent => {
            if !t.has_view_current_term {
                return Ok(None);
            }
            let url = format!("{BASE_URL}/{}/{}", t.ns_course_offer, t.view_current_term);
            Ok(Some(run_oha(opts, &[], &url, None)?))
        }
        WorkloadId::RoutineCredits => {
            if engine != EngineId::Pgsql {
                return Ok(None);
            }
            let Some(ref pid) = t.program_id else {
                return Ok(None);
            };
            let url = format!("{BASE_URL}/academic/fn/calculate_program_credits");
            let body = format!(r#"{{"program_id":"{pid}"}}"#);
            Ok(Some(run_oha(
                opts,
                &[
                    "-m",
                    "POST",
                    "-H",
                    "content-type: application/json",
                    "-d",
                    &body,
                ],
                &url,
                None,
            )?))
        }
        WorkloadId::RefreshLoad => {
            let url = format!("{BASE_URL}/{}/{}?limit=144", t.ns_infrastruct, t.tbl_room);
            // Rebuild the schema generation twice during every timed run.
            let refresh = || {
                thread::spawn(|| {
                    let c = Client::new();
                    for pause in [1, 3] {
                        thread::sleep(Duration::from_secs(pause));
                        let _ = c.post(format!("{BASE_URL}/health/clear-cache")).send();
                    }
                })
            };
            let mut sample = run_oha_during(opts, &[], &url, None, Some(&refresh))?;
            sample.errs = Some(sample.errs.unwrap_or(0));
            Ok(Some(sample))
        }
    }
}

fn fetch_payload_kb(http: &Client, url: &str, post_body: Option<&str>) -> Option<f64> {
    let req = match post_body {
        Some(body) => http
            .post(url)
            .header("content-type", "application/json")
            .body(body.to_owned()),
        None => http.get(url),
    };
    let bytes = req.send().ok()?.bytes().ok()?;
    Some(((bytes.len() as f64 / 1024.0) * 10.0).round() / 10.0)
}

fn run_oha(
    opts: &RunOptions,
    extra_args: &[&str],
    url: &str,
    kb: Option<f64>,
) -> Result<MetricSample, String> {
    run_oha_during(opts, extra_args, url, kb, None)
}

/// Warm up once, time `opts.rounds` runs and report the median run by throughput.
/// `during` starts a side task alongside each timed run.
fn run_oha_during(
    opts: &RunOptions,
    extra_args: &[&str],
    url: &str,
    kb: Option<f64>,
    during: Option<&dyn Fn() -> thread::JoinHandle<()>>,
) -> Result<MetricSample, String> {
    let c_str = opts.concurrency.to_string();

    // Warmup run (ignored output).
    let _ = build_oha_command(&opts.oha_bin, opts.cores)
        .args([
            "-z",
            &opts.warmup,
            "-c",
            &c_str,
            "--latency-correction",
            "--no-tui",
        ])
        .args(extra_args)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let mut runs = Vec::with_capacity(opts.rounds);
    for _ in 0..opts.rounds {
        let side_task = during.map(|start| start());
        runs.push(timed_run(opts, extra_args, url));
        if let Some(task) = side_task {
            let _ = task.join();
        }
    }
    let mut runs = runs.into_iter().collect::<Result<Vec<_>, _>>()?;
    runs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (rps, p50, p99) = runs[(runs.len() - 1) / 2];
    let spread = (runs.len() > 1 && rps > 0.0)
        .then(|| round2((runs[runs.len() - 1].0 - runs[0].0) / rps * 100.0));

    Ok(MetricSample {
        rps,
        p50,
        p99: Some(p99),
        kb,
        errs: None,
        spread,
    })
}

/// One timed run: `(requests per second, p50 ms, p99 ms)`.
fn timed_run(opts: &RunOptions, extra_args: &[&str], url: &str) -> Result<(f64, f64, f64), String> {
    let c_str = opts.concurrency.to_string();
    let output = build_oha_command(&opts.oha_bin, opts.cores)
        .args([
            "-z",
            &opts.duration,
            "-c",
            &c_str,
            "--latency-correction",
            "--no-tui",
            "--output-format",
            "json",
        ])
        .args(extra_args)
        .arg(url)
        .output()
        .map_err(|err| format!("failed to run `{}`: {err}", opts.oha_bin.display()))?;

    if !output.status.success() {
        return Err(format!(
            "`oha` exited with {} for `{url}`: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let json: Value = serde_json::from_slice(&output.stdout)
        .map_err(|err| format!("failed to parse `oha` JSON output: {err}"))?;

    let rps = json["summary"]["requestsPerSec"]
        .as_f64()
        .unwrap_or(0.0)
        .round();
    let p50 = round2(json["latencyPercentiles"]["p50"].as_f64().unwrap_or(0.0) * 1000.0);
    let p99 = round2(json["latencyPercentiles"]["p99"].as_f64().unwrap_or(0.0) * 1000.0);

    let non_2xx: u64 = json["statusCodeDistribution"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(code, _)| !code.starts_with('2'))
                .filter_map(|(_, v)| v.as_u64())
                .sum()
        })
        .unwrap_or(0);

    if non_2xx > 0 {
        return Err(format!(
            "workload `{url}` recorded {non_2xx} non-2xx HTTP responses"
        ));
    }

    Ok((rps, p50, p99))
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn read_proc_rss_mib(pid: u32) -> Option<(f64, f64)> {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let mut rss_kb = None;
    let mut hwm_kb = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss_kb = rest.split_whitespace().next()?.parse::<f64>().ok();
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm_kb = rest.split_whitespace().next()?.parse::<f64>().ok();
        }
    }
    let rss = ((rss_kb? / 1024.0) * 10.0).round() / 10.0;
    let hwm = ((hwm_kb.unwrap_or(rss_kb?) / 1024.0) * 10.0).round() / 10.0;
    Some((rss, hwm))
}
