//! `axion schema export` — fetch and validate `GET /dt/graph` from a running Axion server.

use crate::{
    CliError,
    args::{SchemaArgs, SchemaCommands},
};

pub fn run(args: SchemaArgs) -> Result<(), CliError> {
    match args.command {
        SchemaCommands::Export(export_args) => run_export(export_args),
    }
}

#[cfg(not(feature = "remote"))]
fn run_export(_args: crate::args::SchemaExportArgs) -> Result<(), CliError> {
    Err(CliError::operational(
        "`axion schema export` is not enabled in this build; rebuild with `--features remote`",
    ))
}

#[cfg(feature = "remote")]
fn run_export(args: crate::args::SchemaExportArgs) -> Result<(), CliError> {
    use crate::output::write_artifact;
    use axion_codegen::parse_snapshot_json;
    use reqwest::{
        blocking::Client,
        header::{ACCEPT, AUTHORIZATION, HeaderValue},
        redirect::Policy,
    };
    use std::{env, time::Duration};

    if args.timeout == 0 {
        return Err(CliError::usage("`--timeout` must be at least 1 second"));
    }

    let endpoint = build_graph_url(&args.url)?;

    let auth_header = if let Some(ref var_name) = args.token_env {
        let token = env::var(var_name).map_err(|_| {
            CliError::operational(format!(
                "environment variable `{var_name}` referenced by `--token-env` is not set"
            ))
        })?;
        if token.trim().is_empty() {
            return Err(CliError::operational(format!(
                "environment variable `{var_name}` referenced by `--token-env` is empty"
            )));
        }
        let mut value = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
            CliError::operational(format!(
                "environment variable `{var_name}` contains characters not valid in an HTTP Authorization header"
            ))
        })?;
        value.set_sensitive(true);
        Some(value)
    } else {
        None
    };

    let client = Client::builder()
        .timeout(Duration::from_secs(args.timeout))
        .redirect(Policy::none())
        .build()
        .map_err(|err| CliError::operational(format!("failed to initialize HTTP client: {err}")))?;

    let mut req = client
        .get(endpoint.clone())
        .header(ACCEPT, "application/json");
    if let Some(auth) = auth_header {
        req = req.header(AUTHORIZATION, auth);
    }

    let resp = req.send().map_err(|err| {
        if err.is_timeout() {
            CliError::operational(format!(
                "timed out after {}s requesting `{endpoint}`",
                args.timeout
            ))
        } else {
            CliError::operational(format!("failed to request `{endpoint}`: {err}"))
        }
    })?;

    let status = resp.status();
    if status.is_redirection() {
        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("<unknown>");
        return Err(CliError::operational(format!(
            "server responded with redirect {} (Location: {location}) for `{endpoint}`; pass the final configured base URL via `--url`",
            status.as_u16()
        )));
    }
    if status.as_u16() == 404 {
        return Err(CliError::operational(format!(
            "received HTTP 404 Not Found from `{endpoint}`; verify the API base prefix and ensure `[api] metadata = true` is enabled on the server"
        )));
    }
    if !status.is_success() {
        return Err(CliError::operational(format!(
            "received HTTP {} from `{endpoint}`",
            status
        )));
    }

    let body = resp.bytes().map_err(|err| {
        CliError::operational(format!(
            "failed to read response body from `{endpoint}`: {err}"
        ))
    })?;

    let text = std::str::from_utf8(&body).map_err(|err| {
        CliError::operational(format!(
            "response from `{endpoint}` is not valid UTF-8: {err}"
        ))
    })?;

    // Validate the snapshot using the shared codegen parser without running an emitter,
    // while preserving the server's exact response bytes on write.
    parse_snapshot_json(text).map_err(|err| {
        CliError::operational(format!(
            "invalid schema snapshot received from `{endpoint}`: {err}"
        ))
    })?;

    write_artifact(args.out.as_deref(), &body).map_err(|err| CliError::operational(err.to_string()))
}

#[cfg(feature = "remote")]
fn build_graph_url(base: &str) -> Result<url::Url, CliError> {
    let mut url = url::Url::parse(base).map_err(|err| {
        CliError::usage(format!(
            "invalid `--url` `{base}`: {err} (expected an http:// or https:// base URL)"
        ))
    })?;

    if !matches!(url.scheme(), "http" | "https") {
        return Err(CliError::usage(format!(
            "unsupported URL scheme `{}` in `--url` (only http and https are supported)",
            url.scheme()
        )));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CliError::usage(
            "`--url` must not contain embedded credentials; use `--token-env` for authentication",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(CliError::usage(
            "`--url` must be a base URL without a query string or fragment",
        ));
    }
    if url.host_str().is_none() {
        return Err(CliError::usage("`--url` must include a host"));
    }

    {
        let mut segments = url.path_segments_mut().map_err(|()| {
            CliError::usage("`--url` cannot be used as a base URL for `/dt/graph`")
        })?;
        segments.pop_if_empty();
        segments.push("dt");
        segments.push("graph");
    }

    Ok(url)
}
