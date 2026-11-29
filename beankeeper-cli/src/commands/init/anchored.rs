//! Generated ledgers for risky anchors: year, leap-day and month boundaries.
//!
//! Each case writes real books, runs the ledger's own verification, and checks
//! the reports that default to this month or the year to date.

use beankeeper::types::Currency;
use chrono::{Datelike, Month, NaiveDate};

use super::DemoAnchor;
use super::demo_features::BUDGET_ACCOUNT;
use super::tailored::tests::{INDUSTRIES, country_currencies, ledger, profile};
use super::tests::walkthrough_ledger;
use crate::commands::report_tax::{Period, build_schedule_c};
use crate::db::{
    self, Db,
    budgets::{BudgetCoverage, BudgetMonths, BudgetVarianceParams, compute_budget_variance},
    companies::Company,
    documents::open_items_as_of,
    verification::VerifiedLedger,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// 1 January, 2 January, a leap day, the day after it, a month end and 31 December.
fn risky_anchors() -> Vec<DemoAnchor> {
    [
        (2027, 1, 1),
        (2027, 1, 2),
        (2028, 2, 29),
        (2028, 3, 1),
        (2027, 5, 31),
        (2027, 12, 31),
    ]
    .into_iter()
    .filter_map(|(year, month, day)| NaiveDate::from_ymd_opt(year, month, day))
    .map(DemoAnchor::new)
    .collect()
}

/// Open documents on each control account add up to its balance.
fn assert_aging_matches_controls(
    db: &Db,
    company: &str,
    controls: &[&str],
    (anchor, currency): (DemoAnchor, Currency),
) -> TestResult {
    let date = anchor.date();
    let book = Company::bind(db.read(), company.parse()?)?;
    let open = open_items_as_of(&book, date)?;
    let balances = db::compute_trial_balance(&book, None, None, Some(date), currency)?;
    for control in controls {
        let documents: i64 = open
            .iter()
            .filter(|item| item.document.control_account.as_str() == *control)
            .map(|item| item.open_minor)
            .sum();
        let balance = balances
            .iter()
            .find(|row| row.code == *control)
            .map_or(0, |row| (row.debit_total - row.credit_total).abs());
        assert_eq!(
            documents, balance,
            "{date}: {company} {control} aging differs from its balance"
        );
        assert!(documents > 0, "{date}: {company} {control} has open items");
    }
    Ok(())
}

fn assert_walkthrough_reports(db: &Db, anchor: DemoAnchor) -> TestResult {
    let date = anchor.date();
    let year_start = date.with_ordinal(1).ok_or("year start")?;
    let consulting = Company::bind(db.read(), "acme-consulting".parse()?)?;

    let schedule = build_schedule_c(
        db,
        "acme-consulting",
        Period::new(year_start, date)?,
        Currency::USD,
    )?;
    let gross = schedule
        .summary()
        .lines()
        .iter()
        .find(|row| row.line() == Some("1"))
        .ok_or_else(|| format!("{date}: no Schedule C line 1"))?;
    assert!(gross.net().amount().minor_units() > 0, "{date}: line 1");

    for company in ["acme-consulting", "acme-products"] {
        let book = Company::bind(db.read(), company.parse()?)?;
        let summary = db::compute_tax_summary(&book, Some(year_start), Some(date), Currency::USD)?;
        for tag in ["income", "cogs", "supplies"] {
            if company == "acme-products" && tag == "supplies"
                || company == "acme-consulting" && tag == "cogs"
            {
                continue;
            }
            assert!(
                summary
                    .iter()
                    .any(|row| row.tax_category == tag && row.debit_total + row.credit_total > 0),
                "{date}: {company} tax summary has no {tag}"
            );
        }
    }

    let month = Month::try_from(u8::try_from(date.month())?)?;
    for (period, from) in [("this month", month), ("year to date", Month::January)] {
        let report = compute_budget_variance(
            db,
            &BudgetVarianceParams {
                company_slug: consulting.slug(),
                currency: Currency::USD,
                months: BudgetMonths::new(date.year(), from, month)?,
                account_type: None,
                coverage: BudgetCoverage::Budgeted,
            },
        )?;
        let line = report
            .rows()
            .iter()
            .find(|row| row.code == BUDGET_ACCOUNT)
            .ok_or_else(|| format!("{date}: the budget line is missing for {period}"))?;
        assert!(
            line.actual_amount.amount().minor_units() > 0,
            "{date}: the budget shows no actual for {period}"
        );
    }
    Ok(())
}

#[test]
fn walkthrough_books_verify_and_report_on_risky_anchors() -> TestResult {
    for anchor in risky_anchors() {
        let db = walkthrough_ledger(anchor)?;
        VerifiedLedger::read(&db)?;
        let usd = (anchor, Currency::USD);
        assert_aging_matches_controls(&db, "acme-consulting", &["1100", "2000"], usd)?;
        assert_aging_matches_controls(&db, "acme-products", &["1100"], usd)?;
        assert_walkthrough_reports(&db, anchor)?;
    }
    Ok(())
}

#[test]
fn every_country_and_a_multi_currency_profile_verify_on_risky_anchors() -> TestResult {
    let currencies = country_currencies()?;
    for anchor in risky_anchors() {
        let mut cases = vec![(
            profile(Currency::MXN, "trades", &[Currency::USD, Currency::JPY])?,
            Currency::MXN,
        )];
        for (index, &currency) in currencies.iter().enumerate() {
            cases.push((
                profile(currency, INDUSTRIES[index % INDUSTRIES.len()], &[])?,
                currency,
            ));
        }
        for (profile, primary) in cases {
            let db = ledger(&profile, anchor)?;
            VerifiedLedger::read(&db)?;
            assert_aging_matches_controls(
                &db,
                "demo-book-2",
                &["1100", "2100"],
                (anchor, primary),
            )?;
        }
    }
    Ok(())
}
