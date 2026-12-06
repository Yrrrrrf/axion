//! Entry point for the `axion` native CLI executable.

/// Opt-in allocator for allocation-heavy serving.
#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod args;
mod commands;
#[cfg(feature = "serve")]
mod config;
#[cfg(feature = "serve")]
mod launcher;
mod output;

use args::{Cli, Commands};
use clap::Parser;
use std::{
    io::{self, Write},
    process::ExitCode,
};

/// Exit codes defined by the Axion CLI contract.
pub(crate) const EXIT_OK: u8 = 0;
pub(crate) const EXIT_ERROR: u8 = 1;
pub(crate) const EXIT_USAGE: u8 = 2;
pub(crate) const EXIT_STALE: u8 = 3;

/// An error with what caused it ("Database operation failed" alone says nothing), minus the
/// connection string that some drivers echo.
#[cfg(feature = "serve")]
pub(crate) fn describe_error(error: &dyn std::error::Error, secret_url: &str) -> String {
    let mut message = error.to_string();
    for cause in std::iter::successors(error.source(), |cause| cause.source()) {
        let cause = cause.to_string();
        if !message.contains(&cause) {
            message = format!("{message}: {cause}");
        }
    }
    if secret_url.is_empty() {
        message
    } else {
        message.replace(secret_url, "<redacted-url>")
    }
}

/// Structured top-level CLI error carrying an explicit exit code and message.
#[derive(Debug)]
pub(crate) struct CliError {
    pub exit_code: u8,
    pub message: String,
    #[cfg(feature = "serve")]
    pub startup_error: Option<launcher::StartupError>,
}

impl CliError {
    pub(crate) fn operational(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_ERROR,
            message: message.into(),
            #[cfg(feature = "serve")]
            startup_error: None,
        }
    }

    pub(crate) fn usage(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_USAGE,
            message: message.into(),
            #[cfg(feature = "serve")]
            startup_error: None,
        }
    }

    pub(crate) fn stale(message: impl Into<String>) -> Self {
        Self {
            exit_code: EXIT_STALE,
            message: message.into(),
            #[cfg(feature = "serve")]
            startup_error: None,
        }
    }

    #[cfg(feature = "serve")]
    pub fn during_startup(mut self, code: launcher::StartupError) -> Self {
        self.startup_error = Some(code);
        self
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(()) => ExitCode::from(EXIT_OK),
        Err(err) => {
            let _ = writeln!(io::stderr(), "error: {}", err.message);
            ExitCode::from(err.exit_code)
        }
    }
}

fn dispatch(cli: Cli) -> Result<(), CliError> {
    match cli.command {
        Commands::Generate(args) => commands::generate::run(args),
        Commands::Schema(args) => commands::schema::run(args),
        Commands::Serve(args) => commands::serve::run(args),
        Commands::Full(args) => commands::full::run(args),
        Commands::Db(args) => commands::db::run(args),
    }
}
