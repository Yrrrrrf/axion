use axion::axion_routine;

#[axion_routine(schema = "academic")]
pub async fn calc_credits(program_id: i64) -> i64 {
    program_id
}

fn main() {}
