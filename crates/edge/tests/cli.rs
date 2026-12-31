//! The commands the Windows setup runs, and what they tell the person there.

mod support;

use std::path::Path;
use std::process::Output;

use support::MockCloud;

async fn edge(home: &Path, args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_schoolos-edge"))
        .args(args)
        .env("SCHOOLOS_EDGE_HOME", home)
        .output()
        .await
        .unwrap()
}

fn said(output: &Output) -> String {
    String::from_utf8_lossy(&[output.stdout.as_slice(), &output.stderr].concat()).into_owned()
}

#[tokio::test]
async fn pairing_names_the_school() {
    let cloud = MockCloud::start().await;
    let home = tempfile::tempdir().unwrap();

    let output = edge(home.path(), &["pair", "--cloud", &cloud.base, "--", "ABCD2345"]).await;

    assert!(output.status.success(), "{}", said(&output));
    assert!(said(&output).contains("Connected to Test School, Main Campus."));
    let output = edge(home.path(), &["status"]).await;
    assert!(output.status.success(), "{}", said(&output));
    assert!(said(&output).contains("Test School / Main Campus"));
    assert!(said(&output).contains("0 events pending"));
}

#[tokio::test]
async fn a_code_that_is_not_known_changes_nothing() {
    let cloud = MockCloud::start().await;
    let home = tempfile::tempdir().unwrap();
    edge(home.path(), &["pair", "--cloud", &cloud.base, "ABCD2345"]).await;

    let output = edge(home.path(), &["pair", "--cloud", &cloud.base, support::UNKNOWN_CODE]).await;

    assert_eq!(output.status.code(), Some(1));
    assert!(said(&output).contains("SchoolOS doesn't know this code"));
    assert!(said(&edge(home.path(), &["status"]).await).contains("Test School"));
}

#[tokio::test]
async fn no_connection_is_said_plainly() {
    let home = tempfile::tempdir().unwrap();

    let output = edge(home.path(), &["pair", "--cloud", "http://127.0.0.1:9", "ABCD2345"]).await;

    assert_eq!(output.status.code(), Some(1));
    assert!(said(&output).contains("Can't reach http://127.0.0.1:9."));
}

#[tokio::test]
async fn status_reports_an_unpaired_machine() {
    let home = tempfile::tempdir().unwrap();

    let output = edge(home.path(), &["status"]).await;

    assert!(output.status.success(), "{}", said(&output));
    assert!(said(&output).contains("not paired"));
    assert!(said(&output).contains("0 events pending"));
}
