//! `axion generate` — offline consumer declaration generation from a saved snapshot.

use crate::{
    CliError,
    args::GenerateArgs,
    output::{CheckStatus, check_artifact, is_stdout, paths_refer_to_same_file, write_artifact},
};
use axion_codegen::{ProtoLock, Target, generate_from_json, generate_proto_from_json_with_lock};
use std::{
    fs,
    io::{self, Read},
    path::Path,
};

pub fn run(args: GenerateArgs) -> Result<(), CliError> {
    if args.check && is_stdout(args.out.as_deref()) {
        return Err(CliError::usage(
            "`--check` requires a file destination via `--out <PATH>` (cannot check stdout)",
        ));
    }

    let (generated, updated_lock) = match args.target.trim().to_ascii_lowercase().as_str() {
        kind @ ("settings-schema" | "csharp-options" | "launcher-contract") => {
            if args.graph.is_some() {
                return Err(CliError::usage(format!(
                    "target `{kind}` takes no `--graph`"
                )));
            }
            if args.proto_lock.is_some() {
                return Err(CliError::usage(
                    "`--proto-lock` is only supported with `--target proto`",
                ));
            }
            (from_settings(kind)?, None)
        }
        other => {
            let target = parse_target(other)?;
            if target != Target::Proto && args.proto_lock.is_some() {
                return Err(CliError::usage(
                    "`--proto-lock` is only supported with `--target proto`",
                ));
            }
            from_graph(target, &args)?
        }
    };

    if args.check {
        let out_path = args
            .out
            .as_deref()
            .ok_or_else(|| CliError::usage("`--check` requires `--out <PATH>`"))?;
        match check_artifact(out_path, generated.as_bytes())
            .map_err(|err| CliError::operational(err.to_string()))?
        {
            CheckStatus::UpToDate => {}
            CheckStatus::Missing => {
                return Err(CliError::stale(stale(&args, out_path, "is missing")));
            }
            CheckStatus::Stale => {
                return Err(CliError::stale(stale(&args, out_path, "is out of date")));
            }
        }
        if let (Some(lock_path), Some(lock_bytes)) = (args.proto_lock.as_deref(), updated_lock) {
            match check_artifact(lock_path, &lock_bytes)
                .map_err(|err| CliError::operational(err.to_string()))?
            {
                CheckStatus::UpToDate => {}
                CheckStatus::Missing => {
                    return Err(CliError::stale(stale(&args, lock_path, "is missing")));
                }
                CheckStatus::Stale => {
                    return Err(CliError::stale(stale(&args, lock_path, "is out of date")));
                }
            }
        }
        Ok(())
    } else {
        write_artifact(args.out.as_deref(), generated.as_bytes())
            .map_err(|err| CliError::operational(err.to_string()))?;
        if let (Some(lock_path), Some(lock_bytes)) = (args.proto_lock.as_deref(), updated_lock) {
            write_artifact(Some(lock_path), &lock_bytes)
                .map_err(|err| CliError::operational(err.to_string()))?;
        }
        Ok(())
    }
}

fn stale(args: &GenerateArgs, out: &Path, state: &str) -> String {
    let graph = args
        .graph
        .as_deref()
        .map(|graph| format!(" --graph {}", graph.display()))
        .unwrap_or_default();
    format!(
        "generated file `{}` {state}; run `axion generate{graph} --target {} --out {}`",
        out.display(),
        args.target,
        out.display(),
    )
}

fn from_graph(target: Target, args: &GenerateArgs) -> Result<(String, Option<Vec<u8>>), CliError> {
    let graph = args
        .graph
        .as_deref()
        .ok_or_else(|| CliError::usage("`--graph <PATH|->` is required for this target"))?;
    let reading_stdin = graph == Path::new("-");
    if !reading_stdin
        && let Some(out_path) = args.out.as_deref().filter(|p| *p != Path::new("-"))
        && paths_refer_to_same_file(graph, out_path)
    {
        return Err(CliError::operational(format!(
            "refusing to overwrite input snapshot `{}` with generated output",
            graph.display()
        )));
    }

    let graph_json = if reading_stdin {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf).map_err(|err| {
            CliError::operational(format!("failed to read graph from stdin: {err}"))
        })?;
        buf
    } else {
        fs::read_to_string(graph).map_err(|err| {
            CliError::operational(format!(
                "failed to read graph snapshot `{}`: {err}",
                graph.display()
            ))
        })?
    };

    let source_name = || {
        if reading_stdin {
            "stdin".to_owned()
        } else {
            graph.display().to_string()
        }
    };

    if target == Target::Proto {
        let existing_lock = match args.proto_lock.as_deref() {
            Some(lock_path) if lock_path.exists() => {
                let raw = fs::read_to_string(lock_path).map_err(|err| {
                    CliError::operational(format!(
                        "failed to read proto lockfile `{}`: {err}",
                        lock_path.display()
                    ))
                })?;
                Some(serde_json::from_str::<ProtoLock>(&raw).map_err(|err| {
                    CliError::operational(format!(
                        "invalid proto lockfile `{}`: {err}",
                        lock_path.display()
                    ))
                })?)
            }
            _ => None,
        };
        let (proto_text, next_lock) =
            generate_proto_from_json_with_lock(&graph_json, existing_lock.as_ref()).map_err(
                |err| {
                    CliError::operational(format!(
                        "failed to generate declarations from `{}`: {err}",
                        source_name()
                    ))
                },
            )?;
        let lock_bytes = if args.proto_lock.is_some() {
            let mut text = serde_json::to_string_pretty(&next_lock)
                .map_err(|err| CliError::operational(err.to_string()))?;
            text.push('\n');
            Some(text.into_bytes())
        } else {
            None
        };
        return Ok((proto_text, lock_bytes));
    }

    let out = generate_from_json(&graph_json, target).map_err(|err| {
        CliError::operational(format!(
            "failed to generate declarations from `{}`: {err}",
            source_name()
        ))
    })?;
    Ok((out, None))
}

/// Contracts other languages build on, derived from this build's server settings.
#[cfg(feature = "serve")]
fn from_settings(target: &str) -> Result<String, CliError> {
    use axion::api::ServerSettings;

    let failed =
        |err: String| CliError::operational(format!("failed to generate `{target}`: {err}"));
    if target == "launcher-contract" {
        let text = serde_json::to_string_pretty(&crate::launcher::contract())
            .map_err(|err| failed(err.to_string()))?;
        return Ok(text + "\n");
    }
    let schema = ServerSettings::json_schema();
    if target == "settings-schema" {
        let text = serde_json::to_string_pretty(&schema).map_err(|e| failed(e.to_string()))?;
        return Ok(text + "\n");
    }
    let presets = crate::launcher::docs_presets()
        .into_iter()
        .map(|(name, docs)| serde_json::to_value(docs).map(|value| (name, value)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| failed(err.to_string()))?;
    axion_codegen::csharp_options(&schema, &presets).map_err(|e| failed(e.to_string()))
}

#[cfg(not(feature = "serve"))]
fn from_settings(target: &str) -> Result<String, CliError> {
    Err(CliError::operational(format!(
        "target `{target}` needs a build with a driver feature such as `--features sqlite`"
    )))
}

fn parse_target(raw: &str) -> Result<Target, CliError> {
    match raw {
        "typescript" | "ts" => Ok(Target::TypeScript),
        "client" | "ts-client" => Ok(Target::TypeScriptClient),
        "csharp" | "cs" => Ok(Target::CSharp),
        "proto" | "protobuf" => Ok(Target::Proto),
        other => Err(CliError::usage(format!(
            "unsupported target `{other}` (supported targets: typescript, client, csharp, proto, settings-schema, csharp-options, launcher-contract)"
        ))),
    }
}
