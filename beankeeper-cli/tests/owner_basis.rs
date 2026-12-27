//! Shareholder and partner tax basis from a posted ledger, through the CLI.

use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::{Command, Output},
};

use assert_cmd::prelude::*;
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct Books {
    dir: tempfile::TempDir,
}

impl Books {
    fn new(accounts: &[(&str, &str)]) -> TestResult<Self> {
        let books = Self {
            dir: tempfile::tempdir()?,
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

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, args: &[&str]) -> TestResult<Output> {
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

    fn data(&self, args: &[&str]) -> TestResult<Value> {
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

    fn refusal(&self, args: &[&str]) -> TestResult<String> {
        let output = self.run(args)?;
        assert!(!output.status.success(), "{args:?} should be refused");
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    fn post(&self, date: &str, debit: &str, credit: &str, amount: &str) -> TestResult<String> {
        let posted = self.data(&[
            "txn",
            "post",
            "--description",
            "Basis fixture",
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
            "owner-basis".to_owned(),
            kind.to_owned(),
            "--input".to_owned(),
            path.to_string_lossy().into_owned(),
        ];
        if let Some(receipt) = receipt {
            args.extend(["--expected-receipt".to_owned(), receipt.to_string()]);
        }
        Ok(args)
    }

    fn accept(&self, kind: &str, input: &Value, receipt: Option<&Value>) -> TestResult<Value> {
        let args = self.record(kind, input, receipt)?;
        self.data(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn refuse(&self, kind: &str, input: &Value, receipt: Option<&Value>) -> TestResult<String> {
        let args = self.record(kind, input, receipt)?;
        self.refusal(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn worksheet(&self, year: &str) -> TestResult<Value> {
        self.data(&["owner-basis", "worksheet", "--year", year])
    }
}

/// Amount of a numbered line in a list of worksheet lines.
fn line(lines: &Value, number: &str) -> Option<i64> {
    lines.as_array()?.iter().find(|row| row["line"] == number)?["amount_minor"].as_i64()
}

fn kinds(findings: &Value) -> Vec<&str> {
    findings
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["kind"].as_str())
        .collect()
}

const S_CORPORATION: &[(&str, &str)] = &[
    ("1000", "asset"),
    ("1500", "asset"),
    ("2500", "liability"),
    ("3100", "equity"),
    ("3110", "equity"),
    ("3210", "equity"),
    ("3900", "equity"),
    ("4000", "revenue"),
    ("4100", "revenue"),
    ("4200", "revenue"),
    ("5000", "expense"),
    ("5100", "expense"),
    ("5200", "expense"),
    ("5300", "expense"),
    ("5900", "expense"),
];

fn s_corporation() -> Value {
    json!({
        "entity": {
            "kind": "s_corporation",
            "accumulated_adjustments_minor": 1_000_000,
            "earnings_and_profits_minor": 300_000
        },
        "first_year": 2025,
        "owners": [
            {
                "id": "ann", "name": "Ann",
                "interests": [{"from": "2020-01-01", "units": 60}],
                "opening_basis_minor": 1_200_000,
                "contribution_accounts": ["3100"],
                "distribution_accounts": ["3110"],
                "loans": [{"id": "note-1", "kind": "formal_note", "account": "2500"}]
            },
            {
                "id": "bo", "name": "Bo",
                "interests": [{"from": "2020-01-01", "units": 40}],
                "opening_basis_minor": 200_000,
                "distribution_accounts": ["3210"]
            }
        ],
        "accounts": [
            {"account": "4100", "item": "interest"},
            {"account": "4200", "item": "tax_exempt_income"},
            {"account": "5100", "item": "ordinary_income", "nondeductible_percent": 50},
            {"account": "5200", "item": "nondeductible_expenses"},
            {"account": "5300", "item": "charitable_contributions"},
            {"account": "5900", "item": "book_only"}
        ]
    })
}

fn s_corporation_books() -> TestResult<Books> {
    let books = Books::new(S_CORPORATION)?;
    for (date, debit, credit, amount) in [
        ("2025-01-15", "1000", "4000", "50000.00"),
        ("2025-02-15", "5000", "1000", "72000.01"),
        ("2025-03-01", "1000", "2500", "20000.00"),
        ("2025-03-31", "1000", "4100", "1000.00"),
        ("2025-04-10", "5100", "1000", "333.33"),
        ("2025-05-10", "5200", "1000", "500.00"),
        ("2025-06-10", "5300", "1000", "1000.00"),
        ("2025-06-30", "3110", "1000", "9000.00"),
        ("2025-06-30", "3210", "1000", "6000.00"),
        ("2025-12-31", "5900", "1500", "4000.00"),
        ("2026-01-15", "1000", "4000", "40000.01"),
        ("2026-02-01", "2500", "1000", "5000.00"),
        ("2026-02-15", "5000", "1000", "10000.01"),
        ("2026-03-31", "1000", "4200", "500.00"),
        ("2026-12-01", "3110", "1000", "3000.00"),
        ("2026-12-01", "3210", "1000", "2000.00"),
    ] {
        books.post(date, debit, credit, amount)?;
    }
    books.accept("setup", &s_corporation(), None)?;
    books.accept(
        "year",
        &json!({
            "year": 2025,
            "adjustments": [{
                "item": "ordinary_income",
                "amount_minor": -650_000,
                "note": "Form 4562 line 22"
            }]
        }),
        None,
    )?;
    Ok(books)
}

#[test]
fn shareholders_roll_stock_loans_and_corporate_accounts_over_two_years() -> TestResult {
    let books = s_corporation_books()?;
    let first = books.worksheet("2025")?;
    assert_eq!(first["complete"], true, "{:#}", first["unresolved"]);
    assert_eq!(first["notices"], json!([]));
    assert_eq!(
        first["schedule_k"],
        json!([
            {"item": "ordinary_income", "amount_minor": -2_866_668},
            {"item": "interest", "amount_minor": 100_000},
            {"item": "charitable_contributions", "amount_minor": -100_000},
            {"item": "nondeductible_expenses", "amount_minor": -66_666}
        ])
    );
    let corporation = &first["corporation"];
    for (number, amount) in [("16c", 66_666), ("16d", 1_200_000), ("17c", 300_000)] {
        assert_eq!(line(&corporation["schedule_k_lines"], number), Some(amount));
    }
    assert_eq!(corporation["distributions_beyond_accounts_minor"], 200_000);
    let closing = &corporation["schedule_m2"][7];
    assert_eq!(closing["accumulated_adjustments_minor"], -2_933_334);
    assert_eq!(closing["earnings_and_profits_minor"], 0);

    let [ann, bo] = [&first["owners"][0], &first["owners"][1]];
    assert_eq!(ann["ownership_percent"], "60.000000");
    for (number, amount) in [
        ("3d", 60_000),
        ("5", 1_260_000),
        ("6", 720_000),
        ("8a", 40_000),
        ("10", 500_000),
        ("11", 500_000),
        ("15", 0),
    ] {
        assert_eq!(line(&ann["lines"], number), Some(amount), "line {number}");
    }
    assert_eq!(ann["result"]["dividend_minor"], 180_000);
    assert_eq!(ann["result"]["ending_debt_basis_minor"], 719_999);
    assert_eq!(ann["result"]["suspended_loss_minor"], 0);
    assert_eq!(line(&ann["loans"][0]["lines"], "30"), Some(1_280_001));
    assert_eq!(bo["result"]["distribution_gain_minor"], 240_000);
    assert_eq!(bo["result"]["ending_stock_basis_minor"], 0);
    assert_eq!(bo["result"]["suspended_loss_minor"], 1_186_667);

    let second = books.worksheet("2026")?;
    assert_eq!(second["complete"], true, "{:#}", second["unresolved"]);
    let closing = &second["corporation"]["schedule_m2"][7];
    assert_eq!(closing["accumulated_adjustments_minor"], 0);
    assert_eq!(closing["other_adjustments_minor"], 0);
    assert_eq!(
        second["corporation"]["distributions_beyond_accounts_minor"],
        383_334
    );
    let [ann, bo] = [&second["owners"][0], &second["owners"][1]];
    assert_eq!(line(&ann["lines"], "12"), Some(1_280_001));
    assert_eq!(ann["result"]["ending_stock_basis_minor"], 249_999);
    assert_eq!(ann["result"]["ending_debt_basis_minor"], 1_500_000);
    assert_eq!(ann["result"]["loan_repayment_gain_minor"], 0);
    assert_eq!(bo["result"]["ending_stock_basis_minor"], 0);
    assert_eq!(bo["result"]["suspended_loss_minor"], 166_667);
    Ok(())
}

#[test]
fn corrections_keep_the_dates_and_amounts_of_real_distributions() -> TestResult {
    let books = s_corporation_books()?;
    let before = books.worksheet("2026")?;
    // A reversed distribution and a purchase first booked as a repayment.
    let mistake = books.post("2026-03-01", "3110", "1000", "700.00")?;
    books.data(&["txn", "reverse", &mistake, "--date", "2026-04-01"])?;
    let purchase = books.post("2026-05-01", "2500", "1000", "80.00")?;
    books.data(&[
        "txn",
        "recategorize",
        "--id",
        &purchase,
        "--from-account",
        "2500",
        "--to-account",
        "5900",
        "--date",
        "2026-06-01",
    ])?;
    let after = books.worksheet("2026")?;
    assert_eq!(after["owners"], before["owners"]);
    assert_eq!(after["corporation"], before["corporation"]);
    assert_eq!(after["complete"], true);
    Ok(())
}

#[test]
fn worksheets_name_what_is_missing_instead_of_guessing() -> TestResult {
    let books = s_corporation_books()?;
    let closing = books.post("2026-12-31", "4000", "3900", "40000.01")?;
    books.post("2026-12-15", "1000", "3110", "9000.00")?;
    books.post("2026-12-15", "2500", "1000", "16000.00")?;
    let worksheet = books.worksheet("2026")?;
    assert_eq!(worksheet["complete"], false);
    assert_eq!(
        kinds(&worksheet["unresolved"]),
        ["unmapped_equity", "distribution_credit", "loan_overpaid"]
    );
    assert_eq!(worksheet["unresolved"][1]["amount_minor"], 600_000);
    assert_eq!(worksheet["unresolved"][2]["amount_minor"], 100_000);

    // Leaving out the closing entry restores the year's income.
    let shown = books.data(&["owner-basis", "show"])?;
    let mut setup = s_corporation();
    setup["excluded_transactions"] = json!([closing.parse::<i64>()?]);
    books.accept("setup", &setup, Some(&shown["setup"]["receipt"]))?;
    let worksheet = books.worksheet("2026")?;
    assert_eq!(
        kinds(&worksheet["unresolved"]),
        ["distribution_credit", "loan_overpaid"]
    );
    assert_eq!(worksheet["schedule_k"][0]["amount_minor"], 3_000_000);

    // Later years repeat what earlier tracked years still need.
    books.post("2025-07-01", "2500", "5000", "1.00")?;
    books.post("2025-07-02", "3900", "1000", "5.00")?;
    let worksheet = books.worksheet("2026")?;
    assert_eq!(worksheet["unresolved"][0]["kind"], "unmapped_equity");
    assert_eq!(worksheet["unresolved"][0]["year"], 2025);
    Ok(())
}

#[test]
fn records_are_versioned_validated_and_verified() -> TestResult {
    let books = Books::new(S_CORPORATION)?;
    let missing = books.refusal(&["owner-basis", "worksheet", "--year", "2025"])?;
    assert!(missing.contains("no owner basis setup"), "{missing}");
    let early = books.refuse("year", &json!({"year": 2025}), None)?;
    assert!(early.contains("no owner basis setup"), "{early}");

    let mut setup = s_corporation();
    setup["owners"][1]["distribution_accounts"] = json!(["2500"]);
    let shared = books.refuse("setup", &setup, None)?;
    assert!(shared.contains("two owner basis uses"), "{shared}");
    setup["owners"][1]["distribution_accounts"] = json!(["4000"]);
    let wrong = books.refuse("setup", &setup, None)?;
    assert!(wrong.contains("this use needs equity"), "{wrong}");
    setup["owners"][1]["distribution_accounts"] = json!(["3299"]);
    let unknown = books.refuse("setup", &setup, None)?;
    assert!(unknown.contains("does not exist"), "{unknown}");

    let setup = s_corporation();
    let first = books.accept("setup", &setup, None)?;
    assert_eq!(books.accept("setup", &setup, None)?, first);
    let facts = json!({
        "year": 2026,
        "owners": [{"owner": "bo", "other_increase_minor": 5, "note": "Rounding"}]
    });
    books.accept("year", &facts, None)?;

    let mut revised = setup;
    revised["owners"][1]["name"] = json!("Beau");
    let stale = books.refuse("setup", &revised, None)?;
    assert!(stale.contains("expected receipt"), "{stale}");
    let second = books.accept("setup", &revised, Some(&first["receipt"]))?;
    assert_ne!(second["receipt"], first["receipt"]);
    revised["owners"][1]["id"] = json!("beau");
    let orphan = books.refuse("setup", &revised, Some(&second["receipt"]))?;
    assert!(orphan.contains("not in the basis setup"), "{orphan}");
    let liability = json!({
        "year": 2025,
        "liabilities": [{"account": "2500", "sharing": {"kind": "nonrecourse"}}]
    });
    let refused = books.refuse("year", &liability, None)?;
    assert!(refused.contains("S corporation"), "{refused}");
    let future = books.refuse("year", &json!({"year": 2027}), None)?;
    assert!(future.contains("2025 and 2026"), "{future}");

    let shown = books.data(&["owner-basis", "show"])?;
    assert_eq!(shown["setup"]["setup"]["owners"][1]["name"], "Beau");
    assert_eq!(shown["years"][0]["facts"]["year"], 2026);
    let verified = books.data(&["verify"])?;
    assert!(
        verified["checks"]
            .as_array()
            .ok_or("missing checks")?
            .contains(&json!({"name": "owner_basis", "outcome": "passed"}))
    );
    Ok(())
}

const PARTNERSHIP: &[(&str, &str)] = &[
    ("1000", "asset"),
    ("2100", "liability"),
    ("2200", "liability"),
    ("2300", "liability"),
    ("3110", "equity"),
    ("3210", "equity"),
    ("4000", "revenue"),
    ("5000", "expense"),
    ("5400", "expense"),
    ("5500", "expense"),
];

fn partnership() -> Value {
    json!({
        "entity": {"kind": "partnership"},
        "first_year": 2025,
        "owners": [
            {
                "id": "pat", "name": "Pat",
                "interests": [{"from": "2024-01-01", "units": 1}],
                "opening_basis_minor": 1_000_000,
                "distribution_accounts": ["3110"]
            },
            {
                "id": "quinn", "name": "Quinn",
                "interests": [{"from": "2024-01-01", "units": 1}],
                "opening_basis_minor": 1_000_000,
                "distribution_accounts": ["3210"]
            }
        ],
        "accounts": [{"account": "5400", "item": "business_interest"}]
    })
}

fn liabilities(year: u16) -> Value {
    json!({
        "year": year,
        "liabilities": [
            {"account": "2100", "sharing": {
                "kind": "recourse", "bearers": [{"owner": "pat", "units": 1}]
            }},
            {"account": "2200", "sharing": {"kind": "nonrecourse"}},
            {"account": "2300", "sharing": {
                "kind": "excluded", "reason": "Accrued expense of a cash-basis partnership"
            }}
        ]
    })
}

fn partnership_books() -> TestResult<Books> {
    let books = Books::new(PARTNERSHIP)?;
    for (date, debit, credit, amount) in [
        ("2025-01-10", "1000", "2100", "30000.00"),
        ("2025-02-10", "1000", "4000", "20000.00"),
        ("2025-03-10", "5000", "1000", "45000.00"),
        ("2025-04-10", "5000", "2200", "1000.01"),
        ("2025-05-10", "5400", "1000", "1200.00"),
        ("2025-06-10", "5500", "1000", "6000.00"),
        ("2025-08-10", "3110", "1000", "4000.00"),
        ("2025-08-10", "3210", "1000", "2500.00"),
        ("2025-12-31", "5000", "2300", "700.00"),
        ("2026-02-10", "1000", "4000", "5000.00"),
        ("2026-03-10", "2100", "1000", "10000.00"),
    ] {
        books.post(date, debit, credit, amount)?;
    }
    books.accept("setup", &partnership(), None)?;
    books.accept("year", &liabilities(2025), None)?;
    Ok(books)
}

#[test]
fn partners_share_liabilities_and_carry_limited_losses() -> TestResult {
    let books = partnership_books()?;
    let first = books.worksheet("2025")?;
    assert_eq!(first["complete"], true, "{:#}", first["unresolved"]);
    assert_eq!(first["schedule_k"][0]["amount_minor"], -3_390_001);
    assert_eq!(first["business_interest_minor"], -120_000);
    assert_eq!(
        first["liabilities"][0]["shares_minor"],
        json!([3_000_000, 0])
    );
    let [pat, quinn] = [&first["owners"][0], &first["owners"][1]];
    assert_eq!(pat["result"]["ending_liability_share_minor"], 3_050_001);
    assert_eq!(pat["result"]["ending_outside_basis_minor"], 1_955_000);
    assert_eq!(line(&quinn["lines"], "11a"), Some(800_000));
    assert_eq!(quinn["result"]["ending_outside_basis_minor"], 0);
    assert_eq!(quinn["result"]["suspended_loss_minor"], 895_000);
    assert_eq!(quinn["losses"][0]["line"], "15a");
    assert_eq!(quinn["losses"][1]["line"], "15q");
    assert_eq!(quinn["losses"][1]["current_minor"], 60_000);

    // The next year needs its own December 31 classification.
    let open = books.worksheet("2026")?;
    assert_eq!(kinds(&open["unresolved"]), ["liability_unclassified"; 3]);
    books.accept("year", &liabilities(2026), None)?;
    let second = books.worksheet("2026")?;
    assert_eq!(second["complete"], true, "{:#}", second["unresolved"]);
    let [pat, quinn] = [&second["owners"][0], &second["owners"][1]];
    assert_eq!(line(&pat["lines"], "9c"), Some(1_000_000));
    assert_eq!(pat["result"]["ending_outside_basis_minor"], 1_205_000);
    assert_eq!(quinn["result"]["suspended_loss_minor"], 645_000);
    Ok(())
}

#[test]
fn changed_and_special_partner_shares_must_be_explicit() -> TestResult {
    let books = partnership_books()?;
    let recorded = books.data(&["owner-basis", "show"])?;
    let mut setup = partnership();
    setup["owners"][0]["interests"] = json!([
        {"from": "2024-01-01", "units": 1},
        {"from": "2025-07-01", "units": 3}
    ]);
    books.accept("setup", &setup, Some(&recorded["setup"]["receipt"]))?;
    let varying = books.worksheet("2025")?;
    assert_eq!(
        kinds(&varying["unresolved"]),
        ["varying_interests", "varying_interests", "interest_change"]
    );

    let mut facts = liabilities(2025);
    facts["owners"] = json!([{"owner": "pat", "acquired_minor": 0, "note": "Gift from Quinn"}]);
    facts["allocations"] = json!([
        {"item": "ordinary_income", "shares": [
            {"owner": "pat", "amount_minor": -2_000_000},
            {"owner": "quinn", "amount_minor": -1_390_000}
        ]},
        {"item": "business_interest", "shares": [{"owner": "pat", "amount_minor": -120_000}]}
    ]);
    let receipt = recorded["years"][0]["receipt"].clone();
    let revised = books.accept("year", &facts, Some(&receipt))?;
    let worksheet = books.worksheet("2025")?;
    assert_eq!(kinds(&worksheet["unresolved"]), ["allocation_mismatch"]);
    assert_eq!(worksheet["unresolved"][0]["amount_minor"], -1);

    facts["allocations"][0]["shares"][1]["amount_minor"] = json!(-1_390_001);
    books.accept("year", &facts, Some(&revised["receipt"]))?;
    let worksheet = books.worksheet("2025")?;
    assert_eq!(worksheet["complete"], true, "{:#}", worksheet["unresolved"]);
    // The card balance follows December 31 units, three to one.
    assert_eq!(
        worksheet["liabilities"][1]["shares_minor"],
        json!([75_001, 25_000])
    );
    assert_eq!(
        worksheet["owners"][1]["items"],
        json!([{"item": "ordinary_income", "amount_minor": -1_390_001}])
    );
    Ok(())
}

#[test]
fn a_business_formed_during_the_year_has_a_short_first_year() -> TestResult {
    let books = Books::new(PARTNERSHIP)?;
    books.post("2025-06-15", "1000", "4000", "90.00")?;
    let mut setup = partnership();
    for (index, from) in [(0, "2025-06-01"), (1, "2025-06-01")] {
        setup["owners"][index]["interests"] = json!([{"from": from, "units": 1}]);
        setup["owners"][index]["opening_basis_minor"] = json!(0);
    }
    let recorded = books.accept("setup", &setup, None)?;
    let worksheet = books.worksheet("2025")?;
    assert_eq!(worksheet["complete"], true, "{:#}", worksheet["unresolved"]);
    let ending = &worksheet["owners"][1]["result"]["ending_outside_basis_minor"];
    assert_eq!(ending, 4_500);

    // A partner who joins later changes the split within that short year.
    setup["owners"][1]["interests"][0]["from"] = json!("2025-08-01");
    books.accept("setup", &setup, Some(&recorded["receipt"]))?;
    let worksheet = books.worksheet("2025")?;
    assert_eq!(
        kinds(&worksheet["unresolved"]),
        ["varying_interests", "interest_change"]
    );
    // One owner for 61 of 214 days, then equal halves.
    assert_eq!(worksheet["owners"][1]["ownership_percent"], "35.747664");
    Ok(())
}

#[test]
fn a_restored_backup_keeps_its_basis_records() -> TestResult {
    let books = partnership_books()?;
    let before = books.worksheet("2025")?;
    let backup = books.path("backup.db");
    let backup = backup.to_string_lossy();
    books.data(&["backup", "--output", &backup])?;
    let shown = books.data(&["owner-basis", "show"])?;
    let mut setup = partnership();
    setup["owners"][0]["opening_basis_minor"] = json!(0);
    books.accept("setup", &setup, Some(&shown["setup"]["receipt"]))?;
    assert_ne!(books.worksheet("2025")?, before);
    books.data(&["restore", "--input", &backup])?;
    assert_eq!(books.worksheet("2025")?, before);
    books.data(&["verify"])?;
    Ok(())
}

#[test]
fn posted_tax_depreciation_reduces_basis() -> TestResult {
    let books = Books::new(&[
        ("1000", "asset"),
        ("1200", "asset"),
        ("1210", "asset"),
        ("3100", "equity"),
        ("4000", "revenue"),
        ("5000", "expense"),
        ("5110", "expense"),
    ])?;
    books.post("2025-01-02", "1000", "3100", "20000.00")?;
    books.post("2025-03-01", "1000", "4000", "10000.00")?;
    let desk = books.data(&[
        "fixed-asset",
        "register",
        "--name",
        "Desk",
        "--currency",
        "USD",
        "--acquired-on",
        "2025-06-01",
        "--in-service",
        "2025-06-01",
        "--cost-minor",
        "700000",
        "--tax-basis",
        "--cost-account",
        "1200",
        "--accumulated-account",
        "1210",
        "--expense-account",
        "5000",
        "--offset-account",
        "1000",
        "--reference",
        "desk",
    ])?;
    books.data(&[
        "fixed-asset",
        "tax-set",
        desk["asset"]["id"].as_str().ok_or("asset id")?,
        "--class",
        "7-year",
        "--special-allowance",
        "elect-out",
        "--section-179-minor",
        "100000",
    ])?;
    books.accept(
        "setup",
        &json!({
            "entity": {
                "kind": "s_corporation",
                "accumulated_adjustments_minor": 0,
                "earnings_and_profits_minor": 0
            },
            "first_year": 2025,
            "owners": [{
                "id": "ann", "name": "Ann",
                "interests": [{"from": "2025-01-01", "units": 1}],
                "opening_basis_minor": 0,
                "contribution_accounts": ["3100"]
            }],
            "accounts": [{"account": "5110", "item": "section_179"}]
        }),
        None,
    )?;
    let ending = |sheet: &Value| sheet["owners"][0]["result"]["ending_stock_basis_minor"].as_i64();
    assert_eq!(ending(&books.worksheet("2025")?), Some(3_000_000));

    books.data(&[
        "fixed-asset",
        "tax-post",
        "--year",
        "2025",
        "--section-179-account",
        "5110",
    ])?;
    // $1,000 of section 179, then 14.29% of the other $6,000.
    let sheet = books.worksheet("2025")?;
    assert_eq!(ending(&sheet), Some(3_000_000 - 100_000 - 85_740));
    assert_eq!(kinds(&sheet["unresolved"]), Vec::<&str>::new());
    assert_eq!(books.data(&["verify"])?["status"], "healthy");
    Ok(())
}
