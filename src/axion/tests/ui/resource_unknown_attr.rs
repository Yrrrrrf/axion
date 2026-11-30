use axion::prelude::*;

#[derive(AxionResource, serde::Serialize, serde::Deserialize)]
#[axion(table = "users", bogus = "nope")]
struct BadAttr {
    #[axion(pk)]
    id: i64,
}

fn main() {}
