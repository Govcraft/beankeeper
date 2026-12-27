//! Tax basis of S corporation shareholders and partners.
//!
//! The setup and each year's facts are stored as audited records. The
//! worksheet itself is never stored: it reads the posted ledger and rolls every
//! year forward from the setup's opening figures, so corrections flow through.

mod corporate;
#[cfg(test)]
mod examples;
mod form_1065;
mod ledger;
mod partner;
mod proration;
mod roll;
mod shareholder;
mod sheet;
mod terms;

use std::collections::BTreeMap;

use beankeeper::types::{AccountCode, AccountType};
use rusqlite::{OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};

pub use form_1065::*;
pub use sheet::*;
pub use terms::*;

use super::{companies::Company, ids::ReceiptId};
use crate::error::CliError;
use roll::{BasisState, YearRoll};

/// The stored owners and opening figures, with their audit version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SetupRecord {
    pub receipt: ReceiptId,
    pub setup: BasisSetup,
}

/// One year's stored tax facts, with their audit version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct YearRecord {
    pub receipt: ReceiptId,
    pub facts: BasisYearFacts,
}

/// Everything recorded for a company's owner basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BasisRecords {
    pub setup: Option<SetupRecord>,
    pub years: Vec<YearRecord>,
}

fn decode<T: DeserializeOwned>(payload: &str) -> Result<T, CliError> {
    serde_json::from_str(payload)
        .map_err(|_| CliError::Database("invalid stored owner basis data".into()))
}

/// Read the setup and every year's facts.
///
/// # Errors
/// Returns database errors, including for undecodable records.
pub fn records(company: &Company<'_>) -> Result<BasisRecords, CliError> {
    let setup = company
        .read()
        .query_row(
            "SELECT receipt,payload FROM owner_basis_setups WHERE company_slug=?1",
            [company.slug()],
            |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    let mut query = company.read().prepare(
        "SELECT receipt,payload FROM owner_basis_years WHERE company_slug=?1 ORDER BY year",
    )?;
    let years = query.query_map([company.slug()], |row| {
        Ok((row.get(0)?, row.get::<_, String>(1)?))
    })?;
    Ok(BasisRecords {
        setup: setup
            .map(|(receipt, payload)| {
                Ok::<_, CliError>(SetupRecord {
                    receipt,
                    setup: decode(&payload)?,
                })
            })
            .transpose()?,
        years: years
            .map(|row| {
                let (receipt, payload) = row?;
                Ok(YearRecord {
                    receipt,
                    facts: decode(&payload)?,
                })
            })
            .collect::<Result<_, CliError>>()?,
    })
}

/// Compute one year's basis from the posted ledger.
///
/// # Errors
/// Returns a validation error without a setup for the year, or database errors.
pub fn worksheet(company: &Company<'_>, year: BasisYear) -> Result<BasisWorksheet, CliError> {
    let books = TaxBooks::read(company)?;
    let mut worksheets = books.worksheets(company, year)?;
    let unresolved: Vec<Finding> = worksheets
        .iter_mut()
        .flat_map(|worksheet| std::mem::take(&mut worksheet.unresolved))
        .collect();
    let mut worksheet = worksheets
        .pop()
        .ok_or_else(|| invalid("no tax year to compute"))?;
    worksheet.complete = unresolved.is_empty();
    worksheet.unresolved = unresolved;
    Ok(worksheet)
}

/// The recorded setup with each year's facts.
struct TaxBooks {
    setup: BasisSetup,
    facts: BTreeMap<BasisYear, BasisYearFacts>,
}

impl TaxBooks {
    fn read(company: &Company<'_>) -> Result<Self, CliError> {
        let records = records(company)?;
        Ok(Self {
            setup: require_setup(records.setup)?.setup,
            facts: records
                .years
                .into_iter()
                .map(|record| (record.facts.year, record.facts))
                .collect(),
        })
    }

    /// Compute every year from the first tracked one through `year`. Each
    /// worksheet lists its own year's findings only.
    fn worksheets(
        &self,
        company: &Company<'_>,
        year: BasisYear,
    ) -> Result<Vec<BasisWorksheet>, CliError> {
        let first = self.setup.first_year;
        if year < first {
            return Err(invalid(format!(
                "tax year {year} is before the first tracked year {first}"
            )));
        }
        let mut state = BasisState::opening(&self.setup);
        let mut worksheets = Vec::new();
        for step in first.through(year) {
            let empty = BasisYearFacts::empty(step);
            let facts = self.facts.get(&step).unwrap_or(&empty);
            let ledger = ledger::read(company, &self.setup, step)?;
            let (worksheet, next) = YearRoll::new(&self.setup, facts, &ledger)?.compute(&state)?;
            worksheets.push(worksheet);
            state = next;
        }
        Ok(worksheets)
    }
}

pub(in crate::db) fn require_setup(setup: Option<SetupRecord>) -> Result<SetupRecord, CliError> {
    setup.ok_or_else(|| {
        invalid(
            "this company has no owner basis setup; record the owners and opening figures first",
        )
    })
}

/// Check a setup and the years already recorded against the chart of accounts.
pub(in crate::db) fn validate_setup(
    company: &Company<'_>,
    setup: &BasisSetup,
    years: &[YearRecord],
) -> Result<(), CliError> {
    setup.validate()?;
    let accounts = Accounts::read(company)?;
    for owner in &setup.owners {
        for account in owner
            .contribution_accounts
            .iter()
            .chain(&owner.distribution_accounts)
        {
            accounts.require(account, &[AccountType::Equity])?;
        }
        for loan in &owner.loans {
            accounts.require(&loan.account, &[AccountType::Liability])?;
        }
        for payments in &owner.guaranteed_payments {
            accounts.require(&payments.account, &[AccountType::Expense])?;
        }
    }
    for row in &setup.accounts {
        let allowed: &[AccountType] = if row.item == BasisItem::BookOnly {
            &[
                AccountType::Revenue,
                AccountType::Expense,
                AccountType::Equity,
            ]
        } else {
            &[AccountType::Revenue, AccountType::Expense]
        };
        accounts.require(&row.account, allowed)?;
    }
    for id in &setup.excluded_transactions {
        let posted: bool = company.read().query_row(
            "SELECT EXISTS(SELECT 1 FROM posted_transactions WHERE company_slug=?1 AND id=?2)",
            params![company.slug(), id],
            |row| row.get(0),
        )?;
        if !posted {
            return Err(invalid(format!(
                "excluded transaction {id} is not a posted transaction of this company"
            )));
        }
    }
    for record in years {
        validate_year(setup, &record.facts, &accounts)?;
    }
    Ok(())
}

pub(in crate::db) fn validate_facts(
    company: &Company<'_>,
    setup: &BasisSetup,
    facts: &BasisYearFacts,
) -> Result<(), CliError> {
    validate_year(setup, facts, &Accounts::read(company)?)
}

fn validate_year(
    setup: &BasisSetup,
    facts: &BasisYearFacts,
    accounts: &Accounts,
) -> Result<(), CliError> {
    facts.validate(setup)?;
    for row in &facts.liabilities {
        accounts.require(&row.account, &[AccountType::Liability])?;
    }
    Ok(())
}

struct Accounts(BTreeMap<AccountCode, AccountType>);

impl Accounts {
    fn read(company: &Company<'_>) -> Result<Self, CliError> {
        let mut query = company
            .read()
            .prepare("SELECT code,type FROM accounts WHERE company_slug=?1")?;
        let rows = query.query_map([company.slug()], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(Self(rows.collect::<rusqlite::Result<_>>()?))
    }

    fn require(&self, account: &AccountCode, allowed: &[AccountType]) -> Result<(), CliError> {
        let kind = self
            .0
            .get(account)
            .ok_or_else(|| invalid(format!("account {account} does not exist")))?;
        if allowed.contains(kind) {
            return Ok(());
        }
        let allowed: Vec<&str> = allowed.iter().map(|kind| kind.code()).collect();
        Err(invalid(format!(
            "account {account} is a {} account; this use needs {}",
            kind.code(),
            allowed.join(" or ")
        )))
    }
}
