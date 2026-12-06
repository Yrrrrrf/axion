use axion_codegen::{Target, generate_from_json};
use pretty_assertions::assert_eq;
use serde_json::json;
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn axion_bin() -> &'static str {
    env!("CARGO_BIN_EXE_axion")
}

fn temp_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("axion_cli_{label}_{nonce}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_snapshot_json() -> String {
    serde_json::to_string_pretty(&json!({
        "contract_version": "1.1",
        "source": "sqlite",
        "namespaces": ["main"],
        "resources": [
            {
                "name": "tasks",
                "schema": "main",
                "columns": [
                    {
                        "name": "id",
                        "sql_type": "INTEGER",
                        "is_nullable": false,
                        "is_pk": true,
                        "generated": true,
                        "logical_type": { "kind": "integer", "nullable": false }
                    },
                    {
                        "name": "title",
                        "sql_type": "TEXT",
                        "is_nullable": false,
                        "logical_type": { "kind": "string", "nullable": false }
                    }
                ],
                "primary_key_columns": ["id"],
                "supported_operations": ["read", "create", "update", "delete"],
                "identity_spec": {
                    "strategy": "columns",
                    "components": [
                        {
                            "name": "id",
                            "type": { "kind": "integer", "nullable": false },
                            "generated": true
                        }
                    ],
                    "equality": "backend"
                }
            }
        ],
        "relationships": [],
        "routines": [],
        "capabilities": {
            "operations": ["read", "create", "update", "delete"]
        },
        "custom_server_field": "preserved"
    }))
    .unwrap()
}

#[test]
fn help_and_version_succeed_on_stdout() {
    let ver = Command::new(axion_bin()).arg("--version").output().unwrap();
    assert_eq!(ver.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&ver.stdout).contains("axion "));
    assert!(ver.stderr.is_empty());

    let help = Command::new(axion_bin()).arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(0));
    let out = String::from_utf8_lossy(&help.stdout);
    assert!(out.contains("generate"));
    assert!(out.contains("schema"));
    assert!(out.contains("serve"));
}

#[test]
fn generate_covers_stdout_stdin_spaces_mtime_check_and_errors() {
    let dir = temp_dir("generate");
    let snapshot = sample_snapshot_json();
    let expected = generate_from_json(&snapshot, Target::TypeScript).unwrap();

    let graph_path = dir.join("my schema.json");
    fs::write(&graph_path, &snapshot).unwrap();

    // 1. File -> stdout matches library byte-for-byte
    let out = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&graph_path)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
    assert!(out.stderr.is_empty());

    // 2. Stdin -> file path with spaces
    let dest = dir.join("nested dir").join("axion types.d.ts");
    let mut child = Command::new(axion_bin())
        .args([
            "generate",
            "--graph",
            "-",
            "--target",
            "typescript",
            "--out",
        ])
        .arg(&dest)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(snapshot.as_bytes())
        .unwrap();
    let res = child.wait_with_output().unwrap();
    assert_eq!(res.status.code(), Some(0));
    assert!(res.stdout.is_empty());
    assert!(res.stderr.is_empty());
    assert_eq!(fs::read_to_string(&dest).unwrap(), expected);

    // 3. Re-running with identical output skips write and preserves mtime
    let mtime_before = fs::metadata(&dest).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(25));
    let out2 = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&graph_path)
        .arg("--out")
        .arg(&dest)
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(0));
    let mtime_after = fs::metadata(&dest).unwrap().modified().unwrap();
    assert_eq!(mtime_before, mtime_after);

    // 4. `--check` returns 0 when up to date
    let check_ok = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&graph_path)
        .arg("--out")
        .arg(&dest)
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(check_ok.status.code(), Some(0));
    assert!(check_ok.stdout.is_empty());
    assert!(check_ok.stderr.is_empty());

    // 5. `--check` returns 3 when missing or stale and leaves file untouched
    let missing_dest = dir.join("missing.d.ts");
    let check_missing = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&graph_path)
        .arg("--out")
        .arg(&missing_dest)
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(check_missing.status.code(), Some(3));
    assert!(!missing_dest.exists());

    fs::write(&dest, "// stale\n").unwrap();
    let check_stale = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&graph_path)
        .arg("--out")
        .arg(&dest)
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(check_stale.status.code(), Some(3));
    assert_eq!(fs::read_to_string(&dest).unwrap(), "// stale\n");

    // 6. `--check` without `--out` -> exit 2
    let bad_check = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&graph_path)
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(bad_check.status.code(), Some(2));

    // 7. Unsupported target -> exit 2
    let bad_target = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&graph_path)
        .args(["--target", "cobol"])
        .output()
        .unwrap();
    assert_eq!(bad_target.status.code(), Some(2));

    // 8. Refusing to overwrite input file -> exit 1 and preserves input
    let overwrite_self = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&graph_path)
        .arg("--out")
        .arg(&graph_path)
        .output()
        .unwrap();
    assert_eq!(overwrite_self.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&graph_path).unwrap(), snapshot);

    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "remote")]
#[test]
fn schema_export_handles_prefix_bearer_redirects_errors_and_pipe_to_generate() {
    use std::{
        io::{BufRead, BufReader},
        net::TcpListener,
        thread,
    };

    let snapshot = sample_snapshot_json();
    let expected_ts = generate_from_json(&snapshot, Target::TypeScript).unwrap();

    // Minimal synchronous fixture HTTP server (no Tokio needed under `--features remote`).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let snap_for_server = snapshot.clone();

    let handle = thread::spawn(move || {
        // Handle 5 sequential requests.
        for _ in 0..5 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut req_line = String::new();
            reader.read_line(&mut req_line).unwrap();

            let mut auth_header = None;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(val) = line
                    .strip_prefix("authorization:")
                    .or_else(|| line.strip_prefix("Authorization:"))
                {
                    auth_header = Some(val.trim().to_owned());
                }
            }

            let path = req_line.split_whitespace().nth(1).unwrap_or("");
            let response = match path {
                "/internal/axion/dt/graph" => {
                    if auth_header.as_deref() == Some("Bearer top-secret-token") {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            snap_for_server.len(),
                            snap_for_server
                        )
                    } else {
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned()
                    }
                }
                "/redir/dt/graph" => {
                    "HTTP/1.1 302 Found\r\nLocation: /internal/axion/dt/graph\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                }
                "/badjson/dt/graph" => {
                    let body = r#"{"contract_version":"9.9","source":"s","namespaces":[],"resources":[],"relationships":[],"routines":[],"capabilities":{}}"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                }
                _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned(),
            };
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });

    let dir = temp_dir("remote");
    let out_file = dir.join("schema.json");

    // 1. Valid prefixed export with Bearer token preserves exact bytes
    let ok = Command::new(axion_bin())
        .args([
            "schema",
            "export",
            "--url",
            &format!("http://{addr}/internal/axion/"),
            "--token-env",
            "AXION_TEST_TOKEN",
            "--out",
        ])
        .arg(&out_file)
        .env("AXION_TEST_TOKEN", "top-secret-token")
        .output()
        .unwrap();
    assert_eq!(
        ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(fs::read_to_string(&out_file).unwrap(), snapshot);

    // 2. Redirect does not follow and leaves existing file intact
    let redir = Command::new(axion_bin())
        .args([
            "schema",
            "export",
            "--url",
            &format!("http://{addr}/redir"),
            "--out",
        ])
        .arg(&out_file)
        .output()
        .unwrap();
    assert_eq!(redir.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&redir.stderr).contains("redirect 302"));
    assert_eq!(fs::read_to_string(&out_file).unwrap(), snapshot);

    // 3. 404 gives actionable prefix/metadata message and preserves file
    let not_found = Command::new(axion_bin())
        .args([
            "schema",
            "export",
            "--url",
            &format!("http://{addr}/nope"),
            "--out",
        ])
        .arg(&out_file)
        .output()
        .unwrap();
    assert_eq!(not_found.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&not_found.stderr).contains("404"));
    assert_eq!(fs::read_to_string(&out_file).unwrap(), snapshot);

    // 4. Wrong contract_version fails validation and preserves file
    let bad = Command::new(axion_bin())
        .args([
            "schema",
            "export",
            "--url",
            &format!("http://{addr}/badjson"),
            "--out",
        ])
        .arg(&out_file)
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(1));
    assert_eq!(fs::read_to_string(&out_file).unwrap(), snapshot);

    // 5. Pipe: schema export -> stdout -> generate --graph -
    let exported = Command::new(axion_bin())
        .args([
            "schema",
            "export",
            "--url",
            &format!("http://{addr}/internal/axion"),
            "--token-env",
            "AXION_TEST_TOKEN",
        ])
        .env("AXION_TEST_TOKEN", "top-secret-token")
        .output()
        .unwrap();
    assert_eq!(exported.status.code(), Some(0));

    let mut gen_child = Command::new(axion_bin())
        .args(["generate", "--graph", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gen_child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&exported.stdout)
        .unwrap();
    let gen_out = gen_child.wait_with_output().unwrap();
    assert_eq!(gen_out.status.code(), Some(0));
    assert_eq!(String::from_utf8(gen_out.stdout).unwrap(), expected_ts);

    handle.join().unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(all(feature = "sqlite", feature = "remote"))]
#[test]
fn end_to_end_sqlite_serve_export_generate_and_check() {
    use axion::driver::Driver;
    use std::io::{BufRead, BufReader};

    let dir = temp_dir("e2e_sqlite");
    let db_path = dir.join("app.db");
    let db_url = format!("sqlite:{}?mode=rwc", db_path.display());

    // Initialize a real SQLite table using Axion's SQLite driver.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let adapter = axion::drivers::sqlite::SqliteDriver::default()
            .connect(&db_url)
            .await
            .unwrap();
        adapter
            .exec_raw(
                "CREATE TABLE items (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, note TEXT)",
                json!([]),
            )
            .await
            .unwrap();
    });

    // Write axion.toml with `read_only = true` and port 0.
    let cfg_path = dir.join("axion.toml");
    fs::write(
        &cfg_path,
        format!(
            "[server]\nbind = \"127.0.0.1:0\"\n\n[database]\ndriver = \"sqlite\"\nurl = \"{}\"\n\n[api]\ntitle = \"CLI Test API\"\nmetadata = true\nhealth = true\nread_only = true\n",
            db_url.replace('\\', "\\\\")
        ),
    )
    .unwrap();

    // Pre-flight `axion db check` and `axion db inspect [--json]` before serving
    let db_check = Command::new(axion_bin())
        .args(["db", "check", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(
        db_check.status.code(),
        Some(0),
        "db check stderr: {}",
        String::from_utf8_lossy(&db_check.stderr)
    );
    assert!(String::from_utf8_lossy(&db_check.stdout).contains("ok: driver=sqlite"));

    let db_inspect = Command::new(axion_bin())
        .args(["db", "inspect", "--config"])
        .arg(&cfg_path)
        .output()
        .unwrap();
    assert_eq!(db_inspect.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&db_inspect.stdout).contains("main.items"));

    let db_inspect_json = Command::new(axion_bin())
        .args(["db", "inspect", "--config"])
        .arg(&cfg_path)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(db_inspect_json.status.code(), Some(0));
    axion_codegen::parse_snapshot_json(&String::from_utf8(db_inspect_json.stdout).unwrap())
        .expect("db inspect --json should emit a valid contract 1.1 snapshot");

    let mut server = Command::new(axion_bin())
        .args(["serve", "--config"])
        .arg(&cfg_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Wait for readiness by reading the bound URL from stderr (no fixed sleep).
    let stderr = server.stderr.take().unwrap();
    let mut reader = BufReader::new(stderr);
    let mut base_url = None;
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 {
        // `<title> <version> at http://… (N routes mounted)`
        if let Some((_, rest)) = line.split_once(" at http://") {
            let address = rest.split_whitespace().next().unwrap_or_default();
            base_url = Some(format!("http://{address}"));
            break;
        }
        line.clear();
    }
    let base_url = base_url.expect("server should print its address in the summary on stderr");

    // Verify `/health/live` and `/health/ready`
    let client = reqwest::blocking::Client::new();
    let live = client
        .get(format!("{base_url}/health/live"))
        .send()
        .unwrap();
    assert_eq!(live.status().as_u16(), 200);
    let ready = client
        .get(format!("{base_url}/health/ready"))
        .send()
        .unwrap();
    assert_eq!(ready.status().as_u16(), 200);

    // Export schema snapshot from the live binary
    let schema_path = dir.join("axion.schema.json");
    let export = Command::new(axion_bin())
        .args(["schema", "export", "--url", &base_url, "--out"])
        .arg(&schema_path)
        .output()
        .unwrap();
    assert_eq!(
        export.status.code(),
        Some(0),
        "export stderr: {}",
        String::from_utf8_lossy(&export.stderr)
    );

    // Generate TypeScript declarations from the exported snapshot
    let dts_path = dir.join("axion.d.ts");
    let generated = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&schema_path)
        .arg("--out")
        .arg(&dts_path)
        .output()
        .unwrap();
    assert_eq!(generated.status.code(), Some(0));

    let dts = fs::read_to_string(&dts_path).unwrap();
    assert!(dts.contains("export interface MainItems {"));
    // Because `read_only = true`, Create and Update must NOT be emitted
    assert!(!dts.contains("MainItemsCreate"));
    assert!(!dts.contains("MainItemsUpdate"));

    // Verify `--check` passes
    let check = Command::new(axion_bin())
        .args(["generate", "--graph"])
        .arg(&schema_path)
        .arg("--out")
        .arg(&dts_path)
        .arg("--check")
        .output()
        .unwrap();
    assert_eq!(check.status.code(), Some(0));

    // Terminate the server cleanly and verify stdout stayed empty.
    let _ = server.kill();
    let output = server.wait_with_output().unwrap();
    assert!(output.stdout.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

/// The contract language helpers rely on: JSON config, URL from the environment, one ready line
/// on stdout, and exit once stdin closes.
#[cfg(all(feature = "sqlite", feature = "remote"))]
#[test]
fn serve_launcher_contract() {
    use std::io::{BufRead, BufReader};

    let dir = temp_dir("launcher");
    let cfg = dir.join("axion.json");
    fs::write(
        &cfg,
        json!({
            "server": {"bind": "127.0.0.1:0"},
            "database": {"driver": "sqlite", "url_env": "LAUNCHER_DB"},
            "api": {"title": "Launcher", "cors": true, "docs": {"swagger": false}}
        })
        .to_string(),
    )
    .unwrap();

    let mut server = Command::new(axion_bin())
        .args(["serve", "--ready-json", "--exit-on-stdin-close"])
        .args(["--log-level", "warn", "--config"])
        .arg(&cfg)
        .args(["--bind", "0.0.0.0:0"])
        .env("LAUNCHER_DB", "sqlite::memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // Nothing was asked for, so the ready line is the first thing on stdout.
    let line = BufReader::new(server.stdout.take().unwrap())
        .lines()
        .next()
        .expect("server printed a ready line")
        .unwrap();
    let ready: serde_json::Value = serde_json::from_str(&line).expect("ready line is JSON");
    assert_eq!(ready["event"], "ready");
    assert_eq!(ready["protocol_version"], 1);
    assert_eq!(ready["driver"], "sqlite");
    assert_eq!(ready["version"], env!("CARGO_PKG_VERSION"));
    let url = ready["url"].as_str().unwrap();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");

    let client = reqwest::blocking::Client::new();
    let spec = client
        .get(format!("{url}/openapi.json"))
        .header("origin", "http://example.test")
        .send()
        .unwrap();
    assert!(spec.headers().contains_key("access-control-allow-origin"));
    assert!(spec.text().unwrap().contains("Launcher"));
    let swagger = client.get(format!("{url}/docs")).send().unwrap();
    assert_eq!(swagger.status().as_u16(), 404);

    drop(server.stdin.take());
    let started = std::time::Instant::now();
    while server.try_wait().unwrap().is_none() {
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "server outlived its closed stdin"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(server.wait().unwrap().success());

    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let failed = Command::new(axion_bin())
        .args(["serve", "--ready-json", "--log-level", "warn", "--config"])
        .arg(&cfg)
        .arg("--bind")
        .arg(occupied.local_addr().unwrap().to_string())
        .env("LAUNCHER_DB", "sqlite::memory:")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let event: serde_json::Value = serde_json::from_slice(&failed.stdout).unwrap();
    assert_eq!(event["protocol_version"], 1);
    assert_eq!(event["event"], "startup_error");
    assert_eq!(event["code"], "address_in_use");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("failed to bind listener"));

    // Each report flag adds its part; a closed stdin ends the server after it is ready.
    for (flag, routes, links) in [("--details", true, false), ("--summary", false, true)] {
        let output = Command::new(axion_bin())
            .args(["serve", "--ready-json", "--exit-on-stdin-close", flag])
            .args(["--types", "csharp", "--log-level", "warn", "--config"])
            .arg(&cfg)
            .env("LAUNCHER_DB", "sqlite::memory:")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map(|mut server| {
                let mut lines = BufReader::new(server.stdout.take().unwrap()).lines();
                let mut seen = String::new();
                for line in lines.by_ref().map(Result::unwrap) {
                    seen.push_str(&line);
                    seen.push('\n');
                    if line.starts_with("{\"") {
                        break;
                    }
                }
                drop(server.stdin.take());
                assert!(server.wait().unwrap().success());
                seen
            })
            .unwrap();
        assert!(output.contains("resources · "), "{flag}: {output}");
        assert_eq!(output.contains("Routes  "), routes, "{flag}: {output}");
        assert_eq!(output.contains("SQL → C#"), routes, "{flag}: {output}");
        assert_eq!(output.contains("OpenAPI spec:"), links, "{flag}: {output}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "serve")]
#[test]
fn serve_config_rejects_unknown_keys_and_disabled_drivers() {
    let dir = temp_dir("serve_cfg");

    // Unknown TOML key rejected early
    let bad_toml = dir.join("bad.toml");
    fs::write(
        &bad_toml,
        "[database]\ndriver = \"sqlite\"\nurl = \"sqlite::memory:\"\ntypo_key = true\n",
    )
    .unwrap();
    let res = Command::new(axion_bin())
        .args(["serve", "--config"])
        .arg(&bad_toml)
        .output()
        .unwrap();
    assert_eq!(res.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&res.stderr).contains("typo_key"));

    // Pool settings are validated before connecting
    for (settings, expected) in [
        ("max_connections = 0", "at least 1"),
        (
            "max_connections = 2\nmin_connections = 3",
            "must not exceed",
        ),
    ] {
        let pool_toml = dir.join("pool.toml");
        fs::write(
            &pool_toml,
            format!("[database]\ndriver = \"sqlite\"\nurl = \"sqlite::memory:\"\n{settings}\n"),
        )
        .unwrap();
        let res = Command::new(axion_bin())
            .args(["serve", "--config"])
            .arg(&pool_toml)
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&res.stderr).contains(expected));
    }

    // Disabled driver (`mssql` not enabled in default features) fails before connect
    #[cfg(not(feature = "mssql"))]
    {
        let mssql_toml = dir.join("mssql.toml");
        fs::write(
            &mssql_toml,
            "[database]\ndriver = \"mssql\"\nurl = \"mssql://localhost/db\"\n",
        )
        .unwrap();
        let res = Command::new(axion_bin())
            .args(["serve", "--config"])
            .arg(&mssql_toml)
            .output()
            .unwrap();
        assert_eq!(res.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&res.stderr).contains("--features mssql"));
    }

    let _ = fs::remove_dir_all(&dir);
}

/// The committed settings and launcher artifacts must match the CLI.
#[cfg(feature = "serve")]
#[test]
fn committed_setting_artifacts_are_current() {
    let bindings = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bindings");
    for (target, file, recipe) in [
        ("settings-schema", "dotnet/settings.schema.json", "gen"),
        (
            "csharp-options",
            "dotnet/Axion.Core/GeneratedOptions.g.cs",
            "gen",
        ),
        ("launcher-contract", "_shared/launcher.json", "gen-bindings"),
    ] {
        let out = Command::new(axion_bin())
            .args(["generate", "--target", target, "--check", "--out"])
            .arg(bindings.join(file))
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "run `just {recipe}`: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn full_loads_environment_and_serves_with_the_launcher() {
    use std::io::{BufRead, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let envfile = dir.path().join("explicit.env");
    fs::write(
        &envfile,
        "DATABASE_URL=sqlite::memory:\nAXION_SCHEMAS=main\n",
    )
    .unwrap();
    let mut server = Command::new(axion_bin())
        .current_dir(dir.path())
        .args(["full", "--env-file"])
        .arg(&envfile)
        .args([
            "--driver",
            "sqlite",
            "--listen",
            "127.0.0.1:0",
            "--types",
            "go",
            "--no-docs",
            "--ready-json",
            "--exit-on-stdin-close",
        ])
        .env("DATABASE_URL", "invalid")
        .env_remove("AXION_SCHEMAS")
        .env("RUST_LOG", "warn")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = Vec::new();
    let mut ready = false;
    for line in BufReader::new(server.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        if line.starts_with('{') {
            let event: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(event["event"], "ready");
            assert_eq!(event["driver"], "sqlite");
            ready = true;
            break;
        }
        output.push(line);
    }
    assert!(ready);
    assert!(
        output
            .iter()
            .any(|line| line == "Discovering schemas: main")
    );
    assert!(output.iter().any(|line| line.contains("SQL → Go")));
    assert!(!output.iter().any(|line| line.contains("Docs (Scalar)")));
    drop(server.stdin.take());
    assert!(server.wait().unwrap().success());
}

/// Every type the startup report names for a language is one that language's generator declares.
#[cfg(all(feature = "sqlite", feature = "remote"))]
#[test]
fn route_tree_names_the_generated_types() {
    use axion::{
        Language,
        api::{GeneratedApi, GeneratedOptions},
        driver::Driver,
        engine::Engine,
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (tree, graph) = rt.block_on(async {
        let adapter = axion::drivers::sqlite::SqliteDriver::default()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for sql in [
            "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
            // Its row name is the create type `items` reserves.
            "CREATE TABLE items_create (id INTEGER PRIMARY KEY)",
            "CREATE VIEW item_names AS SELECT name FROM items",
        ] {
            adapter.exec_raw(sql, json!([])).await.unwrap();
        }
        let engine = Engine::discover(adapter, vec![], "default").await.unwrap();
        let api = GeneratedApi::with_options(engine.clone(), GeneratedOptions::default()).unwrap();
        let tree = |language| {
            let mut out = Vec::new();
            api.write_routes_as(&mut out, language).unwrap();
            String::from_utf8(out).unwrap()
        };
        (
            [tree(Language::CSharp), tree(Language::TypeScript)],
            engine.graph().clone(),
        )
    });
    let graph = serde_json::to_string(&graph).unwrap();
    let csharp = generate_from_json(&graph, Target::CSharp).unwrap();
    let typescript = generate_from_json(&graph, Target::TypeScript).unwrap();

    // The word after a success status: `200 MainItems[]`.
    let named = |tree: &str| -> Vec<String> {
        let words: Vec<&str> = tree.split_whitespace().collect();
        words
            .windows(2)
            .filter(|w| matches!(w[0], "200" | "201"))
            .map(|w| w[1].trim_end_matches("[]").to_owned())
            .filter(|w| w.starts_with(char::is_uppercase))
            .collect()
    };
    let [cs_tree, ts_tree] = &tree;
    assert!(!cs_tree.contains('\u{1b}'), "piped output is plain");
    let names = named(cs_tree);
    assert!(names.contains(&"MainItems".to_owned()), "{cs_tree}");
    assert!(names.contains(&"MainItemNames".to_owned()), "{cs_tree}");
    assert!(
        names.iter().any(|n| n.starts_with("MainItemsCreate_")),
        "{cs_tree}"
    );
    assert_eq!(names, named(ts_tree));
    for name in &names {
        assert!(
            csharp
                .lines()
                .any(|l| l == format!("public sealed record {name}")),
            "C# declares no `{name}`:\n{csharp}"
        );
        assert!(
            typescript.contains(&format!("export interface {name} {{")),
            "TypeScript declares no `{name}`:\n{typescript}"
        );
    }
}
