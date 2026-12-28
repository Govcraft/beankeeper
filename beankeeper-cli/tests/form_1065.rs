//! Form 1065 and Schedule K-1 figures from a posted ledger, through the CLI.

use std::{
    error::Error,
    fs,
    path::PathBuf,
    process::{Command, Output},
};

use assert_cmd::prelude::*;
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct Books {
    dir: tempfile::TempDir,
}

impl Books {
    fn new(accounts: &[(&str, &str)]) -> TestResult<Self> {
        let books = Self {
            dir: tempfile::tempdir()?,
        };
        fs::write(books.path("key"), "local test ledger passphrase")?;
        books.data(&["init"])?;
        books.data(&["company", "create", "acme", "Acme"])?;
        for (code, kind) in accounts {
            let name = format!("Account {code}");
            books.data(&["account", "create", code, &name, "--type", kind])?;
        }
        Ok(books)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn run(&self, format: &str, args: &[&str]) -> TestResult<Output> {
        let mut command = Command::cargo_bin("bk")?;
        command
            .arg("--db")
            .arg(self.path("books.db"))
            .arg("--passphrase-file")
            .arg(self.path("key"))
            .args(["--format", format, "--company", "acme"])
            .env("BEANKEEPER_CURRENCY", "USD");
        for key in [
            "BEANKEEPER_DB",
            "BEANKEEPER_COMPANY",
            "BEANKEEPER_PASSPHRASE_CMD",
            "BK_AGENT_TOKEN",
            "BK_ACTOR",
        ] {
            command.env_remove(key);
        }
        Ok(command.args(args).output()?)
    }

    fn text(&self, format: &str, args: &[&str]) -> TestResult<String> {
        let output = self.run(format, args)?;
        assert!(
            output.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    fn data(&self, args: &[&str]) -> TestResult<Value> {
        let envelope: Value = serde_json::from_str(&self.text("json", args)?)?;
        Ok(envelope["data"].clone())
    }

    fn refusal(&self, args: &[&str]) -> TestResult<String> {
        let output = self.run("json", args)?;
        assert!(!output.status.success(), "{args:?} should be refused");
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    fn post(&self, date: &str, debit: &str, credit: &str, amount: &str) -> TestResult {
        self.data(&[
            "txn",
            "post",
            "--description",
            "Return fixture",
            "--date",
            date,
            "--debit",
            &format!("{debit}:{amount}"),
            "--credit",
            &format!("{credit}:{amount}"),
        ])?;
        Ok(())
    }

    /// Arguments that record a JSON input, replacing the current record.
    fn record(&self, kind: &str, input: &Value) -> TestResult<Vec<String>> {
        let path = self.path("input.json");
        fs::write(&path, input.to_string())?;
        let mut args = vec![
            "owner-basis".to_owned(),
            kind.to_owned(),
            "--input".to_owned(),
            path.to_string_lossy().into_owned(),
        ];
        let shown = self.data(&["owner-basis", "show"])?;
        let receipt = if kind == "setup" {
            shown["setup"]["receipt"].clone()
        } else {
            let years = shown["years"].as_array().ok_or("years")?;
            years
                .iter()
                .find(|row| row["facts"]["year"] == input["year"])
                .map_or(Value::Null, |row| row["receipt"].clone())
        };
        if !receipt.is_null() {
            args.extend(["--expected-receipt".to_owned(), receipt.to_string()]);
        }
        Ok(args)
    }

    fn accept(&self, kind: &str, input: &Value) -> TestResult {
        let args = self.record(kind, input)?;
        self.data(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
        Ok(())
    }

    fn refuse(&self, kind: &str, input: &Value) -> TestResult<String> {
        let args = self.record(kind, input)?;
        self.refusal(&args.iter().map(String::as_str).collect::<Vec<_>>())
    }

    fn report(&self, year: &str) -> TestResult<Value> {
        self.data(&["report", "form-1065", "--year", year])
    }
}

/// Amount of a numbered line in a list of form lines.
fn line(lines: &Value, number: &str) -> Option<i64> {
    lines.as_array()?.iter().find(|row| row["line"] == number)?["amount_minor"].as_i64()
}

/// Amount of a Schedule K-1 box, with its code when it has one.
fn part(partner: &Value, number: &str, code: Option<&str>) -> Option<i64> {
    partner["boxes"]
        .as_array()?
        .iter()
        .find(|row| row["box"] == number && row["code"].as_str() == code)?["amount_minor"]
        .as_i64()
}

fn kinds(findings: &Value) -> Vec<&str> {
    findings
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["kind"].as_str())
        .collect()
}

const ACCOUNTS: &[(&str, &str)] = &[
    ("1000", "asset"),
    ("1500", "asset"),
    ("2100", "liability"),
    ("2200", "liability"),
    ("3100", "equity"),
    ("3110", "equity"),
    ("3210", "equity"),
    ("4000", "revenue"),
    ("4100", "revenue"),
    ("4200", "revenue"),
    ("4900", "revenue"),
    ("5000", "expense"),
    ("5010", "expense"),
    ("5015", "expense"),
    ("5020", "expense"),
    ("5100", "expense"),
    ("5200", "expense"),
    ("5300", "expense"),
    ("5400", "expense"),
    ("5500", "expense"),
];

fn setup() -> Value {
    json!({
        "entity": {"kind": "partnership"},
        "first_year": 2025,
        "owners": [
            {
                "id": "pat", "name": "Pat", "role": "general",
                "interests": [{"from": "2020-01-01", "units": 60}],
                "opening_basis_minor": 700_000,
                "opening_liabilities_minor": 100_000,
                "opening_capital_minor": 550_000,
                "contribution_accounts": ["3100"],
                "distribution_accounts": ["3110"],
                "guaranteed_payments": [
                    {"account": "5010", "kind": "services"},
                    {"account": "5015", "kind": "health_insurance"}
                ]
            },
            {
                "id": "quinn", "name": "Quinn", "role": "limited",
                "interests": [{"from": "2020-01-01", "units": 40}],
                "opening_basis_minor": 400_000,
                "distribution_accounts": ["3210"],
                "guaranteed_payments": [{"account": "5020", "kind": "capital"}]
            }
        ],
        "accounts": [
            {"account": "4000", "item": "ordinary_income", "line": "1a"},
            {"account": "4100", "item": "interest"},
            {"account": "4200", "item": "tax_exempt_income"},
            {"account": "4900", "item": "ordinary_income", "line": "6"},
            {"account": "5000", "item": "ordinary_income", "line": "9"},
            {"account": "5100", "item": "ordinary_income", "line": "21", "nondeductible_percent": 50},
            {"account": "5200", "item": "nondeductible_expenses"},
            {"account": "5300", "item": "business_interest"},
            {"account": "5400", "item": "book_only"},
            {"account": "5500", "item": "charitable_contributions"}
        ]
    })
}

fn facts(year: u16) -> Value {
    json!({
        "year": year,
        "adjustments": [{
            "item": "ordinary_income", "amount_minor": -80_000,
            "note": "Form 4562 line 22", "line": "16a"
        }],
        "liabilities": [
            {"account": "2100", "sharing": {"kind": "nonrecourse"}},
            {"account": "2200", "sharing": {
                "kind": "recourse", "bearers": [{"owner": "quinn", "units": 1}]
            }}
        ]
    })
}

/// One year of activity with every kind of difference from the books.
fn books() -> TestResult<Books> {
    let books = Books::new(ACCOUNTS)?;
    for (date, debit, credit, amount) in [
        ("2025-01-10", "1000", "3100", "1000.00"),
        ("2025-02-01", "1000", "4000", "50000.00"),
        ("2025-02-02", "1000", "4100", "100.00"),
        ("2025-02-03", "1000", "4200", "60.00"),
        ("2025-02-04", "1000", "4900", "3000.00"),
        ("2025-03-01", "5000", "1000", "9000.00"),
        ("2025-03-02", "5010", "1000", "12000.00"),
        ("2025-03-03", "5015", "1000", "2400.00"),
        ("2025-03-04", "5020", "1000", "500.00"),
        ("2025-03-05", "5100", "1000", "200.00"),
        ("2025-03-06", "5200", "1000", "75.00"),
        ("2025-03-07", "5300", "1000", "300.00"),
        ("2025-03-08", "5400", "1500", "1000.00"),
        ("2025-03-09", "5500", "1000", "250.00"),
        ("2025-04-01", "1000", "2100", "2000.00"),
        ("2025-04-02", "1000", "2200", "5000.00"),
        ("2025-05-01", "3110", "1000", "4000.00"),
        ("2025-05-02", "3210", "1000", "3000.00"),
        // Year two repays part of the recourse loan.
        ("2026-02-01", "1000", "4000", "10000.00"),
        ("2026-03-01", "2200", "1000", "1500.00"),
    ] {
        books.post(date, debit, credit, amount)?;
    }
    books.accept("setup", &setup())?;
    books.accept("year", &facts(2025))?;
    books.accept("year", &facts(2026))?;
    Ok(books)
}

#[test]
fn page_1_and_the_schedules_agree_with_each_other() -> TestResult {
    let books = books()?;
    let report = books.report("2025")?;
    assert_eq!(report["complete"], true, "{report}");

    // 53,000 income less 9,000 wages, 14,900 guaranteed payments, 300 interest,
    // 800 tax depreciation and half of the 200 meals.
    let page = &report["page_1"];
    for (number, amount) in [
        ("1a", 5_000_000),
        ("1c", 5_000_000),
        ("3", 5_000_000),
        ("6", 300_000),
        ("8", 5_300_000),
        ("9", 900_000),
        ("10", 1_490_000),
        ("15", 30_000),
        ("16a", 80_000),
        ("16c", 80_000),
        ("21", 10_000),
        ("22", 2_510_000),
        ("23", 2_790_000),
    ] {
        assert_eq!(line(page, number), Some(amount), "page 1 line {number}");
    }
    assert_eq!(line(page, "13"), None);

    let schedule_k = &report["schedule_k"];
    for (number, amount) in [
        ("1", 2_790_000),
        ("4a", 1_440_000),
        ("4b", 50_000),
        ("4c", 1_490_000),
        ("5", 10_000),
        ("13a or 13b", 25_000),
        ("13e", 240_000),
        ("18a or 18b", 6_000),
        ("18c", 17_500),
        ("19a", 700_000),
    ] {
        assert_eq!(
            line(schedule_k, number),
            Some(amount),
            "Schedule K line {number}"
        );
    }

    // Income plus guaranteed payments and interest, less the two line 13 items.
    let net = 2_790_000 + 1_490_000 + 10_000 - 25_000 - 240_000;
    assert_eq!(report["net_income_per_return_minor"], net);
    let books_to_return = &report["schedule_m1"];
    for (number, amount) in [
        ("1", 2_743_500),
        ("3", 1_250_000),
        ("4", 117_500),
        ("6", 6_000),
        ("6a", 6_000),
        ("7", 80_000),
        ("9", net),
    ] {
        assert_eq!(
            line(books_to_return, number),
            Some(amount),
            "Schedule M-1 line {number}"
        );
    }

    let capital = &report["schedule_m2"];
    assert_eq!(line(capital, "1"), Some(950_000));
    assert_eq!(line(capital, "2"), Some(100_000));
    assert_eq!(line(capital, "3"), Some(net));
    assert_eq!(line(capital, "6"), Some(700_000));
    let partners = report["partners"].as_array().ok_or("partners")?;
    let ending: i64 = partners
        .iter()
        .filter_map(|partner| partner["capital"]["ending_minor"].as_i64())
        .sum();
    assert_eq!(line(capital, "9"), Some(ending));
    assert_eq!(ending, 950_000 + 100_000 + 2_763_500 - 700_000);
    Ok(())
}

#[test]
fn each_partner_gets_a_schedule_k1() -> TestResult {
    let books = books()?;
    let report = books.report("2025")?;
    let (pat, quinn) = (&report["partners"][0], &report["partners"][1]);

    assert_eq!(part(pat, "1", None), Some(1_674_000));
    assert_eq!(part(quinn, "1", None), Some(1_116_000));
    assert_eq!(part(pat, "4a", None), Some(1_440_000));
    assert_eq!(part(pat, "13", Some("M")), Some(240_000));
    assert_eq!(part(quinn, "4b", None), Some(50_000));
    assert_eq!(part(quinn, "4a", None), None);
    assert_eq!(part(pat, "19", None), Some(400_000));
    assert_eq!(part(pat, "18", Some("C")), Some(10_500));

    // Pat's 60 percent of 27,900 less the 3,000 Form 4797 gain, plus 14,400.
    // A limited partner's profit share and capital payments are left out.
    assert_eq!(part(pat, "14", Some("A")), Some(1_494_000 + 1_440_000));
    assert_eq!(part(quinn, "14", Some("A")), None);
    let worksheet = &report["self_employment"];
    assert_eq!(line(worksheet, "2"), Some(300_000));
    assert_eq!(line(worksheet, "3b"), Some(996_000));
    assert_eq!(line(worksheet, "4b"), Some(50_000));
    assert_eq!(line(worksheet, "5"), Some(2_934_000));
    assert_eq!(line(&report["schedule_k"], "14a"), Some(2_934_000));

    assert_eq!(pat["beginning_percent"], "60.000000");
    assert_eq!(pat["ending_percent"], "60.000000");
    // The setup gives Pat's opening liabilities only as a total.
    assert_eq!(pat["beginning_liabilities"], Value::Null);
    assert_eq!(quinn["beginning_liabilities"]["recourse_minor"], 0);
    assert_eq!(pat["ending_liabilities"]["nonrecourse_minor"], 120_000);
    assert_eq!(quinn["ending_liabilities"]["nonrecourse_minor"], 80_000);
    assert_eq!(quinn["ending_liabilities"]["recourse_minor"], 500_000);
    assert_eq!(
        kinds(&report["notices"]),
        ["opening_liabilities", "opening_capital"]
    );

    // 60 percent of 27,900 + 100 - 250 + 60 - 175.
    assert_eq!(
        pat["capital"],
        json!({
            "beginning_minor": 550_000,
            "contributed_minor": 100_000,
            "net_income_minor": 1_658_100,
            "other_change_minor": 0,
            "distributions_minor": 400_000,
            "ending_minor": 1_908_100
        })
    );
    assert_eq!(quinn["capital"]["beginning_minor"], 400_000);

    // The next year starts where this one ended.
    let next = books.report("2026")?;
    let later = &next["partners"][1];
    assert_eq!(
        next["partners"][0]["capital"]["beginning_minor"],
        pat["capital"]["ending_minor"]
    );
    assert_eq!(later["beginning_liabilities"], quinn["ending_liabilities"]);
    assert_eq!(part(later, "19", Some("D")), Some(150_000));
    // The lower share of the loan is a deemed distribution, not a capital one.
    assert_eq!(line(&next["schedule_k"], "19a"), Some(150_000));
    assert_eq!(line(&next["schedule_m2"], "6"), Some(0));
    assert_eq!(later["capital"]["distributions_minor"], 0);
    Ok(())
}

#[test]
fn missing_facts_leave_the_return_provisional() -> TestResult {
    let books = books()?;
    let mut open = setup();
    open["owners"][1]["role"] = Value::Null;
    open["accounts"][0]["line"] = Value::Null;
    open["accounts"][5]["line"] = Value::Null;
    books.accept("setup", &open)?;
    let mut year = facts(2025);
    year["adjustments"][0]["line"] = Value::Null;
    year["owners"] = json!([{"owner": "pat", "acquired_minor": 5_000, "note": "Bought units"}]);
    books.accept("year", &year)?;

    let report = books.report("2025")?;
    assert_eq!(report["complete"], false);
    assert_eq!(
        kinds(&report["unresolved"]),
        [
            "capital_change",
            "line_unassigned",
            "line_unassigned",
            "line_unassigned",
            "partner_role"
        ]
    );
    // Income waits on line 7 and deductions on line 21, so line 23 holds.
    assert_eq!(line(&report["page_1"], "7"), Some(5_000_000));
    assert_eq!(line(&report["page_1"], "21"), Some(90_000));
    assert_eq!(line(&report["page_1"], "23"), Some(2_790_000));

    year["adjustments"][0]["line"] = "16a".into();
    year["owners"][0]["capital_minor"] = (-7_500).into();
    books.accept("year", &year)?;
    let report = books.report("2025")?;
    assert_eq!(
        report["partners"][0]["capital"]["other_change_minor"],
        -7_500
    );
    assert_eq!(report["partners"][0]["capital"]["ending_minor"], 1_900_600);
    assert_eq!(line(&report["schedule_m2"], "9"), Some(3_106_000));
    Ok(())
}

#[test]
fn partners_who_join_or_leave_show_the_percentage_they_held() -> TestResult {
    let books = books()?;
    let mut sold = setup();
    sold["owners"][1]["interests"] = json!([
        {"from": "2020-01-01", "units": 40}, {"from": "2025-07-01", "units": 0}
    ]);
    sold["owners"].as_array_mut().ok_or("owners")?.push(json!({
        "id": "ray", "name": "Ray", "role": "limited", "opening_basis_minor": 0,
        "interests": [{"from": "2025-07-01", "units": 40}]
    }));
    sold["owners"].as_array_mut().ok_or("owners")?.push(json!({
        "id": "sam", "name": "Sam", "role": "limited", "opening_basis_minor": 0,
        "interests": [{"from": "2026-01-01", "units": 10}]
    }));
    books.accept("setup", &sold)?;

    let report = books.report("2025")?;
    let (quinn, ray) = (&report["partners"][1], &report["partners"][2]);
    for partner in [quinn, ray] {
        assert_eq!(partner["beginning_percent"], "40.000000");
        assert_eq!(partner["ending_percent"], "40.000000");
    }
    // Only year-end shares are known, so the seller's are left to the preparer.
    assert_eq!(quinn["ending_liabilities"], Value::Null);
    assert_eq!(ray["ending_liabilities"]["nonrecourse_minor"], 80_000);
    let notices = report["notices"].as_array().ok_or("notices")?;
    let departed: Vec<&Value> = notices
        .iter()
        .filter(|row| row["kind"] == "departure_liabilities")
        .map(|row| &row["owner"])
        .collect();
    assert_eq!(departed, ["quinn"]);

    // Sam joins in the next year, so this one has no Schedule K-1 for Sam.
    let ids = |report: &Value| -> Vec<Value> {
        let partners = report["partners"].as_array().into_iter().flatten();
        partners.map(|partner| partner["owner"].clone()).collect()
    };
    assert_eq!(ids(&report), ["pat", "quinn", "ray"]);

    // The seller holds nothing in the next year, but still has tax capital.
    let next = books.report("2026")?;
    assert_eq!(ids(&next), ["pat", "quinn", "ray", "sam"]);
    assert_ne!(next["partners"][1]["capital"]["ending_minor"], 0);
    assert_eq!(next["partners"][1]["beginning_percent"], "0.000000");
    assert_eq!(next["partners"][1]["ending_percent"], "0.000000");
    assert!(!kinds(&next["notices"]).contains(&"departure_liabilities"));
    Ok(())
}

#[test]
fn a_property_gain_is_shared_by_units_or_the_recorded_allocation() -> TestResult {
    let books = Books::new(ACCOUNTS)?;
    books.post("2025-02-01", "1000", "4000", "10000.00")?;
    books.post("2025-02-02", "1000", "4900", "50000.00")?;
    books.post("2025-03-01", "5000", "1000", "59999.50")?;
    let owner = |id: &str, units: u64| {
        json!({
            "id": id, "name": id, "role": "general", "opening_basis_minor": 0,
            "interests": [{"from": "2020-01-01", "units": units}]
        })
    };
    let mut partners = setup();
    partners["owners"] = json!([owner("pat", 1), owner("quinn", 2)]);
    books.accept("setup", &partners)?;

    // Box 1 rounds to 0.17 and 0.33, which is not the one to two split.
    let report = books.report("2025")?;
    let earned = |report: &Value, index: usize| part(&report["partners"][index], "14", Some("A"));
    assert_eq!(earned(&report, 0), Some(17 - 1_666_667));
    assert_eq!(earned(&report, 1), Some(33 - 3_333_333));

    books.accept(
        "year",
        &json!({"year": 2025, "allocations": [{"item": "ordinary_income", "shares": [
            {"owner": "pat", "amount_minor": 40}, {"owner": "quinn", "amount_minor": 10}
        ]}]}),
    )?;
    let report = books.report("2025")?;
    assert_eq!(earned(&report, 0), Some(40 - 4_000_000));
    assert_eq!(earned(&report, 1), Some(10 - 1_000_000));
    Ok(())
}

#[test]
fn table_and_csv_carry_the_same_figures() -> TestResult {
    let books = books()?;
    let args = ["report", "form-1065", "--year", "2025"];
    let table = books.text("table", &args)?;
    assert!(table.contains("not a filed form"), "{table}");
    assert!(table.contains("Schedule K-1: Pat"), "{table}");
    assert!(table.contains("27,900.00"), "{table}");
    let csv = books.text("csv", &args)?;
    for row in [
        "page_1,,23,,Ordinary business income,,2790000,USD,2025,true",
        "page_1_sources,,10,,Account 5010,5010,-1200000,USD,2025,true",
        "schedule_k1,pat,14,A,Net earnings from self-employment,,2934000,USD,2025,true",
        "schedule_k1,quinn,L,,Ending capital account,,1205400,USD,2025,true",
    ] {
        assert!(csv.contains(row), "missing {row} in\n{csv}");
    }
    Ok(())
}

#[test]
fn unusable_setups_are_refused() -> TestResult {
    let books = Books::new(ACCOUNTS)?;
    let args = ["report", "form-1065", "--year", "2025"];
    assert!(books.refusal(&args)?.contains("no owner basis setup"));

    let mut wrong = setup();
    wrong["accounts"][0]["line"] = "10".into();
    assert!(books.refuse("setup", &wrong)?.contains("unknown variant"));
    wrong = setup();
    wrong["accounts"][1]["line"] = "7".into();
    assert!(books.refuse("setup", &wrong)?.contains("Form 1065 line"));
    wrong = setup();
    wrong["accounts"][4]["account"] = "5010".into();
    assert!(
        books
            .refuse("setup", &wrong)?
            .contains("two owner basis uses")
    );
    wrong = setup();
    wrong["owners"][0]["guaranteed_payments"][0]["account"] = "2100".into();
    assert!(books.refuse("setup", &wrong)?.contains("needs expense"));

    let corporation = json!({
        "entity": {"kind": "s_corporation"},
        "first_year": 2025,
        "owners": [{
            "id": "ann", "name": "Ann", "opening_basis_minor": 0,
            "interests": [{"from": "2020-01-01", "units": 1}]
        }]
    });
    let mut partner = corporation.clone();
    partner["owners"][0]["role"] = "general".into();
    assert!(books.refuse("setup", &partner)?.contains("partner role"));
    books.accept("setup", &corporation)?;
    assert!(books.refusal(&args)?.contains("S corporation"));
    Ok(())
}
