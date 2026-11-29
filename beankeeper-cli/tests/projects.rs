//! Project distributions, reporting and concurrent source claims through the executable.

use std::{
    error::Error,
    path::PathBuf,
    process::{Command, Output},
};

use assert_cmd::prelude::*;
use serde_json::{Value, json};

#[path = "projects/attribution.rs"]
mod attribution;

type TestResult = Result<(), Box<dyn Error>>;

struct Books {
    directory: tempfile::TempDir,
    path: PathBuf,
    party: String,
    currency: &'static str,
}

impl Books {
    fn new() -> Result<Self, Box<dyn Error>> {
        Self::with_currency("USD")
    }

    fn with_currency(currency: &'static str) -> Result<Self, Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("books.db");
        let mut books = Self {
            directory,
            path,
            party: String::new(),
            currency,
        };
        books.data(&["init"])?;
        books.data(&["company", "create", "acme", "Acme"])?;
        for (code, title, kind) in [
            ("1000", "Cash", "asset"),
            ("1100", "Accounts Receivable", "asset"),
            ("4000", "Sales", "revenue"),
            ("5000", "Supplies", "expense"),
        ] {
            books.data(&["account", "create", code, title, "--type", kind])?;
        }
        let created = books.data(&[
            "counterparty",
            "create",
            "--name",
            "Clearwater",
            "--role",
            "both",
            "--payment-terms",
            "30",
        ])?;
        created["party"]["id"]
            .as_str()
            .ok_or("party without ID")?
            .clone_into(&mut books.party);
        Ok(books)
    }

    fn command(&self) -> Result<Command, Box<dyn Error>> {
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(&self.path)
            .args(["--company", "acme", "--json"]);
        for name in [
            "BEANKEEPER_DB",
            "BEANKEEPER_COMPANY",
            "BEANKEEPER_PASSPHRASE_CMD",
            "BK_AGENT_TOKEN",
            "BK_ACTOR",
        ] {
            command.env_remove(name);
        }
        command.env("BEANKEEPER_CURRENCY", self.currency);
        Ok(command)
    }

    fn data(&self, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let output = self.command()?.args(args).output()?;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: Value = serde_json::from_slice(&output.stdout)?;
        Ok(payload["data"].clone())
    }

    fn project(&self, code: &str) -> Result<String, Box<dyn Error>> {
        let terms = json!({"code":code,"name":code,"customer":self.party,"currency":self.currency});
        id(&self.data(&["project", "create", "--terms", &terms.to_string()])?["project"])
    }

    fn report(&self) -> Result<Value, Box<dyn Error>> {
        self.data(&[
            "project",
            "report",
            "--month",
            "2026-01",
            "--currency",
            self.currency,
            "--detail",
        ])
    }

    fn draft(
        &self,
        project: &str,
        number: &str,
        sources: &[Value],
    ) -> Result<String, Box<dyn Error>> {
        let terms = json!({
            "project":project, "number":number, "receivable_account":"1100", "revenue_account":"4000",
            "from":"2026-01-01", "through":"2026-01-10", "sources":sources,
        });
        id(
            &self.data(&["project", "draft-invoice", "--invoice", &terms.to_string()])?["result"]["record"],
        )
    }

    fn unbilled(&self, project: &str, cutoff: &str) -> Result<Value, Box<dyn Error>> {
        self.data(&[
            "project",
            "unbilled",
            project,
            "--from",
            "2026-01-01",
            "--through",
            cutoff,
        ])
    }

    fn failure(&self, args: &[&str]) -> Result<(i32, Value), Box<dyn Error>> {
        let output = self.command()?.args(args).output()?;
        assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
        let envelope: Value = serde_json::from_slice(&output.stderr)?;
        Ok((
            output.status.code().unwrap_or_default(),
            envelope["error"].clone(),
        ))
    }

    fn credit(&self, document: &str, number: &str, amount: u32, date: &str) -> TestResult {
        let input = json!({
            "document_id":document,"number":number,"line":1,"amount_minor":amount,"date":date,
        });
        self.data(&["document", "credit", "--credit", &input.to_string()])?;
        Ok(())
    }
}

fn id(record: &Value) -> Result<String, Box<dyn Error>> {
    Ok(record["id"].as_str().ok_or("missing ID")?.into())
}

fn row<'a>(report: &'a Value, project: &str) -> Result<&'a Value, Box<dyn Error>> {
    report["projects"]
        .as_array()
        .ok_or("missing project rows")?
        .iter()
        .find(|row| row["project"]["id"] == project)
        .ok_or_else(|| format!("missing project {project}").into())
}

fn expense(books: &Books) -> Result<(String, String), Box<dyn Error>> {
    let posted = books.data(&[
        "txn",
        "post",
        "--date",
        "2026-01-03",
        "-d",
        "Printing",
        "--debit",
        "5000:100",
        "--credit",
        "1000:100",
    ])?;
    let posting = posted["id"].to_string();
    let details = books.data(&["txn", "show", &posting])?;
    let entry = details[0]["entries"]
        .as_array()
        .ok_or("missing entries")?
        .iter()
        .find(|entry| entry["account_code"] == "5000")
        .ok_or("missing expense")?["id"]
        .to_string();
    Ok((posting, entry))
}

#[test]
fn split_expense_margin_budget_and_reversal_tie_to_ledger() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    let pine = books.project("pine")?;
    let (posting, entry) = expense(&books)?;
    let split = json!([
        {"project":oak,"amount_minor":6000,"billable":"billable"},
        {"project":pine,"amount_minor":3000},
    ])
    .to_string();
    let over = json!([{"project":oak,"amount_minor":10001}]).to_string();
    books
        .command()?
        .args([
            "project",
            "split",
            &entry,
            "--date",
            "2026-01-03",
            "--splits",
            &over,
        ])
        .assert()
        .code(3);
    books.data(&[
        "project",
        "split",
        &entry,
        "--date",
        "2026-01-03",
        "--splits",
        &split,
    ])?;
    let budget = json!({"project":oak,"month":"2026-01","amount_minor":5000});
    books.data(&["project", "budget", "--budget", &budget.to_string()])?;
    let before = books.report()?;
    assert_eq!(row(&before, &oak)?["expense_minor"], 6000);
    assert_eq!(row(&before, &oak)?["unbilled_expense_minor"], 6000);
    assert_eq!(row(&before, &oak)?["profit_minor"], -6000);
    assert_eq!(row(&before, &oak)?["budget_remaining_minor"], -1000);
    assert_eq!(row(&before, &pine)?["expense_minor"], 3000);
    assert_eq!(before["unallocated"]["expense_minor"], 1000);
    bill_and_release_expense(&books, &oak, &posting)?;
    books.data(&["txn", "reverse", &posting, "--date", "2026-01-14"])?;
    let after = books.report()?;
    assert_eq!(row(&after, &oak)?["expense_minor"], 0);
    assert_eq!(row(&after, &pine)?["expense_minor"], 0);
    assert_eq!(row(&after, &oak)?["unbilled_expense_minor"], 0);
    assert_eq!(after["unallocated"]["expense_minor"], 0);
    assert_eq!(books.unbilled(&oak, "2026-01-05")?[0]["amount_minor"], 6000);
    books.data(&["verify"])?;
    Ok(())
}

fn bill_and_release_expense(books: &Books, project: &str, posting: &str) -> TestResult {
    let source = books.unbilled(project, "2026-01-10")?[0]["source"].clone();
    assert_eq!(source["kind"], "expense");
    let id = books.draft(project, "EXPENSE", &[source])?;
    books.data(&["document", "issue", &id, "--date", "2026-01-11"])?;
    books
        .command()?
        .args(["txn", "reverse", posting, "--date", "2026-01-12"])
        .assert()
        .code(3);
    books.credit(&id, "EXPENSE-CREDIT", 6000, "2026-01-13")?;
    Ok(())
}

fn approved_work(books: &Books, project: &str) -> Result<Value, Box<dyn Error>> {
    let args = json!({
        "project":project,"description":"Inspection","date":"2026-01-05","minutes":90,"rate_minor":6000,
    });
    let work = id(&books.data(&["project", "record", "--work", &args.to_string()])?["work"])?;
    assert_eq!(books.unbilled(project, "2026-01-05")?, json!([]));
    books.data(&["project", "approve", &work, "--date", "2026-01-06"])?;
    let source = &books.unbilled(project, "2026-01-06")?[0];
    assert_eq!(source["amount_minor"], 9000);
    Ok(source["source"].clone())
}

fn issue_race(books: &Books, first: &str, second: &str) -> Result<String, Box<dyn Error>> {
    use std::process::Stdio;
    let start = |id: &str| -> Result<_, Box<dyn Error>> {
        Ok(books
            .command()?
            .args(["document", "issue", id, "--date", "2026-01-11"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?)
    };
    let first_child = start(first)?;
    let second_child = start(second)?;
    let first_result = first_child.wait_with_output()?;
    let second_result = second_child.wait_with_output()?;
    assert_ne!(
        first_result.status.success(),
        second_result.status.success(),
        "issue race: {first_result:?}, {second_result:?}"
    );
    let (winner, failed) = if first_result.status.success() {
        (first, second_result)
    } else {
        (second, first_result)
    };
    assert_eq!(failed.status.code(), Some(3), "{failed:?}");
    Ok(winner.into())
}

#[test]
fn invoice_source_claim_is_atomic_and_credit_controls_rebilling() -> TestResult {
    let books = Books::new()?;
    let project = books.project("oak")?;
    let source = approved_work(&books, &project)?;
    let sources = &[source];
    let cancelled = books.draft(&project, "CANCELLED", sources)?;
    books.data(&["project", "cancel-invoice", &cancelled])?;
    books
        .command()?
        .args(["document", "issue", &cancelled, "--date", "2026-01-11"])
        .assert()
        .code(3);
    let first = books.draft(&project, "RACE-1", sources)?;
    let second = books.draft(&project, "RACE-2", sources)?;
    let billed = issue_race(&books, &first, &second)?;
    assert_eq!(books.unbilled(&project, "2026-01-11")?, json!([]));
    assert_eq!(row(&books.report()?, &project)?["revenue_minor"], 9000);
    assert_eq!(row(&books.report()?, &project)?["unbilled_time_minor"], 0);
    books.credit(&billed, "CREDIT-1", 3000, "2026-01-12")?;
    assert_eq!(books.unbilled(&project, "2026-01-12")?, json!([]));
    books.credit(&billed, "CREDIT-2", 6000, "2026-01-13")?;
    assert_eq!(
        books.unbilled(&project, "2026-01-13")?[0]["source"],
        sources[0]
    );
    assert_eq!(row(&books.report()?, &project)?["revenue_minor"], 0);
    let new_terms = json!({"project":project,"number":"RE-BILL","receivable_account":"1100",
        "revenue_account":"4000","from":"2026-01-01","through":"2026-01-13","sources":sources});
    let drafted = books.data(&[
        "project",
        "draft-invoice",
        "--invoice",
        &new_terms.to_string(),
    ])?;
    let id = id(&drafted["result"]["record"])?;
    books.data(&["document", "issue", &id, "--date", "2026-01-14"])?;
    books.data(&["project", "archive", &project])?;
    let archived = row(&books.report()?, &project)?.clone();
    assert_eq!(archived["project"]["archived"], true);
    assert_eq!(archived["profit_minor"], 9000);
    let late =
        json!({"project":project,"description":"More work","date":"2026-01-20","minutes":60});
    books
        .command()?
        .args(["project", "record", "--work", &late.to_string()])
        .assert()
        .code(3);
    books.data(&["verify"])?;
    Ok(())
}

#[test]
fn restore_reinstates_project_report_and_claim_state() -> TestResult {
    let books = Books::new()?;
    let project = books.project("oak")?;
    let source = approved_work(&books, &project)?;
    let invoice = books.draft(&project, "RESTORE", &[source])?;
    books.data(&["document", "issue", &invoice, "--date", "2026-01-11"])?;
    let original = books.report()?;
    let backup = books.directory.path().join("projects.bk-backup");
    let path = backup.to_str().ok_or("missing backup path")?;
    books.data(&["backup", "--output", path])?;
    books.credit(&invoice, "FULL-CREDIT", 9000, "2026-01-12")?;
    let credited = books.report()?;
    assert_eq!(row(&credited, &project)?["profit_minor"], 0);
    let restored = books.data(&["restore", "--input", path])?;
    assert_eq!(books.report()?, original);
    assert_eq!(books.unbilled(&project, "2026-01-12")?, json!([]));
    books.data(&["restore-undo", &restored["undo_id"].to_string()])?;
    assert_eq!(books.report()?, credited);
    assert_eq!(
        books.unbilled(&project, "2026-01-12")?[0]["amount_minor"],
        9000
    );
    Ok(())
}

#[test]
fn project_vat_credit_releases_only_after_the_full_gross_amount() -> TestResult {
    let books = Books::with_currency("GBP")?;
    expense(&books)?;
    books.data(&[
        "account",
        "create",
        "2200",
        "Output VAT",
        "--type",
        "liability",
    ])?;
    books.data(&["account", "create", "1300", "Input VAT", "--type", "asset"])?;
    let rate = books.data(&[
        "tax",
        "configure",
        "MAIN",
        "--effective-from",
        "2026-01-01",
        "--treatment",
        "taxable",
        "--rate",
        "20",
        "--output-account",
        "2200",
        "--input-account",
        "1300",
    ])?;
    let project = books.project("oak")?;
    let source = approved_work(&books, &project)?;
    let terms = json!({"project":project,"number":"VAT-JOB","receivable_account":"1100",
        "revenue_account":"4000","from":"2026-01-01","through":"2026-01-10","sources":[source],
        "tax":{"code":rate["code"],"price_mode":"exclusive"}});
    let draft = books.data(&["project", "draft-invoice", "--invoice", &terms.to_string()])?;
    let id = id(&draft["result"]["record"])?;
    let issued = books.data(&["document", "issue", &id, "--date", "2026-01-11"])?;
    assert_eq!(issued["record"]["issued"]["total_minor"], 10_800);
    assert_eq!(row(&books.report()?, &project)?["revenue_minor"], 9000);
    books.credit(&id, "VAT-PART", 9000, "2026-01-12")?;
    assert_eq!(books.unbilled(&project, "2026-01-12")?, json!([]));
    books.credit(&id, "VAT-END", 1800, "2026-01-13")?;
    assert_eq!(
        books.unbilled(&project, "2026-01-13")?[0]["amount_minor"],
        9000
    );
    assert_eq!(row(&books.report()?, &project)?["revenue_minor"], 0);
    books.data(&["verify"])?;
    Ok(())
}

fn entry_ids(posted: &Value, account: &str) -> Result<Vec<String>, Box<dyn Error>> {
    Ok(posted["entries"]
        .as_array()
        .ok_or("posting without entries")?
        .iter()
        .filter(|entry| entry["account_code"] == account)
        .map(|entry| entry["id"].to_string())
        .collect())
}

#[test]
fn split_selects_lines_by_transaction_and_account_in_major_units() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;
    let pine = books.project("pine")?;
    let single = books.data(&[
        "txn",
        "post",
        "--date",
        "2026-01-03",
        "-d",
        "Paper",
        "--reference",
        "PAPER-1",
        "--debit",
        "5000:100",
        "--credit",
        "1000:100",
    ])?;
    assert_eq!(entry_ids(&single, "5000")?.len(), 1);
    let whole = books.data(&[
        "project",
        "split",
        "--reference",
        "PAPER-1",
        "--account",
        "5000",
        "--date",
        "2026-01-03",
        "--project",
        &oak,
        "--billable",
        "billable",
    ])?;
    assert_eq!(whole["distribution"]["splits"][0]["amount_minor"], 10_000);
    assert_eq!(whole["distribution"]["splits"][0]["billable"], "billable");
    assert_eq!(whole["distribution"]["unallocated_minor"], 0);

    let repeated = books.data(&[
        "txn",
        "post",
        "--date",
        "2026-01-04",
        "-d",
        "Ink",
        "--debit",
        "5000:60.25",
        "--debit",
        "5000:39.75",
        "--credit",
        "1000:100",
    ])?;
    let transaction = repeated["id"].to_string();
    let lines = entry_ids(&repeated, "5000")?;
    assert_eq!(lines.len(), 2);
    let shares = json!([{"project":pine,"amount":"10.50"}]).to_string();
    let by_account = [
        "project",
        "split",
        "--transaction-id",
        &transaction,
        "--account",
        "5000",
        "--date",
        "2026-01-04",
        "--splits",
        &shares,
    ];
    let (code, error) = books.failure(&by_account)?;
    assert_eq!(code, 3);
    assert_eq!(error["code"], "AMBIGUOUS_ENTRY", "{error}");
    assert_eq!(error["details"]["transaction_id"], repeated["id"]);
    assert_eq!(error["details"]["account"], "5000");
    let candidates = error["details"]["entry_ids"]
        .as_array()
        .ok_or("missing candidates")?
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert_eq!(candidates, lines);
    let mut chosen = vec![lines[1].as_str()];
    chosen.extend(&by_account[2..]);
    let split = books.data(&[&["project", "split"], chosen.as_slice()].concat())?;
    assert_eq!(split["distribution"]["entry_id"].to_string(), lines[1]);
    assert_eq!(split["distribution"]["splits"][0]["amount_minor"], 1050);
    assert_eq!(split["distribution"]["unallocated_minor"], 2925);
    assert_split_rejections(&books, &transaction, &lines[0], &oak, &pine)?;

    let report = books.report()?;
    assert_eq!(row(&report, &oak)?["expense_minor"], 10_000);
    assert_eq!(row(&report, &oak)?["unbilled_expense_minor"], 10_000);
    assert_eq!(row(&report, &pine)?["expense_minor"], 1050);
    books.data(&["verify"])?;
    Ok(())
}

fn assert_split_rejections(
    books: &Books,
    transaction: &str,
    entry: &str,
    oak: &str,
    pine: &str,
) -> TestResult {
    for (shares, message) in [
        (
            json!([{"project":pine,"amount":"1.005"}]),
            "too many decimal places",
        ),
        (
            json!([{"project":pine,"amount":"1.00","amount_minor":100}]),
            "not both",
        ),
        (json!([{"project":pine,"amount":"60.26"}]), "may not exceed"),
    ] {
        let (code, error) = books.failure(&[
            "project",
            "split",
            entry,
            "--date",
            "2026-01-04",
            "--splits",
            &shares.to_string(),
        ])?;
        assert_eq!((code, &error["code"]), (3, &json!("VALIDATION")), "{error}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|text| text.contains(message)),
            "{error}"
        );
    }
    let (code, error) = books.failure(&[
        "project",
        "split",
        "--transaction-id",
        transaction,
        "--account",
        "4000",
        "--date",
        "2026-01-04",
        "--project",
        oak,
    ])?;
    assert_eq!((code, &error["code"]), (5, &json!("NOT_FOUND")), "{error}");
    let (code, error) = books.failure(&[
        "project",
        "split",
        "--account",
        "5000",
        "--date",
        "2026-01-04",
        "--project",
        oak,
    ])?;
    assert_eq!((code, &error["code"]), (3, &json!("VALIDATION")), "{error}");
    Ok(())
}

fn import(books: &Books, journals: &Value, dry_run: bool) -> Result<Output, Box<dyn Error>> {
    let file = books.directory.path().join("journals.json");
    std::fs::write(&file, journals.to_string())?;
    let mut command = books.command()?;
    command
        .args(["txn", "import", "--input-format", "json", "--file"])
        .arg(&file);
    if dry_run {
        command.arg("--dry-run");
    }
    Ok(command.output()?)
}

fn journals(oak: &str, last_line_account: &str) -> Value {
    json!([
        {"date":"2026-01-05","description":"Job deposit","reference":"JOB-1","entries":[
            {"account_code":"1000","direction":"debit","amount":"250.00"},
            {"account_code":"4000","direction":"credit","amount":"250.00","project":oak},
        ]},
        {"date":"2026-01-06","description":"Job supplies","reference":"JOB-2","entries":[
            {"account_code":"5000","direction":"debit","amount":"40.00","project":oak,"billable":"billable"},
            {"account_code":"1000","direction":"credit","amount":"40.00","project":
                if last_line_account == "1000" { json!(oak) } else { Value::Null }},
        ]},
    ])
}

#[test]
fn journal_import_records_project_splits_in_the_same_atomic_batch() -> TestResult {
    let books = Books::new()?;
    let oak = books.project("oak")?;

    let rejected = import(&books, &journals(&oak, "1000"), false)?;
    assert_eq!(rejected.status.code(), Some(3), "{rejected:?}");
    let message: Value = serde_json::from_slice(&rejected.stderr)?;
    assert!(
        message["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("import transaction 2")),
        "{message}"
    );
    assert_eq!(books.data(&["txn", "list", "--count"])?["count"], 0);
    let preview = import(&books, &journals(&oak, "5000"), true)?;
    assert!(preview.status.success(), "{preview:?}");
    let preview: Value = serde_json::from_slice(&preview.stdout)?;
    assert_eq!(preview["data"]["imported"], 2);
    assert!(preview["data"]["transactions"][0].get("entries").is_none());
    assert_eq!(books.data(&["txn", "list", "--count"])?["count"], 0);

    let imported = import(&books, &journals(&oak, "5000"), false)?;
    assert!(imported.status.success(), "{imported:?}");
    let imported: Value = serde_json::from_slice(&imported.stdout)?;
    let rows = &imported["data"]["transactions"];
    let revenue = &rows[0]["entries"][1];
    assert_eq!(revenue["account_code"], "4000");
    assert!(revenue["id"].as_i64().is_some(), "{revenue}");
    assert!(rows[0]["entries"][0].get("project_split").is_none());
    let split = &revenue["project_split"];
    assert!(split["receipt_id"].as_i64().is_some(), "{split}");
    assert_eq!(split["distribution"]["entry_id"], revenue["id"]);
    assert_eq!(split["distribution"]["splits"][0]["project"], json!(oak));
    assert_eq!(split["distribution"]["splits"][0]["amount_minor"], 25_000);
    let expense = &rows[1]["entries"][0]["project_split"]["distribution"]["splits"][0];
    assert_eq!(expense["billable"], "billable");
    let report = books.report()?;
    assert_eq!(row(&report, &oak)?["revenue_minor"], 25_000);
    assert_eq!(row(&report, &oak)?["expense_minor"], 4000);
    assert_eq!(row(&report, &oak)?["unbilled_expense_minor"], 4000);

    let replay = import(&books, &journals(&oak, "5000"), false)?;
    let replay: Value = serde_json::from_slice(&replay.stdout)?;
    assert_eq!(replay["data"]["skipped"], 2, "{replay}");
    assert_eq!(row(&books.report()?, &oak)?["revenue_minor"], 25_000);

    let revenue_posting = rows[0]["id"].to_string();
    books.data(&["txn", "reverse", &revenue_posting, "--date", "2026-01-07"])?;
    assert_eq!(row(&books.report()?, &oak)?["revenue_minor"], 0);
    books.data(&["verify"])?;
    Ok(())
}
