//! Regressions for Mozap Cases 03 and 06 CLI bugs.

use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use assert_cmd::cargo::CommandCargoExt;
use serde_json::Value;
use tempfile::{TempDir, tempdir};

type TestResult = Result<(), Box<dyn Error>>;

struct Books {
    _dir: TempDir,
    path: PathBuf,
}

fn bk(path: &Path) -> Result<Command, Box<dyn Error>> {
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

impl Books {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("books.db");
        let books = Self { _dir: dir, path };
        books.ok(&["init"])?;
        books.ok(&["company", "create", "llc", "LLC"])?;
        for (code, name, kind, tax) in [
            ("1000", "Checking", "asset", None),
            ("1200", "Equipment", "asset", None),
            ("1210", "Accumulated depreciation", "asset", None),
            ("2100", "Credit card", "liability", None),
            ("4000", "Rent income", "revenue", Some("sched-c:1")),
            ("5000", "Office", "expense", Some("sched-c:18")),
            ("5100", "Depreciation", "expense", None),
            ("9000", "Suspense", "asset", None),
        ] {
            let mut args = vec![
                "--company",
                "llc",
                "account",
                "create",
                code,
                name,
                "--type",
                kind,
            ];
            if let Some(tag) = tax {
                args.extend(["--default-tax-category", tag]);
            }
            books.ok(&args)?;
        }
        Ok(books)
    }

    fn ok(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = bk(&self.path)?.args(args).output()?;
        if !output.status.success() {
            return Err(format!("{args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    fn data(&self, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(args);
        Ok(serde_json::from_str::<Value>(&self.ok(&json_args)?)?["data"].clone())
    }

    fn post(
        &self,
        description: &str,
        date: &str,
        debit: &str,
        credit: &str,
        extra: &[&str],
    ) -> Result<Value, Box<dyn Error>> {
        let mut args = vec![
            "--company",
            "llc",
            "txn",
            "post",
            "-d",
            description,
            "--date",
            date,
            "--debit",
            debit,
            "--credit",
            credit,
        ];
        args.extend_from_slice(extra);
        self.data(&args)
    }

    fn with_clearing() -> Result<Self, Box<dyn Error>> {
        let books = Self::new()?;
        books.ok(&["--company", "llc", "account", "classify", "1000", "cash"])?;
        books.ok(&[
            "--company",
            "llc",
            "account",
            "create",
            "1050",
            "Transfers clearing",
            "--type",
            "asset",
        ])?;
        Ok(books)
    }

    fn vendor(&self, name: &str) -> Result<String, Box<dyn Error>> {
        let created = self.data(&[
            "--company",
            "llc",
            "counterparty",
            "create",
            "--name",
            name,
            "--role",
            "vendor",
        ])?;
        Ok(created["party"]["id"].as_str().ok_or("party")?.to_owned())
    }

    fn review(
        &self,
        posting: &Value,
        party: &str,
        cents: i64,
        service_use: &str,
    ) -> Result<Value, Box<dyn Error>> {
        let review = serde_json::json!({
            "posting_id": posting,
            "party": party,
            "amount_minor": cents,
            "source": {"kind": "direct_payment", "account": "1000"},
            "method": "direct",
            "service_use": service_use,
            "backup_withholding": false,
            "reason": "source_reviewed"
        });
        self.data(&[
            "--company",
            "llc",
            "contractor-tax",
            "review",
            "--payment",
            &review.to_string(),
        ])
    }

    fn clear_card(&self, reference: &str, date: &str) -> Result<Value, Box<dyn Error>> {
        self.data(&[
            "--company",
            "llc",
            "txn",
            "clear",
            "--reference",
            reference,
            "--account",
            "2100",
            "--date",
            date,
            "--statement",
            "VISA-03",
        ])
    }

    fn report_1099(&self, year: &str) -> Result<Value, Box<dyn Error>> {
        self.data(&[
            "--company",
            "llc",
            "report",
            "1099",
            "--from",
            &format!("{year}-01-01"),
            "--to",
            &format!("{year}-12-31"),
            "--threshold",
            "0",
        ])
    }

    fn vendors(&self, year: &str) -> Result<Vec<String>, Box<dyn Error>> {
        Ok(self.report_1099(year)?["vendors"]
            .as_array()
            .ok_or("vendors")?
            .iter()
            .filter_map(|row| row["payee"].as_str().map(str::to_owned))
            .collect())
    }
}

fn tax_debit(summary: &Value, category: &str) -> Result<i64, Box<dyn Error>> {
    summary
        .as_array()
        .ok_or("tax summary")?
        .iter()
        .find(|row| row["tax_category"] == category)
        .and_then(|row| row["debit_total"].as_i64())
        .ok_or_else(|| format!("missing {category}").into())
}

#[test]
fn recategorize_to_account_inherits_destination_default_tax_category() -> TestResult {
    let books = Books::new()?;
    let imported = books.post("Imported office", "2026-03-01", "9000:80", "1000:80", &[])?;
    books.data(&[
        "--company",
        "llc",
        "txn",
        "recategorize",
        "--id",
        &imported["id"].to_string(),
        "--from-account",
        "9000",
        "--to-account",
        "5000",
    ])?;
    let summary = books.data(&[
        "--company",
        "llc",
        "report",
        "tax-summary",
        "--from",
        "2026-01-01",
        "--to",
        "2026-12-31",
    ])?;
    assert_eq!(tax_debit(&summary, "sched-c:18")?, 8_000);

    let split_source = books.post("Imported split", "2026-03-02", "9000:50", "1000:50", &[])?;
    books.data(&[
        "--company",
        "llc",
        "txn",
        "recategorize",
        "--id",
        &split_source["id"].to_string(),
        "--from-account",
        "9000",
        "--split",
        "5000:30",
        "--split",
        "5100:20",
    ])?;
    let after_split = books.data(&[
        "--company",
        "llc",
        "report",
        "tax-summary",
        "--from",
        "2026-01-01",
        "--to",
        "2026-12-31",
    ])?;
    assert_eq!(tax_debit(&after_split, "sched-c:18")?, 11_000);
    Ok(())
}

fn seed_1099_books() -> Result<Books, Box<dyn Error>> {
    let books = Books::new()?;
    books.post(
        "Customer receipt",
        "2025-02-01",
        "1000:900",
        "4000:900",
        &["--meta", "payee=Tenant Deposit"],
    )?;
    books.post(
        "Card purchase",
        "2025-03-01",
        "5000:800",
        "2100:800",
        &["--meta", "payee=Card Vendor"],
    )?;
    books.post(
        "ACH ACME LLC 123",
        "2025-04-01",
        "5000:700",
        "1000:700",
        &[
            "--meta",
            "payee=ACH ACME LLC 123",
            "--meta",
            "vendor_id=acme-llc",
        ],
    )?;
    books.post(
        "ACME LLC PAYMENT",
        "2025-05-01",
        "5000:50",
        "1000:50",
        &[
            "--meta",
            "payee=ACME LLC PAYMENT",
            "--meta",
            "vendor_id=acme-llc",
        ],
    )?;
    books.post(
        "Small vendor",
        "2025-06-01",
        "5000:650",
        "1000:650",
        &["--meta", "payee=Small Vendor"],
    )?;
    books.post(
        "Next year vendor",
        "2026-06-01",
        "5000:1500",
        "1000:1500",
        &["--meta", "payee=Next Year Vendor"],
    )?;
    Ok(books)
}

#[test]
fn report_1099_filters_outflows_groups_vendors_and_uses_year_threshold() -> TestResult {
    let books = seed_1099_books()?;

    let year_2025 = books.data(&[
        "--company",
        "llc",
        "report",
        "1099",
        "--from",
        "2025-01-01",
        "--to",
        "2025-12-31",
        "--threshold",
        "0",
    ])?;
    let vendors_2025 = year_2025["vendors"].as_array().ok_or("vendors")?;
    assert!(
        vendors_2025
            .iter()
            .all(|row| row["payee"] != "Tenant Deposit" && row["payee"] != "Card Vendor")
    );
    let acme = vendors_2025
        .iter()
        .find(|row| row["payee"] == "ACH ACME LLC 123")
        .ok_or("vendor_id group")?;
    assert_eq!(acme["total"], 75_000);
    assert_eq!(acme["payment_count"], 2);

    let default_2025 = books.data(&[
        "--company",
        "llc",
        "report",
        "1099",
        "--from",
        "2025-01-01",
        "--to",
        "2025-12-31",
    ])?;
    assert_eq!(default_2025["threshold"], 60_000);
    assert!(
        default_2025["vendors"]
            .as_array()
            .ok_or("vendors")?
            .iter()
            .any(|row| row["payee"] == "Small Vendor")
    );

    let default_2026 = books.data(&[
        "--company",
        "llc",
        "report",
        "1099",
        "--from",
        "2026-01-01",
        "--to",
        "2026-12-31",
    ])?;
    assert_eq!(default_2026["threshold"], 200_000);
    assert_eq!(default_2026["vendors"].as_array().map(Vec::len), Some(0));
    Ok(())
}

#[test]
fn report_1099_leaves_out_money_from_customers() -> TestResult {
    let books = Books::new()?;
    books.ok(&[
        "--company",
        "llc",
        "account",
        "create",
        "1100",
        "Accounts receivable",
        "--type",
        "asset",
    ])?;
    let vendors = || -> Result<Vec<String>, Box<dyn Error>> {
        let report = books.data(&[
            "--company",
            "llc",
            "report",
            "1099",
            "--from",
            "2025-01-01",
            "--to",
            "2025-12-31",
            "--threshold",
            "0",
        ])?;
        Ok(report["vendors"]
            .as_array()
            .ok_or("vendors")?
            .iter()
            .filter_map(|row| row["payee"].as_str().map(str::to_owned))
            .collect())
    };
    for (name, role) in [("Client Co", "customer"), ("Casey Builder", "vendor")] {
        let party = books.data(&[
            "--company",
            "llc",
            "counterparty",
            "create",
            "--name",
            name,
            "--role",
            role,
        ])?;
        // The receipt and the equipment payment have the same account types.
        let (debit, credit) = if role == "customer" {
            ("1000:5000", "1100:5000")
        } else {
            ("1200:700", "1000:700")
        };
        let posted = books.post(name, "2025-02-10", debit, credit, &[])?;
        books.data(&[
            "--company",
            "llc",
            "counterparty",
            "associate",
            party["party"]["id"].as_str().ok_or("party")?,
            &posted["id"].to_string(),
        ])?;
    }
    assert_eq!(vendors()?, ["Casey Builder"]);

    // A payee annotation alone cannot show direction until cash is classified.
    books.post(
        "Invoice paid",
        "2025-03-10",
        "1000:800",
        "1100:800",
        &["--meta", "payee=Walk-in Client"],
    )?;
    books.ok(&["--company", "llc", "account", "classify", "1000", "cash"])?;
    assert_eq!(vendors()?, ["Casey Builder"]);
    Ok(())
}

#[test]
fn contractor_tax_accepts_masked_w9_profiles_and_rent() -> TestResult {
    let books = Books::new()?;
    books.ok(&["--company", "llc", "account", "classify", "1000", "cash"])?;
    let party = books.data(&[
        "--company",
        "llc",
        "counterparty",
        "create",
        "--name",
        "Casey Landlord",
        "--role",
        "vendor",
    ])?["party"]["id"]
        .as_str()
        .ok_or("party")?
        .to_owned();
    let profile = books.data(&[
        "--company",
        "llc",
        "contractor-tax",
        "profile",
        &party,
        "--classification",
        "individual",
        "--w9-status",
        "masked",
    ])?;
    assert_eq!(profile["w9_status"], "masked");
    assert_eq!(profile["classification"], "individual");

    let rent = books.post("Office rent", "2025-07-01", "5000:900", "1000:900", &[])?;
    let review = serde_json::json!({
        "posting_id": rent["id"],
        "party": party,
        "amount_minor": 90_000,
        "source": {"kind": "direct_payment", "account": "1000"},
        "method": "direct",
        "service_use": "rent",
        "backup_withholding": false,
        "reason": "source_reviewed"
    });
    books.data(&[
        "--company",
        "llc",
        "contractor-tax",
        "review",
        "--payment",
        &review.to_string(),
    ])?;
    let worksheet = books.data(&[
        "--company",
        "llc",
        "contractor-tax",
        "worksheet",
        "--year",
        "2025",
    ])?;
    assert_eq!(worksheet["totals"]["misc_rent_minor"], 90_000);
    let row = worksheet["parties"]
        .as_array()
        .ok_or("parties")?
        .iter()
        .find(|row| row["party"] == party)
        .ok_or("party total")?;
    assert_eq!(row["missing_w9"], false);
    assert_eq!(row["meets_misc_threshold"], true);
    assert!(
        worksheet["evidence"]
            .as_array()
            .ok_or("evidence")?
            .iter()
            .any(|row| row["reason"] == "eligible_rent")
    );
    Ok(())
}

#[test]
fn contractor_tax_reports_vendors_with_unknown_classification() -> TestResult {
    let books = Books::new()?;
    books.ok(&["--company", "llc", "account", "classify", "1000", "cash"])?;
    let party = books.vendor("Trenching LLC")?;
    books.data(&[
        "--company",
        "llc",
        "contractor-tax",
        "profile",
        &party,
        "--classification",
        "unknown",
        "--w9-status",
        "missing",
    ])?;
    let paid = books.post("Trenching", "2026-06-01", "5000:2840", "1000:2840", &[])?;
    books.review(&paid["id"], &party, 284_000, "contractor_services")?;
    let worksheet = books.data(&[
        "--company",
        "llc",
        "contractor-tax",
        "worksheet",
        "--year",
        "2026",
    ])?;
    assert_eq!(worksheet["totals"]["included_minor"], 284_000);
    assert_eq!(worksheet["totals"]["unresolved_minor"], 0);
    assert_eq!(worksheet["parties"][0]["meets_threshold"], true);
    assert_eq!(worksheet["parties"][0]["missing_w9"], true);
    assert_eq!(worksheet["evidence"][0]["reason"], "unknown_classification");
    Ok(())
}

#[test]
fn report_1099_leaves_out_card_payments_through_clearing() -> TestResult {
    let books = Books::with_clearing()?;
    for (vendor, amount) in [("Fastenal", "1000.75"), ("Verizon", "250")] {
        books.post(
            vendor,
            "2025-02-10",
            &format!("5000:{amount}"),
            &format!("2100:{amount}"),
            &["--meta", &format!("payee={vendor}")],
        )?;
    }
    // The year's last autopay reaches the card in the next year.
    for (withdrawn, received, amount) in [
        ("2025-03-18", "2025-03-20", "1250.75"),
        ("2025-12-31", "2026-01-02", "980"),
    ] {
        books.post(
            "VISA AUTOPAY",
            withdrawn,
            &format!("1050:{amount}"),
            &format!("1000:{amount}"),
            &["--meta", "payee=VISA AUTOPAY"],
        )?;
        books.post(
            "PAYMENT - THANK YOU",
            received,
            &format!("2100:{amount}"),
            &format!("1050:{amount}"),
            &[
                "--reference",
                &format!("CARD-{received}"),
                "--meta",
                "payee=PAYMENT - THANK YOU",
            ],
        )?;
    }
    // Nothing shows yet that the liability is the company's own card.
    assert_eq!(
        books.vendors("2025")?,
        ["PAYMENT - THANK YOU", "VISA AUTOPAY"]
    );
    books.clear_card("CARD-2025-03-20", "2025-03-20")?;
    assert_eq!(books.vendors("2025")?, Vec::<String>::new());
    assert_eq!(books.vendors("2026")?, Vec::<String>::new());
    let left_out = &books.report_1099("2025")?["left_out"];
    let autopay = left_out
        .as_array()
        .ok_or("left out")?
        .iter()
        .find(|row| row["payee"] == "VISA AUTOPAY")
        .ok_or("autopay")?;
    assert_eq!(autopay["reason"], "card_or_loan_payment");
    assert_eq!(autopay["payment_count"], 2);
    assert_eq!(autopay["total"], 223_075);

    // Two payees could have funded the card, so both stay.
    books.post(
        "Uncategorized check",
        "2025-03-19",
        "1050:1250.75",
        "1000:1250.75",
        &["--meta", "payee=Corner Welding"],
    )?;
    assert_eq!(books.vendors("2025")?, ["Corner Welding", "VISA AUTOPAY"]);
    Ok(())
}

#[test]
fn report_1099_keeps_named_vendors_paid_through_clearing() -> TestResult {
    let books = Books::with_clearing()?;
    let vendor = ["--meta", "payee=Casey Builder", "--meta", "vendor_id=casey"];
    books.post("Casey", "2025-03-18", "1050:700", "1000:700", &vendor)?;
    books.post("Bill paid", "2025-03-18", "2100:700", "1050:700", &[])?;
    assert_eq!(books.vendors("2025")?, ["Casey Builder"]);
    Ok(())
}

#[test]
fn report_1099_keeps_prepaid_vendors_whose_bill_is_settled_from_the_advance() -> TestResult {
    let named = ["--meta", "payee=Jane Doe"];
    // Each case weakens the evidence that the advance paid a vendor's bill.
    for (bill_debit, bill_meta, applied_meta) in [
        ("5000:3000", &named[..], &named[..]),
        ("5000:3000", &named[..], &[][..]),
        (
            "5000:3000",
            &["--meta", "payee=J. Doe Consulting"][..],
            &[][..],
        ),
        ("1200:3000", &["--meta", "payee=JANE  DOE"][..], &[][..]),
        ("1200:3000", &named[..], &named[..]),
    ] {
        let books = Books::with_clearing()?;
        books.post("Advance", "2025-03-03", "1050:3000", "1000:3000", &named)?;
        books.post("Bill", "2025-03-05", bill_debit, "2100:3000", bill_meta)?;
        books.post(
            "Advance applied",
            "2025-03-06",
            "2100:3000",
            "1050:3000",
            applied_meta,
        )?;
        let report = books.report_1099("2025")?;
        assert_eq!(report["vendors"][0]["payee"], "Jane Doe", "{bill_meta:?}");
        assert_eq!(report["vendors"][0]["total"], 300_000);
        assert_eq!(report["vendors"].as_array().map(Vec::len), Some(1));
    }

    // Nothing links the vendor, and the bill differs in amount and payee.
    let books = Books::with_clearing()?;
    books.post("Advance", "2025-03-03", "1050:3000", "1000:3000", &named)?;
    books.post(
        "Bill",
        "2025-03-05",
        "5000:5000",
        "2100:5000",
        &["--meta", "payee=J. Doe Consulting"],
    )?;
    books.post("Applied", "2025-03-06", "2100:3000", "1050:3000", &[])?;
    assert_eq!(books.vendors("2025")?, ["Jane Doe"]);

    // The vendor stays when only the settlement names her.
    let books = Books::with_clearing()?;
    let funding = ["--meta", "payee=ONLINE TRANSFER"];
    books.post("Funding", "2025-03-03", "1050:3000", "1000:3000", &funding)?;
    books.post("Bill", "2025-03-05", "5000:3000", "2100:3000", &named)?;
    books.post("Paid", "2025-03-06", "2100:3000", "1050:3000", &named)?;
    assert!(books.vendors("2025")?.contains(&"Jane Doe".to_owned()));
    Ok(())
}

#[test]
fn report_1099_counts_a_bill_paid_from_an_advance_that_did_not_count() -> TestResult {
    let named = ["--meta", "payee=Jane Doe"];
    let seed = |books: &Books| -> Result<Value, Box<dyn Error>> {
        let advance = books.post("Advance", "2025-03-03", "1050:3000", "1000:3000", &named)?;
        books.post("Bill", "2025-03-05", "5000:3000", "2100:3000", &named)?;
        books.post("Applied", "2025-03-06", "2100:3000", "1050:3000", &named)?;
        Ok(advance["id"].clone())
    };
    let counts_once = |books: &Books, reason: &str| -> TestResult {
        let report = books.report_1099("2025")?;
        assert_eq!(report["vendors"][0]["payee"], "Jane Doe");
        assert_eq!(report["vendors"][0]["total"], 300_000);
        let left_out = report["left_out"].as_array().ok_or("left out")?;
        assert!(left_out.iter().any(|row| row["reason"] == reason));
        assert!(
            left_out
                .iter()
                .all(|row| row["reason"] != "advance_applied")
        );
        Ok(())
    };

    let books = Books::with_clearing()?;
    let advance = seed(&books)?;
    let other = books.post("Savings", "2025-03-20", "1210:3000", "1050:3000", &[])?;
    books.data(&[
        "--company",
        "llc",
        "txn",
        "link",
        &advance.to_string(),
        &other["id"].to_string(),
        "--kind",
        "transfer",
    ])?;
    counts_once(&books, "linked_transfer")?;

    // A refundable deposit pays nobody until it settles a bill.
    let books = Books::with_clearing()?;
    let deposit = seed(&books)?;
    let jane = books.vendor("Jane Doe")?;
    books.data(&[
        "--company",
        "llc",
        "counterparty",
        "associate",
        &jane,
        &deposit.to_string(),
    ])?;
    books.review(&deposit, &jane, 300_000, "outside_box_one")?;
    counts_once(&books, "outside_box_one")?;

    // An advance by card stays with the card company's 1099-K.
    let books = Books::with_clearing()?;
    let by_card = ["--meta", "payee=Jane Doe", "--meta", "payment_method=card"];
    books.post("Advance", "2025-03-03", "1050:3000", "1000:3000", &by_card)?;
    books.post("Applied", "2025-03-06", "2100:3000", "1050:3000", &named)?;
    let report = books.report_1099("2025")?;
    assert_eq!(report["vendors"], serde_json::json!([]));
    assert_eq!(report["left_out"][0]["reason"], "card_or_processor");
    assert_eq!(report["left_out"][0]["payment_count"], 2);
    Ok(())
}

#[test]
fn report_1099_honors_transfer_links_and_reviews() -> TestResult {
    let books = Books::with_clearing()?;
    let out = books.post(
        "To savings",
        "2025-02-03",
        "1050:5000",
        "1000:5000",
        &["--meta", "payee=ONLINE TRANSFER"],
    )?;
    let back = books.post("Savings", "2025-02-20", "1210:5000", "1050:5000", &[])?;
    let landlord = books.vendor("Yard Properties LLC")?;
    let deposit = books.post("Deposit", "2025-01-05", "1200:3400", "1000:3400", &[])?;
    let rent = books.post("Rent", "2025-01-06", "5000:1700", "1000:1700", &[])?;
    for posting in [&deposit, &rent] {
        books.data(&[
            "--company",
            "llc",
            "counterparty",
            "associate",
            &landlord,
            &posting["id"].to_string(),
        ])?;
    }
    assert_eq!(
        books.vendors("2025")?,
        ["ONLINE TRANSFER", "Yard Properties LLC"]
    );

    books.data(&[
        "--company",
        "llc",
        "txn",
        "link",
        &out["id"].to_string(),
        &back["id"].to_string(),
        "--kind",
        "transfer",
    ])?;
    books.review(&deposit["id"], &landlord, 340_000, "outside_box_one")?;
    books.review(&rent["id"], &landlord, 170_000, "rent")?;
    let report = books.report_1099("2025")?;
    let vendors = report["vendors"].as_array().ok_or("vendors")?;
    assert_eq!(vendors.len(), 1);
    assert_eq!(vendors[0]["payee"], "Yard Properties LLC");
    assert_eq!(vendors[0]["total"], 170_000);
    Ok(())
}

#[test]
fn report_1099_leaves_out_payments_to_a_reconciled_card() -> TestResult {
    let books = Books::with_clearing()?;
    books.post(
        "VISA PAYMENT",
        "2025-03-18",
        "2100:300",
        "1000:300",
        &["--reference", "VISA-03", "--meta", "payee=VISA PAYMENT"],
    )?;
    assert_eq!(books.vendors("2025")?, ["VISA PAYMENT"]);
    books.data(&[
        "--company",
        "llc",
        "txn",
        "clear",
        "--reference",
        "VISA-03",
        "--account",
        "2100",
        "--date",
        "2025-03-18",
    ])?;
    books.data(&[
        "--company",
        "llc",
        "reconcile",
        "statement",
        "--account",
        "2100",
        "--period-end",
        "2025-03-31",
        "--statement-ending-balance",
        "-300",
    ])?;
    assert_eq!(books.vendors("2025")?, Vec::<String>::new());
    Ok(())
}

/// Books with every way a payment can miss the vendor list.
fn seed_left_out(books: &Books) -> TestResult {
    let post = |payee: &str, debit: &str, credit: &str, extra: &[&str]| {
        let payee = format!("payee={payee}");
        let mut args = vec!["--meta", payee.as_str()];
        args.extend_from_slice(extra);
        books.post(&payee, "2025-05-01", debit, credit, &args)
    };
    post("Big Vendor", "5000:900", "1000:900", &[])?;
    post("Small Vendor", "5000:100", "1000:100", &[])?;
    post("Tenant", "1000:900", "4000:900", &[])?;
    post("Card Shop", "5000:80", "2100:80", &[])?;
    post(
        "Stripe Seller",
        "5000:70",
        "1000:70",
        &["--meta", "payment_method=card"],
    )?;
    post("Accrual", "2100:20", "5000:20", &[])?;
    post("Owner Paid", "5000:700", "3000:700", &[])?;
    books.post("Nameless", "2025-05-01", "5000:60", "1000:60", &[])?;
    let out = post("Savings", "1050:50", "1000:50", &[])?;
    let back = post("Savings back", "1210:50", "1050:50", &[])?;
    books.data(&[
        "--company",
        "llc",
        "txn",
        "link",
        &out["id"].to_string(),
        &back["id"].to_string(),
        "--kind",
        "transfer",
    ])?;
    let landlord = books.vendor("Landlord")?;
    let deposit = post("Check 2041", "1200:3400", "1000:3400", &[])?;
    books.data(&[
        "--company",
        "llc",
        "counterparty",
        "associate",
        &landlord,
        &deposit["id"].to_string(),
    ])?;
    books.review(&deposit["id"], &landlord, 340_000, "outside_box_one")?;
    Ok(())
}

#[test]
fn report_1099_names_every_payment_it_leaves_out() -> TestResult {
    let books = Books::with_clearing()?;
    books.ok(&[
        "--company",
        "llc",
        "account",
        "create",
        "3000",
        "Owner capital",
        "--type",
        "equity",
    ])?;
    seed_left_out(&books)?;
    let dates = ["--from", "2025-01-01", "--to", "2025-12-31"];
    let mut args = vec!["--company", "llc", "report", "1099"];
    args.extend(dates);
    let report = books.data(&args)?;
    let vendors = report["vendors"].as_array().ok_or("vendors")?;
    let listed: Vec<_> = vendors.iter().map(|row| &row["payee"]).collect();
    assert_eq!(listed, ["Big Vendor", "Owner Paid"]);
    let left_out = report["left_out"].as_array().ok_or("left out")?;
    let rows: Vec<_> = left_out
        .iter()
        .map(|row| {
            (
                row["payee"].as_str(),
                row["reason"].as_str(),
                row["total"].as_i64(),
            )
        })
        .collect();
    assert_eq!(
        rows,
        [
            (None, Some("no_payee"), Some(6_000)),
            (Some("Accrual"), Some("no_payment"), Some(2_000)),
            (Some("Card Shop"), Some("charged_to_liability"), Some(8_000)),
            (Some("Landlord"), Some("outside_box_one"), Some(340_000)),
            (Some("Savings"), Some("linked_transfer"), Some(5_000)),
            (Some("Savings back"), Some("linked_transfer"), Some(5_000)),
            (Some("Small Vendor"), Some("below_threshold"), Some(10_000)),
            (
                Some("Stripe Seller"),
                Some("card_or_processor"),
                Some(7_000)
            ),
            (Some("Tenant"), Some("money_received"), Some(90_000)),
        ]
    );
    // The bank's text stays findable under the linked party's name.
    assert_eq!(
        left_out[3]["recorded_payees"],
        serde_json::json!(["Check 2041"])
    );
    assert_eq!(
        vendors[0]["recorded_payees"],
        serde_json::json!(["Big Vendor"])
    );
    assert_eq!(left_out[6]["transaction_ids"], serde_json::json!([2]));
    assert_eq!(left_out[6]["total_display"], "100.00");
    let totals = report["left_out_totals"].as_array().ok_or("totals")?;
    let sum = |rows: &[Value], key: &str| rows.iter().filter_map(|row| row[key].as_i64()).sum();
    for key in ["payment_count", "total"] {
        let (listed, totaled): (i64, i64) = (sum(left_out, key), sum(totals, key));
        assert_eq!(listed, totaled, "{key}");
    }
    let linked = totals
        .iter()
        .find(|row| row["reason"] == "linked_transfer")
        .ok_or("linked transfer")?;
    assert_eq!(linked["payment_count"], 2);
    assert_eq!(linked["total_display"], "100.00");

    let table = books.ok(&args)?;
    assert!(table.contains("- vendor total under the threshold: 1 for 100.00"));
    args.extend(["--format", "csv"]);
    let csv = bk(&books.path)?.args(&args).output()?;
    assert_eq!(String::from_utf8(csv.stdout)?.trim().lines().count(), 3);
    assert!(String::from_utf8(csv.stderr)?.contains("linked transfer: 2 for 100.00"));
    Ok(())
}

#[test]
fn contractor_tax_review_names_unclassified_cash_accounts() -> TestResult {
    let unclassified = Books::new()?;
    let party_id = unclassified.data(&[
        "--company",
        "llc",
        "counterparty",
        "create",
        "--name",
        "Casey Landlord",
        "--role",
        "vendor",
    ])?["party"]["id"]
        .as_str()
        .ok_or("party")?
        .to_owned();
    let payment = unclassified.post(
        "Unclassified bank",
        "2025-07-02",
        "5000:100",
        "1000:100",
        &[],
    )?;
    let review = serde_json::json!({
        "posting_id": payment["id"],
        "party": party_id,
        "amount_minor": 10_000,
        "source": {"kind": "direct_payment", "account": "1000"},
        "method": "direct",
        "service_use": "contractor_services",
        "backup_withholding": false,
        "reason": "source_reviewed"
    });
    let failed = bk(&unclassified.path)?
        .args([
            "--json",
            "--company",
            "llc",
            "contractor-tax",
            "review",
            "--payment",
            &review.to_string(),
        ])
        .output()?;
    assert!(!failed.status.success());
    let message = String::from_utf8_lossy(&failed.stderr);
    assert!(
        message.contains("account classify") && message.contains("1000"),
        "{message}"
    );
    Ok(())
}

#[test]
fn fixed_asset_register_accepts_recategorized_acquisition() -> TestResult {
    let books = Books::new()?;
    let imported = books.post("Imported lathe", "2026-01-15", "9000:105", "1000:105", &[])?;
    let moved = books.data(&[
        "--company",
        "llc",
        "txn",
        "recategorize",
        "--id",
        &imported["id"].to_string(),
        "--from-account",
        "9000",
        "--to-account",
        "1200",
    ])?;
    let registered = books.data(&[
        "--company",
        "llc",
        "fixed-asset",
        "register",
        "--name",
        "Lathe",
        "--currency",
        "USD",
        "--acquired-on",
        "2026-01-15",
        "--in-service",
        "2026-01-15",
        "--cost-minor",
        "10500",
        "--salvage-minor",
        "0",
        "--life-months",
        "12",
        "--cost-account",
        "1200",
        "--accumulated-account",
        "1210",
        "--expense-account",
        "5100",
        "--acquisition-transaction",
        &imported["id"].to_string(),
    ])?;
    assert_eq!(registered["asset"]["acquisition_id"], moved["id"]);
    assert_eq!(
        books.data(&["--company", "llc", "verify"])?["status"],
        "healthy"
    );

    let rejected = bk(&books.path)?
        .args([
            "--json",
            "--company",
            "llc",
            "fixed-asset",
            "register",
            "--name",
            "Wrong date",
            "--currency",
            "USD",
            "--acquired-on",
            "2026-01-16",
            "--in-service",
            "2026-01-16",
            "--cost-minor",
            "10500",
            "--salvage-minor",
            "0",
            "--life-months",
            "12",
            "--cost-account",
            "1200",
            "--accumulated-account",
            "1210",
            "--expense-account",
            "5100",
            "--acquisition-transaction",
            &moved["id"].to_string(),
        ])
        .output()?;
    assert!(!rejected.status.success());
    let message = format!(
        "{}{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(
        message.contains("dated") || message.contains("already registered"),
        "{message}"
    );
    Ok(())
}

#[test]
fn loan_schedule_does_not_touch_cwd_database_and_survives_broken_pipe() -> TestResult {
    let dir = tempdir()?;
    let db = dir.path().join("beankeeper.db");
    let init = Command::cargo_bin("bk")?
        .current_dir(dir.path())
        .args(["--db", db.to_str().ok_or("db path")?, "init"])
        .output()?;
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );
    let before = fs::read(&db)?;
    let output = Command::cargo_bin("bk")?
        .current_dir(dir.path())
        .args([
            "loan",
            "schedule",
            "--principal",
            "12000",
            "--rate",
            "6",
            "--months",
            "12",
            "--currency",
            "USD",
        ])
        .env_remove("BEANKEEPER_DB")
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&db)?, before);

    let mut child = Command::cargo_bin("bk")?
        .current_dir(dir.path())
        .args([
            "loan",
            "schedule",
            "--principal",
            "200000",
            "--rate",
            "6",
            "--months",
            "360",
            "--currency",
            "USD",
        ])
        .env_remove("BEANKEEPER_DB")
        .stdout(Stdio::piped())
        .spawn()?;
    drop(child.stdout.take());
    let status = child.wait()?;
    assert!(
        status.success(),
        "broken pipe should exit cleanly: {status}"
    );
    Ok(())
}
