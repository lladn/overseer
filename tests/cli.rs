use std::process::Command;

#[test]
fn version_prints() {
    let out = Command::new(env!("CARGO_BIN_EXE_overseer"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(out.status.success());
    let expected = format!("overseer {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
}
