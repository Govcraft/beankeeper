//! Persisted categorization, import integration, and audit guarantees (issue #6).

#[path = "support/raw_ledger.rs"]
mod raw_ledger;

use beankeeper_cli::db::CreateAccountParams;
use std::error::Error;
use std::path::PathBuf;
use std::process::{Command, Output};

use assert_cmd::cargo::CommandCargoExt;
use beankeeper_cli::db::{Actor, Db, accounts, audit, companies, rules};
use beankeeper_cli::identity::{Admin, Granted, Post};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

type TestResult = Result<(), Box<dyn Error>>;

struct Ledger {
    dir: TempDir,
    path: PathBuf,
}

impl Ledger {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("rules.db");
        let db = Db::open(&path, None)?;
        for company in ["acme", "other"] {
            Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
                companies::create_company(grant, &company.parse()?, &company.parse()?, None)
            })?;
            for (code, kind, tax) in [
                ("1000", beankeeper::types::AccountType::Asset, None),
                (
                    "4000",
                    beankeeper::types::AccountType::Revenue,
                    Some("sales"),
                ),
                (
                    "5000",
                    beankeeper::types::AccountType::Expense,
                    Some("dining"),
                ),
                (
                    "9000",
                    beankeeper::types::AccountType::Expense,
                    Some("fallback"),
                ),
            ] {
                Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
                    accounts::create_account(
                        grant,
                        &CreateAccountParams {
                            company_slug: &company.parse()?,
                            code,
                            name: code,
                            account_type: kind,
                            default_tax_category: tax,
                        },
                    )
                })?;
            }
        }
        Ok(Self { dir, path })
    }

    fn command(&self, company: &str) -> Result<Command, Box<dyn Error>> {
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(&self.path)
            .args(["--json", "--company", company, "--actor", "rules-test"])
            .env_remove("BEANKEEPER_PASSPHRASE_CMD")
            .env_remove("BEANKEEPER_CURRENCY")
            .env_remove("BK_AGENT_TOKEN");
        Ok(command)
    }

    fn create(
        &self,
        pattern: &str,
        account: &str,
        priority: &str,
    ) -> Result<Value, Box<dyn Error>> {
        data(
            &self
                .command("acme")?
                .args([
                    "rule",
                    "create",
                    "--contains",
                    pattern,
                    "--account",
                    account,
                    "--priority",
                    priority,
                ])
                .output()?,
        )
    }

    fn import(
        &self,
        company: &str,
        name: &str,
        content: &str,
        flags: &[&str],
    ) -> Result<Output, Box<dyn Error>> {
        let file = self.dir.path().join(name);
        std::fs::write(&file, content)?;
        Ok(self
            .command(company)?
            .args(["txn", "import", "--file"])
            .arg(file)
            .args(flags)
            .output()?)
    }

    fn count(&self, table: &str) -> Result<i64, Box<dyn Error>> {
        let db = Db::open_existing(&self.path, None)?;
        Ok(db
            .read()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })?)
    }
}

const BANK: &[&str] = &["--account", "1000", "--suspense", "9000"];

fn data(output: &Output) -> Result<Value, Box<dyn Error>> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(envelope["ok"], true);
    Ok(envelope["data"].clone())
}

#[test]
fn cli_rules_persist_are_company_scoped_and_validate_input() -> TestResult {
    let ledger = Ledger::new()?;
    let created = ledger.create("  Starbucks  ", "5000", "12")?;
    assert_eq!(created[0]["contains"], "starbucks");
    assert_eq!(created[0]["priority"], 12);
    let id = created[0]["id"].as_str().ok_or("missing ID")?;
    assert!(id.starts_with("rule_"));
    let list = data(&ledger.command("acme")?.args(["rule", "list"]).output()?)?;
    assert_eq!(list, created);
    assert_eq!(
        data(&ledger.command("other")?.args(["rule", "list"]).output()?)?,
        json!([])
    );
    let wrong_company = ledger
        .command("other")?
        .args(["rule", "delete", id, "--force"])
        .output()?;
    assert_eq!(wrong_company.status.code(), Some(5));
    for (pattern, account) in [("  ", "5000"), ("coffee", "missing")] {
        assert!(
            !ledger
                .command("acme")?
                .args([
                    "rule",
                    "create",
                    "--contains",
                    pattern,
                    "--account",
                    account
                ])
                .output()?
                .status
                .success()
        );
    }
    assert!(
        !ledger
            .command("acme")?
            .args(["rule", "delete", "invalid", "--force"])
            .output()?
            .status
            .success()
    );
    assert_eq!(ledger.count("categorization_rules")?, 1);
    let blocked = ledger
        .command("acme")?
        .args(["account", "delete", "5000", "--force"])
        .output()?;
    assert_eq!(blocked.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&blocked.stderr).contains("categorization rules"));
    data(
        &ledger
            .command("acme")?
            .args(["rule", "delete", id, "--force"])
            .output()?,
    )?;
    assert_eq!(ledger.count("categorization_rules")?, 0);
    let log = data(
        &ledger
            .command("acme")?
            .args(["audit", "log", "--company", "acme", "--entity", "rule"])
            .output()?,
    )?;
    let text = log.to_string();
    assert!(
        text.contains("rule_delete") && text.contains("rules-test") && text.contains("starbucks")
    );
    data(&ledger.command("acme")?.args(["verify"]).output()?)?;
    data(
        &ledger
            .command("acme")?
            .args(["account", "delete", "5000", "--force"])
            .output()?,
    )?;
    Ok(())
}

#[test]
fn matching_is_literal_lowercase_and_uses_priority_then_id() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.create("coffee", "4000", "-1")?;
    ledger.create("coffee", "5000", "10")?;
    ledger.create("coffee", "9000", "10")?;
    ledger.create("CAFÉ 10%_", "5000", "0")?;
    let db = Db::open_existing(&ledger.path, None)?;
    let rules = rules::list_rules(&beankeeper_cli::db::companies::Company::bind(
        db.read(),
        "acme".parse()?,
    )?)?;
    assert_eq!(i32::from(rules[0].priority()), 10);
    assert!(rules[0].id().to_string() < rules[1].id().to_string());
    assert_eq!(
        rules::matching_rule(&rules, &rules::LineFacts::description("COFFEE shop"))
            .map(rules::Rule::id),
        Some(rules[0].id())
    );
    assert!(rules::matching_rule(&rules, &rules::LineFacts::description("café 100X")).is_none());
    assert!(
        rules::matching_rule(&rules, &rules::LineFacts::description("CAFÉ 10%_ receipt")).is_some()
    );
    assert!(rules::matching_rule(&rules, &rules::LineFacts::description("unmatched")).is_none());
    assert!("".parse::<rules::DescriptionPattern>().is_err());
    assert!(
        "account_01h455vb4pex5vsknk084sn02q"
            .parse::<rules::RuleId>()
            .is_err()
    );
    Ok(())
}

#[test]
fn csv_categorizes_both_directions_preserves_fallback_and_isolates_companies() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.create("starbucks", "5000", "0")?;
    ledger.create("deposit", "4000", "0")?;
    let missing_fallback = ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount\n2026-03-15,Starbucks,-12.34\n",
        &["--account", "1000", "--suspense", "missing"],
    )?;
    assert_eq!(missing_fallback.status.code(), Some(3));
    assert_eq!(ledger.count("transactions")?, 0);
    let csv = "date,description,amount\n2026-03-15,STARBUCKS,-12.34\n2026-03-16,Deposit,20\n2026-03-17,Unmatched,-5\n";
    assert_eq!(
        data(&ledger.import("acme", "bank.csv", csv, BANK)?)?["imported"],
        3
    );
    assert_eq!(
        data(&ledger.import("other", "bank.csv", csv, BANK)?)?["imported"],
        3
    );
    let db = Db::open_existing(&ledger.path, None)?;
    let mut stmt = db.read().prepare("SELECT t.description, e.account_code, e.direction, e.amount, e.tax_category FROM entries e JOIN transactions t ON t.id = e.transaction_id WHERE t.company_slug = 'acme' AND e.account_code != '1000' ORDER BY t.id")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        rows,
        vec![
            (
                "STARBUCKS".into(),
                "5000".into(),
                "debit".into(),
                1234,
                "dining".into()
            ),
            (
                "Deposit".into(),
                "4000".into(),
                "credit".into(),
                2000,
                "sales".into()
            ),
            (
                "Unmatched".into(),
                "9000".into(),
                "debit".into(),
                500,
                "fallback".into()
            ),
        ]
    );
    let other_fallback: i64 = db.read().query_row(
        "SELECT COUNT(*) FROM entries WHERE company_slug = 'other' AND account_code = '9000'",
        [],
        |r| r.get(0),
    )?;
    assert_eq!(other_fallback, 3);
    audit::verify_hash_chain(db.read())?;
    audit::verify_creations(db.read())?;
    Ok(())
}

#[test]
fn csv_references_survive_rule_changes_and_dry_runs_do_not_mutate() -> TestResult {
    let ledger = Ledger::new()?;
    let csv = "date,description,amount\n2026-03-15,Coffee,-12.34\n";
    assert_eq!(
        data(&ledger.import("acme", "bank.csv", csv, BANK)?)?["imported"],
        1
    );
    ledger.create("Coffee", "5000", "0")?;
    let audit_count = ledger.count("audit_log")?;
    assert_eq!(
        data(&ledger.import(
            "acme",
            "bank.csv",
            csv,
            &["--account", "1000", "--suspense", "9000", "--dry-run"]
        )?)?["skipped"],
        1
    );
    assert_eq!(
        data(&ledger.import("acme", "bank.csv", csv, BANK)?)?["skipped"],
        1
    );
    let extra = format!("{csv}2026-03-16,Coffee,-1\n");
    assert_eq!(
        data(&ledger.import(
            "acme",
            "bank.csv",
            &extra,
            &["--account", "1000", "--suspense", "9000", "--dry-run"]
        )?)?["imported"],
        1
    );
    assert_eq!(ledger.count("transactions")?, 1);
    assert_eq!(ledger.count("audit_log")?, audit_count);
    let id = ledger.create("Coffee", "4000", "5")?[0]["id"]
        .as_str()
        .ok_or("missing ID")?
        .to_string();
    assert_eq!(
        data(&ledger.import("acme", "bank.csv", &extra, BANK)?)?["imported"],
        1
    );
    data(
        &ledger
            .command("acme")?
            .args(["rule", "delete", &id, "--force"])
            .output()?,
    )?;
    assert_eq!(
        data(&ledger.import("acme", "bank.csv", &extra, BANK)?)?["skipped"],
        2
    );
    Ok(())
}

#[test]
fn leading_account_tags_choose_the_contra_account_and_reject_bad_rows() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.create("deposit", "4000", "5")?;
    let header = "date,description,amount,reference\n";
    let rows = "2026-03-15,[5000] Deposit,-12.34,tagged\n2026-03-16,Deposit [5000],20,embedded\n";
    let csv = format!("{header}{rows}");
    let preview = ["--account", "1000", "--suspense", "9000", "--dry-run"];
    let dry = data(&ledger.import("acme", "bank.csv", &csv, &preview)?)?;
    assert_eq!(dry["imported"], 2);
    assert_eq!(dry["transactions"][0]["contra_account"], "5000");
    assert_eq!(dry["transactions"][1]["contra_account"], "4000");
    assert_eq!(ledger.count("transactions")?, 0);

    for (description, message) in [
        ("[8888] Deposit", "missing in this book"),
        ("[1000] Deposit", "source bank account"),
        ("[5000] [4000] Deposit", "second account tag"),
    ] {
        let invalid = format!("{csv}2026-03-17,{description},1,invalid\n");
        for flags in [BANK, &preview[..]] {
            let output = ledger.import("acme", "bank.csv", &invalid, flags)?;
            assert_eq!(output.status.code(), Some(3));
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(
                error.contains("transaction 3") && error.contains(message),
                "{error}"
            );
            assert_eq!(ledger.count("transactions")?, 0);
        }
    }

    let posted = data(&ledger.import("acme", "bank.csv", &csv, BANK)?)?;
    assert_eq!(posted["transactions"][0]["contra_account"], "5000");
    assert_eq!(posted["transactions"][1]["contra_account"], "4000");
    assert_eq!(
        data(&ledger.import("acme", "bank.csv", &csv, BANK)?)?["skipped"],
        2
    );
    Ok(())
}

#[test]
fn statement_tag_cannot_silently_change_a_matching_holds_contra_account() -> TestResult {
    let ledger = Ledger::new()?;
    data(
        &ledger
            .command("acme")?
            .args([
                "txn",
                "post",
                "--description",
                "[4000] Card payment",
                "--debit",
                "5000:10",
                "--credit",
                "1000:10",
                "--status",
                "pending",
                "--date",
                "2026-03-14",
            ])
            .output()?,
    )?;
    let csv = "date,description,amount,reference\n2026-03-15,[4000] Card payment,-10,settlement\n";
    let output = ledger.import("acme", "bank.csv", csv, BANK)?;
    assert_eq!(output.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&output.stderr).contains("uses another contra account"));
    assert_eq!(ledger.count("transactions")?, 1);
    Ok(())
}

#[test]
fn csv_rules_combine_description_regex_source_account_and_exact_amount() -> TestResult {
    let ledger = Ledger::new()?;
    let scoped = data(
        &ledger
            .command("acme")?
            .args([
                "rule",
                "create",
                "--description-regex",
                r"^stripe[ -]deposit",
                "--bank-account",
                "1000",
                "--amount-eq",
                "291.00",
                "--currency",
                "USD",
                "--account",
                "4000",
            ])
            .output()?,
    )?;
    assert_eq!(scoped[0]["bank_account"], "1000");
    assert_eq!(scoped[0]["description_regex"], "^stripe[ -]deposit");
    let source_only = data(
        &ledger
            .command("acme")?
            .args([
                "rule",
                "create",
                "--bank-account",
                "1000",
                "--account",
                "5000",
                "--priority",
                "-1",
            ])
            .output()?,
    )?;
    assert_eq!(source_only[0]["bank_account"], "1000");
    let delete = ledger
        .command("acme")?
        .args(["account", "delete", "1000", "--force"])
        .output()?;
    assert_eq!(delete.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&delete.stderr).contains("retained categorization rules"));
    let csv = "date,description,amount\n2026-03-15,STRIPE-DEPOSIT,291\n2026-03-16,Stripe Deposit,290\n2026-03-17,Stripe Charge,291\n";
    let result = data(&ledger.import("acme", "bank.csv", csv, BANK)?)?;
    let transactions = result["transactions"]
        .as_array()
        .ok_or("missing imported rows")?;
    assert_eq!(transactions[0]["entries"][1]["account_code"], "4000");
    assert_eq!(transactions[1]["entries"][1]["account_code"], "5000");
    assert_eq!(transactions[2]["entries"][1]["account_code"], "5000");
    assert_eq!(
        data(
            &ledger
                .command("acme")?
                .args([
                    "rule",
                    "match",
                    "--description",
                    "Stripe Deposit",
                    "--amount",
                    "291"
                ])
                .output()?
        )?["outcome"],
        "no_match"
    );
    let invalid = ledger
        .command("acme")?
        .args([
            "rule",
            "create",
            "--description-regex",
            "(",
            "--account",
            "4000",
        ])
        .output()?;
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("description_regex"));
    Ok(())
}

#[test]
fn self_posting_rules_fail_csv_atomically_and_do_not_rewrite_json() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.create("Coffee", "1000", "0")?;
    let csv = "date,description,amount\n2026-03-15,Valid,-1\n2026-03-16,Coffee,-12.34\n";
    let output = ledger.import("acme", "bank.csv", csv, BANK)?;
    assert_eq!(output.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&output.stderr).contains("selects bank account"));
    assert_eq!(ledger.count("transactions")?, 0);
    let json = json!([{"date":"2026-03-15", "description":"Coffee", "entries":[
        {"account_code":"5000", "direction":"debit", "amount":"12.34"},
        {"account_code":"1000", "direction":"credit", "amount":"12.34"}
    ]}])
    .to_string();
    assert_eq!(
        data(&ledger.import("acme", "journals.json", &json, &[])?)?["imported"],
        1
    );
    Ok(())
}

fn ofx() -> &'static str {
    "OFXHEADER:100\nDATA:OFXSGML\nVERSION:102\nSECURITY:NONE\nENCODING:USASCII\nCHARSET:1252\nCOMPRESSION:NONE\nOLDFILEUID:NONE\nNEWFILEUID:NONE\n\n\
    <OFX><SIGNONMSGSRSV1><SONRS><STATUS><CODE>0<SEVERITY>INFO</STATUS><DTSERVER>20260101<LANGUAGE>ENG</SONRS></SIGNONMSGSRSV1>\
    <BANKMSGSRSV1><STMTTRNRS><TRNUID>1<STATUS><CODE>0<SEVERITY>INFO</STATUS><STMTRS><CURDEF>USD\
    <BANKACCTFROM><BANKID>123<ACCTID>456<ACCTTYPE>CHECKING</BANKACCTFROM>\
    <BANKTRANLIST><DTSTART>20260101<DTEND>20260131\
    <STMTTRN><TRNTYPE>DEBIT<DTPOSTED>20260101<TRNAMT>-12.34<FITID>COFFEE<NAME>STARBUCKS<MEMO>Coffee</STMTTRN>\
    <STMTTRN><TRNTYPE>CREDIT<DTPOSTED>20260102<TRNAMT>20<FITID>PAYMENT<NAME>Customer<MEMO>Deposit</STMTTRN>\
    <STMTTRN><TRNTYPE>DEBIT<DTPOSTED>20260103<TRNAMT>-5<FITID>UNKNOWN<NAME>Unmatched</STMTTRN>\
    </BANKTRANLIST><LEDGERBAL><BALAMT>2.66<DTASOF>20260131</LEDGERBAL></STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>"
}

#[test]
fn ofx_matches_name_and_memo_applies_tax_defaults_and_preserves_references() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.create("starbucks", "5000", "0")?;
    ledger.create("deposit", "4000", "0")?;
    let count = ledger.count("audit_log")?;
    let dry = data(&ledger.import(
        "acme",
        "bank.ofx",
        ofx(),
        &["--account", "1000", "--suspense", "9000", "--dry-run"],
    )?)?;
    assert_eq!(dry["imported"], 3);
    assert_eq!(ledger.count("transactions")?, 0);
    assert_eq!(ledger.count("audit_log")?, count);
    assert_eq!(
        data(&ledger.import("acme", "bank.ofx", ofx(), BANK)?)?["imported"],
        3
    );
    ledger.create("starbucks", "4000", "10")?;
    assert_eq!(
        data(&ledger.import("acme", "bank.ofx", ofx(), BANK)?)?["skipped"],
        3
    );
    let db = Db::open_existing(&ledger.path, None)?;
    let mut stmt = db.read().prepare("SELECT e.account_code, e.direction, e.amount, e.tax_category FROM entries e JOIN transactions t ON t.id = e.transaction_id WHERE e.account_code != '1000' ORDER BY t.id")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        rows,
        vec![
            ("5000".into(), "debit".into(), 1234, "dining".into()),
            ("4000".into(), "credit".into(), 2000, "sales".into()),
            ("9000".into(), "debit".into(), 500, "fallback".into())
        ]
    );
    audit::verify_hash_chain(db.read())?;
    audit::verify_creations(db.read())?;
    Ok(())
}

#[test]
fn ofx_routes_valid_account_tags_and_rejects_invalid_tags_atomically() -> TestResult {
    let ledger = Ledger::new()?;
    let valid = ofx().replace("<NAME>STARBUCKS", "<NAME>[5000] STARBUCKS");
    let invalid = valid.replace("<NAME>Unmatched", "<NAME>[8888] Unmatched");
    let preview = ["--account", "1000", "--suspense", "9000", "--dry-run"];
    for flags in [BANK, &preview[..]] {
        let output = ledger.import("acme", "bank.ofx", &invalid, flags)?;
        assert_eq!(output.status.code(), Some(3));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("UNKNOWN") && error.contains("account tag [8888]"),
            "{error}"
        );
        assert_eq!(ledger.count("transactions")?, 0);
    }
    let dry = data(&ledger.import("acme", "bank.ofx", &valid, &preview)?)?;
    assert_eq!(dry["imported"], 3);
    assert_eq!(dry["transactions"][0]["contra_account"], "5000");
    assert_eq!(ledger.count("transactions")?, 0);
    let posted = data(&ledger.import("acme", "bank.ofx", &valid, BANK)?)?;
    assert_eq!(posted["imported"], 3);
    let db = Db::open_existing(&ledger.path, None)?;
    let tagged: i64 = db.read().query_row(
        "SELECT COUNT(*) FROM entries WHERE company_slug = 'acme' AND account_code = '5000'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(tagged, 1);
    Ok(())
}

#[test]
fn ofx_dry_run_and_posting_both_reject_self_posting_rules() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.create("starbucks", "1000", "0")?;
    for flags in [
        vec!["--account", "1000", "--suspense", "9000", "--dry-run"],
        BANK.to_vec(),
    ] {
        let result = data(&ledger.import("acme", "bank.ofx", ofx(), &flags)?)?;
        assert_eq!(result["errors"], 1);
        assert_eq!(result["imported"], 2);
        assert!(result.to_string().contains("selects bank account"));
    }
    assert_eq!(ledger.count("transactions")?, 2);
    Ok(())
}

#[test]
fn rule_mutations_roll_back_when_audit_recording_fails() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("rules.db");
    let db = Db::open(&path, None)?;
    let raw = raw_ledger::open(&path, None)?;
    Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
        companies::create_company(grant, &"acme".parse()?, &"Acme".parse()?, None)
    })?;
    Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
        accounts::create_account(
            grant,
            &CreateAccountParams {
                company_slug: &"acme".parse()?,
                code: "5000",
                name: "Dining",
                account_type: beankeeper::types::AccountType::Expense,
                default_tax_category: None,
            },
        )
    })?;
    let actor = Actor::new("rules-test".parse()?);
    raw.execute_batch("CREATE TRIGGER fail_rule_audit BEFORE INSERT ON audit_log WHEN NEW.entity = 'rule' BEGIN SELECT RAISE(ABORT, 'injected failure'); END;")?;
    Granted::<Post>::with_db(&db, &actor, |grant| {
        assert!(
            rules::create_rule(
                grant,
                &"acme".parse()?,
                (
                    "coffee".parse()?,
                    "5000".parse().map_err(beankeeper::error::BeanError::from)?,
                    None
                )
                    .into()
            )
            .is_err()
        );
        Ok(())
    })?;
    assert_eq!(
        rules::list_rules(&companies::Company::bind(db.read(), "acme".parse()?)?)?,
        Vec::<rules::Rule>::new()
    );
    raw.execute_batch("DROP TRIGGER fail_rule_audit;")?;
    let rule = Granted::<Post>::with_db(&db, &actor, |grant| {
        rules::create_rule(
            grant,
            &"acme".parse()?,
            (
                "coffee".parse()?,
                "5000".parse().map_err(beankeeper::error::BeanError::from)?,
                None,
            )
                .into(),
        )
    })?;
    raw.execute_batch("CREATE TRIGGER fail_rule_audit BEFORE INSERT ON audit_log WHEN NEW.entity = 'rule' BEGIN SELECT RAISE(ABORT, 'injected failure'); END;")?;
    Granted::<Post>::with_db(&db, &actor, |grant| {
        assert!(
            rules::amend_rule(
                grant,
                &"acme".parse()?,
                rule.id(),
                (
                    "tea".parse()?,
                    "5000".parse().map_err(beankeeper::error::BeanError::from)?,
                    None
                )
                    .into(),
            )
            .is_err()
        );
        Ok(())
    })?;
    Granted::<Post>::with_db(&db, &actor, |grant| {
        assert!(
            audit::delete_rule(
                grant,
                &"acme".parse()?,
                rule.id(),
                beankeeper_cli::confirmation::Confirmed::forced(true)?
            )
            .is_err()
        );
        Ok(())
    })?;
    assert_eq!(
        rules::list_rules(&companies::Company::bind(db.read(), "acme".parse()?)?)?,
        [rule]
    );
    audit::verify_hash_chain(db.read())?;
    Ok(())
}

#[test]
fn csv_skips_duplicates_before_evaluating_changed_rules() -> TestResult {
    let ledger = Ledger::new()?;
    let csv = "date,description,amount,reference\n2026-03-15,Coffee,-12.34,coffee-1\n";
    assert_eq!(
        data(&ledger.import("acme", "bank.csv", csv, BANK)?)?["imported"],
        1
    );
    ledger.create("coffee", "1000", "0")?;
    let overlap = format!("{csv}2026-03-16,Unmatched,-2,new-1\n");
    let result = data(&ledger.import("acme", "bank.csv", &overlap, BANK)?)?;
    assert_eq!(result["skipped"], 1);
    assert_eq!(result["imported"], 1);
    assert_eq!(ledger.count("transactions")?, 2);
    let replayed_zero = data(&ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount,reference\n2026-03-15,Coffee,0,coffee-1\n",
        BANK,
    )?)?;
    assert_eq!(replayed_zero["skipped"], 1);
    assert_eq!(ledger.count("transactions")?, 2);
    Ok(())
}

#[test]
fn rule_output_formats_escape_values_and_respect_quiet() -> TestResult {
    let ledger = Ledger::new()?;
    let created = ledger.create("Coffee, shop", "5000", "0")?;
    let id = created[0]["id"].as_str().ok_or("missing ID")?;
    for format in ["csv", "table"] {
        let run = |quiet: bool| -> Result<Output, Box<dyn Error>> {
            let mut command = Command::cargo_bin("bk")?;
            command
                .arg("--db")
                .arg(&ledger.path)
                .args(["rule", "list", "--company", "acme", "--format", format])
                .env_remove("BEANKEEPER_PASSPHRASE_CMD")
                .env_remove("BK_AGENT_TOKEN");
            if quiet {
                command.arg("--quiet");
            }
            Ok(command.output()?)
        };
        let normal = run(false)?;
        assert!(normal.status.success());
        if format == "csv" {
            let mut reader = csv::Reader::from_reader(normal.stdout.as_slice());
            assert_eq!(
                reader.headers()?.iter().collect::<Vec<_>>(),
                [
                    "id",
                    "contains",
                    "account_code",
                    "priority",
                    "conditions",
                    "actions",
                    "inactive"
                ]
            );
            let rows = reader.records().collect::<Result<Vec<_>, _>>()?;
            assert_eq!(&rows[0][1], "coffee, shop");
            assert_eq!(&rows[0][4], "contains \"coffee, shop\"");
            assert_eq!(&rows[0][5], "");
            assert_eq!(&rows[0][6], "");
        } else {
            assert!(String::from_utf8_lossy(&normal.stdout).contains("coffee, shop"));
        }
        let quiet = run(true)?;
        assert!(quiet.status.success());
        assert_eq!(quiet.stdout, b"");
    }
    let deleted = Command::cargo_bin("bk")?
        .arg("--db")
        .arg(&ledger.path)
        .args([
            "rule",
            "delete",
            id,
            "--company",
            "acme",
            "--format",
            "csv",
            "--force",
        ])
        .env_remove("BEANKEEPER_PASSPHRASE_CMD")
        .env_remove("BK_AGENT_TOKEN")
        .output()?;
    assert!(deleted.status.success());
    let mut reader = csv::Reader::from_reader(deleted.stdout.as_slice());
    assert_eq!(reader.headers()?.iter().collect::<Vec<_>>(), ["deleted"]);
    assert_eq!(&reader.records().next().ok_or("missing deletion")??[0], id);
    Ok(())
}

#[test]
fn standing_setting_revisions_roll_back_when_the_audit_insert_fails() -> TestResult {
    use beankeeper_cli::db::standing::{
        self, BookkeepingPolicy, InformPreference, SalesTaxTreatment,
    };

    let ledger = Ledger::new()?;
    let db = Db::open_existing(&ledger.path, None)?;
    let raw = raw_ledger::open(&ledger.path, None)?;
    raw.execute_batch(
        "CREATE TRIGGER fail_settings_audit BEFORE INSERT ON audit_log
         WHEN NEW.entity IN ('bookkeeping_policy', 'inform_preference')
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;",
    )?;
    let actor = Actor::new("rules-test".parse()?);
    let company = "acme".parse()?;
    assert!(
        Granted::<Post>::with_db(&db, &actor, |grant| {
            audit::set_bookkeeping_policy(
                grant,
                &company,
                BookkeepingPolicy::SalesTax(SalesTaxTreatment::TrackLiability),
            )
        })
        .is_err()
    );
    assert!(
        Granted::<Post>::with_db(&db, &actor, |grant| {
            audit::set_inform_preference(grant, &company, InformPreference::WeeklyDigest)
        })
        .is_err()
    );
    assert_eq!(ledger.count("standing_settings")?, 0);
    let scope = companies::Company::bind(db.read(), company)?;
    assert_eq!(
        standing::bookkeeping_policies(&scope)?,
        standing::BookkeepingPolicies::default()
    );
    assert_eq!(
        standing::inform_preference(&scope)?,
        InformPreference::default()
    );
    audit::verify_hash_chain(db.read())?;
    Ok(())
}

impl Ledger {
    fn run(&self, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        data(&self.command("acme")?.args(args).output()?)
    }

    fn rule_id(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let created = self.run(&[&["rule", "create"][..], args].concat())?;
        Ok(created[0]["id"]
            .as_str()
            .ok_or("missing rule ID")?
            .to_owned())
    }

    fn contra(&self, description: &str) -> Result<String, Box<dyn Error>> {
        let db = Db::open_existing(&self.path, None)?;
        Ok(db.read().query_row(
            "SELECT e.account_code FROM entries e JOIN transactions t
               ON t.company_slug = e.company_slug AND t.id = e.transaction_id
             WHERE t.company_slug = 'acme' AND t.description = ?1 AND e.account_code != '1000'
             ORDER BY t.id, e.id LIMIT 1",
            [description],
            |row| row.get(0),
        )?)
    }
}

#[test]
fn direction_and_amount_conditions_route_lines_and_imports_report_the_rule() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run(&["account", "create", "6000", "Large", "--type", "expense"])?;
    let charge = ledger.rule_id(&[
        "--contains",
        "acme store",
        "--direction",
        "outflow",
        "--account",
        "5000",
    ])?;
    let refund = ledger.rule_id(&[
        "--contains",
        "acme store",
        "--direction",
        "inflow",
        "--account",
        "4000",
    ])?;
    let large = ledger.rule_id(&[
        "--direction",
        "outflow",
        "--amount-gt",
        "100",
        "--account",
        "6000",
        "--priority",
        "5",
    ])?;
    let csv = "date,description,amount\n2026-03-15,ACME STORE,-12.00\n2026-03-16,Acme Store refund,8.00\n2026-03-17,Acme Store bulk,-150.00\n2026-03-18,Unmatched,-5\n";
    let imported = data(&ledger.import("acme", "bank.csv", csv, BANK)?)?;
    assert_eq!(imported["imported"], 4);
    let rules: Vec<_> = imported["transactions"]
        .as_array()
        .ok_or("missing transactions")?
        .iter()
        .map(|line| line.get("rule").cloned())
        .collect();
    assert_eq!(
        rules,
        vec![
            Some(json!(charge)),
            Some(json!(refund)),
            Some(json!(large)),
            None
        ]
    );
    assert_eq!(ledger.contra("ACME STORE")?, "5000");
    assert_eq!(ledger.contra("Acme Store refund")?, "4000");
    assert_eq!(ledger.contra("Acme Store bulk")?, "6000");
    assert_eq!(ledger.contra("Unmatched")?, "9000");

    let probe = ledger.run(&[
        "rule",
        "match",
        "--description",
        "ACME STORE",
        "--direction",
        "inflow",
        "--amount",
        "3",
    ])?;
    assert_eq!(probe["rule"]["id"], json!(refund));
    let bare = ledger.run(&["rule", "match", "--description", "ACME STORE"])?;
    assert_eq!(bare, json!({"outcome":"no_match"}));
    let db = Db::open_existing(&ledger.path, None)?;
    audit::verify_hash_chain(db.read())?;
    Ok(())
}

#[test]
fn rule_actions_apply_at_import_and_to_posted_lines_with_retries() -> TestResult {
    let ledger = Ledger::new()?;
    let party = ledger.run(&[
        "counterparty",
        "create",
        "--name",
        "Clearwater",
        "--role",
        "customer",
        "--payment-terms",
        "30",
    ])?["party"]["id"]
        .as_str()
        .ok_or("missing party")?
        .to_owned();
    let terms = json!({"code":"oak","name":"Oak","customer":party,"currency":"USD"});
    let project =
        ledger.run(&["project", "create", "--terms", &terms.to_string()])?["project"]["id"]
            .as_str()
            .ok_or("missing project")?
            .to_owned();
    let csv = "date,description,amount\n2026-03-15,Clearwater invoice 1,250\n2026-03-16,CLEARWATER invoice 2,100\n2026-03-17,Coffee,-4\n";
    assert_eq!(
        data(&ledger.import("acme", "bank.csv", csv, BANK)?)?["imported"],
        3
    );
    let rule = ledger.rule_id(&[
        "--counterparty",
        &party,
        "--direction",
        "inflow",
        "--account",
        "4000",
        "--set-counterparty",
        &party,
        "--set-project",
        &project,
    ])?;
    let transactions = ledger.count("transactions")?;

    let preview = ledger.run(&["rule", "apply", "--account", "9000", "--dry-run"])?;
    assert_eq!(preview["matched"], 2);
    assert_eq!(preview["lines"][0]["rule"], json!(rule));
    assert_eq!(ledger.count("transactions")?, transactions);

    let applied = ledger.run(&[
        "rule",
        "apply",
        "--account",
        "9000",
        "--from",
        "2026-03-01",
        "--to",
        "2026-03-31",
        "--posting-reference",
        "RULES-Q1",
    ])?;
    assert_eq!(applied["changed"], 2);
    assert!(applied["lines"][1]["counterparty_receipt_id"].is_number());
    assert!(applied["lines"][1]["project_receipt_id"].is_number());
    assert_eq!(ledger.count("transaction_counterparties")?, 2);
    let report = || {
        ledger.run(&[
            "project",
            "report",
            "--month",
            "2026-03",
            "--currency",
            "USD",
        ])
    };
    assert_eq!(report()?["projects"][0]["revenue_minor"], 35_000);
    let replay = ledger.run(&[
        "rule",
        "apply",
        "--account",
        "9000",
        "--from",
        "2026-03-01",
        "--to",
        "2026-03-31",
        "--posting-reference",
        "RULES-Q1",
        "--on-conflict",
        "skip",
    ])?;
    assert_eq!(replay["receipt_id"], applied["receipt_id"]);

    // New imports carry the rule's counterparty and project too.
    let later = data(&ledger.import(
        "acme",
        "later.csv",
        "date,description,amount\n2026-03-20,Clearwater retainer,50\n",
        BANK,
    )?)?;
    assert_eq!(later["transactions"][0]["rule"], json!(rule));
    assert_eq!(ledger.contra("Clearwater retainer")?, "4000");
    assert_eq!(ledger.count("transaction_counterparties")?, 3);
    assert_eq!(report()?["projects"][0]["revenue_minor"], 40_000);
    let db = Db::open_existing(&ledger.path, None)?;
    audit::verify_hash_chain(db.read())?;
    Ok(())
}

#[test]
fn rule_apply_leaves_out_a_rule_whose_account_is_already_on_the_transaction() -> TestResult {
    let ledger = Ledger::new()?;
    let csv = "date,description,amount\n2026-03-15,Coffee,-4\n";
    data(&ledger.import("acme", "bank.csv", csv, BANK)?)?;
    ledger.rule_id(&["--contains", "coffee", "--account", "1000"])?;
    let transactions = ledger.count("transactions")?;
    let applied = ledger.run(&["rule", "apply", "--account", "9000"])?;
    assert_eq!(applied["matched"], 0, "{applied}");
    assert_eq!(applied["blocked"]["count"], 1, "{applied}");
    let blocked = &applied["blocked"]["lines"][0];
    assert_eq!(blocked["code"], "VALIDATION");
    assert_eq!(blocked["date"], "2026-03-15");
    assert!(blocked["transaction_id"].is_number());
    assert!(blocked["entry_id"].is_number());
    assert!(
        blocked["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("already on this transaction")),
        "{blocked}"
    );
    assert_eq!(ledger.count("transactions")?, transactions);
    Ok(())
}

impl Ledger {
    fn party(&self, name: &str) -> Result<String, Box<dyn Error>> {
        Ok(self.run(&[
            "counterparty",
            "create",
            "--name",
            name,
            "--role",
            "customer",
        ])?["party"]["id"]
            .as_str()
            .ok_or("missing party")?
            .to_owned())
    }

    fn project(&self, code: &str, party: &str, currency: &str) -> Result<String, Box<dyn Error>> {
        let terms = json!({"code":code,"name":code,"customer":party,"currency":currency});
        Ok(
            self.run(&["project", "create", "--terms", &terms.to_string()])?["project"]["id"]
                .as_str()
                .ok_or("missing project")?
                .to_owned(),
        )
    }

    /// The transaction and entry IDs of a description's line on an account.
    fn entry(&self, description: &str, account: &str) -> Result<(i64, i64), Box<dyn Error>> {
        let db = Db::open_existing(&self.path, None)?;
        Ok(db.read().query_row(
            "SELECT e.transaction_id, e.id FROM entries e JOIN transactions t
               ON t.company_slug = e.company_slug AND t.id = e.transaction_id
             WHERE t.company_slug = 'acme' AND t.description = ?1 AND e.account_code = ?2
             ORDER BY t.id LIMIT 1",
            [description, account],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    fn failure(&self, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let output = self.command("acme")?.args(args).output()?;
        assert_eq!(
            output.status.code(),
            Some(3),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        Ok(serde_json::from_slice::<Value>(&output.stderr)?["error"].clone())
    }
}

fn texts(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

#[test]
fn rule_apply_refuses_the_bank_side_and_reads_direction_from_it() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run(&["account", "create", "4900", "Refunds", "--type", "revenue"])?;
    let csv = "date,description,amount\n2026-03-15,AMAZON order,-30\n2026-03-16,AMAZON refund,12\n";
    data(&ledger.import("acme", "bank.csv", csv, BANK)?)?;
    let refund = ledger.rule_id(&[
        "--contains",
        "amazon",
        "--direction",
        "inflow",
        "--account",
        "4900",
    ])?;
    let transactions = ledger.count("transactions")?;

    // The bank side of a transaction is never a rule's to move.
    let refused = ledger.failure(&["rule", "apply", "--account", "1000"])?;
    assert_eq!(refused["code"], "RULE_STATEMENT_ACCOUNT", "{refused}");
    assert_eq!(
        refused["details"],
        json!({"account":"1000","account_type":"asset"})
    );
    let message = texts(&refused["message"]);
    assert!(
        message.contains("Rules are not applied to asset or liability accounts"),
        "{refused}"
    );
    assert!(message.contains("txn_bulk_recategorize"), "{refused}");
    assert!(!message.contains("suspense account your imports use"));
    assert_eq!(ledger.count("transactions")?, transactions);

    // A card (liability) account is refused the same way.
    ledger.run(&["account", "create", "2100", "Card", "--type", "liability"])?;
    let card = ledger.failure(&["rule", "apply", "--account", "2100"])?;
    assert_eq!(card["code"], "RULE_STATEMENT_ACCOUNT", "{card}");
    assert_eq!(
        card["details"],
        json!({"account":"2100","account_type":"liability"})
    );
    assert_eq!(ledger.count("transactions")?, transactions);

    // On suspense, the inflow rule moves the refund and leaves the order alone.
    let preview = ledger.run(&["rule", "apply", "--account", "9000", "--dry-run"])?;
    assert_eq!(preview["matched"], 1, "{preview}");
    assert_eq!(preview["not_matched"], 1, "{preview}");
    assert_eq!(preview["lines"][0]["rule"], json!(refund));
    let (refund_txn, _) = ledger.entry("AMAZON refund", "9000")?;
    assert_eq!(preview["lines"][0]["transaction_id"], refund_txn);
    let applied = ledger.run(&["rule", "apply", "--account", "9000"])?;
    assert_eq!(applied["changed"], 1);
    assert_eq!(applied["moves"], 1);
    let again = ledger.run(&["rule", "apply", "--account", "9000", "--dry-run"])?;
    assert_eq!(again["matched"], 0);
    assert_eq!(again["not_matched"], 1);

    // Dr Bank 985, Dr Suspense 15, Cr Suspense 1000: only the credit line is
    // the bank line's counterpart, so only it is an inflow.
    ledger.run(&[
        "txn",
        "post",
        "-d",
        "AMAZON refund less fee",
        "--date",
        "2026-03-20",
        "--debit",
        "1000:985",
        "--debit",
        "9000:15",
        "--credit",
        "9000:1000",
    ])?;
    let fee = ledger.run(&["rule", "apply", "--account", "9000", "--dry-run"])?;
    assert_eq!(fee["matched"], 1, "{fee}");
    assert_eq!(fee["not_matched"], 2, "{fee}");
    assert_eq!(fee["lines"][0]["direction"], "credit", "{fee}");
    Ok(())
}

#[test]
fn rule_apply_reports_reconciled_and_closed_period_lines_and_changes_the_rest() -> TestResult {
    let ledger = Ledger::new()?;
    let csv = "date,description,amount\n2026-02-10,Coffee A,-4\n2026-03-15,Coffee B,-4\n2026-03-16,Coffee C,-4\n";
    data(&ledger.import("acme", "bank.csv", csv, BANK)?)?;
    ledger.rule_id(&["--contains", "coffee", "--account", "5000"])?;
    let (closed, _) = ledger.entry("Coffee A", "9000")?;
    let (reconciled, bank_entry) = ledger.entry("Coffee C", "1000")?;
    ledger.run(&[
        "txn",
        "clear",
        &reconciled.to_string(),
        "--entry",
        &bank_entry.to_string(),
        "--status",
        "reconciled",
        "--date",
        "2026-03-20",
    ])?;
    ledger.run(&["period", "close", "--through", "2026-02-28"])?;

    let preview = ledger.run(&["rule", "apply", "--account", "9000", "--dry-run"])?;
    assert_eq!(preview["matched"], 1, "{preview}");
    assert_eq!(preview["blocked"]["count"], 2, "{preview}");
    let mut blocked: Vec<_> = preview["blocked"]["lines"]
        .as_array()
        .ok_or("missing blocked lines")?
        .iter()
        .map(|line| {
            assert!(line["entry_id"].is_number(), "{line}");
            assert!(!texts(&line["reason"]).is_empty(), "{line}");
            assert!(line["code"].is_string(), "{line}");
            (line["transaction_id"].clone(), line["date"].clone())
        })
        .collect();
    blocked.sort_by_key(|(id, _)| id.as_i64());
    assert_eq!(
        blocked,
        vec![
            (json!(closed), json!("2026-02-10")),
            (json!(reconciled), json!("2026-03-16"))
        ]
    );
    let token = texts(&preview["selection_token"]);
    assert!(token.starts_with("1-"), "{preview}");

    let applied = ledger.run(&[
        "rule",
        "apply",
        "--account",
        "9000",
        "--selection-token",
        &token,
    ])?;
    assert_eq!(applied["changed"], 1, "{applied}");
    assert_eq!(applied["blocked"]["count"], 2);
    let db = Db::open_existing(&ledger.path, None)?;
    audit::verify_hash_chain(db.read())?;
    Ok(())
}

#[test]
fn rule_apply_selection_tokens_cover_the_rule_version_and_destination() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run(&["account", "create", "6000", "Meals", "--type", "expense"])?;
    data(&ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount\n2026-03-15,Coffee,-4\n",
        BANK,
    )?)?;
    let rule = ledger.rule_id(&["--contains", "coffee", "--account", "5000"])?;
    let preview = ledger.run(&["rule", "apply", "--account", "9000", "--dry-run"])?;
    let token = texts(&preview["selection_token"]);
    ledger.run(&[
        "rule",
        "amend",
        &rule,
        "--contains",
        "coffee",
        "--account",
        "6000",
    ])?;
    let transactions = ledger.count("transactions")?;
    let changed = ledger.failure(&[
        "rule",
        "apply",
        "--account",
        "9000",
        "--selection-token",
        &token,
    ])?;
    assert_eq!(changed["code"], "SELECTION_CHANGED", "{changed}");
    assert_eq!(ledger.count("transactions")?, transactions);
    Ok(())
}

#[test]
fn rule_apply_adds_missing_actions_to_lines_already_on_the_rule_account() -> TestResult {
    let ledger = Ledger::new()?;
    let party = ledger.party("Clearwater")?;
    let rule = ledger.rule_id(&["--contains", "clearwater", "--account", "4000"])?;
    data(&ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount\n2026-03-15,Clearwater invoice,250\n",
        BANK,
    )?)?;
    assert_eq!(ledger.contra("Clearwater invoice")?, "4000");
    let amended = ledger.run(&[
        "rule",
        "amend",
        &rule,
        "--contains",
        "clearwater",
        "--account",
        "4000",
        "--set-counterparty",
        &party,
    ])?;
    let current = amended[0]["id"].clone();
    let transactions = ledger.count("transactions")?;

    let preview = ledger.run(&["rule", "apply", "--account", "4000", "--dry-run"])?;
    assert_eq!(preview["actions_only"], 1, "{preview}");
    assert_eq!(preview["moves"], 0);
    assert_eq!(preview["lines"][0]["change"], "actions_only");
    assert_eq!(preview["lines"][0]["rule"], current);
    assert_eq!(
        preview["lines"][0]["effect"]["link"],
        json!(party),
        "{preview}"
    );
    let applied = ledger.run(&["rule", "apply", "--account", "4000"])?;
    assert_eq!(applied["actions_only"], 1, "{applied}");
    assert!(applied["lines"][0]["counterparty_receipt_id"].is_number());
    assert_eq!(applied["lines"][0]["set_counterparty"], json!(party));
    // With no move there is no batch receipt, and the result says why.
    assert!(applied.get("receipt_id").is_none(), "{applied}");
    assert_eq!(applied["no_batch_receipt"], "actions_only", "{applied}");
    assert!(
        texts(&applied["summary"]).contains("There is no batch receipt because no line was moved"),
        "{applied}"
    );
    assert!(preview.get("no_batch_receipt").is_none(), "{preview}");
    // Nothing moved, but the link was made.
    assert_eq!(ledger.count("transactions")?, transactions);
    assert_eq!(ledger.count("transaction_counterparties")?, 1);
    let again = ledger.run(&["rule", "apply", "--account", "4000", "--dry-run"])?;
    assert_eq!(again["matched"], 0, "{again}");
    assert_eq!(again["unchanged"], 1, "{again}");
    Ok(())
}

#[test]
fn rules_inactive_from_an_archived_target_are_reported_everywhere() -> TestResult {
    let ledger = Ledger::new()?;
    let party = ledger.party("Harbor")?;
    let rule = ledger.rule_id(&[
        "--contains",
        "harbor",
        "--account",
        "4000",
        "--set-counterparty",
        &party,
    ])?;
    ledger.run(&["counterparty", "archive", &party])?;

    let listed = ledger.run(&["rule", "list"])?;
    let row = listed
        .as_array()
        .ok_or("missing rules")?
        .iter()
        .find(|row| row["id"] == json!(rule))
        .cloned()
        .ok_or("missing rule")?;
    assert_eq!(
        row["inactive"],
        json!([{"target":"set_counterparty","id":party}])
    );

    let imported = data(&ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount\n2026-03-15,Harbor deposit,40\n",
        BANK,
    )?)?;
    assert!(imported["transactions"][0].get("rule").is_none());
    assert_eq!(ledger.contra("Harbor deposit")?, "9000");
    let notice = &imported["inactive_rules"][0];
    assert_eq!(notice["rule_id"], json!(rule), "{imported}");
    assert_eq!(notice["lines"], 1);
    assert_eq!(notice["account_code"], "4000");
    assert_eq!(
        notice["reasons"],
        json!([{"target":"set_counterparty","id":party}])
    );
    assert!(texts(&notice["message"]).contains("archived"), "{notice}");

    let preview = ledger.run(&["rule", "apply", "--account", "9000", "--dry-run"])?;
    assert_eq!(
        preview["inactive_rules"][0]["rule_id"],
        json!(rule),
        "{preview}"
    );
    assert_eq!(preview["matched"], 0);
    let refused = ledger.failure(&["rule", "apply", "--account", "9000", "--rule", &rule])?;
    assert_eq!(refused["code"], "VALIDATION", "{refused}");
    assert!(texts(&refused["message"]).contains("archived"), "{refused}");
    Ok(())
}

#[test]
fn set_project_skips_lines_in_another_currency_and_still_categorizes() -> TestResult {
    let ledger = Ledger::new()?;
    let party = ledger.party("Clearwater")?;
    let project = ledger.project("oak", &party, "MXN")?;
    data(&ledger.import(
        "acme",
        "early.csv",
        "date,description,amount\n2026-03-10,Clearwater early,100\n",
        BANK,
    )?)?;
    let rule = ledger.rule_id(&[
        "--contains",
        "clearwater",
        "--account",
        "4000",
        "--set-counterparty",
        &party,
        "--set-project",
        &project,
    ])?;

    let imported = data(&ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount\n2026-03-15,Clearwater invoice,250\n",
        BANK,
    )?)?;
    let line = &imported["transactions"][0];
    assert_eq!(line["rule"], json!(rule), "{imported}");
    assert_eq!(line["set_counterparty"], json!(party));
    assert!(line.get("set_project").is_none(), "{line}");
    assert_eq!(
        line["skipped_actions"][0]["action"], "set_project",
        "{line}"
    );
    assert_eq!(line["skipped_actions"][0]["reason"], "currency");
    assert_eq!(ledger.contra("Clearwater invoice")?, "4000");

    let applied = ledger.run(&["rule", "apply", "--account", "9000"])?;
    assert_eq!(applied["changed"], 1, "{applied}");
    assert_eq!(
        applied["lines"][0]["skipped_actions"][0]["reason"],
        "currency"
    );
    assert!(applied["lines"][0]["counterparty_receipt_id"].is_number());
    assert_eq!(ledger.count("transaction_counterparties")?, 2);
    assert_eq!(ledger.count("project_splits")?, 0);
    Ok(())
}

#[test]
fn amount_conditions_ignore_lines_in_another_currency_at_import() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.rule_id(&[
        "--direction",
        "outflow",
        "--amount-gt",
        "100",
        "--currency",
        "USD",
        "--account",
        "5000",
    ])?;
    let csv = "date,description,amount\n2026-03-15,Big purchase,-150\n";
    let pesos = data(&ledger.import(
        "acme",
        "pesos.csv",
        csv,
        &[
            "--account",
            "1000",
            "--suspense",
            "9000",
            "--currency",
            "MXN",
        ],
    )?)?;
    assert!(pesos["transactions"][0].get("rule").is_none(), "{pesos}");
    let dollars = data(&ledger.import(
        "acme",
        "dollars.csv",
        "date,description,amount\n2026-03-16,Big purchase USD,-150\n",
        BANK,
    )?)?;
    assert!(dollars["transactions"][0]["rule"].is_string(), "{dollars}");
    assert_eq!(ledger.contra("Big purchase")?, "9000");
    assert_eq!(ledger.contra("Big purchase USD")?, "5000");
    Ok(())
}

#[test]
fn rule_apply_retries_return_the_original_rule_effects() -> TestResult {
    let ledger = Ledger::new()?;
    let party = ledger.party("Clearwater")?;
    let project = ledger.project("oak", &party, "USD")?;
    let csv = "date,description,amount\n2026-03-15,Clearwater invoice 1,250\n2026-03-16,Clearwater invoice 2,100\n";
    data(&ledger.import("acme", "bank.csv", csv, BANK)?)?;
    let rule = ledger.rule_id(&[
        "--contains",
        "clearwater",
        "--account",
        "4000",
        "--set-counterparty",
        &party,
        "--set-project",
        &project,
    ])?;
    let request = [
        "rule",
        "apply",
        "--account",
        "9000",
        "--posting-reference",
        "RULES-UNDO",
        "--on-conflict",
        "skip",
    ];
    let applied = ledger.run(&request)?;
    assert_eq!(applied["changed"], 2);
    let replay = ledger.run(&request)?;
    assert_eq!(replay["skipped"], true);
    assert_eq!(replay["receipt_id"], applied["receipt_id"]);
    for (original, retried) in applied["lines"]
        .as_array()
        .ok_or("missing lines")?
        .iter()
        .zip(replay["lines"].as_array().ok_or("missing replay lines")?)
    {
        for field in [
            "transaction_id",
            "posting_id",
            "receipt_id",
            "rule",
            "set_counterparty",
            "set_project",
            "counterparty_receipt_id",
            "project_receipt_id",
        ] {
            assert_eq!(retried[field], original[field], "{field}: {replay}");
        }
        assert_eq!(original["rule"], json!(rule));
    }

    Ok(())
}

#[test]
fn usd_and_mxn_books_categorize_and_apply_rules_end_to_end() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.run(&["account", "create", "1100", "Pesos", "--type", "asset"])?;
    ledger.run(&["account", "create", "6000", "Hardware", "--type", "expense"])?;
    let party = ledger.party("Casa")?;
    let project = ledger.project("casa", &party, "USD")?;
    let casa = ledger.rule_id(&[
        "--contains",
        "casa",
        "--account",
        "5000",
        "--set-counterparty",
        &party,
        "--set-project",
        &project,
    ])?;
    let large = ledger.rule_id(&[
        "--direction",
        "outflow",
        "--amount-gt",
        "1000",
        "--currency",
        "MXN",
        "--account",
        "6000",
        "--priority",
        "5",
    ])?;
    let dollars = data(&ledger.import(
        "acme",
        "usd.csv",
        "date,description,amount\n2026-03-05,Casa supplies,-40\n2026-03-06,Ferreteria,-1500\n",
        BANK,
    )?)?;
    assert_eq!(dollars["transactions"][0]["rule"], json!(casa));
    assert!(
        dollars["transactions"][0]["project_receipt_id"].is_number(),
        "{dollars}"
    );
    assert!(
        dollars["transactions"][1].get("rule").is_none(),
        "{dollars}"
    );
    let pesos = data(&ledger.import(
        "acme",
        "mxn.csv",
        "date,description,amount\n2026-03-07,Casa supplies MX,-800\n2026-03-08,Ferreteria grande,-1500\n2026-03-09,Ferreteria chica,-500\n",
        &["--account", "1100", "--suspense", "9000", "--currency", "MXN"],
    )?)?;
    let lines = &pesos["transactions"];
    assert_eq!(lines[0]["rule"], json!(casa), "{pesos}");
    assert_eq!(lines[0]["set_counterparty"], json!(party));
    assert_eq!(lines[0]["skipped_actions"][0]["reason"], "currency");
    assert_eq!(lines[1]["rule"], json!(large));
    assert!(lines[2].get("rule").is_none());

    // A later rule picks up the leftovers in both currencies under one receipt.
    ledger.rule_id(&["--contains", "ferreteria", "--account", "5000"])?;
    let applied = ledger.run(&["rule", "apply", "--account", "9000"])?;
    assert_eq!(applied["changed"], 2, "{applied}");
    let mut currencies: Vec<_> = applied["totals"]
        .as_array()
        .ok_or("missing totals")?
        .iter()
        .map(|total| texts(&total["currency"]))
        .collect();
    currencies.sort();
    assert_eq!(currencies, ["MXN", "USD"]);
    let report = ledger.run(&[
        "project",
        "report",
        "--month",
        "2026-03",
        "--currency",
        "USD",
    ])?;
    assert_eq!(report["projects"][0]["expense_minor"], 4000, "{report}");
    assert_eq!(ledger.count("transaction_counterparties")?, 2);
    let db = Db::open_existing(&ledger.path, None)?;
    audit::verify_hash_chain(db.read())?;
    Ok(())
}

impl Ledger {
    /// Run a command with human output and return its stdout and stderr.
    fn human(&self, args: &[&str]) -> Result<(String, String), Box<dyn Error>> {
        let output = Command::cargo_bin("bk")?
            .arg("--db")
            .arg(&self.path)
            .args(["--company", "acme", "--actor", "rules-test"])
            .args(args)
            .env_remove("BEANKEEPER_PASSPHRASE_CMD")
            .env_remove("BEANKEEPER_CURRENCY")
            .env_remove("BK_AGENT_TOKEN")
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok((
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ))
    }
}

#[test]
fn a_mixed_rule_batch_takes_its_receipt_from_the_moved_line() -> TestResult {
    let ledger = Ledger::new()?;
    let party = ledger.party("Clearwater")?;
    let invoices = ledger.rule_id(&["--contains", "clearwater", "--account", "4000"])?;
    let coffee = ledger.rule_id(&["--contains", "coffee", "--account", "4000"])?;
    // Both rows land on 4000; the actions-only row comes first.
    data(&ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount\n2026-03-10,Clearwater invoice,250\n2026-03-12,Coffee beans,-4\n",
        BANK,
    )?)?;
    ledger.run(&[
        "rule",
        "amend",
        &invoices,
        "--contains",
        "clearwater",
        "--account",
        "4000",
        "--set-counterparty",
        &party,
    ])?;
    ledger.run(&[
        "rule",
        "amend",
        &coffee,
        "--contains",
        "coffee",
        "--account",
        "5000",
    ])?;

    let applied = ledger.run(&["rule", "apply", "--account", "4000"])?;
    assert_eq!(applied["moves"], 1, "{applied}");
    assert_eq!(applied["actions_only"], 1, "{applied}");
    let lines = applied["lines"].as_array().ok_or("missing lines")?;
    assert_eq!(lines[0]["change"], "actions_only", "{applied}");
    assert!(lines[0].get("receipt_id").is_none(), "{applied}");
    assert_eq!(lines[1]["change"], "move", "{applied}");
    assert!(lines[1]["receipt_id"].is_number(), "{applied}");
    assert_eq!(applied["receipt_id"], lines[1]["receipt_id"], "{applied}");
    assert!(applied.get("no_batch_receipt").is_none(), "{applied}");
    let summary = texts(&applied["summary"]);
    assert!(
        summary.contains("That undo reverses the moves and nets out their project attributions"),
        "{summary}"
    );
    assert!(
        summary.contains("on lines given actions only are not part of the batch"),
        "{summary}"
    );
    assert_eq!(ledger.count("transaction_counterparties")?, 1);
    Ok(())
}

#[test]
fn counterparty_names_fall_back_without_case_or_accents_and_warn_when_they_cannot() -> TestResult {
    let ledger = Ledger::new()?;
    let cafe = ledger.party("Café Ñandú")?;
    let carrier = ledger.party("AT&T")?;
    let created = ledger.run(&[
        "rule",
        "create",
        "--counterparty",
        &cafe,
        "--account",
        "5000",
    ])?;
    assert!(created[0].get("warnings").is_none(), "{created}");
    let short = ledger.run(&[
        "rule",
        "create",
        "--counterparty",
        &carrier,
        "--account",
        "4000",
    ])?;
    let warning = texts(&short[0]["warnings"][0]);
    assert!(warning.contains("never matches it by name"), "{short}");
    assert!(warning.contains("AT&T"), "{short}");
    let rule = short[0]["id"].as_str().ok_or("missing rule")?.to_owned();
    let amended = ledger.run(&[
        "rule",
        "amend",
        &rule,
        "--counterparty",
        &carrier,
        "--account",
        "4000",
        "--priority",
        "5",
    ])?;
    assert!(texts(&amended[0]["warnings"][0]).contains("never matches it by name"));
    // Human output prints the warning on stderr.
    let (_, stderr) = ledger.human(&[
        "rule",
        "create",
        "--counterparty",
        &carrier,
        "--account",
        "4000",
    ])?;
    assert!(stderr.contains("warning: counterparty name"), "{stderr}");

    let imported = data(&ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount\n2026-03-10,CAFE NANDU MERIDA,-12\n2026-03-11,LOOK AT T-SHIRTS,-30\n",
        BANK,
    )?)?;
    assert_eq!(imported["imported"], 2);
    assert_eq!(ledger.contra("CAFE NANDU MERIDA")?, "5000");
    assert_eq!(ledger.contra("LOOK AT T-SHIRTS")?, "9000");
    Ok(())
}

#[test]
fn dry_runs_with_action_rules_leave_no_link_or_attribution() -> TestResult {
    let ledger = Ledger::new()?;
    let party = ledger.party("Customer")?;
    let project = ledger.project("oak", &party, "USD")?;
    ledger.rule_id(&[
        "--contains",
        "deposit",
        "--account",
        "4000",
        "--set-counterparty",
        &party,
        "--set-project",
        &project,
    ])?;
    let counts = || -> Result<[i64; 4], Box<dyn Error>> {
        Ok([
            ledger.count("transactions")?,
            ledger.count("transaction_counterparties")?,
            ledger.count("project_splits")?,
            ledger.count("audit_log")?,
        ])
    };
    let before = counts()?;
    let dry = ["--account", "1000", "--suspense", "9000", "--dry-run"];
    let csv = data(&ledger.import(
        "acme",
        "bank.csv",
        "date,description,amount\n2026-03-10,Client deposit,20\n",
        &dry,
    )?)?;
    let ofx = data(&ledger.import("acme", "bank.ofx", ofx(), &dry)?)?;
    for (format, line) in [
        ("csv", &csv["transactions"][0]),
        ("ofx", &ofx["transactions"][1]),
    ] {
        assert_eq!(line["set_counterparty"], json!(party), "{format}: {line}");
        assert_eq!(line["set_project"], json!(project), "{format}: {line}");
        assert!(
            line.get("counterparty_receipt_id").is_none(),
            "{format}: {line}"
        );
        assert!(line.get("project_receipt_id").is_none(), "{format}: {line}");
    }
    assert_eq!(counts()?, before);
    Ok(())
}

#[test]
fn human_output_shows_rule_effects_notices_and_every_condition() -> TestResult {
    let ledger = Ledger::new()?;
    let party = ledger.party("Harbor")?;
    let project = ledger.project("mxn", &party, "MXN")?;
    let inflow = ledger.rule_id(&["--direction", "inflow", "--account", "4000"])?;
    ledger.rule_id(&[
        "--contains",
        "harbor",
        "--direction",
        "outflow",
        "--account",
        "5000",
        "--set-project",
        &project,
        "--priority",
        "5",
    ])?;
    let archived = ledger.party("Archived")?;
    ledger.rule_id(&[
        "--contains",
        "archived",
        "--account",
        "4000",
        "--set-counterparty",
        &archived,
        "--priority",
        "9",
    ])?;
    ledger.run(&["counterparty", "archive", &archived])?;

    let (listed, _) = ledger.human(&["rule", "list", "--format", "csv"])?;
    let mut reader = csv::Reader::from_reader(listed.as_bytes());
    let rows = reader.records().collect::<Result<Vec<_>, _>>()?;
    let direction_only = rows
        .iter()
        .find(|row| row[0] == *inflow)
        .ok_or("missing direction-only rule")?;
    assert_eq!(&direction_only[1], "");
    assert_eq!(&direction_only[4], "inflow");
    assert!(
        rows.iter()
            .any(|row| row[5].contains(&format!("project {project}"))),
        "{listed}"
    );

    let file = ledger.dir.path().join("human.csv");
    std::fs::write(
        &file,
        "date,description,amount\n2026-03-10,Harbor fuel,-12\n2026-03-11,Archived refund,8\n",
    )?;
    let path = file.to_string_lossy().into_owned();
    let (summary, _) = ledger.human(&[
        "txn",
        "import",
        "--file",
        &path,
        "--account",
        "1000",
        "--suspense",
        "9000",
    ])?;
    assert!(summary.contains(": rule "), "{summary}");
    assert!(
        summary.contains("skipped set_project (currency)"),
        "{summary}"
    );
    assert!(summary.contains("did not fire because"), "{summary}");
    Ok(())
}
