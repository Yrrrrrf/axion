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
    let target = parse_target(&args.target)?;

    if args.check && is_stdout(args.out.as_deref()) {
        return Err(CliError::usage(
            "`--check` requires a file destination via `--out <PATH>` (cannot check stdout)",
        ));
    }

    let reading_stdin = args.graph == Path::new("-");
    if !reading_stdin
        && let Some(out_path) = args.out.as_deref().filter(|p| *p != Path::new("-"))
        && paths_refer_to_same_file(&args.graph, out_path)
    {
        return Err(CliError::operational(format!(
            "refusing to overwrite input snapshot `{}` with generated output",
            args.graph.display()
        )));
    }

    let graph_json = if reading_stdin {
        let mut buf = String::new();
        io::stdin().read_to_string(&mut buf).map_err(|err| {
            CliError::operational(format!("failed to read graph from stdin: {err}"))
        })?;
        buf
    } else {
        fs::read_to_string(&args.graph).map_err(|err| {
            CliError::operational(format!(
                "failed to read graph snapshot `{}`: {err}",
                args.graph.display()
            ))
        })?
    };

    let generated = generate_from_json(&graph_json, target).map_err(|err| {
        let source = if reading_stdin {
            "stdin".to_owned()
        } else {
            args.graph.display().to_string()
        };
        CliError::operational(format!(
            "failed to generate declarations from `{source}`: {err}"
        ))
    })?;

    if args.check {
        let out_path = args
            .out
            .as_deref()
            .ok_or_else(|| CliError::usage("`--check` requires `--out <PATH>`"))?;
        match check_artifact(out_path, generated.as_bytes())
            .map_err(|err| CliError::operational(err.to_string()))?
        {
            CheckStatus::UpToDate => Ok(()),
            CheckStatus::Missing => Err(CliError::stale(format!(
                "generated file `{}` is missing; run `axion generate --graph {} --out {}` to generate it",
                out_path.display(),
                args.graph.display(),
                out_path.display(),
            ))),
            CheckStatus::Stale => Err(CliError::stale(format!(
                "generated file `{}` is out of date; run `axion generate --graph {} --out {}` to update it",
                out_path.display(),
                args.graph.display(),
                out_path.display(),
            ))),
        }
    } else {
        write_artifact(args.out.as_deref(), generated.as_bytes())
            .map_err(|err| CliError::operational(err.to_string()))
    }
}

fn parse_target(raw: &str) -> Result<Target, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "typescript" | "ts" => Ok(Target::TypeScript),
        "client" | "ts-client" => Ok(Target::TypeScriptClient),
        other => Err(CliError::usage(format!(
            "unsupported target `{other}` (supported targets: typescript, client)"
        ))),
    }
}
