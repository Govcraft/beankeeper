//! Account aging honours document allocations (issues #386 and #388).
//!
//! `report aging --account <control>` applies each active `document allocate`
//! record exactly to the allocated invoice or bill before any link or FIFO
//! matching. These tests check that, for books whose payments are allocated,
//! every typed document shows the same open amount in `report aging` (grouped
//! by counterparty and ungrouped) and in `document aging`, and that the
//! summary's aged receivables agree; and that allocations that do not apply
//! at the as-of date are reported.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::cargo::CommandCargoExt;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;
/// `(reason, source, fallback)` of one unmatched entry.
type Unmatched = (String, String, String);

/// `bk --db <path>` with the caller's output format.
fn formatted(path: &Path) -> Result<Command, Box<dyn Error>> {
    let mut command = Command::cargo_bin("bk")?;
    command.arg("--db").arg(path);
    for key in [
        "BEANKEEPER_DB",
        "BEANKEEPER_COMPANY",
        "BEANKEEPER_CURRENCY",
        "BEANKEEPER_PASSPHRASE_CMD",
        "BK_AGENT_TOKEN",
        "BK_ACTOR",
    ] {
        command.env_remove(key);
    }
    Ok(command)
}

fn data(path: &Path, args: &[&str]) -> Result<Value, Box<dyn Error>> {
    let output = formatted(path)?.arg("--json").args(args).output()?;
    assert!(
        output.status.success(),
        "bk {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Value = serde_json::from_slice(&output.stdout)?;
    Ok(response["data"].clone())
}

/// `report aging` for acme's 1100 in a text `format`, plus `extra` options.
fn text_report(
    path: &Path,
    format: &str,
    as_of: &str,
    extra: &[&str],
) -> Result<String, Box<dyn Error>> {
    let output = formatted(path)?
        .args(["--company", "acme", "--format", format, "report", "aging"])
        .args(["--account", "1100", "--as-of", as_of])
        .args(extra)
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

fn int(value: &Value) -> Result<i64, Box<dyn Error>> {
    value
        .as_i64()
        .ok_or_else(|| format!("expected an integer, got {value}").into())
}

/// Open amount per issue posting of the given document kind (open > 0).
fn document_open(
    path: &Path,
    company: &str,
    as_of: &str,
    kind: &str,
) -> Result<BTreeMap<i64, i64>, Box<dyn Error>> {
    let aging = data(
        path,
        &["--company", company, "document", "aging", "--as-of", as_of],
    )?;
    let mut open = BTreeMap::new();
    for item in aging["items"].as_array().ok_or("document aging items")? {
        let amount = int(&item["open_minor"])?;
        if item["document"]["kind"] == kind && amount > 0 {
            open.insert(int(&item["document"]["posting_id"])?, amount);
        }
    }
    Ok(open)
}

/// One `report aging` run.
struct Aging {
    data: Value,
}

impl Aging {
    fn run(
        path: &Path,
        company: &str,
        account: &str,
        as_of: &str,
        extra: &[&str],
    ) -> Result<Self, Box<dyn Error>> {
        let mut args = vec![
            "--company",
            company,
            "report",
            "aging",
            "--account",
            account,
            "--as-of",
            as_of,
        ];
        args.extend_from_slice(extra);
        Ok(Self {
            data: data(path, &args)?,
        })
    }

    fn items(&self) -> Result<Vec<&Value>, Box<dyn Error>> {
        let mut items = Vec::new();
        for group in self.data["groups"].as_array().ok_or("aging groups")? {
            items.extend(group["open_items"].as_array().ok_or("open items")?);
        }
        Ok(items)
    }

    /// Open amount per charge transaction.
    fn open(&self) -> Result<BTreeMap<i64, i64>, Box<dyn Error>> {
        self.items()?
            .into_iter()
            .map(|item| Ok((int(&item["transaction_id"])?, int(&item["open_amount"])?)))
            .collect()
    }

    /// Open amount of the charges more than 30 days old.
    fn aged_over_30(&self) -> Result<i64, Box<dyn Error>> {
        let mut total = 0;
        for item in self.items()? {
            if int(&item["age_days"])? > 30 {
                total += int(&item["open_amount"])?;
            }
        }
        Ok(total)
    }

    fn tally(&self, basis: &str) -> Result<(i64, i64), Box<dyn Error>> {
        let tally = &self.data["matching"][basis];
        Ok((int(&tally["settlements"])?, int(&tally["amount"])?))
    }

    /// `(reason, source, fallback)` per unmatched entry.
    fn unmatched(&self) -> Result<Vec<Unmatched>, Box<dyn Error>> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        Ok(self.data["unmatched_links"]
            .as_array()
            .ok_or("unmatched links")?
            .iter()
            .map(|u| (text(&u["reason"]), text(&u["source"]), text(&u["fallback"])))
            .collect())
    }

    /// `total_open - unapplied_credit` equals the account balance.
    fn assert_ties_out(&self) -> TestResult {
        let totals = &self.data["totals"];
        assert_eq!(
            int(&totals["total_open"])? - int(&totals["unapplied_credit"])?,
            int(&self.data["account_balance"])?,
            "{}",
            self.data
        );
        Ok(())
    }
}

/// The documents' open amounts equal `report aging`'s, grouped by
/// counterparty and ungrouped, for `account`.
fn assert_agrees_with_document_aging(
    path: &Path,
    company: &str,
    account: &str,
    kind: &str,
    as_of: &str,
) -> Result<BTreeMap<i64, i64>, Box<dyn Error>> {
    let documents = document_open(path, company, as_of, kind)?;
    assert!(!documents.is_empty(), "{company} has open {kind}s");
    for extra in [&["--group-by-counterparty"][..], &[]] {
        let aging = Aging::run(path, company, account, as_of, extra)?;
        let open = aging.open()?;
        for (posting, amount) in &documents {
            assert_eq!(
                open.get(posting),
                Some(amount),
                "{company} {account} {extra:?}: posting {posting}: {}",
                aging.data
            );
        }
        // No fully allocated document shows as open in the account report.
        for posting in open.keys() {
            assert!(
                documents.contains_key(posting) || !is_document(path, company, *posting)?,
                "{company} {account} {extra:?}: settled document posting {posting} is open"
            );
        }
        assert_eq!(aging.data["method"], "specific");
        assert!(aging.tally("allocated")?.1 > 0, "{}", aging.data);
        aging.assert_ties_out()?;
    }
    Ok(documents)
}

/// Whether `posting` is the issue posting of a typed document.
fn is_document(path: &Path, company: &str, posting: i64) -> Result<bool, Box<dyn Error>> {
    let aging = data(
        path,
        &[
            "--company",
            company,
            "document",
            "aging",
            "--as-of",
            "2999-12-31",
        ],
    )?;
    Ok(aging["items"]
        .as_array()
        .ok_or("document aging items")?
        .iter()
        .any(|item| item["document"]["posting_id"] == posting))
}

fn aged_receivables(path: &Path, company: &str, as_of: &str) -> Result<i64, Box<dyn Error>> {
    let summary = data(path, &["--company", company, "summary", "--to", as_of])?;
    int(&summary["needs_attention"]["items"]["aged_receivables"]["total"])
}

#[test]
fn walkthrough_demo_invoices_age_the_same_in_both_reports() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("demo.db");
    let as_of = "2026-06-30";
    data(&path, &["init", "--demo", "--as-of", as_of])?;
    let company = "acme-consulting";
    let documents = assert_agrees_with_document_aging(&path, company, "1100", "invoice", as_of)?;
    // INV-102 (850.00, 48 days) and INV-104 (400.00, today) are open, and
    // INV-103 is partly paid: 350.00 of 600.00. FIFO would have put the
    // INV-103 payment on INV-102.
    let mut amounts: Vec<i64> = documents.values().copied().collect();
    amounts.sort_unstable();
    assert_eq!(amounts, [350_000, 400_000, 850_000]);
    let fifo = Aging::run(&path, company, "1100", as_of, &["--method", "fifo"])?;
    assert_ne!(fifo.open()?, documents, "FIFO tells the old story");
    assert_eq!(fifo.tally("allocated")?, (0, 0));

    // The summary's aged receivables are the same charges.
    let aging = Aging::run(&path, company, "1100", as_of, &[])?;
    assert_eq!(aged_receivables(&path, company, as_of)?, 850_000);
    assert_eq!(aging.aged_over_30()?, 850_000);
    assert_eq!(aging.tally("allocated")?, (2, 1_450_000));
    assert_eq!(aging.tally("fifo")?, (0, 0));
    assert!(aging.unmatched()?.is_empty(), "{}", aging.data);
    Ok(())
}

#[test]
fn tailored_demo_invoices_and_bills_age_the_same_in_both_reports() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("tailored.db");
    let as_of = "2026-06-30";
    let profile = r#"{"work_shape":"employee","books":[
        {"kind":"personal"},{"kind":"llc","industry":"trades"}
    ]}"#;
    data(
        &path,
        &["init", "--demo", "--profile", profile, "--as-of", as_of],
    )?;
    let company = "demo-book-2";
    assert_agrees_with_document_aging(&path, company, "1100", "invoice", as_of)?;
    assert_agrees_with_document_aging(&path, company, "2100", "bill", as_of)?;
    let aging = Aging::run(&path, company, "1100", as_of, &[])?;
    assert_eq!(
        aged_receivables(&path, company, as_of)?,
        aging.aged_over_30()?
    );
    Ok(())
}

/// Books with typed invoices for two customers, allocated payments and a
/// credit note.
struct Books {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Books {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("books.db");
        let books = Self { _dir: dir, path };
        books.run(&["init"])?;
        books.run(&["company", "create", "acme", "Acme"])?;
        for (code, title, kind) in [
            ("1000", "Cash", "asset"),
            ("1100", "Accounts Receivable", "asset"),
            ("4000", "Sales", "revenue"),
        ] {
            books.acme(&["account", "create", code, title, "--type", kind])?;
        }
        Ok(books)
    }

    fn run(&self, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        data(&self.path, args)
    }

    fn acme(&self, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let mut full = vec!["--company", "acme"];
        full.extend_from_slice(args);
        self.run(&full)
    }

    fn customer(&self, name: &str) -> Result<String, Box<dyn Error>> {
        let created = self.acme(&[
            "counterparty",
            "create",
            "--name",
            name,
            "--role",
            "customer",
            "--payment-terms",
            "30",
        ])?;
        Ok(created["party"]["id"]
            .as_str()
            .ok_or("party id")?
            .to_owned())
    }

    /// Draft and issue an invoice; returns (document id, issue posting).
    fn invoice(
        &self,
        party: &str,
        number: &str,
        minor: u32,
        date: &str,
    ) -> Result<(String, i64), Box<dyn Error>> {
        let terms = json!({
            "kind":"invoice", "number":number, "counterparty_id":party, "control_account":"1100",
            "lines":[{"description":"Service", "quantity":"1", "unit_price_minor":minor, "account":"4000"}],
        })
        .to_string();
        let drafted = self.acme(&["document", "draft", "--terms", &terms])?;
        let id = drafted["record"]["id"]
            .as_str()
            .ok_or("document id")?
            .to_owned();
        let issued = self.acme(&["document", "issue", &id, "--date", date])?;
        Ok((id, int(&issued["record"]["issued"]["posting_id"])?))
    }

    /// Post a customer payment and associate it with the customer.
    fn payment(&self, party: &str, major: &str, date: &str) -> Result<String, Box<dyn Error>> {
        let debit = format!("1000:{major}");
        let credit = format!("1100:{major}");
        let posted = self.acme(&[
            "txn", "post", "-d", "Payment", "--date", date, "--debit", &debit, "--credit", &credit,
        ])?;
        let id = posted["id"].to_string();
        self.acme(&["counterparty", "associate", party, &id])?;
        Ok(id)
    }

    fn allocate(
        &self,
        payment: &str,
        date: &str,
        allocations: &Value,
    ) -> Result<Value, Box<dyn Error>> {
        self.acme(&[
            "document",
            "allocate",
            payment,
            "--date",
            date,
            "--allocations",
            &allocations.to_string(),
        ])
    }
}

#[test]
fn allocated_payments_split_partial_and_credited_invoices_agree_with_document_aging() -> TestResult
{
    let books = Books::new()?;
    let clearwater = books.customer("Clearwater")?;
    let birch = books.customer("Birch")?;
    let (inv_1, post_1) = books.invoice(&clearwater, "INV-1", 10_000, "2026-01-01")?;
    let (inv_2, post_2) = books.invoice(&clearwater, "INV-2", 7_000, "2026-01-02")?;
    let (inv_3, post_3) = books.invoice(&birch, "INV-3", 5_000, "2026-01-03")?;
    let (inv_4, post_4) = books.invoice(&birch, "INV-4", 4_000, "2026-03-01")?;

    // One payment split across two invoices: INV-1 partly, INV-2 fully less
    // the credit note below.
    let split = books.payment(&clearwater, "110", "2026-02-06")?;
    books.allocate(
        &split,
        "2026-02-06",
        &json!([{"document_id":inv_1, "amount_minor":5000},
                {"document_id":inv_2, "amount_minor":6000}]),
    )?;
    let credit = json!({"document_id":inv_2, "number":"CN-1", "line":1,
        "amount_minor":1000, "date":"2026-02-07"})
    .to_string();
    books.acme(&["document", "credit", "--credit", &credit])?;
    // A Birch payment first allocated to the wrong invoice, revoked and
    // reallocated: INV-4 is partly paid and INV-3 stays open.
    let birch_pay = books.payment(&birch, "30", "2026-03-05")?;
    let wrong = books.allocate(
        &birch_pay,
        "2026-03-05",
        &json!([{"document_id":inv_3, "amount_minor":3000}]),
    )?;
    let wrong_id = wrong["items"][0]["id"].as_str().ok_or("allocation id")?;
    books.acme(&["document", "revoke", wrong_id, "--date", "2026-03-06"])?;
    books.allocate(
        &birch_pay,
        "2026-03-06",
        &json!([{"document_id":inv_4, "amount_minor":3000}]),
    )?;

    let as_of = "2026-03-31";
    let documents =
        assert_agrees_with_document_aging(&books.path, "acme", "1100", "invoice", as_of)?;
    let expected: BTreeMap<i64, i64> = [(post_1, 5_000), (post_3, 5_000), (post_4, 1_000)]
        .into_iter()
        .collect();
    assert_eq!(documents, expected);
    assert!(!documents.contains_key(&post_2));

    let aging = Aging::run(&books.path, "acme", "1100", as_of, &[])?;
    // Two payments and the credit note, all by allocation.
    assert_eq!(aging.tally("allocated")?, (3, 15_000));
    assert_eq!(aging.tally("linked")?, (0, 0));
    assert_eq!(aging.tally("fifo")?, (0, 0));
    // The revoked allocation is reported; the payment's other allocation
    // covers it.
    assert_eq!(
        aging.unmatched()?,
        [(
            "allocation_reversed".to_owned(),
            "allocation".to_owned(),
            "allocation".to_owned()
        )]
    );
    let entry = &aging.data["unmatched_links"][0];
    assert_eq!(entry["link"], "INV-3");
    assert_eq!(entry["allocation"]["document_number"], "INV-3");
    assert_eq!(entry["allocation"]["status"], "reversed");
    assert_eq!(entry["allocation"]["amount"], 3000);
    assert_eq!(entry["resolved"]["resolved_by"], "allocation");
    // The applied entries name the allocation.
    let partly = aging
        .items()?
        .into_iter()
        .find(|item| item["transaction_id"] == post_1)
        .ok_or("INV-1 open")?;
    assert_eq!(partly["applied"][0]["by"], "allocation");
    assert_eq!(partly["applied"][0]["amount"], 5000);

    // Before the revocation, the first allocation applied to INV-3.
    let earlier = Aging::run(&books.path, "acme", "1100", "2026-03-05", &[])?;
    assert_eq!(
        earlier.open()?.get(&post_3),
        document_open(&books.path, "acme", "2026-03-05", "invoice")?.get(&post_3)
    );
    assert_eq!(earlier.open()?.get(&post_3), Some(&2_000));

    assert_formats_name_allocations(&books.path, as_of, &split)
}

/// CSV and table name allocations too.
fn assert_formats_name_allocations(path: &Path, as_of: &str, split: &str) -> TestResult {
    let csv = text_report(path, "csv", as_of, &["--detail"])?;
    assert!(
        csv.lines().next().is_some_and(|header| header
            .contains("net,allocated_settlements,allocated_amount,linked_settlements")),
        "{csv}"
    );
    assert!(csv.contains(&format!("{split}:5000:allocation")), "{csv}");
    let table = text_report(path, "table", as_of, &[])?;
    assert!(
        table.contains("3 settlements (150.00) applied by document allocation"),
        "{table}"
    );
    Ok(())
}

#[test]
fn an_overpayment_beyond_its_allocations_is_unapplied_credit_like_document_aging() -> TestResult {
    let books = Books::new()?;
    let clearwater = books.customer("Clearwater")?;
    let (inv_1, _) = books.invoice(&clearwater, "INV-1", 10_000, "2026-01-01")?;
    let (inv_2, _) = books.invoice(&clearwater, "INV-2", 7_000, "2026-01-02")?;
    let pay = books.payment(&clearwater, "180", "2026-02-06")?;
    let applied = books.allocate(
        &pay,
        "2026-02-06",
        &json!([{"document_id":inv_1, "amount_minor":10000},
                {"document_id":inv_2, "amount_minor":7000}]),
    )?;
    assert_eq!(applied["unapplied_minor"], 1_000);
    let as_of = "2026-03-31";
    assert!(document_open(&books.path, "acme", as_of, "invoice")?.is_empty());
    for extra in [&["--group-by-counterparty"][..], &[]] {
        let aging = Aging::run(&books.path, "acme", "1100", as_of, extra)?;
        assert!(aging.open()?.is_empty(), "{}", aging.data);
        assert_eq!(int(&aging.data["totals"]["unapplied_credit"])?, 1_000);
        assert_eq!(aging.tally("allocated")?, (1, 17_000));
        aging.assert_ties_out()?;
    }
    Ok(())
}

#[test]
fn allocations_not_in_force_at_the_as_of_date_are_reported() -> TestResult {
    let books = Books::new()?;
    let clearwater = books.customer("Clearwater")?;
    let (inv_1, post_1) = books.invoice(&clearwater, "INV-1", 10_000, "2026-01-01")?;
    // Paid in January, allocated in February.
    let pay = books.payment(&clearwater, "40", "2026-01-20")?;
    books.allocate(
        &pay,
        "2026-02-10",
        &json!([{"document_id":inv_1, "amount_minor":4000}]),
    )?;
    let january = Aging::run(&books.path, "acme", "1100", "2026-01-31", &[])?;
    assert_eq!(
        january.unmatched()?,
        [(
            "allocated_after_as_of".to_owned(),
            "allocation".to_owned(),
            "fifo".to_owned()
        )]
    );
    assert_eq!(
        january.data["unmatched_links"][0]["allocation"]["status"],
        "after_as_of"
    );
    // Not yet allocated, the payment was applied oldest-first.
    assert_eq!(january.tally("fifo")?, (1, 4_000));
    let february = Aging::run(&books.path, "acme", "1100", "2026-02-28", &[])?;
    assert!(february.unmatched()?.is_empty(), "{}", february.data);
    assert_eq!(february.tally("allocated")?, (1, 4_000));
    assert_eq!(february.open()?.get(&post_1), Some(&6_000));

    // FIFO ignores allocations and says so.
    let table = text_report(&books.path, "table", "2026-02-28", &["--method", "fifo"])?;
    assert!(
        table.contains("--method fifo ignores document allocations and links"),
        "{table}"
    );
    assert!(
        table.contains("document allocations and links are ignored"),
        "{table}"
    );
    Ok(())
}

#[test]
fn an_allocation_to_an_invoice_on_another_account_is_reported_not_applied() -> TestResult {
    let books = Books::new()?;
    books.acme(&[
        "account",
        "create",
        "1200",
        "Other Receivables",
        "--type",
        "asset",
    ])?;
    let clearwater = books.customer("Clearwater")?;
    let (inv_1, post_1) = books.invoice(&clearwater, "INV-1", 10_000, "2026-01-01")?;
    let pay = books.payment(&clearwater, "40", "2026-01-20")?;
    books.allocate(
        &pay,
        "2026-01-20",
        &json!([{"document_id":inv_1, "amount_minor":4000}]),
    )?;
    // The same payment amount also moved on 1200 (a journal reclass).
    books.acme(&[
        "txn",
        "post",
        "-d",
        "Reclass",
        "--date",
        "2026-01-21",
        "--debit",
        "1100:5",
        "--credit",
        "1200:5",
    ])?;
    let other = Aging::run(&books.path, "acme", "1200", "2026-01-31", &[])?;
    // The 1200 settlement has no allocation; nothing to report.
    assert!(other.unmatched()?.is_empty(), "{}", other.data);
    let aging = Aging::run(&books.path, "acme", "1100", "2026-01-31", &[])?;
    assert_eq!(aging.open()?.get(&post_1), Some(&6_000));
    Ok(())
}
