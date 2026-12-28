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
            "problems": [],
            "unread_lines": [],
            "account": null,
            "other_accounts": [],
        })
    );
    assert_eq!(imported["transactions"][0]["reference"], "VIS-0162");
    assert_eq!(imported["transactions"][0]["amount"], -13_049);
    assert_eq!(imported["transactions"][0]["amount_display"], "-130.49");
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
fn unverified_rows_can_be_previewed_but_not_posted() -> TestResult {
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

    let message = ledger.refusal(&pdf, "2100", &["--allow-unverified"])?;
    assert!(message.contains("--dry-run"), "{message}");

    let preview = ledger.success(&pdf, "2100", &["--allow-unverified", "--dry-run"])?;
    assert_eq!(preview["imported"], 3);
    assert_eq!(preview["transactions"][1]["amount"], 100_000);
    assert_eq!(preview["statement"]["balance_check"], "mismatched");
    assert_eq!(preview["statement"]["unread_lines"][0]["page"], 2);
    let output = ledger
        .import(&pdf, "2100", &["--allow-unverified", "--dry-run"])?
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let output = String::from_utf8(output)?;
    for expected in [
        "OREGON 811 UTILITY LOCATE -269.16",
        "2025-10-24  1,000.00  AUTOPAY PAYMENT - THANK YOU",
        "2025-11-12   -412.80  COSTCO WHSE #0101 BEND OR",
    ] {
        assert!(output.contains(expected), "{output}");
    }
    assert_eq!(ledger.lines("2100")?, []);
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
    let preview = ledger.success(&pdf, "1000", &["--allow-unverified", "--dry-run"])?;
    assert_eq!(preview["statement"]["balance_check"], "not_found");
    assert_eq!(preview["statement"]["opening_balance"], Value::Null);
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

    // A notice between the balances and the rows could be about the rows.
    let ledger = Ledger::new()?;
    let page = format!("{period}{balances}Offer valid through 06/30/2027\n{table}");
    let message = ledger.refusal(
        &pdf::statement(&[&page]),
        "2100",
        &["--positive-amount", "outflow"],
    )?;
    assert!(message.contains("nothing explains this line"), "{message}");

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

/// Two accounts in one file. The summary headings wrap, amounts come before
/// the description, and withdrawals are in brackets.
const CONSOLIDATED: &str = "\
Statement period October 1, 2026 through October 31, 2026
                          Beginning                               Ending
Account                     Balance    Deposits  Withdrawals     Balance
Savings - 1000000002         200.00        0.00     (200.00)        0.00
Checking - 1000000001      1,300.00      300.00      (40.00)    1,560.00
Total                      1,500.00      300.00     (240.00)    1,560.00

Savings - 1000000002
Withdrawals
Date         Amount      Transaction Description
10/07/26     (200.00)    Transfer to checking

Checking - 1000000001
Deposits
Date         Amount      Transaction Description
10/07/26     200.00      Transfer from savings
10/08/26     100.00      Customer payment
Withdrawals
Date         Amount      Transaction Description
10/09/26     (40.00)     Purchase EXAMPLE CAFE incl fee 0.25
10/10/26     (10.00)     Purchase incl fee 0.25 EXAMPLE CAFE
10/11/26     10.00       Refund EXAMPLE CAFE
";

#[test]
fn accounts_in_one_file_are_imported_one_at_a_time() -> TestResult {
    let ledger = Ledger::new()?;
    let pdf = pdf::statement(&[CONSOLIDATED]);
    for args in [[].as_slice(), &["--allow-unverified", "--dry-run"]] {
        let message = ledger.refusal(&pdf, "1000", args)?;
        assert!(
            message.contains("savings ending 0002, checking ending 0001"),
            "{message}"
        );
        assert!(message.contains("--statement-account"), "{message}");
    }
    let message = ledger.refusal(&pdf, "1000", &["--statement-account", "0009"])?;
    assert!(message.contains("'0009' was not found"), "{message}");

    let imported = ledger.success(&pdf, "1000", &["--statement-account", "0001"])?;
    let statement = &imported["statement"];
    assert_eq!(statement["account"], "checking ending 0001");
    assert_eq!(statement["opening_balance"], 130_000);
    assert_eq!(
        statement["other_accounts"],
        json!([{"account": "savings ending 0002", "rows": 1}])
    );
    assert_eq!(
        ledger.lines("1000")?,
        [
            line("2026-10-07", "Transfer from savings", 20_000),
            line("2026-10-08", "Customer payment", 10_000),
            line("2026-10-09", "Purchase EXAMPLE CAFE incl fee 0.25", -4_000),
            line("2026-10-10", "Purchase incl fee 0.25 EXAMPLE CAFE", -1_000),
            line("2026-10-11", "Refund EXAMPLE CAFE", 1_000),
        ]
    );
    Ok(())
}

/// Every statement here adds up to its closing balance, but leaves open
/// whether its rows, signs, dates, or account are right.
const DOUBTS: [(&str, &str, &str); 36] = [
    (
        "a title that does not say the rows are posted",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
Memo items
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
",
        "nothing explains this line",
    ),
    (
        "a title in the preamble's place",
        "\
EXAMPLE BANK
Transaction history
Memo items
Date       Description     Amount
10/27/26   Customer         10.00
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
Opening balance 100.00
Closing balance 110.00
",
        "nothing explains this line",
    ),
    (
        "transactions after the closing date",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
Transactions after the closing date
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
",
        "nothing explains this line",
    ),
    (
        "two accounts under names of their own",
        "\
Beginning Balance 1,500.00
Ending Balance 1,560.00
REGULAR SHARES ID 0001
10/27/26   Transfer          (200.00)
SHARE DRAFT ID 0075
10/27/26   Transfer            200.00
10/28/26   Customer             60.00
",
        "nothing explains this line",
    ),
    (
        "balances of several accounts together",
        "\
Combined Opening Balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
",
        "nothing explains what this amount is",
    ),
    (
        "balances for all accounts",
        "\
Beginning Balance (all accounts) 100.00
Ending Balance (all accounts) 110.00
Date       Description     Amount
10/27/26   Customer         10.00
",
        "nothing explains what this amount is",
    ),
    (
        "one number with two names",
        "\
Opening balance 100.00
Closing balance 110.00
Account 123456 Payroll
Date       Description     Amount
10/27/26   Customer         10.00
Account 123456 Tax
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
",
        "nothing explains this line",
    ),
    (
        "a summary that repeats rows",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
Fee summary for this period
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
",
        "announces a summary",
    ),
    (
        "undated rows after a total",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
Total 10.00
Fee        -35.00
Fee returned         35.00
",
        "does not follow from the rows",
    ),
    (
        "an undated row that starts like a total",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
TOTAL WINE 221       -20.00
TOTAL WINE 221        20.00
",
        "nothing explains what this amount is",
    ),
    (
        "text above a dated line",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00

           Example Cafe
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
",
        "nothing explains this line",
    ),
    (
        "a note about a row",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
10/28/26   Transfer        200.00  *
10/28/26   Transfer       -200.00  *
",
        "refers to a note",
    ),
    (
        "a fee beside an amount",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Fee       Amount
10/27/26   Customer        1.00       10.00
",
        "a heading that is not for its own amount",
    ),
    (
        "a heading without a known meaning",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Hold      Amount
10/27/26   Customer                   10.00
",
        "headings is not known",
    ),
    (
        "all rows printed twice",
        "\
Opening balance 100.00
Closing balance 100.00
Date       Description     Amount
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
Transactions
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
Transactions
",
        "prints all of its rows twice",
    ),
    (
        "a summary row for an account with a name of its own",
        "\
Statement period October 1, 2026 through October 31, 2026
Account                       Beginning Balance    Ending Balance
Example Plus Fund                     500.00            560.00
Checking - 1000000001
10/27/26   Customer             60.00
",
        "nothing explains what this amount is",
    ),
    (
        "a card statement for a bank account",
        "\
Previous Balance 120.00
New Balance 80.00
Date       Description     Amount
10/27/26   Payment        -120.00
10/28/26   Books            80.00
",
        "looks like one for a card or a loan",
    ),
    (
        "transactions that have not posted",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
Pending transactions (not included in balance)
10/28/26   Transfer        200.00
10/28/26   Transfer       -200.00
",
        "has not posted",
    ),
    (
        "amounts that cannot be read",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
10/28/26   Fee             -1Z.00
10/28/26   Fee waived       1Z.00
",
        "in a form that cannot be read",
    ),
    (
        "totals over accounts that are not named",
        "\
Total Beginning Balance   1,500.00
Total Ending Balance      1,560.00
10/27/26   Customer             60.00
",
        "only balances found are totals",
    ),
    (
        "dates that start again",
        "\
Beginning Balance   500.00
Ending Balance      560.00
Rainy Day Fund
10/27/26   Transfer          (200.00)
Everyday Spending
10/26/26   Transfer            200.00
10/28/26   Customer             60.00
",
        "start again below 'Everyday Spending'",
    ),
    (
        "two accounts under one total",
        "\
Total Beginning Balance   1,500.00
Total Ending Balance      1,560.00
Savings - 1000000002
10/27/26   Transfer          (200.00)
Checking - 1000000001
10/27/26   Transfer            200.00
10/28/26   Customer            100.00
10/29/26   Cafe               (40.00)
",
        "more than one account",
    ),
    (
        "two accounts without numbers",
        "\
Beginning Balance 0.00
Ending Balance 60.00
Savings
10/27/26   Transfer          (200.00)
Checking
10/27/26   Transfer            200.00
10/28/26   Customer             60.00
",
        "more than one account: savings, checking",
    ),
    (
        "two accounts without headings",
        "\
Beginning Balance 200.00
Ending Balance 0.00
10/27/26   Transfer          (200.00)
Beginning Balance 0.00
Ending Balance 160.00
10/27/26   Transfer            200.00
10/28/26   Cafe               (40.00)
",
        "do not prove that the statements follow each other",
    ),
    (
        "an account heading after the first rows",
        "\
Beginning Balance 100.00
Ending Balance 160.00
10/27/26   Transfer          (200.00)
Checking - 1000000001
10/27/26   Transfer            200.00
10/28/26   Customer             60.00
",
        "which account it belongs to",
    ),
    (
        "signed rows that add up to zero",
        "\
Opening balance 100.00
Closing balance 100.00
Date       Description     Amount
10/27/26   Payment        -100.00
10/28/26   Books           100.00
",
        "add up to zero",
    ),
    (
        "titles without totals",
        "\
Beginning Balance 100.00
Ending Balance 130.00
Deposits
10/27/26   One    50.00
Withdrawals
10/28/26   Two    20.00
",
        "totals of those sections were not found",
    ),
    (
        "rows without a date",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
           Transfer        200.00
           Transfer       -200.00
",
        "but no date",
    ),
    (
        "rows without a description",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
10/28/26                   200.00
10/28/26                  -200.00
",
        "it has no description",
    ),
    (
        "an amount in another notation",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
10/28/26   Transfer      1.200,00
10/28/26   Transfer     -1.200,00
",
        "in a form that cannot be read",
    ),
    (
        "a number beside the table",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/27/26   Customer         10.00
10/28/26   Transfer          5.00                 5.00
10/28/26   Transfer         -5.00
",
        "do not line up",
    ),
    (
        "two amounts without headings",
        "\
Opening balance 100.00
Closing balance 110.00
10/27/26   Customer  10.00  500.00
",
        "no heading says which number is its amount",
    ),
    (
        "a running balance that does not follow",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount    Balance
10/27/26   Transfer        200.00     300.00
10/28/26   Transfer       -200.00     300.00
10/29/26   Customer         10.00     110.00
",
        "does not follow from the rows at page 1: 10/28/26",
    ),
    (
        "a date outside the period",
        "\
Statement period 10/01/26 - 10/31/26
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
11/27/26   Customer         10.00
",
        "outside the statement period",
    ),
    (
        "a date that could be day first",
        "\
Opening balance 100.00
Closing balance 110.00
Date       Description     Amount
10/07/26   Customer         10.00
",
        "--date-format",
    ),
    (
        "another currency",
        "\
Opening balance EUR 100.00
Closing balance EUR 110.00
Date       Description     Amount
10/27/26   Customer         10.00
",
        "in another currency",
    ),
];

#[test]
fn whatever_the_balances_leave_open_is_refused() -> TestResult {
    let ledger = Ledger::new()?;
    for (name, page, expected) in DOUBTS {
        let message = ledger.refusal(&pdf::statement(&[page]), "1000", &[])?;
        assert!(message.contains(expected), "{name}: {message}");
    }
    // Saying what the statement leaves open settles it.
    for (name, args) in [(
        "a date that could be day first",
        ["--date-format", "%m/%d/%y"],
    )] {
        let page = DOUBTS
            .iter()
            .find(|doubt| doubt.0 == name)
            .map(|doubt| doubt.1)
            .ok_or(name)?;
        let args = [args.as_slice(), &["--dry-run"]].concat();
        ledger.success(&pdf::statement(&[page]), "1000", &args)?;
    }
    // Which way the signs go does not show that the rows have posted.
    let page = DOUBTS
        .iter()
        .find(|doubt| doubt.0 == "signed rows that add up to zero")
        .map(|doubt| doubt.1)
        .ok_or("missing doubt")?;
    let inflow = ["--positive-amount", "inflow"];
    let message = ledger.refusal(&pdf::statement(&[page]), "1000", &inflow)?;
    assert!(
        message.contains("groups of rows add up to zero"),
        "{message}"
    );
    // A wrong answer must not turn the signs around, and neither must an
    // account of the other type.
    let page = "\
Opening balance 100.00
Closing balance 100.00
Date       Description     Amount
10/27/26   Customer         75.00
10/28/26   Books           -75.00
";
    let pdf = pdf::statement(&[page]);
    let outflow = ["--positive-amount", "outflow"];
    let message = ledger.refusal(&pdf, "1000", &outflow)?;
    assert!(message.contains("add up to zero"), "{message}");
    let message = ledger.refusal(&pdf, "2100", &outflow)?;
    assert!(message.contains("2100 is a liability"), "{message}");
    Ok(())
}

#[test]
fn unread_transactions_come_before_totals_in_the_refusal() -> TestResult {
    let ledger = Ledger::new()?;
    let page = [
        "Opening balance 100.00\nClosing balance 110.00\n",
        &"Average balance:  1.00\n".repeat(12),
        "10/27/26   Customer 5.00 Refund 6.00 10.00\n",
    ]
    .concat();
    let message = ledger.refusal(&pdf::statement(&[&page]), "1000", &[])?;
    let first = message
        .lines()
        .find(|line| line.starts_with("  page 1:"))
        .unwrap_or_default();
    assert!(first.contains("Customer 5.00 Refund"), "{message}");
    Ok(())
}

#[test]
fn consecutive_statements_in_one_file_are_checked_together() -> TestResult {
    let ledger = Ledger::new()?;
    let months = [
        "\
Statement period 10/01/26 - 10/31/26
Opening balance 100.00
Closing balance 110.00
10/27/26   Customer   10.00
",
        "\
Statement period 11/01/26 - 11/30/26
Opening balance 110.00
Closing balance 105.00
11/27/26   Cafe       -5.00
",
    ];
    let imported = ledger.success(&pdf::statement(&months), "1000", &[])?;
    assert_eq!(imported["imported"], 2);
    assert_eq!(imported["statement"]["closing_balance"], 10_500);
    Ok(())
}

#[test]
fn a_heading_that_leaves_the_account_open_is_refused() -> TestResult {
    let ledger = Ledger::new()?;
    let checking = "\
Account Number: 1000000001
Statement period October 1, 2026 through October 31, 2026
Beginning Balance 100.00
Ending Balance 110.00
10/27/26   Customer             10.00
Savings - 1000000002
10/27/26   Transfer            200.00
";
    // Page 2 repeats the letterhead, but goes on with the savings account.
    let letterhead = "\
Account Number: 1000000001
Statement period October 1, 2026 through October 31, 2026
10/28/26   Transfer           (200.00)
10/29/26   Transfer            200.00
";
    // A heading without a number does not say which account goes on.
    let kind = "\
Loan Account Activity (continued)
10/28/26   Transfer           (200.00)
10/29/26   Transfer            200.00
";
    for (page, line) in [
        (letterhead, "Account Number: 1000000001 (nothing explains"),
        (kind, "Loan Account Activity (continued) (nothing explains"),
    ] {
        let pdf = pdf::statement(&[checking, page]);
        for account in ["0001", "0002"] {
            let message = ledger.refusal(&pdf, "1000", &["--statement-account", account])?;
            assert!(message.contains(line), "{message}");
        }
    }
    Ok(())
}

#[test]
fn text_below_a_row_joins_only_its_own_description() -> TestResult {
    let ledger = Ledger::new()?;
    let pages = [
        "\
Opening balance 100.00
Closing balance 104.00
Date       Description     Amount
10/27/26   Customer         10.00
           Invoice 7
           Continued on next page
",
        "\
Date       Description     Amount
10/28/26   Cafe             -6.00
           Withdrawals
Date       Description     Amount
10/29/26   Refund            0.00
",
    ];
    let preview = ledger.success(&pdf::statement(&pages), "1000", &["--dry-run"])?;
    let descriptions = preview["transactions"]
        .as_array()
        .ok_or("no transactions")?
        .iter()
        .map(|row| row["description"].clone())
        .collect::<Vec<_>>();
    assert_eq!(descriptions, ["Customer Invoice 7", "Cafe", "Refund"]);
    Ok(())
}
