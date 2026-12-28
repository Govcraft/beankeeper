//! Failed JSON commands answer on stdout without changing stderr.

use std::error::Error;
use std::process::{Command, Stdio};

use assert_cmd::cargo::CommandCargoExt;
use serde_json::Value;
use tempfile::{TempDir, tempdir};

type TestResult = Result<(), Box<dyn Error>>;

fn ledger() -> Result<TempDir, Box<dyn Error>> {
    let dir = tempdir()?;
    assert!(bk(&dir)?.arg("init").output()?.status.success());
    Ok(dir)
}

fn bk(dir: &TempDir) -> Result<Command, Box<dyn Error>> {
    let mut command = Command::cargo_bin("bk")?;
    command
        .env_remove("BEANKEEPER_PASSPHRASE_CMD")
        .env_remove("BEANKEEPER_COMPANY")
        .arg("--db")
        .arg(dir.path().join("books.db"));
    Ok(command)
}

#[test]
fn json_failure_writes_the_same_envelope_to_both_streams() -> TestResult {
    let dir = ledger()?;
    for (args, code, exit) in [
        (
            ["--json", "company", "show", "missing"].as_slice(),
            "NOT_FOUND",
            5,
        ),
        // Rejected while parsing arguments, before the command runs.
        (
            &["--json", "txn", "list", "--currency", "bogus"],
            "VALIDATION",
            3,
        ),
    ] {
        let output = bk(&dir)?.args(args).output()?;
        assert_eq!(output.status.code(), Some(exit), "{args:?}");
        assert_eq!(output.stdout, output.stderr, "{args:?}");
        let envelope: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["error"]["code"], code);
    }
    Ok(())
}

#[test]
fn table_failure_leaves_stdout_empty() -> TestResult {
    let dir = ledger()?;
    let output = bk(&dir)?.args(["company", "show", "missing"]).output()?;
    assert_eq!(output.status.code(), Some(5));
    assert_eq!(output.stdout, b"");
    assert!(String::from_utf8(output.stderr)?.starts_with("error: "));
    Ok(())
}

#[cfg(unix)]
#[test]
fn merged_streams_receive_one_envelope() -> TestResult {
    let dir = ledger()?;
    let (mut reader, writer) = std::io::pipe()?;
    let mut command = bk(&dir)?;
    command
        .args(["--json", "company", "show", "missing"])
        .stdout(writer.try_clone()?)
        .stderr(writer);
    let mut child = command.spawn()?;
    // The command keeps the write ends open until it is dropped.
    drop(command);
    let envelope: Value = serde_json::from_reader(&mut reader)?;
    assert_eq!(envelope["error"]["code"], "NOT_FOUND");
    assert_eq!(child.wait()?.code(), Some(5));
    Ok(())
}

#[test]
fn closed_stdout_preserves_the_failure_exit_code() -> TestResult {
    let dir = ledger()?;
    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    let output = bk(&dir)?
        .args(["--json", "company", "show", "missing"])
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()?;
    assert_eq!(output.status.code(), Some(5));
    let envelope: Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(envelope["error"]["code"], "NOT_FOUND");
    Ok(())
}
