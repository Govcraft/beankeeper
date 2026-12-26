//! Feature examples for the demo walkthrough, dated from the anchor and
//! requested through the demo sink.
//!
//! Examples that year-to-date tax reports total (gross receipts, contractor
//! payments, tax-mapped supplies and the first loan payment) fall in the
//! anchor's month, so their totals are the same whichever day of the year the
//! demo is generated on, including 1 January.

use beankeeper::core::Frequency;
use beankeeper::core::investments::PositiveQuantity;
use beankeeper::loan::{AnnualRate, LoanTerm, LoanTerms};
use beankeeper::types::{AccountType, Amount, Currency, Money, NonNegativeMoney, PositiveMoney};
use chrono::{Datelike, Months};

use super::sink::{Clearing, DemoSink, Feature};
use super::{
    cr, cr_tax, demo_amount, dr, dr_tax, post, post_with_metadata, seed_company_accounts, slug,
};
use crate::db::{companies::CompanySlug, investments, schedules};
use crate::demo::DemoAnchor;
use crate::error::CliError;

/// Journal reference of the settlement example's charge, linked by `applies_to`.
const SETTLEMENT_CHARGE: &str = "AC-SETTLE-CHARGE-1";
/// Statement that cleared the settlement example.
const SETTLEMENT_STATEMENT: &str = "DEMO-SETTLEMENT-1";
/// The budgeted account. This month's supplies are posted, so the budget shows actuals.
pub(super) const BUDGET_ACCOUNT: &str = "5200";

pub(super) fn seed<S: DemoSink>(sink: &S, anchor: DemoAnchor) -> Result<(), CliError> {
    let consulting = slug("acme-consulting")?;
    let personal = slug("personal")?;
    seed_company_accounts(
        sink,
        &consulting,
        &[
            ("1150", "Settlement Receivables", AccountType::Asset, None),
            ("2100", "Business Loan", AccountType::Liability, None),
            (
                "5400",
                "Loan Interest",
                AccountType::Expense,
                Some("sched-c:16c"),
            ),
            (
                "5500",
                "Contract Labor",
                AccountType::Expense,
                Some("sched-c:11"),
            ),
        ],
    )?;
    seed_company_accounts(
        sink,
        &personal,
        &[("1200", "Brokerage Investments", AccountType::Asset, None)],
    )?;
    seed_automation(sink, &consulting, anchor)?;
    seed_tax_payments(sink, &consulting, anchor)?;
    seed_investments(sink, &personal, anchor)?;
    seed_loan(sink, &consulting, anchor)?;
    seed_settlement(sink, &consulting, anchor)
}

fn seed_automation<S: DemoSink>(
    sink: &S,
    company: &CompanySlug,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    sink.feature(
        company,
        Feature::Budget {
            account: BUDGET_ACCOUNT,
            currency: Currency::USD,
            year: anchor.date().year(),
            annual_minor: 360_000,
            notes: Some("Office supplies: $300 per month"),
        },
    )?;
    sink.feature(
        company,
        Feature::Rule(
            (
                "office supplies".parse()?,
                BUDGET_ACCOUNT
                    .parse()
                    .map_err(beankeeper::error::BeanError::from)?,
                Some(10.into()),
            )
                .into(),
        ),
    )?;
    // Pending templates are separate from postings. This month's rent is the
    // first occurrence, so a dry run through today previews exactly one.
    let start = anchor.month_day(0, 5);
    sink.feature(
        company,
        Feature::Schedule(schedules::CreateScheduleParams {
            description: "Monthly office rent".into(),
            currency: Currency::USD,
            start_date: start,
            frequency: Frequency::Monthly,
            end_date: start.checked_add_months(Months::new(9)),
            entries: vec![dr_tax("5000", 250_000, "sched-c:20b"), cr("1000", 250_000)],
            metadata: None,
        }),
    )
}

fn seed_tax_payments<S: DemoSink>(
    sink: &S,
    company: &CompanySlug,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    use crate::db::counterparties::CounterpartyRole;

    let studio = sink.party(
        company,
        "Example Design Studio (fictional)",
        CounterpartyRole::Vendor,
        0,
    )?;
    for (reference, day, amount) in [
        ("AC-CONTRACT-001", 2, 90_000),
        ("AC-CONTRACT-002", 4, 60_000),
    ] {
        let id = post_with_metadata(
            sink,
            company,
            (
                "Contractor payment - Example Design Studio (fictional)",
                anchor.month_day(0, day),
            ),
            &[dr_tax("5500", amount, "sched-c:11"), cr("1000", amount)],
            (reference, None),
            Some(r#"{"payee":"Example Design Studio (fictional)"}"#),
        )?;
        sink.associate(company, &studio, id)?;
    }
    post(
        sink,
        company,
        ("Quarterly office supplies", anchor.month_day(0, 3)),
        &[dr_tax("5200", 12_000, "sched-c:22"), cr("1000", 12_000)],
        ("AC-SUPPLIES-003", None),
    )?;
    Ok(())
}

fn seed_investments<S: DemoSink>(
    sink: &S,
    company: &CompanySlug,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    let quantity = |value: &str| {
        value
            .parse::<PositiveQuantity>()
            .map_err(|error| CliError::Bean(error.into()))
    };
    sink.feature(
        company,
        Feature::Security(investments::SecurityParams {
            symbol: "DEMO".parse()?,
            name: "Fictional Demo Fund".parse()?,
            currency: Currency::USD,
        }),
    )?;
    for (reference, months_back, shares, cost) in [
        ("PR-BUY-001", 2, "10", 100_000),
        ("PR-BUY-002", 1, "5", 60_000),
    ] {
        sink.feature(
            company,
            Feature::Buy(investments::BuyParams {
                symbol: "DEMO".into(),
                quantity: quantity(shares)?,
                cost: PositiveMoney::new(Money::usd(cost))
                    .map_err(|error| CliError::Bean(error.into()))?,
                date: anchor.month_day(months_back, 10),
                asset: "1200".into(),
                cash: "1100".into(),
                settlement: investments::TradeSettlement::Cash,
                reference: Some(reference.into()),
            }),
        )?;
    }
    sink.feature(
        company,
        Feature::Sell(investments::SellParams {
            symbol: "DEMO".into(),
            quantity: quantity("4")?,
            proceeds: NonNegativeMoney::new(Money::usd(52_000))
                .map_err(|error| CliError::Bean(error.into()))?,
            date: anchor.month_day(0, 10),
            asset: "1200".into(),
            cash: "1100".into(),
            settlement: investments::TradeSettlement::Cash,
            gain: "4100".into(),
            selection: investments::LotSelection::Fifo,
            reference: Some("PR-SELL-001".into()),
        }),
    )?;
    sink.feature(
        company,
        Feature::Price(investments::PriceParams {
            symbol: "DEMO".into(),
            date: anchor.date(),
            price: NonNegativeMoney::new(Money::usd(13_000))
                .map_err(|error| CliError::Bean(error.into()))?,
        }),
    )
}

fn seed_loan<S: DemoSink>(
    sink: &S,
    company: &CompanySlug,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    // Loans are stateless: store the funding and first calculated payment,
    // then show the original terms in the walkthrough's loan schedule command.
    let terms = LoanTerms::new(
        Amount::new(1_200_000),
        "6".parse::<AnnualRate>()
            .map_err(|error| CliError::Bean(error.into()))?,
        LoanTerm::new(12).map_err(|error| CliError::Bean(error.into()))?,
    )
    .map_err(|error| CliError::Bean(error.into()))?;
    let schedule = terms
        .schedule()
        .map_err(|error| CliError::Bean(error.into()))?;
    let first = schedule
        .payments
        .first()
        .ok_or_else(|| CliError::Validation("demo loan must have at least one payment".into()))?;
    let minor = |amount: Amount| {
        i64::try_from(amount.minor_units())
            .map_err(|error| CliError::Validation(format!("invalid demo loan amount: {error}")))
    };
    post(
        sink,
        company,
        (
            "Business loan funding: $12,000 at 6% for 12 months",
            anchor.month_day(1, 1),
        ),
        &[dr("1000", 1_200_000), cr("2100", 1_200_000)],
        ("AC-LOAN-FUNDING", None),
    )?;
    post(
        sink,
        company,
        ("Business loan payment 1", anchor.month_day(0, 1)),
        &[
            dr("2100", minor(first.principal)?),
            dr_tax("5400", minor(first.interest)?, "sched-c:16c"),
            cr("1000", minor(first.payment)?),
        ],
        ("AC-LOAN-001", None),
    )?;
    Ok(())
}

/// A journal-level charge and short payment for the account aging and
/// settlement reports. Typed invoices are the way to record customer billing;
/// this example shows `applies_to` linking for journals that are not documents.
/// The charge is 30 days old, so it can fall in the previous calendar year; it
/// carries the free-form `income` tag rather than a Schedule C line.
fn seed_settlement<S: DemoSink>(
    sink: &S,
    company: &CompanySlug,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    let charge = post(
        sink,
        company,
        (
            "Settlement example - journal charge",
            anchor.days_before(30),
        ),
        &[dr("1150", 180_000), cr_tax("4000", 180_000, "income")],
        (SETTLEMENT_CHARGE, None),
    )?;
    let metadata = serde_json::json!({ "applies_to": SETTLEMENT_CHARGE }).to_string();
    let payment = post_with_metadata(
        sink,
        company,
        (
            "Settlement example - partial payment",
            anchor.days_before(6),
        ),
        &[dr("1000", 162_000), cr("1150", 162_000)],
        ("AC-SETTLE-PAYMENT-1", None),
        Some(&metadata),
    )?;
    for id in [charge, payment] {
        sink.clear(
            company,
            id,
            &Clearing {
                account: "1150",
                amount: demo_amount(162_000),
                date: anchor.date(),
                statement: SETTLEMENT_STATEMENT,
            },
        )?;
    }
    Ok(())
}
