//! `bench` — Cross-database Hurl parity and `oha` benchmark runner for Axion.

mod model;
mod runner;

use clap::Parser;
use model::{EngineId, WorkloadId, load_baseline_js, print_summary, write_engine_js};
use runner::{RunOptions, load_ahub_env, run_engine};
use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
};

#[derive(Debug, Parser)]
#[command(
    name = "bench",
    version,
    about = "Axion cross-database Hurl parity and oha benchmark runner",
    after_help = "\
Examples:
  cargo run --release --bin bench -- surql
  cargo run --release --bin bench -- pgsql turso --duration 15s --concurrency 32 --cores 4
  cargo run --release --bin bench -- surql --only expand_d1,room_full --skip-hurl --diff"
)]
struct Cli {
    /// One or more engines to benchmark: pgsql, sqlserver, sqlite, turso, surql, or all
    #[arg(value_name = "ENGINE")]
    engines: Vec<String>,

    /// Timed oha window per workload
    #[arg(short = 'd', long, default_value = "10s", value_name = "DUR")]
    duration: String,

    /// Warmup window before timing
    #[arg(short = 'w', long, default_value = "2s", value_name = "DUR")]
    warmup: String,

    /// Concurrent keep-alive workers (`oha -c`)
    #[arg(short = 'c', long, default_value_t = 16, value_name = "N")]
    concurrency: usize,

    /// Timed runs per workload; the median is reported with the min-to-max spread
    #[arg(short = 'r', long, default_value_t = 3, value_name = "N")]
    rounds: usize,

    /// Extra `key = value` line for the `[database]` section (repeatable), e.g. `max_connections=32`
    #[arg(long = "db-option", value_name = "KEY=VALUE")]
    db_options: Vec<String>,

    /// Pin Axion server to N Tokio worker threads / CPU cores (`taskset` + `TOKIO_WORKER_THREADS`)
    #[arg(long, value_name = "N")]
    cores: Option<usize>,

    /// Comma-separated subset of workloads to run (non-destructively merges into existing data)
    #[arg(long, value_delimiter = ',', value_name = "LIST")]
    only: Vec<String>,

    /// Skip Stage 1 `just test-api <engine>` Hurl parity gate
    #[arg(long)]
    skip_hurl: bool,

    /// Path to the A-Hub multi-DB fixture repo
    #[arg(long, value_name = "PATH")]
    ahub_dir: Option<PathBuf>,

    /// Directory where `<engine>.js` files are read/written
    #[arg(long, default_value = "benchmarks/data", value_name = "DIR")]
    out: PathBuf,

    /// Path to the `oha` binary (defaults to `OHA_BIN` env var or `oha` on PATH)
    #[arg(long, value_name = "PATH")]
    oha_bin: Option<PathBuf>,

    /// Path to the release `axion` binary (defaults to `target/release/axion`)
    #[arg(long, default_value = "target/release/axion", value_name = "PATH")]
    axion_bin: PathBuf,

    /// Print before/after % delta against existing `benchmarks/data/<engine>.js`
    #[arg(long)]
    diff: bool,

    /// Auto-open `benchmarks/index.html` in the default browser when finished
    #[arg(long)]
    open: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("bench error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let engines = resolve_engines(&cli.engines)?;
    let (workloads, is_partial) = resolve_workloads(&cli.only)?;
    let ahub_dir = resolve_ahub_dir(cli.ahub_dir)?;
    let oha_bin = resolve_oha_bin(cli.oha_bin)?;

    if !cli.axion_bin.exists() {
        return Err(format!(
            "release binary `{}` not found; build it first with `cargo build --release -p axion-cli --all-features`",
            cli.axion_bin.display()
        ));
    }

    let env_map = load_ahub_env(&ahub_dir)?;
    let opts = RunOptions {
        duration: cli.duration,
        warmup: cli.warmup,
        rounds: cli.rounds.max(1),
        db_options: cli.db_options,
        concurrency: cli.concurrency,
        cores: cli.cores,
        workloads: workloads.clone(),
        is_partial,
        skip_hurl: cli.skip_hurl,
        ahub_dir,
        oha_bin,
        axion_bin: cli.axion_bin,
    };

    for engine in engines {
        let out_file = cli.out.join(format!("{}.js", engine.id()));
        let baseline = load_baseline_js(&out_file)?;
        let result = run_engine(engine, &opts, &env_map, baseline.as_ref())?;
        write_engine_js(&out_file, &result)?;
        print_summary(engine, &result, baseline.as_ref(), &workloads, cli.diff);
        println!("Wrote {}", out_file.display());
    }

    if cli.open {
        let index = Path::new("benchmarks/index.html");
        if index.exists() {
            let opener = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let _ = Command::new(opener)
                .arg(index)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }

    Ok(())
}

fn resolve_engines(raw: &[String]) -> Result<Vec<EngineId>, String> {
    if raw.is_empty() || raw.iter().any(|s| s.eq_ignore_ascii_case("all")) {
        return Ok(EngineId::ALL.to_vec());
    }
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let id = EngineId::parse(item)?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok(out)
}

fn resolve_workloads(only: &[String]) -> Result<(Vec<WorkloadId>, bool), String> {
    if only.is_empty() {
        return Ok((WorkloadId::ALL.to_vec(), false));
    }
    let mut out = Vec::with_capacity(only.len());
    for item in only {
        let id = WorkloadId::parse(item)?;
        if !out.contains(&id) {
            out.push(id);
        }
    }
    Ok((out, true))
}

fn resolve_ahub_dir(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    let dir = match explicit {
        Some(p) => p,
        None => {
            let home = env::var("HOME")
                .map_err(|_| "HOME is not set; pass `--ahub-dir <PATH>` explicitly".to_owned())?;
            PathBuf::from(home).join("Downloads/ahub-test-server")
        }
    };
    if !dir.is_dir() {
        return Err(format!(
            "A-Hub fixture directory `{}` does not exist; pass `--ahub-dir <PATH>`",
            dir.display()
        ));
    }
    Ok(dir)
}

fn resolve_oha_bin(explicit: Option<PathBuf>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p);
    }
    if let Ok(env_path) = env::var("OHA_BIN")
        && !env_path.trim().is_empty()
    {
        return Ok(PathBuf::from(env_path));
    }
    if let Ok(output) = Command::new("which").arg("oha").output()
        && output.status.success()
    {
        let found = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !found.is_empty() {
            return Ok(PathBuf::from(found));
        }
    }
    Err(
        "`oha` was not found on PATH; install `oha`, set `OHA_BIN`, or pass `--oha-bin <PATH>` (e.g. via `nix shell nixpkgs#oha`)"
            .to_owned(),
    )
}
