//! Minimal TypeScript declaration generator example.
//!
//! Usage:
//!   cargo run --quiet -p axion-codegen --example generate -- schema.json > axion.d.ts
//!   cargo run --quiet -p axion-codegen --example generate -- - < schema.json > axion.d.ts

use axion_codegen::{Target, generate_from_json};
use std::{
    env, fs,
    io::{self, Read, Write},
    process::ExitCode,
};

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "axion-codegen: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut args = env::args().skip(1);
    let Some(path) = args.next() else {
        return Err("usage: generate <schema.json | ->".into());
    };
    if args.next().is_some() {
        return Err("expected a single input argument: <schema.json | ->".into());
    }

    let json = if path == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|err| format!("failed to read stdin: {err}"))?;
        buf
    } else {
        fs::read_to_string(&path).map_err(|err| format!("failed to read `{path}`: {err}"))?
    };

    let output = generate_from_json(&json, Target::TypeScript).map_err(|err| err.to_string())?;
    io::stdout()
        .write_all(output.as_bytes())
        .map_err(|err| format!("failed to write stdout: {err}"))?;
    Ok(())
}
