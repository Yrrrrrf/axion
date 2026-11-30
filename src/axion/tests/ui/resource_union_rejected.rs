use axion::prelude::*;

#[derive(AxionResource)]
#[axion(table = "bad")]
union BadUnion {
    a: i32,
    b: u32,
}

fn main() {}
