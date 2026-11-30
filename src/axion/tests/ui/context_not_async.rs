use axion::prelude::*;

#[axion_context]
fn not_async(parts: &Parts) -> Result<ExecutionContext, Response> {
    let _ = parts;
    Ok(ExecutionContext::new())
}

fn main() {}
