//! End-to-end PDF statement import guarantees.

#[path = "support/pdf.rs"]
mod pdf;

use std::{error::Error, fs, path::PathBuf, process::Command};

use assert_cmd::prelude::*;
use beankeeper::types::AccountType;
use beankeeper_cli::{
    db::{Actor, CreateAccountParams, accounts, companies, connection::Db},
    identity::{Admin, Granted},
};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

type TestResult = Result<(), Box<dyn Error>>;
/// Date, description, and signed amount of one line on an account.
type Posted = (String, String, i64);

/// A card statement across two pages, with a sign convention of its own.
const CARD: [&str; 2] = [
    "\
EXAMPLE BUSINESS VISA *4810
Opening Liability Entering Oct 19 Window (Nov 18 Cycle):  $500.00
Closing Liability After Dec 18 Statement:                 $312.45
Sign convention: Negative (-) = Purchase; Positive (+) = Payment
------------------------------------------------------------------
TXN_ID       TXN_DATE     DESCRIPTION                       AMOUNT
------------------------------------------------------------------
VIS-0162     2025-10-20   HOME DEPOT PRO #4012 BEND        -130.49
VIS-0163     2025-10-24   AUTOPAY PAYMENT - THANK YOU     1,000.00
",
    "\
TXN_ID       TXN_DATE     DESCRIPTION                    AMOUNT
VIS-0164     2025-11-12   COSTCO WHSE #0101 BEND OR     -412.80
VIS-0165     2025-12-01   OREGON 811 UTILITY LOCATE     -269.16
",
];

/// A checking statement whose sections give unsigned amounts their direction.
const SECTIONS: &str = "\
December 16, 2026 through January 15, 2027
CHECKING SUMMARY
Beginning Balance                                      $1,000.00
Deposits and Additions                                    250.00
Checks Paid                                              -100.00
Ending Balance                                         $1,134.75

DEPOSITS AND ADDITIONS
DATE    DESCRIPTION                                       AMOUNT
12/18   Orig CO Name:Stripe                              $250.00
        Descr:Transfer Sec:CCD
Total Deposits and Additions                             $250.00

CHECKS PAID
CHECK NO.        DATE PAID                                AMOUNT
1041 ^           01/06                                   $100.00

FEES
DATE    DESCRIPTION                                       AMOUNT
01/15   Monthly Service Fee                               $15.25

DAILY ENDING BALANCE
DATE           AMOUNT      DATE           AMOUNT
12/18       $1,250.00      01/06       $1,150.00
";

/// Separate columns for each direction and a running balance.
const COLUMNS: &str = "\
Statement period 1 October 2026 to 31 October 2026
Opening balance  100.00
Closing balance  167.50
Date     Details                    Money out    Money in    Balance
02 Oct   TESCO STORES 3312              20.00                  80.00
05 Oct   A CUSTOMER                                100.00     180.00
23 Oct   REFUND 9.99 ORDER              12.50                 167.50
";

/// A page picture without text, as a scanner produces.
const SCAN: &str = "q 500 0 0 700 50 50 cm BI /W 1 /H 1 /BPC 8 /CS /G ID x EI Q\n";

struct Ledger {
    dir: TempDir,
    path: PathBuf,
}

impl Ledger {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("books.db");
        let db = Db::open(&path, None)?;
        let (company, name) = ("acme".parse()?, "Acme".parse()?);
        let actor = Actor::new("fixture".parse()?);
        Granted::<Admin>::with_db(&db, &actor, |grant| {
            companies::create_company(grant, &company, &name, None)
        })?;
        for (code, account_type) in [
            ("1000", AccountType::Asset),
            ("2100", AccountType::Liability),
            ("9000", AccountType::Expense),
        ] {
            Granted::<Admin>::with_db(&db, &actor, |grant| {
                accounts::create_account(
                    grant,
                    &CreateAccountParams {
                        company_slug: &company,
                        code,
                        name: code,
                        account_type,
                        default_tax_category: None,
                    },
                )
            })?;
        }
        Ok(Self { dir, path })
    }

    fn import(&self, pdf: &[u8], account: &str, args: &[&str]) -> Result<Command, Box<dyn Error>> {
        let file = self.dir.path().join("statement.pdf");
        fs::write(&file, pdf)?;
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(&self.path)
            .args(["--company", "acme", "txn", "import", "--file"])
            .arg(file)
            .args(["--account", account, "--suspense", "9000"])
            .args(args)
            .env_remove("BEANKEEPER_CURRENCY")
            .env_remove("BEANKEEPER_PASSPHRASE_CMD");
        Ok(command)
    }

    fn success(&self, pdf: &[u8], account: &str, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let output = self
            .import(pdf, account, args)?
            .arg("--json")
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        Ok(serde_json::from_slice::<Value>(&output)?["data"].clone())
    }

    /// The message of a refused import, which must post nothing.
    fn refusal(&self, pdf: &[u8], account: &str, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let before = self.lines(account)?;
        let output = self
            .import(pdf, account, args)?
            .assert()
            .failure()
            .get_output()
            .stderr
            .clone();
        assert_eq!(self.lines(account)?, before);
        Ok(String::from_utf8(output)?)
    }

    /// Every posting to an account.
    fn lines(&self, account: &str) -> Result<Vec<Posted>, Box<dyn Error>> {
        let connection = rusqlite::Connection::open(&self.path)?;
        let mut statement = connection.prepare(
            "SELECT t.date, t.description,
                    CASE e.direction WHEN 'debit' THEN e.amount ELSE -e.amount END
             FROM entries e JOIN transactions t ON t.id = e.transaction_id
             WHERE e.account_code = ?1 ORDER BY t.id",
        )?;
        let rows =
            statement.query_map([account], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

fn line(date: &str, description: &str, amount: i64) -> Posted {
    (date.to_owned(), description.to_owned(), amount)
}

#[test]
fn a_card_statement_imports_every_page_and_skips_a_replay() -> TestResult {
    let ledger = Ledger::new()?;
    let pdf = pdf::statement(&CARD);
    let args = ["--reference-col", "TXN_ID"];

    let preview = ledger.success(&pdf, "2100", &[args.as_slice(), &["--dry-run"]].concat())?;
    assert_eq!(preview["imported"], 4);
    assert_eq!(ledger.lines("2100")?, []);

    let imported = ledger.success(&pdf, "2100", &args)?;
    assert_eq!(
        imported["statement"],
        json!({
            "balance_check": "matched",
            "opening_balance": 50_000,
            "opening_balance_display": "500.00",
            "closing_balance": 31_245,
            "closing_balance_display": "312.45",
            "unread_lines": [],
        })
    );
    assert_eq!(imported["transactions"][0]["reference"], "VIS-0162");
    assert_eq!(
        ledger.lines("2100")?,
        [
            line("2025-10-20", "HOME DEPOT PRO #4012 BEND", -13_049),
            line("2025-10-24", "AUTOPAY PAYMENT - THANK YOU", 100_000),
            line("2025-11-12", "COSTCO WHSE #0101 BEND OR", -41_280),
            line("2025-12-01", "OREGON 811 UTILITY LOCATE", -26_916),
        ]
    );

    let replay = ledger.success(&pdf, "2100", &args)?;
    assert_eq!(
        (&replay["imported"], &replay["skipped"]),
        (&json!(0), &json!(4))
    );
    Ok(())
}

#[test]
fn sections_give_direction_and_the_period_gives_the_year() -> TestResult {
    let ledger = Ledger::new()?;
    let imported = ledger.success(&pdf::statement(&[SECTIONS]), "1000", &[])?;
    assert_eq!(imported["statement"]["balance_check"], "matched");
    let unread = imported["statement"]["unread_lines"].to_string();
    assert!(
        unread.contains("12/18 $1,250.00 01/06 $1,150.00"),
        "{unread}"
    );
    assert_eq!(
        ledger.lines("1000")?,
        [
            line(
                "2026-12-18",
                "Orig CO Name:Stripe Descr:Transfer Sec:CCD",
                25_000
            ),
            line("2027-01-06", "Check 1041", -10_000),
            line("2027-01-15", "Monthly Service Fee", -1_525),
        ]
    );
    Ok(())
}

#[test]
fn separate_columns_give_direction_by_position() -> TestResult {
    let ledger = Ledger::new()?;
    ledger.success(&pdf::statement(&[COLUMNS]), "1000", &["--currency", "GBP"])?;
    assert_eq!(
        ledger.lines("1000")?,
        [
            line("2026-10-02", "TESCO STORES 3312", -2_000),
            line("2026-10-05", "A CUSTOMER", 10_000),
            line("2026-10-23", "REFUND 9.99 ORDER", -1_250),
        ]
    );
    Ok(())
}

#[test]
fn a_missing_row_stops_the_import_until_it_is_accepted() -> TestResult {
    let ledger = Ledger::new()?;
    let page = CARD[1].replace("2025-12-01", "2025-13-01");
    let pdf = pdf::statement(&[CARD[0], &page]);

    let message = ledger.refusal(&pdf, "2100", &[])?;
    for expected in [
        "the rows add up to 43.29, but the statement's closing balance is 312.45",
        "page 2: VIS-0165 2025-13-01 OREGON 811 UTILITY LOCATE -269.16",
        "--allow-unverified --dry-run",
    ] {
        assert!(message.contains(expected), "{message}");
    }

    let accepted = ledger.success(&pdf, "2100", &["--allow-unverified"])?;
    assert_eq!(accepted["imported"], 3);
    assert_eq!(accepted["statement"]["balance_check"], "mismatched");
    assert_eq!(accepted["statement"]["unread_lines"][0]["page"], 2);
    let output = ledger
        .import(&pdf, "2100", &["--allow-unverified", "--dry-run"])?
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(String::from_utf8(output)?.contains("OREGON 811 UTILITY LOCATE -269.16"));
    Ok(())
}

#[test]
fn a_statement_without_balances_is_not_assumed_complete() -> TestResult {
    let ledger = Ledger::new()?;
    let pdf =
        pdf::statement(&["Date        Description   Amount\n2026-10-02  LUNCH         -12.00\n"]);
    let message = ledger.refusal(&pdf, "1000", &[])?;
    assert!(
        message.contains("balances were not both found"),
        "{message}"
    );
    let accepted = ledger.success(&pdf, "1000", &["--allow-unverified"])?;
    assert_eq!(accepted["statement"]["balance_check"], "not_found");
    assert_eq!(accepted["statement"]["opening_balance"], Value::Null);
    Ok(())
}

#[test]
fn a_reversed_sign_convention_is_caught_and_explained() -> TestResult {
    let ledger = Ledger::new()?;
    let pdf = pdf::statement(&["\
Opening/Closing Date 09/19/26 - 10/18/26
Previous Balance          $220.00
New Balance                $75.50
Trans Date  Post Date  Description                Amount
10/01       10/02      PAYMENT - THANK YOU       -220.00
10/03       10/05      NEW BALANCE BOSTON MA       75.50
"]);
    let message = ledger.refusal(&pdf, "2100", &[])?;
    assert!(message.contains("--positive-amount"), "{message}");
    ledger.success(&pdf, "2100", &["--positive-amount", "outflow"])?;
    assert_eq!(
        ledger.lines("2100")?,
        [
            line("2026-10-01", "PAYMENT - THANK YOU", 22_000),
            line("2026-10-03", "NEW BALANCE BOSTON MA", -7_550),
        ]
    );
    Ok(())
}

#[test]
fn a_date_in_a_notice_does_not_change_the_year() -> TestResult {
    let period = "Opening/Closing Date 02/19/2026 - 03/18/2026\n";
    let balances = "Previous Balance  $0.00\nNew Balance      $60.00\n";
    let table = "\
Date    Description    Amount
02/20   COFFEE          10.00
03/03   BOOKS           20.00
03/15   LUNCH           30.00
";
    for notice in [
        "0% intro APR on balance transfers through 06/30/2027\n",
        "Offer valid from April 1, 2026 to May 31, 2027\n",
    ] {
        for page in [
            format!("{period}{balances}{notice}{table}"),
            format!("{period}{notice}{balances}{table}"),
            format!("{notice}{period}{balances}{table}"),
        ] {
            let ledger = Ledger::new()?;
            let pdf = pdf::statement(&[&page]);
            ledger.success(&pdf, "2100", &["--positive-amount", "outflow"])?;
            assert_eq!(
                ledger.lines("2100")?,
                [
                    line("2026-02-20", "COFFEE", -1_000),
                    line("2026-03-03", "BOOKS", -2_000),
                    line("2026-03-15", "LUNCH", -3_000),
                ],
                "{page}"
            );
        }
    }

    // Two periods a year apart leave the year open, although the balances match.
    let ledger = Ledger::new()?;
    let page = format!("{period}Statement period 02/19/2027 - 03/18/2027\n{balances}{table}");
    let message = ledger.refusal(
        &pdf::statement(&[&page]),
        "2100",
        &["--positive-amount", "outflow"],
    )?;
    assert!(message.contains("periods in different years"), "{message}");
    Ok(())
}

#[test]
fn pages_without_text_are_reported_not_skipped() -> TestResult {
    let ledger = Ledger::new()?;
    let scan = pdf::document(&[SCAN.to_owned()]);
    let message = ledger.refusal(&scan, "1000", &[])?;
    assert!(message.contains("probably a scan"), "{message}");

    // The balances match, but the scanned page could hold rows that cancel out.
    let text = "BT /F1 9 Tf 11 TL 36 756 Td (Opening balance 5.00) Tj T* \
         (2026-10-02 LUNCH -1.00) Tj T* (Closing balance 4.00) Tj ET\n"
        .to_owned();
    let mixed = pdf::document(&[text, SCAN.to_owned()]);
    let message = ledger.refusal(&mixed, "1000", &[])?;
    assert!(message.contains("page 2: (the whole page)"), "{message}");
    Ok(())
}

#[test]
fn unusable_input_has_a_clear_error() -> TestResult {
    let ledger = Ledger::new()?;
    let card = pdf::statement(&CARD);
    let repeated = pdf::statement(&[&CARD[1].replace("VIS-0165", "VIS-0164")]);
    let ambiguous = pdf::statement(&["Date Details Amount\n05/10/2026 LUNCH -12.00\n"]);
    for (pdf, account, args, expected) in [
        (
            b"date,amount".as_slice(),
            "1000",
            [""; 0].as_slice(),
            "not a readable PDF",
        ),
        (&card, "9000", &[], "must be different"),
        (&card, "2100", &["--currency", "JPY"], "no decimal places"),
        (
            &card,
            "2100",
            &["--reference-col", "Ref"],
            "PDF heading 'Ref' not found",
        ),
        (
            &card,
            "2100",
            &["--amount-col", "Amt"],
            "only CSV columns can be mapped",
        ),
        (
            &repeated,
            "2100",
            &["--reference-col", "TXN_ID"],
            "more than one row",
        ),
        (&ambiguous, "1000", &["--currency", "GBP"], "--date-format"),
    ] {
        let message = ledger.refusal(pdf, account, args)?;
        assert!(message.contains(expected), "{message}");
    }

    let unknown = ledger.dir.path().join("statement.txt");
    fs::write(&unknown, "")?;
    let output = Command::cargo_bin("bk")?
        .arg("--db")
        .arg(&ledger.path)
        .args(["--company", "acme", "txn", "import", "--file"])
        .arg(unknown)
        .assert()
        .code(2)
        .get_output()
        .stderr
        .clone();
    assert!(String::from_utf8(output)?.contains("specify --input-format explicitly"));
    Ok(())
}
