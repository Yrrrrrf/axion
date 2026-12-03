//! `axion generate` — offline consumer declaration generation from a saved snapshot.

use crate::{
    CliError,
    args::GenerateArgs,
    output::{CheckStatus, check_artifact, is_stdout, paths_refer_to_same_file, write_artifact},
};
use axion_codegen::{Target, generate_from_json};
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

    let generated = match args.target.trim().to_ascii_lowercase().as_str() {
        kind @ ("settings-schema" | "csharp-options") => {
            if args.graph.is_some() {
                return Err(CliError::usage(format!(
                    "target `{kind}` takes no `--graph`"
                )));
            }
            from_settings(kind)?
        }
        other => from_graph(parse_target(other)?, &args)?,
    };

    if args.check {
        let out_path = args
            .out
            .as_deref()
            .ok_or_else(|| CliError::usage("`--check` requires `--out <PATH>`"))?;
        match check_artifact(out_path, generated.as_bytes())
            .map_err(|err| CliError::operational(err.to_string()))?
        {
            CheckStatus::UpToDate => Ok(()),
            CheckStatus::Missing => Err(CliError::stale(stale(&args, out_path, "is missing"))),
            CheckStatus::Stale => Err(CliError::stale(stale(&args, out_path, "is out of date"))),
        }
    } else {
        write_artifact(args.out.as_deref(), generated.as_bytes())
            .map_err(|err| CliError::operational(err.to_string()))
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

fn from_graph(target: Target, args: &GenerateArgs) -> Result<String, CliError> {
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

    generate_from_json(&graph_json, target).map_err(|err| {
        let source = if reading_stdin {
            "stdin".to_owned()
        } else {
            graph.display().to_string()
        };
        CliError::operational(format!(
            "failed to generate declarations from `{source}`: {err}"
        ))
    })
}

/// Contracts other languages build on, derived from this build's server settings.
#[cfg(feature = "serve")]
fn from_settings(target: &str) -> Result<String, CliError> {
    use axion::api::{DocsConfig, ServerSettings};

    let failed =
        |err: String| CliError::operational(format!("failed to generate `{target}`: {err}"));
    let schema = ServerSettings::json_schema();
    if target == "settings-schema" {
        let text = serde_json::to_string_pretty(&schema).map_err(|e| failed(e.to_string()))?;
        return Ok(text + "\n");
    }
    let preset = |name, docs: DocsConfig| {
        serde_json::to_value(docs)
            .map(|value| (name, value))
            .map_err(|e| failed(e.to_string()))
    };
    let presets = [
        preset("all", DocsConfig::all())?,
        preset("none", DocsConfig::none())?,
        preset("scalar_only", DocsConfig::scalar_only())?,
        preset("swagger_only", DocsConfig::swagger_only())?,
    ];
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
        other => Err(CliError::usage(format!(
            "unsupported target `{other}` (supported targets: typescript, client, csharp, settings-schema, csharp-options)"
        ))),
    }
}
