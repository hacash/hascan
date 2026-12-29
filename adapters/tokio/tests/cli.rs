use std::process::Command;

#[test]
fn cli_contract() {
    let binary = env!("CARGO_BIN_EXE_hascan-query");
    let help = Command::new(binary).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(
        String::from_utf8(help.stdout)
            .unwrap()
            .contains("hascan-query serve --db FILE")
    );
    for (args, message) in [
        (vec!["serve"], "--db is required"),
        (
            vec!["serve", "--readers", "0"],
            "readers must be between 1 and 32",
        ),
        (
            vec!["serve", "--bind", "0.0.0.0:0"],
            "bind must be a loopback address",
        ),
    ] {
        let result = Command::new(binary).args(args).output().unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8(result.stderr).unwrap().contains(message));
    }
}
