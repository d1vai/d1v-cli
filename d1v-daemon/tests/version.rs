//! `d1vd --version` prints the version and exits without starting the daemon: the data
//! directory is not created, so no lock or endpoint can exist.

use std::process::{Command, Stdio};

#[test]
fn version_prints_and_exits_without_touching_the_data_directory() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("never-created");
    let output = Command::new(env!("CARGO_BIN_EXE_d1vd"))
        .arg("--version")
        .env("D1V_LOCAL_HOME", &root)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(output.status.success(), "exit status {}", output.status);
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("d1vd {}\n", env!("CARGO_PKG_VERSION"))
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!root.exists(), "the data directory was created");
}
