use tear_run::HostCommand;
use tear_run::test::{BatchConfig, SingleTest};

const RUNS: usize = 16;

pub fn run(binary: &str, test: &str) {
    let command = HostCommand::new(binary);
    let report = SingleTest::process(command).run(&BatchConfig {
        test: Some(test.into()),
        runs: RUNS,
        ..Default::default()
    });
    assert!(report.is_ok(), "{:?}", report.failure);
    assert_eq!(report.runs_executed, RUNS);
    assert!(report.total_steps > 0);
}
