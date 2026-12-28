//! Preview finalized payroll data through the CLI and validate control totals.

use std::{error::Error, fs, path::Path, process::Command};

use assert_cmd::cargo::CommandCargoExt;
use serde_json::{Value, json};

fn bk(db: &Path) -> Result<Command, Box<dyn Error>> {
    let mut command = Command::cargo_bin("bk")?;
    command
        .env_remove("BK_AGENT_TOKEN")
        .env_remove("BEANKEEPER_PASSPHRASE_CMD")
        .args(["--json", "--db"])
        .arg(db);
    Ok(command)
}

fn run(command: &mut Command) -> Result<Value, Box<dyn Error>> {
    let output = command.output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn payroll() -> Value {
    json!({
        "run": {
            "key": {"provider":"adapter", "organization":"org-1", "run":"run-1"},
            "revision": 1, "kind": "regular",
            "period": {"start":"2026-01-01","end":"2026-01-14"}, "pay_date":"2026-01-16",
            "currency": "USD", "total_minor": 10_000,
            "components":[
                {"component":"net_pay", "amount_minor":8_000},
                {"component":"gross_wages", "amount_minor":10_000},
                {"component":"tax_withholdings", "amount_minor":2_000}
            ]
        },
        "accounts":[
            {"component":"gross_wages","code":"5000"},
            {"component":"net_pay","code":"2000"},
            {"component":"tax_withholdings","code":"2100"}
        ]
    })
}

/// Create books with the accounts that the exports in this file map to.
fn books(db: &Path) -> Result<(), Box<dyn Error>> {
    run(bk(db)?.args(["init"]))?;
    run(bk(db)?.args(["company", "create", "acme", "Acme"]))?;
    for (code, kind) in [
        ("1000", "asset"),
        ("5000", "expense"),
        ("5200", "expense"),
        ("2000", "liability"),
        ("2100", "liability"),
        ("2200", "liability"),
    ] {
        run(bk(db)?.args([
            "--company",
            "acme",
            "account",
            "create",
            code,
            code,
            "--type",
            kind,
        ]))?;
    }
    Ok(())
}

fn preview(db: &Path, source: &Path) -> Result<Command, Box<dyn Error>> {
    let mut command = bk(db)?;
    command
        .args(["--company", "acme", "payroll", "preview", "--file"])
        .arg(source);
    Ok(command)
}

fn import(db: &Path, source: &Path, digest: &Value) -> Result<Command, Box<dyn Error>> {
    let mut command = bk(db)?;
    command
        .args(["--company", "acme", "payroll", "import", "--digest"])
        .arg(digest.as_str().ok_or("missing preview digest")?)
        .arg("--file")
        .arg(source);
    Ok(command)
}

fn refusal(command: &mut Command) -> Result<String, Box<dyn Error>> {
    let output = command.output()?;
    assert!(!output.status.success());
    let failure: Value = serde_json::from_slice(&output.stderr)?;
    Ok(failure["error"]["message"]
        .as_str()
        .ok_or("missing error message")?
        .to_owned())
}

fn posted(db: &Path) -> Result<usize, Box<dyn Error>> {
    let listed = run(bk(db)?.args(["--company", "acme", "txn", "list"]))?;
    Ok(listed["data"].as_array().ok_or("missing journals")?.len())
}

/// The fixture run under another run key and pay date.
fn batched(key: &str, pay_date: &str) -> Value {
    let mut source = payroll()["run"].take();
    source["key"]["run"] = json!(key);
    source["pay_date"] = json!(pay_date);
    json!({ "run": source })
}

#[test]
fn payroll_batch_uses_one_digest_and_reuses_recorded_runs() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("books.db");
    let source = tmp.path().join("batch.json");
    books(&db)?;

    // A run imported on its own keeps its identity when a batch repeats it.
    fs::write(&source, serde_json::to_vec(&payroll())?)?;
    let single = run(&mut preview(&db, &source)?)?;
    let single = run(&mut import(&db, &source, &single["data"]["digest"])?)?;

    let mut batch = json!({
        "runs": [batched("run-1", "2026-01-16"), batched("run-2", "2026-01-30")],
        "accounts": payroll()["accounts"],
    });
    fs::write(&source, serde_json::to_vec(&batch)?)?;
    let reviewed = run(&mut preview(&db, &source)?)?;
    assert_eq!(reviewed["data"]["run_count"], 2);
    assert_eq!(reviewed["data"]["runs"][1]["run"]["key"]["run"], "run-2");
    let totals = reviewed["data"]["totals"]
        .as_array()
        .ok_or("missing batch totals")?;
    assert!(totals.iter().any(|line| line["account_code"] == "5000"
        && line["direction"] == "debit"
        && line["amount_display"] == "200.00"));
    assert_eq!(posted(&db)?, 1);

    let digest = &reviewed["data"]["digest"];
    let imported = run(&mut import(&db, &source, digest)?)?;
    let runs = &imported["data"]["runs"];
    assert_eq!(runs[0]["payroll_id"], single["data"]["payroll_id"]);
    assert_eq!(runs[0]["existing"], true);
    assert_eq!(runs[1]["key"]["run"], "run-2");
    assert_eq!(runs[1]["status"], "posted");
    assert_eq!(runs[1]["existing"], false);
    let retry = run(&mut import(&db, &source, digest)?)?;
    assert_eq!(retry["data"]["runs"][1]["existing"], true);
    assert_eq!(posted(&db)?, 2);

    batch["runs"][1]["run"]["pay_date"] = json!("2026-01-31");
    fs::write(&source, serde_json::to_vec(&batch)?)?;
    assert!(refusal(&mut import(&db, &source, digest)?)?.contains("reviewed preview"));
    run(bk(&db)?.arg("verify"))?;
    Ok(())
}

#[test]
fn payroll_batch_posts_nothing_when_one_run_is_refused() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("books.db");
    let source = tmp.path().join("batch.json");
    books(&db)?;
    let write = |runs: Value| -> Result<(), Box<dyn Error>> {
        let batch = json!({"runs": runs, "accounts": payroll()["accounts"]});
        Ok(fs::write(&source, serde_json::to_vec(&batch)?)?)
    };

    write(json!([
        batched("run-1", "2026-01-16"),
        batched("run-1", "2026-01-30")
    ]))?;
    assert!(refusal(&mut preview(&db, &source)?)?.contains("run-1 appears twice"));
    write(json!([]))?;
    assert!(refusal(&mut preview(&db, &source)?)?.contains("at least one run"));

    // Only the second run conflicts with the ledger, after the first would post.
    write(json!([batched("run-2", "2026-01-30")]))?;
    let reviewed = run(&mut preview(&db, &source)?)?;
    run(&mut import(&db, &source, &reviewed["data"]["digest"])?)?;
    write(json!([
        batched("run-1", "2026-01-16"),
        batched("run-2", "2026-01-31")
    ]))?;
    let reviewed = run(&mut preview(&db, &source)?)?;
    let message = refusal(&mut import(&db, &source, &reviewed["data"]["digest"])?)?;
    assert!(message.contains("run-2 already has a different reviewed import"));
    assert_eq!(posted(&db)?, 1);
    Ok(())
}

#[test]
fn gusto_annual_summary_posts_disclosed_equal_shares() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("books.db");
    let source = tmp.path().join("summary.json");
    books(&db)?;
    let mut summary = json!({
        "gusto_summary": {
            "organization": "org-1", "year": 2025, "revision": 1,
            "totals": {
                "gross_pay": "200.00", "net_pay": "140.00", "employee_taxes": "40.00",
                "employer_taxes": "15.00", "employee_benefits_deductions": "20.00"
            },
            "split": {"equal": [
                {"run_id": "2025-01a", "period": {"start": "2025-01-01", "end": "2025-01-15"},
                 "check_date": "2025-01-15"},
                {"run_id": "2025-01b", "period": {"start": "2025-01-16", "end": "2025-01-31"},
                 "check_date": "2025-01-31"}
            ]}
        },
        "accounts": [
            {"component": "gross_wages", "code": "5000"},
            {"component": "employer_taxes", "code": "5200"},
            {"component": "net_pay", "code": "2000"},
            {"component": "tax_withholdings", "code": "2100"},
            {"component": "benefit_withholdings", "code": "2200"}
        ]
    });
    fs::write(&source, serde_json::to_vec(&summary)?)?;
    let reviewed = run(&mut preview(&db, &source)?)?;
    let line = &reviewed["data"]["runs"][0]["entries"][0];
    assert_eq!(line["amount_display"], "100.00");
    assert_eq!(line["memo"], "Gross wages (1/2 of 2025 annual total)");
    let imported = run(&mut import(&db, &source, &reviewed["data"]["digest"])?)?;
    assert_eq!(imported["data"]["runs"].as_array().map(Vec::len), Some(2));
    assert_eq!(posted(&db)?, 2);

    // An annual total alone never becomes a journal.
    summary["gusto_summary"]
        .as_object_mut()
        .ok_or("missing summary")?
        .remove("split");
    fs::write(&source, serde_json::to_vec(&summary)?)?;
    assert!(refusal(&mut preview(&db, &source)?)?.contains("invalid aggregate payroll export"));
    Ok(())
}

#[test]
fn payroll_preview_reconciles_both_sides_to_the_provider_total() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("books.db");
    let source = tmp.path().join("export.json");
    books(&db)?;
    let mut export = payroll();
    fs::write(&source, serde_json::to_vec(&export)?)?;
    let result = run(&mut preview(&db, &source)?)?;
    assert_eq!(result["data"]["entries"][0]["amount"], 10_000);
    assert_eq!(result["data"]["entries"][1]["amount_display"], "80.00");
    assert_eq!(result["data"]["entries"][2]["amount_display"], "20.00");
    let transactions = run(bk(&db)?.args(["--company", "acme", "txn", "list"]))?;
    assert_eq!(transactions["data"], json!([]));

    let digest = &result["data"]["digest"];
    let original = run(&mut import(&db, &source, digest)?)?;
    let retry = run(&mut import(&db, &source, digest)?)?;
    assert_eq!(original["data"]["status"], "posted");
    assert_eq!(original["data"]["existing"], false);
    assert_eq!(retry["data"]["existing"], true);
    assert_eq!(original["data"]["payroll_id"], retry["data"]["payroll_id"]);
    assert_eq!(
        original["data"]["transaction_id"],
        retry["data"]["transaction_id"]
    );
    run(bk(&db)?.arg("verify"))?;

    check_funding(&db, &original["data"])?;

    export["run"]["total_minor"] = json!(9999);
    fs::write(&source, serde_json::to_vec(&export)?)?;
    let failure = preview(&db, &source)?.output()?;
    assert!(!failure.status.success());
    let failure: Value = serde_json::from_slice(&failure.stderr)?;
    assert_eq!(failure["error"]["code"], "VALIDATION");
    assert!(
        failure["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("9999 minor units"))
    );
    Ok(())
}

fn check_funding(db: &Path, payroll: &Value) -> Result<(), Box<dyn Error>> {
    let id = payroll["payroll_id"].as_str().ok_or("missing payroll ID")?;
    let show = || -> Result<Value, Box<dyn Error>> {
        run(bk(db)?.args(["--company", "acme", "payroll", "show", "--payroll", id]))
    };
    let before = show()?;
    let liability_id = before["data"]["liabilities"][0]["entry_id"].to_string();
    let cash = run(bk(db)?.args([
        "--company",
        "acme",
        "txn",
        "post",
        "-d",
        "Provider withdrawal",
        "--debit",
        "2000:25",
        "--credit",
        "1000:25",
    ]))?;
    let payment_id = cash["data"]["id"]
        .as_i64()
        .ok_or("missing withdrawal ID")?
        .to_string();
    let details = run(bk(db)?.args(["--company", "acme", "txn", "show", &payment_id]))?;
    let payment_entry = details["data"][0]["entries"]
        .as_array()
        .ok_or("missing funding entries")?
        .iter()
        .find(|entry| entry["account_code"] == "2000")
        .ok_or("missing liability line")?["id"]
        .to_string();
    let allocation = |amount: &str| -> Result<Command, Box<dyn Error>> {
        let mut command = bk(db)?;
        command.args([
            "--company",
            "acme",
            "payroll",
            "fund",
            "--payroll",
            id,
            "--liability-entry",
            &liability_id,
            "--payment-transaction",
            &payment_id,
            "--payment-entry",
            &payment_entry,
            "--amount-minor",
            amount,
        ]);
        Ok(command)
    };
    assert!(!allocation("2501")?.output()?.status.success());
    let first = run(&mut allocation("2500")?)?;
    assert_eq!(
        run(&mut allocation("2500")?)?["data"]["id"],
        first["data"]["id"]
    );
    let after = show()?;
    assert_eq!(after["data"]["liabilities"][0]["outstanding"], 5500);
    assert_eq!(
        after["data"]["allocations"].as_array().map(Vec::len),
        Some(1)
    );
    run(bk(db)?.arg("verify"))?;
    Ok(())
}

#[test]
fn statement_list_leaves_out_imported_payroll_liabilities() -> Result<(), Box<dyn Error>> {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("books.db");
    let source = tmp.path().join("run.json");
    books(&db)?;
    fs::write(&source, serde_json::to_vec(&payroll())?)?;
    let reviewed = run(&mut preview(&db, &source)?)?;
    run(&mut import(&db, &source, &reviewed["data"]["digest"])?)?;
    // A liability that no payroll run posted to may still get statements.
    run(bk(&db)?.args([
        "--company",
        "acme",
        "txn",
        "post",
        "-d",
        "Loan",
        "--date",
        "2026-01-20",
        "--debit",
        "1000:50",
        "--credit",
        "2200:50",
    ]))?;
    let listed = run(bk(&db)?.args(["--company", "acme", "reconcile", "list"]))?;
    let accounts = |key: &str| -> Vec<&str> {
        listed["data"][key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["account"].as_str())
            .collect()
    };
    assert_eq!(accounts("unreconciled_months"), ["1000", "2200"]);
    assert_eq!(accounts("accounts_without_statements"), ["2000", "2100"]);
    Ok(())
}
