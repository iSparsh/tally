#[path = "../../tear.rs"]
mod tear;

const HOST: &str = env!("CARGO_BIN_EXE_tally-tear-transfers");

#[test]
fn transfer_conflicts() {
    tear::run(HOST, "transfer-conflicts");
}

#[test]
fn transfer_merges() {
    tear::run(HOST, "transfer-merges");
}
