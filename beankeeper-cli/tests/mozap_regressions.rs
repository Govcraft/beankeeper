//! Focused regressions derived from the Mozap messy-bookkeeping cases.

use std::{error::Error, path::PathBuf, process::Command};

use assert_cmd::prelude::*;
use beankeeper_cli::db::{Actor, CreateAccountParams, Db, accounts, companies};
use beankeeper_cli::identity::{Admin, Granted};
use serde_json::Value;
use tempfile::{TempDir, tempdir};

type TestResult = Result<(), Box<dyn Error>>;

struct Ledger {
    dir: TempDir,
    path: PathBuf,
}

impl Ledger {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("books.db");
        let db = Db::open(&path, None)?;
        Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
            companies::create_company(grant, &"acme".parse()?, &"Acme".parse()?, None)
        })?;
        for (code, name, kind) in [
            ("1000", "Checking", beankeeper::types::AccountType::Asset),
            ("1010", "Brokerage", beankeeper::types::AccountType::Asset),
            ("1200", "Investments", beankeeper::types::AccountType::Asset),
            ("4000", "Income", beankeeper::types::AccountType::Revenue),
            ("4100", "Gains", beankeeper::types::AccountType::Revenue),
            (
                "5000",
                "Contractors",
                beankeeper::types::AccountType::Expense,
            ),
            ("9000", "Suspense", beankeeper::types::AccountType::Asset),
        ] {
            Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
                accounts::create_account(
                    grant,
                    &CreateAccountParams {
                        company_slug: &"acme".parse()?,
                        code,
                        name,
                        account_type: kind,
                        default_tax_category: None,
                    },
                )
            })?;
        }
        Ok(Self { dir, path })
    }

    fn command(&self) -> Result<Command, Box<dyn Error>> {
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(&self.path)
            .args(["--json", "--company", "acme"])
            .env_remove("BEANKEEPER_CURRENCY")
            .env_remove("BEANKEEPER_PASSPHRASE_CMD");
        Ok(command)
    }

    fn data(&self, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let output = self.command()?.args(args).output()?;
        if !output.status.success() {
            return Err(format!(
                "bk {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        let value: Value = serde_json::from_slice(&output.stdout)?;
        Ok(value["data"].clone())
    }

    fn import_csv(
        &self,
        name: &str,
        content: &str,
        extra: &[&str],
    ) -> Result<Value, Box<dyn Error>> {
        let file = self.dir.path().join(name);
        std::fs::write(&file, content)?;
        let mut command = self.command()?;
        command
            .args(["txn", "import", "--file"])
            .arg(&file)
            .args(extra);
        let output = command.output()?;
        if !output.status.success() {
            return Err(format!(
                "import failed: {} {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(serde_json::from_slice::<Value>(&output.stdout)?["data"].clone())
    }
}

const BANK: &[&str] = &["--account", "1010", "--suspense", "9000"];

#[test]
fn zero_cash_csv_rows_import_without_posting_and_keep_references() -> TestResult {
    let ledger = Ledger::new()?;
    let csv = "\
txn_id,date,notes,net_cash_change_usd
fid25_rsu_01,2025-02-18,E*TRADE RSU Release net shares journaled in,0.00
fid25_div_01,2025-02-13,Ordinary dividend on AAPL,22.50
cb25_stk_01,2025-03-31,Unlocked staking reward credited,0.00
";
    let first = ledger.import_csv(
        "case04.csv",
        csv,
        &[
            "--account",
            "1010",
            "--suspense",
            "9000",
            "--date-col",
            "date",
            "--description-col",
            "notes",
            "--amount-col",
            "net_cash_change_usd",
            "--reference-col",
            "txn_id",
        ],
    )?;
    assert_eq!(first["imported"], 1);
    let statuses: Vec<_> = first["transactions"]
        .as_array()
        .ok_or("transactions")?
        .iter()
        .map(|row| row["status"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(statuses.iter().any(|status| status == "zerocash"));
    let replay = ledger.import_csv(
        "case04-again.csv",
        csv,
        &[
            "--account",
            "1010",
            "--suspense",
            "9000",
            "--date-col",
            "date",
            "--description-col",
            "notes",
            "--amount-col",
            "net_cash_change_usd",
            "--reference-col",
            "txn_id",
        ],
    )?;
    assert_eq!(replay["imported"], 0);
    let cash = ledger.data(&["report", "trial-balance"])?;
    let brokerage = cash["accounts"]
        .as_array()
        .ok_or("accounts")?
        .iter()
        .find(|row| row["code"] == "1010")
        .ok_or("brokerage")?;
    assert_eq!(brokerage["debit_total"], 2250);
    Ok(())
}

#[test]
fn imported_brokerage_cash_is_not_posted_twice_by_investment_buy() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.import_csv(
        "buy.csv",
        "date,description,amount,reference\n2025-01-03,BUY GOOGL,-4536.20,fid25_bg_001_b\n",
        BANK,
    )?;
    let imported = ledger.data(&["txn", "list"])?;
    let txn_id = imported[0]["id"].as_i64().ok_or("id")?;
    ledger.data(&["security", "create", "GOOGL", "--name", "Alphabet"])?;
    ledger.data(&[
        "investment",
        "buy",
        "GOOGL",
        "--quantity",
        "20",
        "--cost",
        "4536.20",
        "--date",
        "2025-01-03",
        "--asset",
        "1200",
        "--cash",
        "1010",
        "--settlement",
        "imported",
        "--from-transaction",
        &txn_id.to_string(),
        "--reference",
        "broker-buy-googl",
    ])?;
    let trial = ledger.data(&["report", "trial-balance"])?;
    let brokerage = trial["accounts"]
        .as_array()
        .ok_or("accounts")?
        .iter()
        .find(|row| row["code"] == "1010")
        .ok_or("brokerage")?;
    assert_eq!(brokerage["credit_total"], 453_620);
    let investments = trial["accounts"]
        .as_array()
        .ok_or("accounts")?
        .iter()
        .find(|row| row["code"] == "1200")
        .ok_or("investments")?;
    assert_eq!(investments["debit_total"], 453_620);
    Ok(())
}

#[test]
fn noncash_buy_records_rsu_lots_without_moving_cash() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.data(&["security", "create", "CCLD", "--name", "Cascadia"])?;
    ledger.data(&[
        "investment",
        "buy",
        "CCLD",
        "--quantity",
        "75",
        "--cost",
        "11730.35",
        "--date",
        "2025-02-18",
        "--asset",
        "1200",
        "--settlement",
        "noncash",
        "--offset",
        "4000",
        "--reference",
        "fid25_rsu_01",
    ])?;
    let lots = ledger.data(&["investment", "lots", "CCLD"])?;
    assert_eq!(lots[0]["remaining_quantity"], "75");
    let trial = ledger.data(&["report", "trial-balance"])?;
    let brokerage = trial["accounts"]
        .as_array()
        .ok_or("accounts")?
        .iter()
        .find(|row| row["code"] == "1010")
        .ok_or("brokerage")?;
    assert_eq!(brokerage["debit_total"], 0);
    assert_eq!(brokerage["credit_total"], 0);
    Ok(())
}

#[test]
fn reversing_the_latest_trade_restores_lots_and_verify() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.data(&["security", "create", "ABC", "--name", "ABC shares"])?;
    let bought = ledger.data(&[
        "investment",
        "buy",
        "ABC",
        "--quantity",
        "2",
        "--cost",
        "200",
        "--date",
        "2026-01-01",
        "--asset",
        "1200",
        "--cash",
        "1010",
    ])?;
    let sold = ledger.data(&[
        "investment",
        "sell",
        "ABC",
        "--quantity",
        "1",
        "--proceeds",
        "150",
        "--date",
        "2026-01-02",
        "--asset",
        "1200",
        "--cash",
        "1010",
        "--gain",
        "4100",
    ])?;
    ledger.data(&[
        "txn",
        "reverse",
        &sold["transaction_id"].to_string(),
        "--date",
        "2026-01-03",
    ])?;
    let lots = ledger.data(&["investment", "lots", "ABC"])?;
    assert_eq!(lots[0]["remaining_quantity"], "2");
    ledger.data(&[
        "txn",
        "reverse",
        &bought["transaction_id"].to_string(),
        "--date",
        "2026-01-03",
    ])?;
    let lots = ledger.data(&["investment", "lots", "ABC"])?;
    assert_eq!(lots[0]["remaining_quantity"], "0");
    assert_eq!(ledger.data(&["verify"])?["status"], "healthy");
    Ok(())
}

#[test]
fn csv_import_payee_feeds_1099_and_2026_contractor_year_is_supported() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.import_csv(
        "checking.csv",
        "transaction_id,posting_date,description,amount
chk25_ml_1,2025-05-08,ACH DEBIT MAYA LIN DESIGN,-814.60
chk25_ml_2,2025-10-09,ACH DEBIT MAYA LIN DESIGN,-672.90
chk26_ml_1,2026-04-16,ACH DEBIT MAYA LIN DESIGN,-845.25
",
        &[
            "--account",
            "1000",
            "--suspense",
            "9000",
            "--date-col",
            "posting_date",
            "--description-col",
            "description",
            "--amount-col",
            "amount",
            "--reference-col",
            "transaction_id",
        ],
    )?;
    let vendors_2025 = ledger.data(&[
        "report",
        "1099",
        "--from",
        "2025-01-01",
        "--to",
        "2025-12-31",
        "--threshold",
        "0",
    ])?;
    let maya = vendors_2025["vendors"]
        .as_array()
        .ok_or("vendors")?
        .iter()
        .find(|row| row["payee"] == "ACH DEBIT MAYA LIN DESIGN")
        .ok_or("imported payee missing from 1099")?;
    assert_eq!(maya["total"], 148_750);
    let worksheet = ledger.data(&["contractor-tax", "worksheet", "--year", "2026"])?;
    assert_eq!(worksheet["policy"]["year"], 2026);
    assert_eq!(worksheet["policy"]["threshold_minor"], 200_000);
    Ok(())
}
