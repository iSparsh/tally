#[path = "../../tear.rs"]
mod tear;

const HOST: &str = env!("CARGO_BIN_EXE_tally-tear-history");

#[test]
fn copy_history() {
    tear::run(HOST, "copy-history");
}
