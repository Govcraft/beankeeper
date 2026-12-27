//! A company ledger with yearly tax facts, driven through the CLI.

use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::{Command, Output},
};

use assert_cmd::prelude::*;
use serde_json::Value;

pub type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Books of one company and the command that keeps its tax facts.
pub struct TaxBooks {
    dir: tempfile::TempDir,
    command: &'static str,
}

impl TaxBooks {
    pub fn new(command: &'static str, accounts: &[(&str, &str)]) -> TestResult<Self> {
        let books = Self {
            dir: tempfile::tempdir()?,
            command,
        };
        fs::write(books.path("key"), "local test ledger passphrase")?;
        books.data(&["init"])?;
        books.data(&["company", "create", "acme", "Acme"])?;
        for (code, kind) in accounts {
            let name = format!("Account {code}");
            books.data(&["account", "create", code, &name, "--type", kind])?;
        }
        Ok(books)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn run(&self, args: &[&str]) -> TestResult<Output> {
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(self.path("books.db"))
            .arg("--passphrase-file")
            .arg(self.path("key"))
            .args(["--json", "--company", "acme"])
            .env("BEANKEEPER_CURRENCY", "USD");
        for key in [
            "BEANKEEPER_DB",
            "BEANKEEPER_COMPANY",
            "BEANKEEPER_PASSPHRASE_CMD",
            "BK_AGENT_TOKEN",
            "BK_ACTOR",
        ] {
            command.env_remove(key);
        }
        Ok(command.args(args).output()?)
    }

    pub fn data(&self, args: &[&str]) -> TestResult<Value> {
        let output = self.run(args)?;
        assert!(
            output.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let envelope: Value = serde_json::from_slice(&output.stdout)?;
        Ok(envelope["data"].clone())
    }

    pub fn refusal(&self, args: &[&str]) -> TestResult<String> {
        let output = self.run(args)?;
        assert!(!output.status.success(), "{args:?} should be refused");
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    pub fn post(&self, date: &str, debit: &str, credit: &str, amount: &str) -> TestResult<String> {
        let posted = self.data(&[
            "txn",
            "post",
            "--description",
            "Tax fixture",
            "--date",
            date,
            "--debit",
            &format!("{debit}:{amount}"),
            "--credit",
            &format!("{credit}:{amount}"),
        ])?;
        Ok(posted["id"].to_string())
    }

    /// Write a JSON input and return the arguments that record it.
    fn record(
        &self,
        kind: &str,
        input: &Value,
        receipt: Option<&Value>,
    ) -> TestResult<Vec<String>> {
        let path = self.path("input.json");
        fs::write(&path, input.to_string())?;
        let mut args = vec![
            self.command.to_owned(),
            kind.to_owned(),
            "--input".to_owned(),
            path.to_string_lossy().into_owned(),
        ];
        if let Some(receipt) = receipt {
            args.extend(["--expected-receipt".to_owned(), receipt.to_string()]);
        }
        Ok(args)
    }

    pub fn accept(&self, kind: &str, input: &Value, receipt: Option<&Value>) -> TestResult<Value> {
        let args = self.record(kind, input, receipt)?;
        self.data(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    pub fn refuse(&self, kind: &str, input: &Value, receipt: Option<&Value>) -> TestResult<String> {
        let args = self.record(kind, input, receipt)?;
        self.refusal(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    pub fn worksheet(&self, year: &str) -> TestResult<Value> {
        self.data(&[self.command, "worksheet", "--year", year])
    }
}

/// Amount of a numbered line in a list of worksheet lines.
pub fn line(lines: &Value, number: &str) -> Option<i64> {
    lines.as_array()?.iter().find(|row| row["line"] == number)?["amount_minor"].as_i64()
}

pub fn kinds(findings: &Value) -> Vec<&str> {
    findings
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["kind"].as_str())
        .collect()
}
