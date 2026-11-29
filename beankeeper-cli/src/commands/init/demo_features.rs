//! Feature examples for the demo walkthrough, dated from the anchor and
//! written through audited domain APIs.
//!
//! Examples that year-to-date reports total (contractor payments, tax-mapped
//! supplies and the first loan payment) fall in the anchor's month, so their
//! totals are the same whichever month the demo is generated in.

use beankeeper::core::Frequency;
use beankeeper::core::investments::PositiveQuantity;
use beankeeper::loan::{AnnualRate, LoanTerm, LoanTerms};
use beankeeper::types::{Amount, Currency, Money, NonNegativeMoney, PositiveMoney};
use chrono::{Datelike, Months};

use super::{cr, cr_tax, dr, dr_tax, open_items, post, post_with_metadata, seed_company_accounts};
use crate::db::{self, Actor, Db, audit, investments, rules, schedules};
use crate::demo::DemoAnchor;
use crate::error::CliError;
use crate::identity::{Budget, Granted, Post, Reconcile};

/// Journal reference of the settlement example's charge, linked by `applies_to`.
const SETTLEMENT_CHARGE: &str = "AC-SETTLE-CHARGE-1";
/// Statement that cleared the settlement example.
const SETTLEMENT_STATEMENT: &str = "DEMO-SETTLEMENT-1";

pub(super) fn seed(db: &Db, actor: &Actor, anchor: DemoAnchor) -> Result<(), CliError> {
    seed_company_accounts(
        db,
        actor,
        "acme-consulting",
        &[
            (
                "1150",
                "Settlement Receivables",
                beankeeper::types::AccountType::Asset,
                None,
            ),
            (
                "2100",
                "Business Loan",
                beankeeper::types::AccountType::Liability,
                None,
            ),
            (
                "5400",
                "Loan Interest",
                beankeeper::types::AccountType::Expense,
                Some("sched-c:16c"),
            ),
            (
                "5500",
                "Contract Labor",
                beankeeper::types::AccountType::Expense,
                Some("sched-c:11"),
            ),
        ],
    )?;
    seed_company_accounts(
        db,
        actor,
        "personal",
        &[(
            "1200",
            "Brokerage Investments",
            beankeeper::types::AccountType::Asset,
            None,
        )],
    )?;
    seed_automation(db, actor, anchor)?;
    seed_tax_payments(db, actor, anchor)?;
    seed_investments(db, actor, anchor)?;
    seed_loan(db, actor, anchor)?;
    seed_settlement(db, actor, anchor)
}

fn seed_automation(db: &Db, actor: &Actor, anchor: DemoAnchor) -> Result<(), CliError> {
    Granted::<Budget>::with_db(db, actor, |grant| {
        audit::set_annual_budget(
            grant,
            &db::SetAnnualBudgetParams {
                company_slug: &"acme-consulting".parse()?,
                account_code: "5000",
                currency: Currency::USD,
                year: anchor.date().year(),
                annual_amount: 3_000_000,
                notes: Some("Office rent: $2,500 per month"),
            },
        )
    })?;
    Granted::<Post>::with_db(db, actor, |grant| {
        rules::create_rule(
            grant,
            &"acme-consulting".parse()?,
            (
                "office supplies".parse()?,
                "5200".parse().map_err(beankeeper::error::BeanError::from)?,
                Some(10.into()),
            )
                .into(),
        )
    })?;
    // Pending templates are separate from postings. This month's rent is the
    // first occurrence, so a dry run through today previews exactly one.
    let start = anchor.month_day(0, 5);
    Granted::<Post>::with_db(db, actor, |grant| {
        schedules::create_schedule(
            grant,
            &"acme-consulting".parse()?,
            &schedules::CreateScheduleParams {
                description: "Monthly office rent".into(),
                currency: Currency::USD,
                start_date: start,
                frequency: Frequency::Monthly,
                end_date: start.checked_add_months(Months::new(9)),
                entries: vec![dr_tax("5000", 250_000, "sched-c:20b"), cr("1000", 250_000)],
                metadata: None,
            },
        )
    })?;
    Ok(())
}

fn seed_tax_payments(db: &Db, actor: &Actor, anchor: DemoAnchor) -> Result<(), CliError> {
    use crate::db::counterparties::CounterpartyRole;

    let company = "acme-consulting".parse()?;
    let items = open_items(db, actor, &company);
    let studio = items.party(
        "Example Design Studio (fictional)",
        CounterpartyRole::Vendor,
        0,
    )?;
    for (reference, day, amount) in [
        ("AC-CONTRACT-001", 2, 90_000),
        ("AC-CONTRACT-002", 4, 60_000),
    ] {
        let id = post_with_metadata(
            (db, actor),
            "acme-consulting",
            (
                "Contractor payment - Example Design Studio (fictional)",
                anchor.month_day(0, day),
            ),
            &[dr_tax("5500", amount, "sched-c:11"), cr("1000", amount)],
            (reference, None),
            Some(r#"{"payee":"Example Design Studio (fictional)"}"#),
        )?;
        items.associate(&studio, id)?;
    }
    post(
        (db, actor),
        "acme-consulting",
        "Quarterly office supplies",
        anchor.month_day(0, 3),
        &[dr_tax("5200", 12_000, "sched-c:22"), cr("1000", 12_000)],
        ("AC-SUPPLIES-003", None),
    )?;
    Ok(())
}

fn seed_investments(db: &Db, actor: &Actor, anchor: DemoAnchor) -> Result<(), CliError> {
    Granted::<Post>::with_db(db, actor, |grant| {
        investments::create_security(
            grant,
            &"personal".parse()?,
            &investments::SecurityParams {
                symbol: "DEMO".parse()?,
                name: "Fictional Demo Fund".parse()?,
                currency: Currency::USD,
            },
        )
    })?;
    for (reference, months_back, quantity, cost) in [
        ("PR-BUY-001", 2, "10", 100_000),
        ("PR-BUY-002", 1, "5", 60_000),
    ] {
        Granted::<Post>::with_db(db, actor, |grant| {
            investments::buy(
                grant,
                &"personal".parse()?,
                &investments::BuyParams {
                    symbol: "DEMO".into(),
                    quantity: quantity
                        .parse::<PositiveQuantity>()
                        .map_err(|error| CliError::Bean(error.into()))?,
                    cost: PositiveMoney::new(Money::usd(cost))
                        .map_err(|error| CliError::Bean(error.into()))?,
                    date: anchor.month_day(months_back, 10),
                    asset: "1200".into(),
                    cash: "1100".into(),
                    reference: Some(reference.into()),
                },
            )
        })?;
    }
    Granted::<Post>::with_db(db, actor, |grant| {
        investments::sell(
            grant,
            &"personal".parse()?,
            &investments::SellParams {
                symbol: "DEMO".into(),
                quantity: "4"
                    .parse::<PositiveQuantity>()
                    .map_err(|error| CliError::Bean(error.into()))?,
                proceeds: NonNegativeMoney::new(Money::usd(52_000))
                    .map_err(|error| CliError::Bean(error.into()))?,
                date: anchor.month_day(0, 10),
                asset: "1200".into(),
                cash: "1100".into(),
                gain: "4100".into(),
                selection: investments::LotSelection::Fifo,
                reference: Some("PR-SELL-001".into()),
            },
        )
    })?;
    Granted::<Post>::with_db(db, actor, |grant| {
        investments::record_price(
            grant,
            &"personal".parse()?,
            &investments::PriceParams {
                symbol: "DEMO".into(),
                date: anchor.date(),
                price: NonNegativeMoney::new(Money::usd(13_000))
                    .map_err(|error| CliError::Bean(error.into()))?,
            },
        )
    })?;
    Ok(())
}

fn seed_loan(db: &Db, actor: &Actor, anchor: DemoAnchor) -> Result<(), CliError> {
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
        (db, actor),
        "acme-consulting",
        "Business loan funding: $12,000 at 6% for 12 months",
        anchor.month_day(1, 1),
        &[dr("1000", 1_200_000), cr("2100", 1_200_000)],
        ("AC-LOAN-FUNDING", None),
    )?;
    post(
        (db, actor),
        "acme-consulting",
        "Business loan payment 1",
        anchor.month_day(0, 1),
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
fn seed_settlement(db: &Db, actor: &Actor, anchor: DemoAnchor) -> Result<(), CliError> {
    let charge = post(
        (db, actor),
        "acme-consulting",
        "Settlement example - journal charge",
        anchor.days_before(30),
        &[dr("1150", 180_000), cr_tax("4000", 180_000, "sched-c:1")],
        (SETTLEMENT_CHARGE, None),
    )?;
    let metadata = serde_json::json!({ "applies_to": SETTLEMENT_CHARGE }).to_string();
    let payment = post_with_metadata(
        (db, actor),
        "acme-consulting",
        (
            "Settlement example - partial payment",
            anchor.days_before(6),
        ),
        &[dr("1000", 162_000), cr("1150", 162_000)],
        ("AC-SETTLE-PAYMENT-1", None),
        Some(&metadata),
    )?;
    for id in [charge, payment] {
        let (_, entries) = db::get_transaction(
            &crate::db::companies::Company::bind(db.read(), "acme-consulting".parse()?)?,
            id,
        )?;
        for entry in entries.iter().filter(|entry| entry.account_code == "1150") {
            Granted::<Reconcile>::with_db(db, actor, |grant| {
                audit::clear_entry(
                    grant,
                    &audit::ClearRequest {
                        company_slug: &"acme-consulting".parse()?,
                        transaction_id: id,
                        entry_id: entry.id,
                        amount: Some(162_000_i64.try_into()?),
                        date: anchor.date(),
                        statement: Some(SETTLEMENT_STATEMENT),
                        status: db::clearings::ClearingStatus::Cleared,
                    },
                )
            })?;
        }
    }
    Ok(())
}
