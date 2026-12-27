//! Passive activity losses of rentals and other passive businesses.
//!
//! The setup and each year's facts are stored as audited records. The
//! worksheet itself is never stored: it reads the posted ledger, completes Form
//! 8582 and carries unallowed losses forward from the setup's opening figures.

mod activity;
#[cfg(test)]
mod examples;
mod limit;
mod roll;
mod sheet;
mod terms;

use std::collections::BTreeMap;

use beankeeper::types::AccountType;
use serde::Serialize;

pub use activity::Treatment;
pub use sheet::*;
pub use terms::*;

use super::{
    audit::tax_facts::PASSIVE_LOSS,
    companies::Company,
    fixed_assets::tax,
    ids::ReceiptId,
    tax_facts::{Chart, FactYear, invalid, ledger, require_posted},
};
use crate::error::CliError;
use roll::{Books, YearRoll};

/// The stored activities and opening figures, with their audit version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassiveSetupRecord {
    pub receipt: ReceiptId,
    pub setup: PassiveSetup,
}

/// One year's stored facts, with their audit version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassiveYearRecord {
    pub receipt: ReceiptId,
    pub facts: PassiveYearFacts,
}

/// Everything recorded for a company's passive activities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassiveRecords {
    pub setup: Option<PassiveSetupRecord>,
    pub years: Vec<PassiveYearRecord>,
}

/// Read the setup and every year's facts.
///
/// # Errors
/// Returns database errors, including for undecodable records.
pub fn records(company: &Company<'_>) -> Result<PassiveRecords, CliError> {
    let setup = PASSIVE_LOSS.setup(company)?;
    Ok(PassiveRecords {
        setup: setup.map(|(receipt, setup)| PassiveSetupRecord { receipt, setup }),
        years: PASSIVE_LOSS
            .years(company)?
            .into_iter()
            .map(|(receipt, facts)| PassiveYearRecord { receipt, facts })
            .collect(),
    })
}

/// Compute one year's passive losses from the posted ledger.
///
/// # Errors
/// Returns a validation error without a setup for the year, or database errors.
pub fn worksheet(company: &Company<'_>, year: FactYear) -> Result<PassiveWorksheet, CliError> {
    let records = records(company)?;
    let setup = require_setup(records.setup)?.setup;
    if year < setup.first_year {
        return Err(invalid(format!(
            "tax year {year} is before the first tracked year {}",
            setup.first_year
        )));
    }
    let facts: BTreeMap<FactYear, PassiveYearFacts> = records
        .years
        .into_iter()
        .map(|record| (record.facts.year, record.facts))
        .collect();
    let mut carried = roll::opening(&setup);
    let mut unresolved = Vec::new();
    let mut current = None;
    for step in setup.first_year.through(year) {
        let range = step.range()?;
        let books = Books {
            activity: ledger::activity(company, range, &setup.excluded_transactions)?,
            foreign: ledger::foreign(company, range)?,
            assets: tax::year_by_asset(company, step.into())?,
        };
        let (worksheet, next) =
            YearRoll::new(&setup, step, facts.get(&step), &books).compute(&carried)?;
        unresolved.extend(worksheet.unresolved.iter().cloned());
        current = Some(worksheet);
        carried = next;
    }
    let mut worksheet = current.ok_or_else(|| invalid("no tax year to compute"))?;
    worksheet.complete = unresolved.is_empty();
    worksheet.unresolved = unresolved;
    Ok(worksheet)
}

pub(in crate::db) fn require_setup(
    setup: Option<PassiveSetupRecord>,
) -> Result<PassiveSetupRecord, CliError> {
    setup.ok_or_else(|| {
        invalid("this company has no passive loss setup; record its activities first")
    })
}

/// Check a setup and the years already recorded against the chart of accounts.
pub(in crate::db) fn validate_setup(
    company: &Company<'_>,
    setup: &PassiveSetup,
    years: &[PassiveYearRecord],
) -> Result<(), CliError> {
    setup.validate()?;
    let accounts = Chart::read(company)?;
    for activity in &setup.activities {
        for row in &activity.accounts {
            accounts.require(&row.account, &[AccountType::Revenue, AccountType::Expense])?;
        }
    }
    for account in &setup.outside_accounts {
        accounts.require(account, &[AccountType::Revenue, AccountType::Expense])?;
    }
    require_posted(company, &setup.excluded_transactions)?;
    years
        .iter()
        .try_for_each(|record| validate_facts(setup, &record.facts))
}

pub(in crate::db) fn validate_facts(
    setup: &PassiveSetup,
    facts: &PassiveYearFacts,
) -> Result<(), CliError> {
    facts.validate(setup)
}
