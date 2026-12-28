//! Rows skipped as identical to a posted transaction are reported, and a
//! separate purchase among them can be imported once.

use std::error::Error;
use std::process::{Command, Output};

use assert_cmd::prelude::*;
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

type TestResult = Result<(), Box<dyn Error>>;

const FEBRUARY: &str =
    "date,description,amount\n2026-02-27,Lunch,-12.00\n2026-02-28,Coffee,-4.50\n";
/// Overlaps one February row, which here is a second coffee that posted late.
const MARCH: &str = "date,description,amount\n2026-02-28,Coffee,-4.50\n2026-03-02,Pay,100\n";
/// One export of the whole period holds both coffees.
const BOTH_MONTHS: &str = "date,description,amount\n2026-02-27,Lunch,-12.00\n2026-02-28,Coffee,-4.50\n2026-02-28,Coffee,-4.50\n2026-03-02,Pay,100\n";

struct Books(TempDir);

impl Books {
    fn new() -> Result<Self, Box<dyn Error>> {
        let books = Self(tempdir()?);
        books.bk(&["init"])?.assert().success();
        books
            .bk(&["company", "create", "acme", "Acme"])?
            .assert()
            .success();
        for (code, kind) in [("1000", "asset"), ("9000", "expense")] {
            books
                .bk(&[
                    "--company",
                    "acme",
                    "account",
                    "create",
                    code,
                    code,
                    "--type",
                    kind,
                ])?
                .assert()
                .success();
        }
        Ok(books)
    }

    fn bk(&self, args: &[&str]) -> Result<Command, Box<dyn Error>> {
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(self.0.path().join("books.db"))
            .args(args)
            .env_remove("BEANKEEPER_CURRENCY")
            .env_remove("BEANKEEPER_PASSPHRASE_CMD");
        Ok(command)
    }

    fn run(
        &self,
        name: &str,
        content: &str,
        global: &[&str],
        extra: &[&str],
    ) -> Result<Output, Box<dyn Error>> {
        let file = self.0.path().join(name);
        std::fs::write(&file, content)?;
        let mut command = self.bk(&["--company", "acme"])?;
        command
            .args(global)
            .args(["txn", "import", "--file"])
            .arg(&file)
            .args(extra);
        if file.extension().is_none_or(|extension| extension != "json") {
            command.args(["--account", "1000", "--suspense", "9000"]);
        }
        Ok(command.output()?)
    }

    fn import(&self, name: &str, content: &str, extra: &[&str]) -> Result<Value, Box<dyn Error>> {
        let output = self.run(name, content, &["--json"], extra)?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice::<Value>(&output.stdout)?["data"].take())
    }

    fn refused(&self, name: &str, content: &str, extra: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = self.run(name, content, &["--json"], extra)?;
        assert!(!output.status.success());
        let error: Value = serde_json::from_slice(&output.stderr)?;
        Ok(error["error"]["message"]
            .as_str()
            .ok_or("missing message")?
            .to_owned())
    }

    /// How many transactions the books hold.
    fn transactions(&self) -> Result<usize, Box<dyn Error>> {
        let output = self
            .bk(&["--json", "--company", "acme", "txn", "list"])?
            .output()?;
        let listed: Value = serde_json::from_slice(&output.stdout)?;
        Ok(listed["data"]
            .as_array()
            .ok_or("missing transactions")?
            .len())
    }
}

fn key(row: &Value) -> Result<&str, Box<dyn Error>> {
    Ok(row["import_key"].as_str().ok_or("missing import_key")?)
}

#[test]
fn a_late_identical_purchase_is_reported_and_imported_once() -> TestResult {
    let books = Books::new()?;
    let february = books.import("feb.csv", FEBRUARY, &[])?;
    assert_eq!(february["imported"], 2);
    assert!(february["skipped_rows"].is_null());

    let march = books.import("mar.csv", MARCH, &[])?;
    assert_eq!(
        (&march["imported"], &march["skipped"]),
        (&json!(1), &json!(1))
    );
    let skipped = march["skipped_rows"].as_array().ok_or("missing rows")?;
    assert_eq!(skipped.len(), 1);
    let coffee = key(&skipped[0])?;
    assert_eq!(
        skipped[0],
        json!({
            "date": "2026-02-28", "description": "Coffee", "amount": 450,
            "amount_display": "4.50", "currency": "USD", "direction": "credit",
            "transaction_id": february["transactions"][1]["id"], "import_key": coffee
        })
    );

    let confirm = ["--import-skipped", coffee];
    let preview = books.import("mar.csv", MARCH, &[&confirm[..], &["--dry-run"]].concat())?;
    assert_eq!(preview["imported"], 1);
    assert_eq!(books.transactions()?, 3);

    let confirmed = books.import("mar.csv", MARCH, &confirm)?;
    assert_eq!(confirmed["imported"], 1);
    assert_eq!(confirmed["transactions"][0]["description"], "Coffee");
    assert!(confirmed["skipped_rows"].is_null());
    assert_eq!(books.transactions()?, 4);

    // A repeated confirmation, both files again, and one export of the whole
    // period leave the two coffees alone.
    for (name, content, extra) in [
        ("mar.csv", MARCH, &confirm[..]),
        ("feb.csv", FEBRUARY, &[]),
        ("mar.csv", MARCH, &[]),
        ("both.csv", BOTH_MONTHS, &[]),
    ] {
        assert_eq!(books.import(name, content, extra)?["imported"], 0, "{name}");
    }
    assert_eq!(books.transactions()?, 4);
    Ok(())
}

#[test]
fn a_fresh_export_of_the_whole_period_finds_a_purchase_skipped_earlier() -> TestResult {
    let books = Books::new()?;
    books.import("feb.csv", FEBRUARY, &[])?;
    books.import("mar.csv", MARCH, &[])?;
    let found = books.import("both.csv", BOTH_MONTHS, &["--dry-run"])?;
    assert_eq!(found["imported"], 1);
    assert_eq!(found["transactions"][2]["status"], "imported");
    assert_eq!(found["transactions"][2]["description"], "Coffee");
    Ok(())
}

#[test]
fn several_identical_rows_get_their_own_keys_without_gaps() -> TestResult {
    let books = Books::new()?;
    let twice = "date,description,amount\n2026-02-28,Coffee,-4.50\n2026-02-28,Coffee,-4.50\n";
    books.import("feb.csv", twice, &[])?;
    let again = books.import("mar.csv", twice, &[])?;
    let rows = again["skipped_rows"].as_array().ok_or("missing rows")?;
    let (third, fourth) = (key(&rows[0])?, key(&rows[1])?);
    assert!(third.ends_with(":3") && fourth.ends_with(":4"), "{again}");

    let gap = books.refused("mar.csv", twice, &["--import-skipped", fourth])?;
    assert!(gap.contains(third), "{gap}");
    assert_eq!(books.transactions()?, 2);

    let both = ["--import-skipped", fourth, "--import-skipped", third];
    assert_eq!(books.import("mar.csv", twice, &both)?["imported"], 2);
    assert_eq!(books.import("mar.csv", twice, &both)?["imported"], 0);
    assert_eq!(books.transactions()?, 4);
    Ok(())
}

#[test]
fn a_key_that_names_no_skipped_row_rolls_back_the_import() -> TestResult {
    let books = Books::new()?;
    books.import("feb.csv", FEBRUARY, &[])?;
    for (key, expected) in [
        ("0123456789abcdef:2", "names no row that this import skips"),
        ("0123456789abcdef", "is not an import_key"),
        ("0123456789abcdef:0", "is not an import_key"),
    ] {
        let output = books.run("mar.csv", MARCH, &[], &["--import-skipped", key])?;
        assert!(!output.status.success());
        let message = String::from_utf8(output.stderr)?;
        assert!(message.contains(expected), "{message}");
    }
    assert_eq!(books.transactions()?, 2);
    Ok(())
}

#[test]
fn identical_journals_without_references_are_reported_and_imported_once() -> TestResult {
    let books = Books::new()?;
    let journal = json!([{
        "date": "2026-02-28", "description": "Coffee",
        "entries": [
            {"account_code": "9000", "direction": "debit", "amount": "4.50"},
            {"account_code": "1000", "direction": "credit", "amount": "4.50"}
        ]
    }])
    .to_string();
    books.import("feb.json", &journal, &[])?;
    let march = books.import("mar.json", &journal, &[])?;
    let row = &march["skipped_rows"][0];
    assert_eq!(row["amount_display"], "4.50");
    assert!(row["direction"].is_null());
    let confirm = ["--import-skipped", key(row)?];
    assert_eq!(books.import("mar.json", &journal, &confirm)?["imported"], 1);
    assert_eq!(books.import("mar.json", &journal, &confirm)?["imported"], 0);
    assert_eq!(books.transactions()?, 2);
    Ok(())
}

#[test]
fn table_output_shows_each_skipped_row_and_how_to_import_it() -> TestResult {
    let books = Books::new()?;
    let output = books.run("feb.csv", FEBRUARY, &[], &[])?;
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "Imported 2 transactions, skipped 0 duplicates.\n"
    );
    let output = books.run("mar.csv", MARCH, &[], &[])?;
    let text = String::from_utf8(output.stdout)?;
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("Imported 1 transactions, skipped 1 duplicates.")
    );
    assert!(
        lines
            .next()
            .is_some_and(|line| line.starts_with("Check 1 skipped row:"))
    );
    assert!(
        lines.next().is_some_and(|line| line
            .starts_with("  2026-02-28  Coffee  -4.50  matches transaction 2  --import-skipped ")),
        "{text}"
    );
    assert_eq!(lines.next(), None);
    let quiet = books.run("mar.csv", MARCH, &["--quiet"], &[])?;
    assert_eq!(quiet.stdout, b"");
    Ok(())
}

#[test]
fn a_bank_reference_shared_by_different_rows_is_reported() -> TestResult {
    let books = Books::new()?;
    let shared = "date,description,amount,reference\n2026-02-01,Rent,-900,CARD\n2026-02-02,Fuel,-20,CARD\n2026-02-01,Rent,-900,CARD\n";
    let imported = books.import("feb.csv", shared, &[])?;
    assert_eq!(imported["skipped"], 2);
    let rows = imported["skipped_rows"].as_array().ok_or("missing rows")?;
    assert_eq!(rows.len(), 1, "a true repeat needs no check: {imported}");
    assert_eq!(rows[0]["description"], "Fuel");
    assert!(rows[0]["import_key"].is_null());
    assert_eq!(
        rows[0]["conflict"],
        json!({
            "reference": "CARD", "date": "2026-02-01", "description": "Rent",
            "amount": 90000, "amount_display": "900.00"
        })
    );
    Ok(())
}

fn ofx(date: &str, name: &str, amount: &str) -> String {
    format!(
        "OFXHEADER:100\nDATA:OFXSGML\nVERSION:102\nSECURITY:NONE\nENCODING:USASCII\nCHARSET:1252\nCOMPRESSION:NONE\nOLDFILEUID:NONE\nNEWFILEUID:NONE\n\n\
<OFX><SIGNONMSGSRSV1><SONRS><STATUS><CODE>0<SEVERITY>INFO</STATUS><DTSERVER>20260301<LANGUAGE>ENG</SONRS></SIGNONMSGSRSV1>\
<BANKMSGSRSV1><STMTTRNRS><TRNUID>1<STATUS><CODE>0<SEVERITY>INFO</STATUS><STMTRS><CURDEF>USD\
<BANKACCTFROM><BANKID>1<ACCTID>9<ACCTTYPE>CHECKING</BANKACCTFROM><BANKTRANLIST><DTSTART>20260201<DTEND>20260331\
<STMTTRN><TRNTYPE>DEBIT<DTPOSTED>{date}<TRNAMT>{amount}<FITID>F1<NAME>{name}</STMTTRN></BANKTRANLIST>\
<LEDGERBAL><BALAMT>1<DTASOF>20260301</LEDGERBAL></STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>"
    )
}

#[test]
fn a_fitid_reused_for_another_transaction_is_reported() -> TestResult {
    let books = Books::new()?;
    let coffee = ofx("20260228", "Coffee", "-5.00");
    assert_eq!(books.import("feb.ofx", &coffee, &[])?["imported"], 1);
    let repeat = books.import("feb.ofx", &coffee, &[])?;
    assert_eq!(repeat["skipped"], 1);
    assert!(repeat["skipped_rows"].is_null(), "{repeat}");

    let book = ofx("20260305", "Book Shop", "-8.00");
    let reused = books.import("mar.ofx", &book, &[])?;
    let row = &reused["skipped_rows"][0];
    assert_eq!(row["amount_display"], "8.00");
    assert_eq!(row["conflict"]["description"], "Coffee");
    let output = books.run("mar.ofx", &book, &[], &[])?;
    let text = String::from_utf8(output.stdout)?;
    assert!(
        text.contains("2026-03-05  Book Shop  -8.00  has reference ofx:USD:9:F1 of transaction 1 (2026-02-28 Coffee 5.00)"),
        "{text}"
    );
    let error = books.refused(
        "mar.ofx",
        &book,
        &["--import-skipped", "0123456789abcdef:2"],
    )?;
    assert!(error.contains("CSV and JSON"), "{error}");
    Ok(())
}
