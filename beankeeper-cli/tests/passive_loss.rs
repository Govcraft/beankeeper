//! Passive activity losses of rentals from a posted ledger, through the CLI.

#[path = "support/tax_books.rs"]
mod tax_books;

use serde_json::{Value, json};
use tax_books::{TaxBooks, TestResult, kinds, line};

const ACCOUNTS: &[(&str, &str)] = &[
    ("1000", "asset"),
    ("1700", "asset"),
    ("1710", "asset"),
    ("3000", "equity"),
    ("4000", "revenue"),
    ("4100", "revenue"),
    ("4900", "revenue"),
    ("5010", "expense"),
    ("5020", "expense"),
    ("5030", "expense"),
    ("5100", "expense"),
    ("5110", "expense"),
    ("5120", "expense"),
    ("5130", "expense"),
    ("5140", "expense"),
];

/// A long-term rental and a lake house that the owner also uses.
fn setup() -> Value {
    json!({
        "first_year": 2025,
        "activities": [
            {
                "id": "elm", "name": "12 Elm Street", "kind": "rental_real_estate",
                "accounts": [
                    {"account": "4000", "item": "rents"},
                    {"account": "5010", "item": "mortgage_interest"},
                    {"account": "5020", "item": "taxes"},
                    {"account": "5030", "item": "repairs"}
                ]
            },
            {
                "id": "lake", "name": "Lake house", "kind": "rental_real_estate",
                "accounts": [
                    {"account": "4100", "item": "rents"},
                    {"account": "5100", "item": "commissions", "rental_only": true},
                    {"account": "5110", "item": "mortgage_interest"},
                    {"account": "5120", "item": "taxes"},
                    {"account": "5130", "item": "utilities"},
                    {"account": "5140", "item": "depreciation"}
                ]
            }
        ],
        "outside_accounts": ["4900"]
    })
}

fn facts(year: u16, other_income: i64, rented: u16, personal: u16) -> Value {
    json!({
        "year": year,
        "filing_status": "married_joint",
        "other_modified_agi_minor": other_income,
        "activities": [
            {
                "activity": "elm", "participation": "active",
                "customer_use": {"kind": "long_term"},
                "adjustments": [{
                    "item": "depreciation", "amount_minor": -1_000_000,
                    "note": "Schedule kept by the preparer"
                }]
            },
            {
                "activity": "lake", "participation": "active",
                "customer_use": {"kind": "stays", "days": rented, "stays": rented / 10},
                "dwelling_days": {"rented": rented, "personal": personal}
            }
        ]
    })
}

/// Two years of rent and cash costs, and a building that is not yet
/// depreciated.
fn rental_books() -> TestResult<(TaxBooks, String)> {
    let books = TaxBooks::new("passive-loss", ACCOUNTS)?;
    books.post("2025-01-02", "1000", "3000", "400000.00")?;
    for (year, amounts) in [
        (
            "2025",
            [
                "24000.00", "15000.00", "3600.00", "9400.00", "15000.00", "2250.00", "9000.01",
                "2010.00", "1340.00",
            ],
        ),
        (
            "2026",
            [
                "30000.00", "13000.00", "3700.00", "1000.00", "20000.00", "3000.00", "8800.00",
                "2000.00", "1200.00",
            ],
        ),
    ] {
        let accounts = [
            "4000", "5010", "5020", "5030", "4100", "5100", "5110", "5120", "5130",
        ];
        for (account, amount) in accounts.into_iter().zip(amounts) {
            let (debit, credit) = if account.starts_with('4') {
                ("1000", account)
            } else {
                (account, "1000")
            };
            books.post(&format!("{year}-07-01"), debit, credit, amount)?;
        }
    }
    books.post("2025-12-31", "1000", "4900", "12.34")?;
    let house = books.data(&[
        "fixed-asset",
        "register",
        "--name",
        "Lake house",
        "--currency",
        "USD",
        "--acquired-on",
        "2025-03-01",
        "--in-service",
        "2025-03-01",
        "--cost-minor",
        "20000000",
        "--tax-basis",
        "--cost-account",
        "1700",
        "--accumulated-account",
        "1710",
        "--expense-account",
        "5140",
        "--offset-account",
        "1000",
        "--reference",
        "lake-house",
    ])?;
    let house = house["asset"]["id"].as_str().ok_or("asset id")?.to_owned();
    set_rental_use(&books, &house, &[])?;
    Ok((books, house))
}

fn set_rental_use(books: &TaxBooks, house: &str, by_year: &[&str]) -> TestResult {
    let mut args = vec![
        "fixed-asset",
        "tax-set",
        house,
        "--class",
        "residential-rental",
    ];
    for year in by_year {
        args.extend(["--business-use-year", year]);
    }
    books.data(&args)?;
    Ok(())
}

fn post_depreciation(books: &TaxBooks, year: &str) -> TestResult {
    books.data(&["fixed-asset", "tax-post", "--year", year])?;
    Ok(())
}

fn item<'a>(sheet: &'a Value, name: &str) -> &'a Value {
    sheet["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["item"] == name)
        .unwrap_or(&Value::Null)
}

#[test]
fn rentals_divide_costs_by_days_and_carry_losses_into_the_next_year() -> TestResult {
    let (books, house) = rental_books()?;
    books.accept("setup", &setup(), None)?;
    books.accept("year", &facts(2025, 12_000_000, 120, 14), None)?;
    books.accept("year", &facts(2026, 16_000_000, 150, 10), None)?;

    // The register still depreciates the whole building and posted nothing.
    let sheet = books.worksheet("2025")?;
    assert_eq!(
        kinds(&sheet["unresolved"]),
        ["depreciation_unposted", "depreciation_share"]
    );
    set_rental_use(&books, &house, &["2025=120/134", "2026=150/160"])?;
    post_depreciation(&books, "2025")?;

    let sheet = books.worksheet("2025")?;
    assert_eq!(sheet["complete"], true, "{:#}", sheet["unresolved"]);
    let lake = &sheet["activities"][1];
    assert_eq!(lake["treatment"], "active_rental");
    // 14 of 134 days of the shared $12,350.01 is personal, and no host fees.
    assert_eq!(
        item(lake, "mortgage_interest"),
        &json!({
            "item": "mortgage_interest", "schedule_e_line": "12",
            "total_minor": 900_001, "personal_minor": 94_030, "deductible_minor": 805_971
        })
    );
    assert_eq!(item(lake, "commissions")["personal_minor"], 0);
    assert_eq!(sheet["totals"]["personal_minor"], 129_030);
    // 2.879% of 120/134 of the building.
    assert_eq!(item(lake, "depreciation")["deductible_minor"], 515_642);
    assert_eq!(lake["net_before_limits_minor"], -346_613);
    assert_eq!(
        sheet["activities"][0]["net_before_limits_minor"],
        -1_400_000
    );

    // $120,000 of income leaves a $15,000 allowance for $17,466.13 of losses.
    let form = &sheet["form_8582"];
    assert_eq!(line(&form["lines"], "1d"), Some(-1_746_613));
    assert_eq!(line(&form["lines"], "9"), Some(1_500_000));
    assert_eq!(form["activities"][0]["unallowed_minor"], 197_673);
    assert_eq!(form["activities"][1]["unallowed_minor"], 48_940);
    assert_eq!(sheet["totals"]["net_after_limits_minor"], -1_500_000);
    assert_eq!(sheet["totals"]["suspended_minor"], 246_613);

    // Elm Street earns $2,300 in 2026, and $160,000 of income rules out the
    // allowance, so losses are deductible up to that amount.
    post_depreciation(&books, "2026")?;
    let sheet = books.worksheet("2026")?;
    assert_eq!(sheet["complete"], true, "{:#}", sheet["unresolved"]);
    let totals = &sheet["totals"];
    assert_eq!(totals["personal_minor"], 75_000);
    assert_eq!(totals["net_before_limits_minor"], 230_000 - 106_750);
    assert_eq!(totals["net_after_limits_minor"], 0);
    assert_eq!(totals["suspended_minor"], 246_613 + 106_750 - 230_000);
    let lines = &sheet["form_8582"]["lines"];
    assert_eq!(line(lines, "1c"), Some(246_613));
    assert_eq!(line(lines, "9"), Some(0));

    // A correction of 2025 reaches 2026 without another step.
    books.post("2025-08-01", "5030", "1000", "1000.00")?;
    let suspended = books.worksheet("2026")?["totals"]["suspended_minor"].clone();
    assert_eq!(suspended, 123_363 + 100_000);
    assert_eq!(books.data(&["verify"])?["status"], "healthy");
    Ok(())
}

#[test]
fn worksheets_name_what_is_missing_instead_of_guessing() -> TestResult {
    let (books, _) = rental_books()?;
    books.post("2025-12-31", "4000", "3000", "24000.00")?;
    let missing = books.refusal(&["passive-loss", "worksheet", "--year", "2025"])?;
    assert!(missing.contains("no passive loss setup"), "{missing}");

    let mut incomplete = setup();
    incomplete["outside_accounts"] = json!([]);
    let recorded = books.accept("setup", &incomplete, None)?;
    let sheet = books.worksheet("2025")?;
    assert_eq!(sheet["complete"], false);
    assert_eq!(
        kinds(&sheet["unresolved"]),
        ["year_facts_missing", "unassigned_account"]
    );
    assert_eq!(sheet["unresolved"][1]["account"], "4900");
    // Closing entries cancel the year's rent until they are left out.
    let elm = &sheet["activities"][0];
    assert_eq!(item(elm, "rents"), &Value::Null);

    let listed = books.data(&["txn", "list", "--account", "3000"])?;
    let closing = listed
        .as_array()
        .or_else(|| listed["transactions"].as_array())
        .into_iter()
        .flatten()
        .find(|row| row["date"] == "2025-12-31")
        .ok_or("closing entry")?;
    let mut complete = setup();
    complete["excluded_transactions"] = json!([closing["id"]]);
    books.accept("setup", &complete, Some(&recorded["receipt"]))?;
    let mut year = facts(2025, 12_000_000, 120, 0);
    year["activities"][0]
        .as_object_mut()
        .ok_or("elm facts")?
        .remove("customer_use");
    year.as_object_mut()
        .ok_or("year facts")?
        .remove("other_modified_agi_minor");
    books.accept("year", &year, None)?;
    let sheet = books.worksheet("2025")?;
    assert_eq!(
        item(&sheet["activities"][0], "rents")["deductible_minor"],
        2_400_000
    );
    assert_eq!(
        kinds(&sheet["unresolved"]),
        [
            "customer_use_missing",
            "depreciation_unposted",
            "modified_agi_missing"
        ]
    );
    Ok(())
}

#[test]
fn records_are_versioned_validated_and_restored() -> TestResult {
    let books = TaxBooks::new("passive-loss", ACCOUNTS)?;
    books.post("2025-07-01", "1000", "4000", "24000.00")?;
    let mut invalid = setup();
    invalid["activities"][1]["accounts"][0]["account"] = json!("4000");
    let refused = books.refuse("setup", &invalid, None)?;
    assert!(refused.contains("4000 is listed twice"), "{refused}");
    invalid["activities"][1]["accounts"][0]["account"] = json!("9999");
    let refused = books.refuse("setup", &invalid, None)?;
    assert!(refused.contains("9999"), "{refused}");
    invalid["activities"][1]["accounts"][0]["account"] = json!("1000");
    let refused = books.refuse("setup", &invalid, None)?;
    assert!(refused.contains("1000"), "{refused}");

    let first = books.accept("setup", &setup(), None)?;
    let mut renamed = setup();
    renamed["activities"][0]["name"] = json!("Elm Street");
    let refused = books.refuse("setup", &renamed, None)?;
    assert!(refused.contains(&first["receipt"].to_string()), "{refused}");
    let recorded = books.accept("year", &facts(2025, 0, 120, 14), None)?;
    let mut unknown = facts(2025, 0, 120, 14);
    unknown["activities"][0]["activity"] = json!("oak");
    let refused = books.refuse("year", &unknown, Some(&recorded["receipt"]))?;
    assert!(refused.contains("oak"), "{refused}");
    // An activity with recorded facts has to stay in the setup.
    let mut smaller = setup();
    smaller["activities"].as_array_mut().ok_or("list")?.pop();
    let refused = books.refuse("setup", &smaller, Some(&first["receipt"]))?;
    assert!(refused.contains("lake"), "{refused}");

    let before = books.worksheet("2025")?;
    let backup = books.path("backup.db");
    let backup = backup.to_string_lossy();
    books.data(&["backup", "--output", &backup])?;
    let changed = facts(2025, 0, 200, 0);
    books.accept("year", &changed, Some(&recorded["receipt"]))?;
    let shown = books.data(&["passive-loss", "show"])?;
    assert_eq!(shown["setup"]["receipt"], first["receipt"]);
    assert_eq!(
        shown["years"][0]["facts"]["activities"][1]["dwelling_days"]["rented"],
        200
    );
    books.data(&["restore", "--input", &backup])?;
    assert_eq!(books.worksheet("2025")?, before);
    assert_eq!(books.data(&["verify"])?["status"], "healthy");
    Ok(())
}
