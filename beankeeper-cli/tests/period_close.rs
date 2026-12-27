//! Inclusive company cutoffs, audited reopening, and atomic posting failures.

use beankeeper_cli::db::CreateAccountParams;
use beankeeper_cli::identity::{Admin, Granted};
use std::error::Error;
use std::path::PathBuf;
use std::process::{Command, Output};

use assert_cmd::cargo::CommandCargoExt;
use beankeeper_cli::db::verification::VerifiedLedger;
use beankeeper_cli::db::{self, Actor, Db, audit, periods, transactions};
use beankeeper_cli::error::CliError;
use serde_json::Value;
use tempfile::{TempDir, tempdir};

type TestResult = Result<(), Box<dyn Error>>;

struct Ledger {
    dir: TempDir,
    path: PathBuf,
    db: Db,
}

impl Ledger {
    fn raw(&self) -> rusqlite::Result<rusqlite::Connection> {
        let connection = rusqlite::Connection::open(&self.path)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        Ok(connection)
    }

    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("books.db");
        let db = Db::open(&path, None)?;
        for company in ["acme", "other"] {
            Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
                db::create_company(grant, &company.parse()?, &company.parse()?, None)
            })?;
            for (code, kind) in [
                ("1000", beankeeper::types::AccountType::Asset),
                ("4000", beankeeper::types::AccountType::Revenue),
            ] {
                Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
                    db::create_account(
                        grant,
                        &CreateAccountParams {
                            company_slug: &company.parse()?,
                            code,
                            name: code,
                            account_type: kind,
                            default_tax_category: None,
                        },
                    )
                })?;
            }
        }
        Ok(Self { dir, path, db })
    }

    fn call(&self, company: &str, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        let mut cmd = Command::cargo_bin("bk")?;
        cmd.arg("--db")
            .arg(&self.path)
            .args(["--company", company, "--actor", "owner"]);
        for variable in [
            "BK_AGENT_TOKEN",
            "BK_ACTOR",
            "BEANKEEPER_COMPANY",
            "BEANKEEPER_CURRENCY",
            "BEANKEEPER_PASSPHRASE_CMD",
        ] {
            cmd.env_remove(variable);
        }
        Ok(cmd.args(args).output()?)
    }

    fn run(&self, company: &str, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let mut flags = vec!["--json"];
        flags.extend_from_slice(args);
        let output = self.call(company, &flags)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice::<Value>(&output.stdout)?["data"].clone())
    }

    fn state(&self) -> Result<(i64, i64, i64), CliError> {
        Ok(self.db.read().query_row(
            "SELECT (SELECT COUNT(*) FROM transactions), (SELECT COUNT(*) FROM entries),
             (SELECT COUNT(*) FROM audit_log)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
    }
}

fn post_args(date: &str) -> Vec<&str> {
    vec![
        "txn",
        "post",
        "--description",
        "Sale",
        "--date",
        date,
        "--debit",
        "1000:1.00",
        "--credit",
        "4000:1.00",
    ]
}

fn rejected(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("closed period"));
}

#[test]
fn close_blocks_inclusive_dates_but_keeps_company_and_later_dates_open() -> TestResult {
    let ledger = Ledger::new()?;
    assert_eq!(
        ledger.run("acme", &["period", "list"])?,
        serde_json::json!([])
    );
    let closed = ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
    assert_eq!(closed[0]["closed_through"], "2026-01-31");
    assert_eq!(closed[0]["actor"], "owner");
    let state = ledger.state()?;
    for date in ["2025-12-01", "2026-01-31", "2026-1-31"] {
        rejected(&ledger.call("acme", &post_args(date))?);
        assert_eq!(ledger.state()?, state);
    }
    ledger.run("acme", &post_args("2026-02-01"))?;
    ledger.run("other", &post_args("2026-01-31"))?;
    ledger.run("acme", &["verify"])?;
    let table = ledger.call("acme", &["period", "list"])?;
    assert!(table.status.success());
    assert!(String::from_utf8_lossy(&table.stdout).contains("2026-01-31"));
    let csv = ledger.call("acme", &["--format", "csv", "period", "list"])?;
    assert!(csv.status.success());
    assert_eq!(String::from_utf8_lossy(&csv.stdout).lines().count(), 2);
    Ok(())
}

#[test]
fn reopen_requires_a_reason_records_history_and_allows_backdated_posts() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
    let before = ledger.state()?;
    for args in [
        vec!["period", "close", "--through", "2026-01-30"],
        vec!["period", "close", "--through", "2026-01-31"],
        vec!["period", "reopen", "--reason", "  "],
        vec!["period", "close", "--through", "2026-02-30"],
        vec!["period", "close", "--through", "2026-2-28"],
    ] {
        assert_eq!(ledger.call("acme", &args)?.status.code(), Some(3));
        assert_eq!(ledger.state()?, before);
    }
    assert_eq!(
        ledger.call("acme", &["period", "reopen"])?.status.code(),
        Some(2)
    );
    ledger.run("acme", &["period", "close", "--through", "2026-02-28"])?;
    let reopened = ledger.run(
        "acme",
        &[
            "period",
            "reopen",
            "--reason",
            "  Correct missing receipt  ",
        ],
    )?;
    assert!(reopened[0]["closed_through"].is_null());
    assert_eq!(reopened[0]["reason"], "Correct missing receipt");
    assert_eq!(ledger.run("acme", &["period", "list"])?, reopened);
    ledger.run("acme", &post_args("2026-01-31"))?;
    assert_eq!(
        ledger
            .call("acme", &["period", "reopen", "--reason", "Again"])?
            .status
            .code(),
        Some(3)
    );
    let history = ledger.run(
        "acme",
        &[
            "audit",
            "log",
            "--entity",
            "period",
            "--action",
            "period_reopen",
        ],
    )?;
    assert_eq!(history.as_array().map(Vec::len), Some(1));
    assert_eq!(history[0]["actor"], "owner");
    let snapshot: Value = serde_json::from_str(history[0]["after"].as_str().ok_or("snapshot")?)?;
    assert_eq!(snapshot["reason"], "Correct missing receipt");
    assert_eq!(ledger.state()?.0, 1);
    ledger.run("acme", &["verify"])?;
    // A new close after reopening may choose an earlier cutoff.
    ledger.run("acme", &["period", "close", "--through", "2025-12-31"])?;
    Ok(())
}

#[test]
fn csv_and_json_import_lines_into_closed_dates_are_rejected_atomically() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
    let before = ledger.state()?;
    let csv = ledger.dir.path().join("bank.csv");
    std::fs::write(
        &csv,
        "date,description,amount\n2026-01-31,Closed sale,1.00\n",
    )?;
    rejected(&ledger.call(
        "acme",
        &[
            "txn",
            "import",
            "--file",
            csv.to_str().ok_or("path")?,
            "--account",
            "1000",
            "--suspense",
            "4000",
        ],
    )?);
    assert_eq!(ledger.state()?, before);
    let json = ledger.dir.path().join("bulk.json");
    std::fs::write(
        &json,
        r#"[{"date":"2026-01-31","description":"Closed sale","entries":[{"account_code":"1000","direction":"debit","amount":"1.00"},{"account_code":"4000","direction":"credit","amount":"1.00"}]}]"#,
    )?;
    rejected(&ledger.call(
        "acme",
        &["txn", "import", "--file", json.to_str().ok_or("path")?],
    )?);
    assert_eq!(ledger.state()?, before);
    Ok(())
}

#[test]
fn direct_posting_and_sql_cannot_bypass_a_closed_period() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
    let entries = [
        transactions::PostEntryParams {
            account_code: "1000".into(),
            direction: beankeeper::types::DebitOrCredit::Debit,
            amount: 100_i64
                .try_into()
                .unwrap_or_else(|error| panic!("invalid fixture amount: {error}")),
            memo: None,
            tax_category: None,
        },
        transactions::PostEntryParams {
            account_code: "4000".into(),
            direction: beankeeper::types::DebitOrCredit::Credit,
            amount: 100_i64
                .try_into()
                .unwrap_or_else(|error| panic!("invalid fixture amount: {error}")),
            memo: None,
            tax_category: None,
        },
    ];
    let actor = Actor::new("direct".parse()?);
    let before = ledger.state()?;
    assert!(matches!(
        {
            let params = transactions::PostTransactionParams {
                company_slug: &"acme".parse()?,
                description: "Bypass",
                currency: beankeeper::types::Currency::USD,
                date: "2026-1-31"
                    .parse()
                    .unwrap_or_else(|error| panic!("fixture date: {error}")),
                entries: &entries,
                metadata: None,
                correlate: None,
                reference: None,
                on_conflict: transactions::ConflictStrategy::Error,
                actor: &actor,
            };
            beankeeper_cli::identity::Granted::<beankeeper_cli::identity::Post>::with_db(
                &ledger.db,
                params.actor,
                |grant| transactions::post_transaction(grant, &params),
            )
        },
        Err(CliError::Validation(_))
    ));
    assert!(ledger.raw()?.execute("INSERT INTO transactions (company_slug, description, date) VALUES ('acme', 'bypass', '2026-01-31')", []).is_err());
    assert_eq!(ledger.state()?, before);
    Ok(())
}

#[test]
fn lock_mutations_require_audit_and_verify_detects_trigger_bypass() -> TestResult {
    for tamper in [
        "UPDATE period_locks SET closed_through = NULL, reason = 'bypass'",
        "DELETE FROM period_locks",
        "UPDATE period_locks SET actor = 'forged'",
        "INSERT OR REPLACE INTO period_locks SELECT * FROM period_locks",
    ] {
        let ledger = Ledger::new()?;
        ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
        assert!(ledger.raw()?.execute(tamper, []).is_err(), "{tamper}");
        VerifiedLedger::read(&ledger.db)?;
    }
    for tamper in [
        "UPDATE period_locks SET closed_through = NULL, reason = 'bypass'",
        "DELETE FROM period_locks",
    ] {
        let ledger = Ledger::new()?;
        ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
        ledger.raw()?.execute_batch(
            "DROP TRIGGER protect_period_update; DROP TRIGGER protect_period_delete;",
        )?;
        ledger.raw()?.execute(tamper, [])?;
        assert!(matches!(
            VerifiedLedger::read(&ledger.db),
            Err(CliError::Database(_))
        ));
        assert!(matches!(
            periods::ensure_open(ledger.db.read(), &"acme".parse()?, "2026-02-01".parse()?),
            Err(CliError::Database(_))
        ));
    }
    // An audit-row edit also remains detectable with periods present.
    let ledger = Ledger::new()?;
    ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
    ledger.raw()?.execute_batch("DROP TRIGGER protect_audit_update; UPDATE audit_log SET actor = 'tampered' WHERE entity = 'period';")?;
    assert!(audit::verify_hash_chain(ledger.db.read()).is_err());
    Ok(())
}

#[test]
fn a_noop_retry_remains_allowed_after_close_and_reversals_use_their_own_date() -> TestResult {
    let ledger = Ledger::new()?;
    let mut args = post_args("2026-01-01");
    args.extend(["--reference", "retry-closed"]);
    let created = ledger.run("acme", &args)?;
    ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
    let before = ledger.state()?;
    args.extend(["--on-conflict", "skip"]);
    assert_eq!(ledger.run("acme", &args)?["skipped"], true);
    assert_eq!(ledger.state()?, before);
    let id = created["id"].as_i64().ok_or("transaction ID")?.to_string();
    rejected(&ledger.call("acme", &["txn", "reverse", &id, "--date", "2026-01-31"])?);
    assert_eq!(ledger.state()?, before);
    ledger.run("acme", &["txn", "reverse", &id, "--date", "2026-02-01"])?;
    ledger.run("acme", &["verify"])?;
    Ok(())
}

#[test]
fn close_certifies_posted_balances_through_the_cutoff_and_detects_changes() -> TestResult {
    let ledger = Ledger::new()?;
    // Write later and earlier dates first to distinguish as-of from insertion order.
    ledger.run("acme", &post_args("2026-02-01"))?;
    ledger.run("acme", &post_args("2026-01-31"))?;
    let mut yen = post_args("2026-01-01");
    yen[6..].copy_from_slice(&["--debit", "1000:20", "--credit", "4000:20"]);
    yen.extend(["--currency", "JPY"]);
    ledger.run("acme", &yen)?;
    let mut pending = post_args("2026-01-30");
    pending.extend(["--status", "pending"]);
    ledger.run("acme", &pending)?;
    ledger.run("other", &post_args("2026-01-31"))?;
    ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;

    let raw = ledger.raw()?;
    let (certificate, predecessor): (String, String) = raw.query_row(
        "SELECT json_extract(after, '$.close_certificate'), prev_hash
         FROM audit_log WHERE action = 'period_close'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let certificate: Value = serde_json::from_str(&certificate)?;
    assert_eq!(certificate["cutoff"], "2026-01-31");
    assert_eq!(certificate["audit_head"], predecessor);
    assert_eq!(
        certificate["balances"],
        serde_json::json!([
            {"account":"1000","currency":"JPY","minor_units":20},
            {"account":"1000","currency":"USD","minor_units":100},
            {"account":"4000","currency":"JPY","minor_units":-20},
            {"account":"4000","currency":"USD","minor_units":-100}
        ])
    );
    assert_eq!(
        certificate["trial_totals"],
        serde_json::json!([
            {"currency":"JPY","net_minor_units":0},
            {"currency":"USD","net_minor_units":0}
        ])
    );
    ledger.run("acme", &["verify"])?;

    raw.execute_batch(
        "DROP TRIGGER protect_entries_update;
         UPDATE entries SET amount = 175 WHERE transaction_id IN
            (SELECT id FROM transactions WHERE company_slug = 'acme' AND date = '2026-01-31');",
    )?;
    let failed = ledger.call("acme", &["--json", "verify"])?;
    assert_eq!(failed.status.code(), Some(4));
    let json: Value = serde_json::from_slice(&failed.stderr)?;
    let error = &json["error"];
    assert_eq!(error["code"], "DATABASE");
    let message = error["message"].as_str().ok_or("missing verify message")?;
    for value in ["acme", "2026-01-31", "1000", "USD 1.00", "USD 1.75"] {
        assert!(message.contains(value), "{message}");
    }
    Ok(())
}

#[test]
fn reclose_reports_the_change_at_the_old_cutoff_and_retains_both_certificates() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run("acme", &post_args("2026-01-30"))?;
    ledger.run("acme", &["period", "close", "--through", "2026-01-31"])?;
    ledger.run(
        "acme",
        &["period", "reopen", "--reason", "Record missing sale"],
    )?;
    ledger.run("acme", &post_args("2026-01-31"))?;
    ledger.run("acme", &post_args("2026-02-01"))?;
    ledger.run("acme", &["verify"])?;
    let close = ledger.run("acme", &["period", "close", "--through", "2026-02-28"])?;
    let diff = &close[0]["close_diff"];
    assert_eq!(diff["comparison_through"], "2026-01-31");
    assert_eq!(diff["changes"][0]["before_display"], "1.00");
    assert_eq!(diff["changes"][0]["after_display"], "2.00");
    assert_eq!(diff["changes"][0]["change_minor_units"], 100);
    assert_eq!(diff["changes"][1]["change_minor_units"], -100);
    assert_eq!(
        diff["changes"][0]["desktop_view"]["url"],
        "/transactions?company=acme&account=1000&currency=USD&to=2026-01-31"
    );
    let raw = ledger.raw()?;
    let mut statement = raw.prepare(
        "SELECT json_extract(after, '$.close_certificate.balances[0].minor_units')
         FROM audit_log WHERE action = 'period_close' ORDER BY id",
    )?;
    let snapshots = statement
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(snapshots, [100, 300]);
    ledger.run("acme", &["verify"])?;

    ledger.run(
        "acme",
        &["period", "reopen", "--reason", "Check prior figures"],
    )?;
    let table = ledger.call("acme", &["period", "close", "--through", "2026-01-31"])?;
    assert!(table.status.success());
    assert!(
        String::from_utf8_lossy(&table.stdout)
            .contains("Reopening left balances through 2026-02-28 unchanged.")
    );
    ledger.run("acme", &["verify"])?;
    Ok(())
}

#[test]
fn a_close_in_the_future_has_a_named_error_and_writes_nothing() -> TestResult {
    let ledger = Ledger::new()?;
    let state = ledger.state()?;
    let today = chrono::Local::now().date_naive();
    let future = today
        .checked_add_days(chrono::Days::new(2))
        .ok_or("future date")?
        .to_string();
    let rejected = ledger.call("acme", &["--json", "period", "close", "--through", &future])?;
    assert_eq!(rejected.status.code(), Some(3));
    let error = serde_json::from_slice::<Value>(&rejected.stderr)?["error"].clone();
    assert_eq!(error["code"], "FUTURE_PERIOD_CUTOFF");
    let message = error["message"].as_str().ok_or("missing message")?;
    assert!(message.contains(&future));
    assert!(message.contains("Choose that date or an earlier date"));
    assert!(message.contains("--allow-future"));
    assert_eq!(ledger.state()?, state);
    assert_eq!(
        ledger.run("acme", &["period", "list"])?,
        serde_json::json!([])
    );
    ledger.run(
        "acme",
        &["period", "close", "--through", &today.to_string()],
    )?;
    Ok(())
}

#[test]
fn an_allowed_future_close_locks_every_date_through_its_cutoff() -> TestResult {
    let ledger = Ledger::new()?;
    let today = chrono::Local::now().date_naive();
    let days_ahead = |days| {
        today
            .checked_add_days(chrono::Days::new(days))
            .map(|date| date.to_string())
            .ok_or("future date")
    };
    let (cutoff, after) = (days_ahead(10)?, days_ahead(11)?);
    ledger.run("acme", &post_args(&cutoff))?;
    let ahead = ["period", "close", "--through", &cutoff, "--allow-future"];
    assert_eq!(ledger.run("acme", &ahead)?[0]["closed_through"], cutoff);
    for date in [&today.to_string(), &cutoff] {
        let rejected = ledger.call("acme", &post_args(date))?;
        assert_eq!(rejected.status.code(), Some(3));
    }
    ledger.run("acme", &post_args(&after))?;
    ledger.run("acme", &["verify"])?;

    // Allowing a future date does not let an active cutoff stand still or move back.
    let repeated = ledger.call("acme", &ahead)?;
    assert_eq!(repeated.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&repeated.stderr).contains("close must advance the cutoff"));
    Ok(())
}

#[test]
fn unbalanced_books_cannot_write_a_certificate_or_a_close() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run("acme", &post_args("2026-01-15"))?;
    ledger.raw()?.execute_batch(
        "DROP TRIGGER protect_entries_update;
         UPDATE entries SET amount = 150 WHERE direction = 'debit';",
    )?;
    let before = ledger.state()?;
    let close = ledger.call("acme", &["period", "close", "--through", "2026-01-31"])?;
    assert_eq!(close.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&close.stderr).contains("The USD trial balance is 0.50."));
    assert_eq!(ledger.state()?, before);
    assert_eq!(
        ledger.run("acme", &["period", "list"])?,
        serde_json::json!([])
    );
    Ok(())
}

#[test]
fn restore_uses_the_active_certificate_from_the_restored_history() -> TestResult {
    let ledger = Ledger::new()?;
    let backup = ledger.dir.path().join("period.bk-backup");
    let backup = backup.to_str().ok_or("backup path")?;
    let close = ["period", "close", "--through", "2026-01-31"];
    let reopen = ["period", "reopen", "--reason", "Record a backdated sale"];
    ledger.run("acme", &post_args("2026-01-15"))?;
    ledger.run("acme", &close)?;
    ledger.run("acme", &["backup", "--output", backup])?;

    ledger.run("acme", &reopen)?;
    ledger.run("acme", &post_args("2026-01-20"))?;
    ledger.run("acme", &close)?;
    ledger.run("acme", &["restore", "--input", backup])?;
    ledger.run("acme", &["verify"])?;

    ledger.run("acme", &reopen)?;
    ledger.run("acme", &post_args("2026-01-25"))?;
    let reclosed = ledger.run("acme", &close)?;
    assert_eq!(
        reclosed[0]["close_diff"]["changes"][0]["change_display"],
        "1.00"
    );
    Ok(())
}
