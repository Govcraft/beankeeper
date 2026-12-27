//! Execute the README's demo commands so dates and examples cannot drift.
//!
//! The README's report commands rely on defaults that read today's date in
//! each command. The test anchors `bk init` to one date, computes every
//! calendar-dependent expectation from that same value, and reruns the
//! walkthrough if the date changes while it runs.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;
use std::process::Command;

use assert_cmd::cargo::CommandCargoExt;
use beankeeper_cli::demo::DemoAnchor;
use chrono::Datelike;
use serde_json::Value;

type TestResult = Result<(), Box<dyn Error>>;

fn run(path: &Path, args: &[String]) -> Result<Value, Box<dyn Error>> {
    let mut command = Command::cargo_bin("bk")?;
    command
        .arg("--db")
        .arg(path)
        .args(["--json", "--actor", "demo-test"])
        .args(args);
    for key in [
        "BEANKEEPER_PASSPHRASE_CMD",
        "BEANKEEPER_COMPANY",
        "BEANKEEPER_CURRENCY",
        "BK_AGENT_TOKEN",
        "BK_ACTOR",
    ] {
        command.env_remove(key);
    }
    let output = command.output()?;
    assert!(
        output.status.success(),
        "bk {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(response["ok"], true, "{args:?}: {response}");
    Ok(response)
}

/// Expand the shell substitutions the README uses for the current year and month.
fn expand_dates(line: &str, anchor: DemoAnchor) -> String {
    let date = anchor.date();
    line.replace("\"$(date +%Y)\"", &date.year().to_string())
        .replace("\"$(date +%m)\"", &format!("{:02}", date.month()))
}

fn walkthrough_commands(anchor: DemoAnchor) -> Result<Vec<Vec<String>>, Box<dyn Error>> {
    let readme = include_str!("../../README.md");
    let section = readme
        .split_once("## Demo Mode\n")
        .ok_or("missing demo section")?
        .1
        .split("\n### Intercompany Transactions")
        .next()
        .ok_or("missing demo walkthrough")?
        .replace("\\\n", " ");
    let mut in_shell = false;
    let mut commands = Vec::new();
    for line in section.lines().map(str::trim) {
        if line == "```sh" {
            in_shell = true;
        } else if line == "```" {
            in_shell = false;
        } else if in_shell && let Some(args) = line.strip_prefix("bk ") {
            // Walkthrough commands use whitespace-separated arguments, with
            // optional quotes around single words (e.g. "payroll").
            let mut command: Vec<String> = expand_dates(args, anchor)
                .split_whitespace()
                .map(|arg| arg.trim_matches('"').to_owned())
                .collect();
            if command.first().is_some_and(|name| name == "init") {
                command.extend(["--as-of".into(), anchor.date().to_string()]);
            }
            commands.push(command);
        }
    }
    assert!(!commands.is_empty(), "README must contain demo commands");
    Ok(commands)
}

#[test]
fn readme_demo_reports_show_seeded_features() -> TestResult {
    for _ in 0..2 {
        let anchor = DemoAnchor::today();
        let outcome = readme_walkthrough(anchor);
        if DemoAnchor::today() == anchor {
            return outcome;
        }
    }
    Err("the date changed during both walkthrough runs".into())
}

fn assert_demo_1099(vendors: &Value) -> TestResult {
    assert_eq!(vendors["threshold"], 200_000);
    let rows = vendors["vendors"].as_array().ok_or("1099 vendors")?;
    assert!(
        rows.iter()
            .all(|row| row["payee"] != "Example Design Studio (fictional)"),
        "2026 default threshold excludes the $1,500 contractor: {vendors}"
    );
    let globex = rows
        .iter()
        .find(|row| row["payee"] == "Globex Corp (fictional)")
        .ok_or("Globex vendor")?;
    assert_eq!(globex["total"], 1_450_000);
    assert_eq!(globex["payment_count"], 2);
    Ok(())
}

fn readme_walkthrough(anchor: DemoAnchor) -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("demo.db");
    let mut results = BTreeMap::new();
    for args in walkthrough_commands(anchor)? {
        let response = run(&path, &args)?;
        let name = response["meta"]["command"]
            .as_str()
            .ok_or("response command name")?;
        results.insert(name.to_owned(), response["data"].clone());
    }

    let balance = results.get("report.balance-sheet").ok_or("balance sheet")?;
    assert!(balance["total_assets"].as_i64().is_some_and(|n| n > 0));
    assert_eq!(balance["balanced"], true);
    // Every year-to-date example falls in the anchor's month.
    let tax = results.get("report.schedule-c").ok_or("Schedule C")?;
    let lines = tax["lines"].as_array().ok_or("mapped Schedule C lines")?;
    for (line, expected) in [
        ("1", 150_000),
        ("11", 150_000),
        ("16c", 6_000),
        ("22", 12_000),
    ] {
        let row = lines
            .iter()
            .find(|row| row["line"] == line)
            .ok_or("tax line")?;
        assert_eq!(row["net"], expected, "Schedule C line {line}");
    }
    // Typed documents carry no tax category; the tagged journals fill the tax summary.
    let categories = results.get("report.tax-summary").ok_or("tax summary")?;
    let rows = categories.as_array().ok_or("tax summary rows")?;
    for category in ["income", "sched-c:1", "sched-c:22", "supplies"] {
        assert!(
            rows.iter().any(|row| row["tax_category"] == category),
            "tax summary has no {category}: {categories}"
        );
    }
    assert_demo_1099(results.get("report.1099").ok_or("1099 report")?)?;

    let lots = results.get("investment.lots").ok_or("lots report")?;
    assert_eq!(lots.as_array().map(Vec::len), Some(2));
    assert_eq!(lots[0]["remaining_quantity"], "6");
    assert_eq!(lots[0]["remaining_cost_basis"], 60_000);
    assert_eq!(lots[1]["remaining_quantity"], "5");
    let holdings = results
        .get("investment.holdings")
        .ok_or("holdings report")?;
    assert_eq!(holdings[0]["quantity"], "11");
    assert_eq!(holdings[0]["cost_basis"], 120_000);
    assert_eq!(holdings[0]["market_value"], 143_000);

    let rules = results.get("rule.list").ok_or("rules")?;
    assert_eq!(rules[0]["contains"], "office supplies");
    assert_eq!(rules[0]["account_code"], "5200");
    let schedules = results.get("schedule.list").ok_or("schedules")?;
    assert_eq!(schedules[0]["status"], "pending");
    let preview = results.get("schedule.run").ok_or("schedule preview")?;
    assert_eq!(preview.as_array().map(Vec::len), Some(1));
    assert_eq!(preview[0]["date"], anchor.month_day(0, 5).to_string());
    assert!(preview[0]["transaction_id"].is_null());

    let loan = results.get("loan.schedule").ok_or("loan schedule")?;
    assert_eq!(loan["payments"].as_array().map(Vec::len), Some(12));
    assert_eq!(loan["payments"][0]["interest"], 6_000);
    let ledger = results.get("report.ledger").ok_or("loan ledger")?;
    let loan_account = &ledger["accounts"][0];
    assert_eq!(loan_account["entries"].as_array().map(Vec::len), Some(2));
    assert_eq!(loan_account["total_credits"], 1_200_000);
    assert_eq!(
        loan_account["total_debits"],
        loan["payments"][0]["principal"]
    );
    let settlement = results.get("report.reconciliation").ok_or("settlement")?;
    assert_eq!(settlement["reconciled"], true);
    assert_eq!(settlement["difference"], 0);
    assert_eq!(settlement["uncleared_total"], 18_000);
    assert_eq!(settlement["charges"][0]["age_days"], 30);
    assert_eq!(settlement["charges"][0]["short_pay"], 18_000);

    // The README preview must not post or advance the pending rent schedule.
    let after = run(
        &path,
        &["--company", "acme-consulting", "schedule", "list"].map(str::to_owned),
    )?;
    assert_eq!(after["data"], *schedules);
    // This month's office supplies: a $180 bill, $120 and $100 purchases.
    let budget = results
        .get("report.budget-variance")
        .ok_or("supplies budget")?;
    assert_eq!(budget["totals"]["budget"], 30_000);
    assert_eq!(budget["totals"]["actual"], 40_000);
    assert_current_open_items(&results, anchor)?;
    let verification = results.get("verify").ok_or("ledger verification")?;
    assert_eq!(
        verification["schema_version"],
        i64::from(beankeeper_cli::db::current_schema_version())
    );
    assert_eq!(verification["status"], "healthy");
    Ok(())
}

/// This month, the year to date and the typed invoices all have something to show.
fn assert_current_open_items(results: &BTreeMap<String, Value>, anchor: DemoAnchor) -> TestResult {
    let summary = results.get("summary").ok_or("summary")?;
    assert_eq!(
        summary["periods"]["current"]["to"],
        anchor.date().to_string()
    );
    let income = summary["comparison"]["series"]
        .as_array()
        .ok_or("summary series")?
        .iter()
        .find(|series| series["id"] == "income")
        .ok_or("income series")?;
    assert!(
        income["current"].as_i64().is_some_and(|n| n > 0),
        "{income}"
    );
    assert!(income["prior"].as_i64().is_some_and(|n| n > 0), "{income}");
    let statement = results
        .get("report.income-statement")
        .ok_or("income statement")?;
    assert_eq!(statement["from"], format!("{}-01-01", anchor.date().year()));
    assert!(statement["total_revenue"].as_i64().is_some_and(|n| n > 0));

    let aging = results.get("document.aging").ok_or("document aging")?;
    let item = |number: &str| {
        aging["items"]
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item["document"]["number"] == number)
            })
            .ok_or_else(|| format!("missing {number}"))
    };
    assert_eq!(item("INV-101")?["status"], "paid");
    assert_eq!(item("INV-102")?["status"], "open");
    assert_eq!(item("INV-102")?["days_overdue"], 18);
    assert_eq!(item("INV-103")?["status"], "partial");
    assert_eq!(item("INV-103")?["open_minor"], 350_000);
    let current = item("INV-104")?;
    assert_eq!(current["status"], "open");
    assert_eq!(current["document"]["issue_date"], anchor.date().to_string());
    assert_eq!(current["days_overdue"], 0);
    assert_eq!(item("BILL-202")?["document"]["kind"], "bill");

    let receivables = results.get("report.aging").ok_or("receivables aging")?;
    let groups = receivables["accounts"][0]["groups"]
        .as_array()
        .ok_or("aging groups")?;
    let names: Vec<_> = groups
        .iter()
        .filter_map(|group| group["counterparty"].as_str())
        .collect();
    assert_eq!(names.len(), groups.len(), "every group has a counterparty");
    for customer in ["Globex Corp (fictional)", "Initech (fictional)"] {
        assert!(
            names.iter().any(|name| name.starts_with(customer)),
            "{names:?}"
        );
    }
    assert_eq!(receivables["account_balance"], 1_600_000);
    Ok(())
}

#[test]
fn demo_help_describes_multiple_companies() -> TestResult {
    let output = Command::cargo_bin("bk")?
        .args(["init", "--demo", "--help"])
        .output()?;
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout)?;
    assert!(help.contains("multi-company sample data"));
    assert!(!help.contains("a sample company"));
    Ok(())
}
