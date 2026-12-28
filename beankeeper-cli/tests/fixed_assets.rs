//! Fixed asset workflow tests through the public CLI.

use assert_cmd::cargo::CommandCargoExt;
use serde_json::Value;
use std::{
    path::Path,
    process::{Command, Output},
};
use tempfile::TempDir;

type TestError = Box<dyn std::error::Error>;

struct Ledger {
    dir: TempDir,
}

impl Ledger {
    fn run(&self, args: &[&str]) -> Result<Output, TestError> {
        Ok(Command::cargo_bin("bk")?
            .arg("--db")
            .arg(self.dir.path().join("books.db"))
            .args(["--company", "acme", "--json"])
            .args(args)
            .output()?)
    }

    fn data(&self, args: &[&str]) -> Result<Value, TestError> {
        let out = self.run(args)?;
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let envelope: Value = serde_json::from_slice(&out.stdout)?;
        Ok(envelope["data"].clone())
    }

    fn new() -> Result<Self, TestError> {
        let ledger = Self {
            dir: tempfile::tempdir()?,
        };
        ledger.data(&["init"])?;
        ledger.data(&["company", "create", "acme", "Acme"])?;
        for (code, name, ty) in [
            ("1000", "Cash", "asset"),
            ("1200", "Equipment", "asset"),
            ("1210", "Accumulated depreciation", "asset"),
            ("5100", "Depreciation", "expense"),
            ("5900", "Disposal loss", "expense"),
            ("4900", "Disposal gain", "revenue"),
            ("3000", "Equity", "equity"),
        ] {
            ledger.data(&["account", "create", code, name, "--type", ty])?;
        }
        Ok(ledger)
    }

    fn path(&self, name: &str) -> impl AsRef<Path> {
        self.dir.path().join(name)
    }
}

const REGISTER: &[&str] = &[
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
    "105",
    "--salvage-minor",
    "5",
    "--life-months",
    "3",
    "--cost-account",
    "1200",
    "--accumulated-account",
    "1210",
    "--expense-account",
    "5100",
    "--offset-account",
    "1000",
    "--reference",
    "lathe-purchase",
];

#[test]
fn fixed_asset_lifecycle_reconciles_and_restores() -> Result<(), TestError> {
    let ledger = Ledger::new()?;
    let issued = ledger.data(REGISTER)?;
    let id = issued["asset"]["id"].as_str().ok_or("fixed asset id")?;
    assert!(id.starts_with("asset_"));
    assert_eq!(ledger.data(REGISTER)?["asset"]["id"], id);
    let projected = ledger.data(&["fixed-asset", "preview", id, "--through", "2026-03-31"])?;
    assert_eq!(projected[0]["amount"], 33);
    assert_eq!(projected[0]["date"], "2026-02-28");
    assert_eq!(projected[1]["amount"], 33);
    let posted = ledger.data(&["fixed-asset", "depreciate", id, "--through", "2026-02-28"])?;
    assert!(posted[0]["transaction_id"].is_number());
    assert_eq!(
        ledger.data(&["fixed-asset", "depreciate", id, "--through", "2026-02-28"])?,
        serde_json::json!([])
    );
    let archive = ledger.path("before-disposal.db");
    let archive = archive.as_ref().to_str().ok_or("backup path")?;
    ledger.data(&["backup", "--output", archive])?;
    let sale = [
        "fixed-asset",
        "dispose",
        id,
        "--date",
        "2026-03-12",
        "--proceeds-minor",
        "75",
        "--proceeds-account",
        "1000",
        "--gain-account",
        "4900",
        "--loss-account",
        "5900",
    ];
    let sold = ledger.data(&sale)?;
    assert_eq!(sold["book_value"], 0);
    assert_eq!(sold["disposal_gain_loss"], 3);
    assert_eq!(ledger.data(&sale)?, sold);
    let past = ledger.data(&["fixed-asset", "show", id, "--as-of", "2026-02-28"])?;
    assert_eq!(past["book_value"], 72);
    let register = ledger.data(&["fixed-asset", "list", "--as-of", "2026-04-01"])?;
    assert_eq!(register["rollforward"]["disposed_book_value_minor"], 72);
    assert_eq!(register["rollforward"]["ending_book_value_minor"], 0);
    for control in register["control_accounts"]
        .as_array()
        .ok_or("control accounts")?
    {
        assert_eq!(control["difference_minor"], 0);
    }
    assert_eq!(ledger.data(&["verify"])?["status"], "healthy");
    let reversed = ledger.run(&["txn", "reverse", &posted[0]["transaction_id"].to_string()])?;
    assert!(!reversed.status.success());
    let failure = format!(
        "{}{}",
        String::from_utf8_lossy(&reversed.stdout),
        String::from_utf8_lossy(&reversed.stderr)
    );
    assert!(
        failure.contains("fixed asset movements cannot be reversed"),
        "{failure}"
    );
    ledger.data(&["restore", "--input", archive])?;
    let restored = ledger.data(&["fixed-asset", "show", id, "--as-of", "2026-04-01"])?;
    assert_eq!(restored["book_value"], 72);
    assert_eq!(restored["movements"].as_array().map(Vec::len), Some(1));
    assert_eq!(ledger.data(&["verify"])?["status"], "healthy");
    Ok(())
}

#[test]
fn existing_opening_acquisition_and_locked_charge_are_atomic() -> Result<(), TestError> {
    let ledger = Ledger::new()?;
    let journal = ledger.data(&[
        "txn",
        "post",
        "-d",
        "Opening equipment",
        "--date",
        "2026-01-01",
        "--currency",
        "USD",
        "--debit",
        "1200:105",
        "--credit",
        "1210:5",
        "--credit",
        "3000:100",
    ])?;
    let id = journal["id"].to_string();
    let issued = ledger.data(&[
        "fixed-asset",
        "register",
        "--name",
        "Opening asset",
        "--currency",
        "USD",
        "--acquired-on",
        "2026-01-01",
        "--in-service",
        "2026-02-01",
        "--cost-minor",
        "10500",
        "--opening-depreciation-minor",
        "500",
        "--life-months",
        "2",
        "--cost-account",
        "1200",
        "--accumulated-account",
        "1210",
        "--expense-account",
        "5100",
        "--acquisition-transaction",
        &id,
    ])?;
    let asset = issued["asset"]["id"].as_str().ok_or("fixed asset id")?;
    assert_eq!(issued["book_value"], 10000);
    ledger.data(&["period", "close", "--through", "2026-02-28"])?;
    let denied = ledger.run(&[
        "fixed-asset",
        "depreciate",
        asset,
        "--through",
        "2026-03-31",
    ])?;
    assert!(!denied.status.success());
    let error: Value = serde_json::from_slice(&denied.stderr)?;
    assert_eq!(error["error"]["code"], "VALIDATION");
    let view = ledger.data(&["fixed-asset", "show", asset, "--as-of", "2026-03-31"])?;
    assert_eq!(view["book_value"], 10000);
    assert_eq!(view["movements"], serde_json::json!([]));
    Ok(())
}

#[test]
fn opening_asset_keeps_its_original_dates() -> Result<(), TestError> {
    let ledger = Ledger::new()?;
    let journal = ledger.data(&[
        "txn",
        "post",
        "-d",
        "Opening truck",
        "--date",
        "2024-12-31",
        "--currency",
        "USD",
        "--debit",
        "1200:420",
        "--credit",
        "1210:300",
        "--credit",
        "3000:120",
    ])?["id"]
        .to_string();
    let mut args = REGISTER.to_vec();
    for (flag, value) in [
        ("--acquired-on", "2019-07-01"),
        ("--in-service", "2019-07-15"),
        ("--cost-minor", "42000"),
        ("--salvage-minor", "0"),
    ] {
        if let Some(index) = args.iter().position(|arg| *arg == flag) {
            args[index + 1] = value;
        }
    }
    let posted = ledger.refusal(&[&args[..], &["--opening-date", "2024-12-31"]].concat())?;
    assert!(posted.contains("cannot be used with"), "{posted}");
    args.truncate(args.len() - 4);
    args.extend([
        "--opening-depreciation-minor",
        "30000",
        "--acquisition-transaction",
        &journal,
    ]);
    let undated = ledger.refusal(&args)?;
    assert!(
        undated.contains("give its date as --opening-date"),
        "{undated}"
    );
    let early = ledger.refusal(&[&args[..], &["--opening-date", "2019-06-30"]].concat())?;
    assert!(early.contains("cannot precede acquisition"), "{early}");
    let wrong = ledger.refusal(&[&args[..], &["--opening-date", "2025-01-01"]].concat())?;
    assert!(
        wrong.contains("but --opening-date is 2025-01-01"),
        "{wrong}"
    );

    args.extend(["--opening-date", "2024-12-31"]);
    let truck = ledger.register(&args)?;
    assert_eq!(ledger.register(&args)?, truck);
    let before = ledger.data(&["fixed-asset", "list", "--as-of", "2024-12-30"])?;
    assert_eq!(before["assets"], serde_json::json!([]));
    let absent = ledger.refusal(&["fixed-asset", "show", &truck, "--as-of", "2024-12-30"])?;
    assert!(absent.contains("was not in these books"), "{absent}");
    let opened = ledger.data(&["fixed-asset", "list", "--as-of", "2024-12-31"])?;
    let terms = &opened["assets"][0]["asset"]["terms"];
    assert_eq!(terms["acquired_on"], "2019-07-01");
    assert_eq!(terms["in_service"], "2019-07-15");
    assert_eq!(terms["opening_date"], "2024-12-31");
    for control in opened["control_accounts"]
        .as_array()
        .ok_or("control accounts")?
    {
        assert_eq!(control["difference_minor"], 0);
    }

    let mut sale = vec!["fixed-asset", "dispose", &truck, "--date", "2024-12-30"];
    sale.extend(["--gain-account", "4900", "--loss-account", "5900"]);
    let unopened = ledger.refusal(&sale)?;
    assert!(unopened.contains("cannot precede service"), "{unopened}");
    let charges = ledger.data(&[
        "fixed-asset",
        "depreciate",
        &truck,
        "--through",
        "2025-12-31",
    ])?;
    assert_eq!(
        charges
            .as_array()
            .ok_or("charges")?
            .iter()
            .map(|charge| (charge["date"].as_str(), charge["amount"].as_i64()))
            .collect::<Vec<_>>(),
        [
            (Some("2025-01-31"), Some(4_000)),
            (Some("2025-02-28"), Some(4_000)),
            (Some("2025-03-31"), Some(4_000)),
        ]
    );
    let facts = ledger.set_tax(&truck, ELECT_OUT)?;
    assert_eq!(facts["facts"]["acquired_on"], "2019-07-01");
    assert_eq!(facts["facts"]["placed_in_service"], "2019-07-15");
    assert_eq!(ledger.data(&["verify"])?["status"], "healthy");
    Ok(())
}

/// Arguments that register an asset whose ledger depreciation follows tax.
fn tax_basis<'a>(name: &'a str, date: &'a str, cost_minor: &'a str) -> Vec<&'a str> {
    let mut args = REGISTER.to_vec();
    for (flag, value) in [
        ("--name", name),
        ("--acquired-on", date),
        ("--in-service", date),
        ("--cost-minor", cost_minor),
        ("--salvage-minor", "0"),
        ("--reference", name),
    ] {
        if let Some(index) = args.iter().position(|arg| *arg == flag) {
            args[index + 1] = value;
        }
    }
    if let Some(index) = args.iter().position(|arg| *arg == "--life-months") {
        args.splice(index..index + 2, ["--tax-basis"]);
    }
    args
}

impl Ledger {
    fn register(&self, args: &[&str]) -> Result<String, TestError> {
        Ok(self.data(args)?["asset"]["id"]
            .as_str()
            .ok_or("fixed asset id")?
            .to_owned())
    }

    fn set_tax(&self, id: &str, facts: &[&str]) -> Result<Value, TestError> {
        self.data(&[&["fixed-asset", "tax-set", id], facts].concat())
    }

    fn worksheet(&self, year: &str) -> Result<Value, TestError> {
        self.data(&["fixed-asset", "tax-worksheet", "--year", year])
    }

    fn refusal(&self, args: &[&str]) -> Result<String, TestError> {
        let out = self.run(args)?;
        assert!(!out.status.success(), "{args:?} succeeded");
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
    }

    /// Debits less credits on an account through the end of 2026.
    fn balance(&self, account: &str) -> Result<i64, TestError> {
        let trial = self.data(&["report", "trial-balance", "--as-of", "2026-12-31"])?;
        let mut net = 0;
        let rows = trial["accounts"].as_array().ok_or("trial balance rows")?;
        for row in rows.iter().filter(|row| row["code"] == account) {
            net += row["debit_total"].as_i64().ok_or("debits")?
                - row["credit_total"].as_i64().ok_or("credits")?;
        }
        Ok(net)
    }
}

const ELECT_OUT: &[&str] = &["--class", "5-year", "--special-allowance", "elect-out"];

const POST_2025: &[&str] = &["fixed-asset", "tax-post", "--year", "2025"];

/// Post 2025 twice, with a late purchase in between that changes the
/// convention. Returns the laptop and the first charge posted for it.
fn post_2025(ledger: &Ledger) -> Result<(String, Value), TestError> {
    ledger.data(&[
        "account",
        "create",
        "5110",
        "Section 179",
        "--type",
        "expense",
    ])?;
    let laptop = ledger.register(&tax_basis("Laptop", "2025-03-10", "240000"))?;
    let desk = ledger.register(&tax_basis("Desk", "2025-06-01", "700000"))?;
    let schedule = ledger.set_tax(&laptop, ELECT_OUT)?;
    assert_eq!(schedule["convention"], "half-year");
    assert_eq!(schedule["schedule"][0]["total_minor"], 48_000);
    ledger.set_tax(
        &desk,
        &[
            "--class",
            "7-year",
            "--special-allowance",
            "allowed",
            "--section-179-minor",
            "100000",
        ],
    )?;
    let first = ledger.data(&[POST_2025, &["--section-179-account", "5110"]].concat())?;
    assert_eq!(first[0]["amount"], 48_000);
    assert_eq!(first[1]["amount"], 700_000);
    assert_eq!(first[1]["section_179"], 100_000);
    assert_eq!(ledger.data(POST_2025)?, serde_json::json!([]));
    assert_eq!(ledger.balance("5110")?, 100_000);

    // A large fourth-quarter purchase moves the year to mid-quarter, so the
    // laptop's posted charge is raised from 20% to 35%.
    let server = ledger.register(&tax_basis("Server", "2025-11-15", "1500000"))?;
    let missing = ledger.refusal(POST_2025)?;
    assert!(missing.contains("has no tax facts"), "{missing}");
    ledger.set_tax(&server, ELECT_OUT)?;
    let second = ledger.data(POST_2025)?;
    assert_eq!(second[0]["amount"], 36_000);
    assert_eq!(second[1]["amount"], 75_000);
    Ok((laptop, first[0].clone()))
}

#[test]
fn tax_basis_assets_follow_the_published_tables_through_a_sale() -> Result<(), TestError> {
    let ledger = Ledger::new()?;
    let (laptop, first) = post_2025(&ledger)?;
    let sheet = ledger.worksheet("2025")?;
    assert_eq!(sheet["conventions"][0]["convention"], "mid-quarter");
    assert_eq!(
        sheet["form_4562"]
            .as_array()
            .ok_or("form lines")?
            .iter()
            .map(|line| (line["line"].as_str(), line["amount_minor"].as_i64()))
            .collect::<Vec<_>>(),
        [
            (Some("12"), Some(100_000)),
            (Some("14"), Some(600_000)),
            (Some("19b"), Some(159_000)),
        ]
    );
    assert_eq!(sheet["totals"]["ledger_difference_minor"], 0);
    assert_eq!(ledger.balance("1210")?, -859_000);

    let archive = ledger.path("before-sale.db");
    let archive = archive.as_ref().to_str().ok_or("backup path")?;
    ledger.data(&["backup", "--output", archive])?;
    // The year is posted before the May sale is recorded, so the sale has to
    // take the laptop's December charge back out.
    let year = ["fixed-asset", "tax-post", "--year", "2026"];
    ledger.data(&year)?;
    let sale = [
        "fixed-asset",
        "dispose",
        &laptop,
        "--date",
        "2026-05-05",
        "--proceeds-minor",
        "300000",
        "--proceeds-account",
        "1000",
        "--gain-account",
        "4900",
        "--loss-account",
        "5900",
    ];
    let sold = ledger.data(&sale)?;
    assert_eq!(sold["disposal_gain_loss"], 167_400);
    assert_eq!(ledger.data(&sale)?, sold);
    assert_eq!(ledger.data(&year)?, serde_json::json!([]));
    let sheet = ledger.worksheet("2026")?;
    // 26% for the year times 37.5% for a second-quarter sale.
    assert_eq!(sheet["assets"][0]["total_minor"], 23_400);
    assert_eq!(sheet["totals"]["ordinary_gain_minor"], 107_400);
    assert_eq!(sheet["totals"]["section_1231_minor"], 60_000);
    assert_eq!(sheet["totals"]["year_end_cost_minor"], 2_200_000);
    assert_eq!(sheet["totals"]["year_end_accumulated_minor"], 1_345_000);
    assert_eq!(sheet["totals"]["ledger_difference_minor"], 0);
    assert_eq!(ledger.balance("1210")?, -1_345_000);
    assert_eq!(ledger.balance("4900")?, -167_400);
    assert_eq!(ledger.data(&["verify"])?["status"], "healthy");
    let settled = ledger.refusal(
        &[
            &["fixed-asset", "tax-set", &laptop],
            ELECT_OUT,
            &["--straight-line"],
        ]
        .concat(),
    )?;
    assert!(settled.contains("tax facts are final"), "{settled}");

    let journal = first["transaction_id"].to_string();
    let reversed = ledger.refusal(&["txn", "reverse", &journal])?;
    assert!(
        reversed.contains("fixed asset movements cannot be reversed"),
        "{reversed}"
    );
    ledger.data(&["restore", "--input", archive])?;
    assert_eq!(ledger.balance("1210")?, -859_000);
    assert_eq!(
        ledger.worksheet("2025")?["totals"]["ledger_difference_minor"],
        0
    );
    assert_eq!(ledger.data(&["verify"])?["status"], "healthy");
    Ok(())
}

#[test]
fn rental_property_takes_a_personal_share_and_keeps_its_book_life() -> Result<(), TestError> {
    let ledger = Ledger::new()?;
    // Pub. 946 Table A-6: placed in service in July, 1.667% in year 1 and
    // 3.636% in years 2 through 9.
    let house = ledger.register(&[
        "fixed-asset",
        "register",
        "--name",
        "Duplex",
        "--currency",
        "USD",
        "--acquired-on",
        "2023-07-01",
        "--in-service",
        "2023-07-01",
        "--cost-minor",
        "27500000",
        "--life-months",
        "330",
        "--cost-account",
        "1200",
        "--accumulated-account",
        "1210",
        "--expense-account",
        "5100",
        "--offset-account",
        "3000",
        "--reference",
        "duplex",
    ])?;
    let view = ledger.set_tax(
        &house,
        &[
            "--class",
            "residential-rental",
            "--business-use-percent",
            "80",
        ],
    )?;
    assert_eq!(view["convention"], "mid-month");
    assert_eq!(view["tax_basis_books"], false);
    assert_eq!(view["schedule"][0]["rate_percent"], "1.667");
    let sheet = ledger.worksheet("2025")?;
    assert_eq!(sheet["assets"][0]["depreciation_minor"], 799_920);
    assert_eq!(sheet["form_4562"][0]["line"], "17");
    // The ledger carries the book life, so no tax journal is posted.
    assert_eq!(
        ledger.data(&["fixed-asset", "tax-post", "--year", "2025"])?,
        serde_json::json!([])
    );
    assert_eq!(ledger.data(&["verify"])?["status"], "healthy");
    Ok(())
}

#[test]
fn opening_tax_basis_asset_continues_from_filed_returns() -> Result<(), TestError> {
    let ledger = Ledger::new()?;
    let opening = ledger.data(&[
        "txn",
        "post",
        "-d",
        "Opening van",
        "--date",
        "2025-01-01",
        "--currency",
        "USD",
        "--debit",
        "1200:10000",
        "--credit",
        "1210:5200",
        "--credit",
        "3000:4800",
    ])?["id"]
        .to_string();
    let mut args = tax_basis("Opening van", "2025-01-01", "1000000");
    let offset = args
        .iter()
        .position(|arg| *arg == "--offset-account")
        .ok_or("offset flag")?;
    args.truncate(offset);
    args.extend([
        "--opening-depreciation-minor",
        "520000",
        "--acquisition-transaction",
        &opening,
    ]);
    let van = ledger.register(&args)?;
    let facts = [
        "--class",
        "5-year",
        "--special-allowance",
        "elect-out",
        "--acquired-on",
        "2023-04-01",
        "--placed-in-service",
        "2023-04-01",
    ];
    let unfiled = ledger.refusal(&[&["fixed-asset", "tax-set", &van], &facts[..]].concat())?;
    assert!(unfiled.contains("prior tax depreciation"), "{unfiled}");
    let filed = [
        &facts[..],
        &[
            "--prior-through-year",
            "2024",
            "--prior-depreciation-minor",
            "520000",
            "--prior-convention",
            "half-year",
        ],
    ]
    .concat();
    ledger.set_tax(&van, &filed)?;
    let skipped = ledger.refusal(&["fixed-asset", "tax-post", "--year", "2026"])?;
    assert!(skipped.contains("post 2025 first"), "{skipped}");
    ledger.data(&["period", "close", "--through", "2025-12-31"])?;
    let closed = ledger.refusal(&["fixed-asset", "tax-post", "--year", "2025"])?;
    assert!(closed.contains("closed"), "{closed}");
    ledger.data(&["period", "reopen", "--reason", "Post tax depreciation"])?;
    let posted = ledger.data(&["fixed-asset", "tax-post", "--year", "2025"])?;
    assert_eq!(posted[0]["amount"], 192_000);
    let wrong_tool =
        ledger.refusal(&["fixed-asset", "depreciate", &van, "--through", "2025-12-31"])?;
    assert!(wrong_tool.contains("tax-post"), "{wrong_tool}");
    assert_eq!(ledger.balance("1210")?, -712_000);
    assert_eq!(ledger.data(&["verify"])?["status"], "healthy");
    Ok(())
}

#[test]
fn registration_needs_either_a_book_life_or_the_tax_basis() -> Result<(), TestError> {
    let ledger = Ledger::new()?;
    let both = [REGISTER, &["--tax-basis"]].concat();
    assert!(!ledger.run(&both)?.status.success());
    let mut neither = tax_basis("Lathe", "2026-01-15", "10500");
    neither.retain(|arg| *arg != "--tax-basis");
    assert!(!ledger.run(&neither)?.status.success());
    let mut salvage = tax_basis("Lathe", "2026-01-15", "10500");
    if let Some(index) = salvage.iter().position(|arg| *arg == "--salvage-minor") {
        salvage[index + 1] = "5";
    }
    let salvage = ledger.refusal(&salvage)?;
    assert!(salvage.contains("ignores salvage"), "{salvage}");
    let id = ledger.register(&tax_basis("Lathe", "2026-01-15", "10500"))?;
    let undecided = ledger.refusal(&["fixed-asset", "tax-set", &id, "--class", "7-year"])?;
    assert!(
        undecided.contains("special depreciation allowance"),
        "{undecided}"
    );
    let year = ledger.refusal(&["fixed-asset", "tax-worksheet", "--year", "2024"])?;
    assert!(year.contains("2025 through 2026"), "{year}");
    let sheet = ledger.worksheet("2026")?;
    assert_eq!(sheet["assets_without_tax_facts"], serde_json::json!([id]));
    Ok(())
}
