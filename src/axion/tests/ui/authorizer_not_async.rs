use axion::prelude::*;

#[axion_authorizer]
fn not_async(parts: &Parts) -> Result<(), Response> {
    let _ = parts;
    Ok(())
}

fn main() {}
