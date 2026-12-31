use std::process::Command;

#[test]
fn status_reports_an_unpaired_machine() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_schoolos-edge"))
        .arg("status")
        .env("SCHOOLOS_EDGE_HOME", home.path())
        .output()
        .unwrap();

    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("not paired"), "{text}");
    assert!(text.contains("buffer:  0 events pending"), "{text}");
}
