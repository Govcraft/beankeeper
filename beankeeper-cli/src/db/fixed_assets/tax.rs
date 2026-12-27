//! Federal tax depreciation (MACRS) for registered assets.
//!
//! An asset registered with a book life keeps its straight-line journal, and
//! its tax depreciation is only calculated. An asset registered without one is
//! kept on the tax basis, and [`post`] journals the calculated amounts.

mod facts;
mod limits;
mod portfolio;
mod schedule;
mod tables;
mod worksheet;

use std::{collections::BTreeMap, fmt, str::FromStr};

use beankeeper::types::{AccountCode, AccountType, Currency, DebitOrCredit};
use chrono::{Datelike, NaiveDate};
use rusqlite::params;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub(crate) use facts::{
    BusinessUse, FiledConvention, PriorDepreciation, SpecialAllowance, TaxClass, TaxFacts,
    UsePercent, Vehicle, YearUse,
};
use portfolio::{Holding, Portfolio};
pub(crate) use worksheet::{Section179Income, Worksheet, worksheet};

use super::{
    Asset, FixedAssetId, Movement, MovementKind, Terms, Writer, decode_error, get, invalid, line,
    require_account,
};
use crate::{
    db::{
        amounts::PositiveMinorUnits,
        audit,
        companies::{Company, CompanySlug},
        connection::ReadConn,
        ids::TransactionId,
        schema::TAX_DEPRECIATION_SCHEMA_VERSION,
        transactions::PostEntryParams,
    },
    error::CliError,
    identity::{Granted, Post},
    output::amounts::MoneyField,
};

/// Calendar tax year with built-in federal depreciation limits: 2025 or 2026.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "u16", into = "u16")]
pub(crate) struct DepreciationYear(#[schemars(range(min = 2025, max = 2026))] u16);

impl DepreciationYear {
    fn calendar(self) -> i32 {
        i32::from(self.0)
    }

    fn last_day(self) -> Result<NaiveDate, CliError> {
        NaiveDate::from_ymd_opt(self.calendar(), 12, 31)
            .ok_or_else(|| invalid("tax year is outside the supported calendar"))
    }
}

impl TryFrom<u16> for DepreciationYear {
    type Error = CliError;

    fn try_from(year: u16) -> Result<Self, Self::Error> {
        if limits::SUPPORTED_YEARS.contains(&year) {
            Ok(Self(year))
        } else {
            Err(invalid(format!(
                "tax depreciation supports tax years {} through {}",
                limits::SUPPORTED_YEARS.start(),
                limits::SUPPORTED_YEARS.end()
            )))
        }
    }
}

impl From<DepreciationYear> for u16 {
    fn from(year: DepreciationYear) -> Self {
        year.0
    }
}

impl FromStr for DepreciationYear {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.parse::<u16>()
            .map_err(|_| invalid("tax year must be a four-digit year"))?
            .try_into()
    }
}

impl fmt::Display for DepreciationYear {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// One immutable revision of an asset's tax facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::db) struct TaxRecord {
    pub(in crate::db) asset_id: FixedAssetId,
    pub(in crate::db) revision: u32,
    pub(in crate::db) facts: TaxFacts,
}

impl TaxRecord {
    /// Identity of this revision in the audit trail.
    pub(in crate::db) fn audit_id(&self) -> String {
        format!("{}:{}", self.asset_id, self.revision)
    }
}

/// One journal that brings a tax-basis asset to its calculated depreciation.
///
/// Corrections append another charge, so an amount can be negative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(in crate::db) struct TaxCharge {
    pub(in crate::db) asset_id: FixedAssetId,
    pub(in crate::db) transaction_id: TransactionId,
    pub(in crate::db) tax_year: u16,
    pub(in crate::db) date: NaiveDate,
    pub(in crate::db) amount: i64,
    /// Part of `amount` that is the section 179 deduction.
    pub(in crate::db) section_179: i64,
    pub(in crate::db) section_179_account: Option<AccountCode>,
}

impl TaxCharge {
    /// Journal lines this charge must have posted.
    pub(super) fn lines(&self, terms: &Terms) -> Result<Vec<PostEntryParams>, CliError> {
        let change = Change {
            amount: self.amount,
            section_179: self.section_179,
        };
        charge_lines(terms, change, self.section_179_account.as_ref())
    }
}

impl From<&TaxCharge> for Movement {
    fn from(charge: &TaxCharge) -> Self {
        Self {
            asset_id: charge.asset_id.clone(),
            transaction_id: charge.transaction_id,
            date: charge.date,
            kind: MovementKind::TaxDepreciation,
            amount: charge.amount,
        }
    }
}

/// Tax facts as entered, before the asset supplies its defaults.
#[derive(Debug, Clone)]
pub(crate) struct TaxInput {
    pub(crate) class: TaxClass,
    pub(crate) straight_line: bool,
    pub(crate) acquired_on: Option<NaiveDate>,
    pub(crate) placed_in_service: Option<NaiveDate>,
    pub(crate) basis: Option<PositiveMinorUnits>,
    pub(crate) business_use: BusinessUse,
    pub(crate) section_179_minor: i64,
    pub(crate) special_allowance: Option<SpecialAllowance>,
    pub(crate) vehicle: Option<Vehicle>,
    pub(crate) prior: Option<PriorDepreciation>,
}

impl TaxInput {
    fn into_facts(self, terms: &Terms) -> Result<TaxFacts, CliError> {
        let placed_in_service = self.placed_in_service.unwrap_or(terms.in_service);
        let special_allowance = match self.special_allowance {
            Some(choice) => choice,
            None if self.class.is_real_property() => SpecialAllowance::NotQualified,
            None => {
                return Err(invalid(
                    "state how the special depreciation allowance applies: allowed, elect-out, elect-40 or not-qualified",
                ));
            }
        };
        let facts = TaxFacts {
            class: self.class,
            straight_line: self.straight_line,
            acquired_on: self
                .acquired_on
                .unwrap_or_else(|| terms.acquired_on.min(placed_in_service)),
            placed_in_service,
            basis: self.basis.unwrap_or(terms.cost),
            business_use: self.business_use,
            section_179_minor: self.section_179_minor,
            special_allowance,
            vehicle: self.vehicle,
            prior: self.prior,
        };
        check(&facts, terms)?;
        Ok(facts)
    }
}

/// Check the facts by themselves and against the registered asset.
pub(super) fn check(facts: &TaxFacts, terms: &Terms) -> Result<(), CliError> {
    facts.check()?;
    if terms.currency != Currency::USD {
        return Err(invalid("tax depreciation requires a USD asset"));
    }
    if !terms.is_tax_basis() {
        return Ok(());
    }
    if facts.basis != terms.cost {
        return Err(invalid(
            "an asset kept on the tax basis needs a tax basis equal to its registered cost",
        ));
    }
    let prior = facts
        .prior
        .as_ref()
        .map_or(0, |prior| prior.depreciation_minor);
    if prior != terms.opening_depreciation_minor {
        return Err(invalid(format!(
            "prior tax depreciation of {prior} must equal the registered opening depreciation of {}",
            terms.opening_depreciation_minor
        )));
    }
    if facts.prior.is_none() && facts.service_year() < i32::from(*limits::SUPPORTED_YEARS.start()) {
        return Err(invalid(format!(
            "an asset kept on the tax basis and placed in service before {} needs its prior depreciation",
            limits::SUPPORTED_YEARS.start()
        )));
    }
    Ok(())
}

pub(super) fn supported(reader: ReadConn<'_>) -> Result<bool, CliError> {
    Ok(reader.schema_version()? >= TAX_DEPRECIATION_SCHEMA_VERSION)
}

/// Whether a transaction is a tax depreciation journal.
pub(super) fn posted(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    id: TransactionId,
) -> Result<bool, CliError> {
    if !supported(reader)? {
        return Ok(false);
    }
    Ok(reader.query_row(
        "SELECT EXISTS(SELECT 1 FROM fixed_asset_tax_charges WHERE company_slug=?1 AND transaction_id=?2)",
        params![company, id],
        |row| row.get(0),
    )?)
}

/// Every revision for a company, oldest first within each asset.
pub(super) fn records(company: &Company<'_>) -> Result<Vec<TaxRecord>, CliError> {
    if !supported(company.read())? {
        return Ok(Vec::new());
    }
    let mut query = company.read().prepare(
        "SELECT asset_id,revision,details FROM fixed_asset_tax_records
         WHERE company_slug=?1 ORDER BY asset_id,revision",
    )?;
    let rows = query.query_map([company.slug()], |row| {
        Ok(TaxRecord {
            asset_id: super::decode_text(row, 0)?,
            revision: row.get(1)?,
            facts: serde_json::from_str(row.get_ref(2)?.as_str()?)
                .map_err(|error| decode_error(2, error))?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Tax charges for one asset, or for the whole company.
pub(super) fn charges(
    company: &Company<'_>,
    asset: Option<&FixedAssetId>,
) -> Result<Vec<TaxCharge>, CliError> {
    if !supported(company.read())? {
        return Ok(Vec::new());
    }
    let mut query = company.read().prepare(
        "SELECT asset_id,transaction_id,tax_year,date,amount,section_179,section_179_account
         FROM fixed_asset_tax_charges
         WHERE company_slug=?1 AND (?2 IS NULL OR asset_id=?2) ORDER BY date,transaction_id",
    )?;
    let rows = query.query_map(
        params![company.slug(), asset.map(ToString::to_string)],
        |row| {
            Ok(TaxCharge {
                asset_id: super::decode_text(row, 0)?,
                transaction_id: row.get(1)?,
                tax_year: row.get(2)?,
                date: crate::db::calendar_date::read(row, 3)?,
                amount: row.get(4)?,
                section_179: row.get(5)?,
                section_179_account: row
                    .get::<_, Option<String>>(6)?
                    .map(|code| AccountCode::new(&code).map_err(|error| decode_error(6, error)))
                    .transpose()?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// What one asset with tax facts deducts in a year, for other tax worksheets.
#[derive(Debug, Clone)]
pub(in crate::db) struct AssetYear {
    pub(in crate::db) name: String,
    /// Account that receives the asset's depreciation.
    pub(in crate::db) expense_account: AccountCode,
    pub(in crate::db) business_use: UsePercent,
    /// Tax depreciation calculated but not yet in a ledger on the tax basis.
    pub(in crate::db) unposted: i64,
    /// Whether the ledger carries a book life instead of tax depreciation.
    pub(in crate::db) book_life: bool,
}

/// Every asset with tax facts that was held during a year.
pub(in crate::db) fn year_by_asset(
    company: &Company<'_>,
    year: u16,
) -> Result<Vec<AssetYear>, CliError> {
    let portfolio = Portfolio::load(company)?;
    let calendar = i32::from(year);
    let mut assets = Vec::new();
    for holding in portfolio
        .holdings
        .iter()
        .filter(|item| item.held_in(calendar))
    {
        let Some(facts) = &holding.facts else {
            continue;
        };
        let deductions = holding.deductions(portfolio.convention(facts))?;
        let terms = &holding.asset.terms;
        assets.push(AssetYear {
            name: terms.name.to_string(),
            expense_account: terms.accounts.expense.clone(),
            business_use: facts.business_use.in_year(calendar),
            unposted: if terms.is_tax_basis() {
                deductions.accumulated(calendar) - holding.posted_through(calendar)
            } else {
                0
            },
            book_life: !terms.is_tax_basis(),
        });
    }
    Ok(assets)
}

/// Save the tax facts for an asset. Repeating the current facts adds nothing.
pub(crate) fn set(
    grant: Granted<'_, Post>,
    slug: CompanySlug,
    id: &FixedAssetId,
    input: TaxInput,
) -> Result<TaxView, CliError> {
    grant.mutate("sp_fixed_asset_tax_set", |tx, actor| {
        let company = Company::bind(tx.read(), slug)?;
        let asset = get(&company, id)?;
        let facts = input.into_facts(&asset.terms)?;
        let current = records(&company)?
            .into_iter()
            .rfind(|record| record.asset_id == *id);
        if current.as_ref().is_none_or(|record| record.facts != facts) {
            if asset.terms.is_tax_basis()
                && super::movements(&company, id)?
                    .iter()
                    .any(|movement| movement.kind == MovementKind::Disposal)
            {
                return Err(invalid(
                    "the asset was disposed of on the tax basis, so its tax facts are final",
                ));
            }
            let record = TaxRecord {
                asset_id: id.clone(),
                revision: current.map_or(1, |record| record.revision + 1),
                facts,
            };
            audit::fixed_assets::store_tax_record(tx, actor, company.slug(), &record)?;
        }
        show(&company, id)
    })
}

/// Read an asset's current tax facts and its projected yearly deductions.
pub(crate) fn show(company: &Company<'_>, id: &FixedAssetId) -> Result<TaxView, CliError> {
    get(company, id)?;
    let portfolio = Portfolio::load(company)?;
    let holding = portfolio
        .find(id)
        .ok_or_else(|| CliError::NotFound(format!("asset {id} not found")))?;
    let facts = holding.facts.as_ref().ok_or_else(|| {
        CliError::NotFound(format!(
            "asset {id} has no tax facts; record them with fixed-asset tax-set"
        ))
    })?;
    let convention = portfolio.convention(facts);
    let deductions = holding.deductions(convention)?;
    Ok(TaxView {
        asset_id: id.clone(),
        name: holding.asset.terms.name.to_string(),
        revision: holding.revision,
        tax_basis_books: holding.asset.terms.is_tax_basis(),
        convention: convention.label(),
        schedule: deductions
            .years
            .iter()
            .map(|year| ScheduleRow {
                tax_year: year.year,
                recovery_year: year.recovery_year,
                rate_percent: worksheet::rate_percent(year.rate),
                section_179: usd("section_179_minor", year.section_179),
                special_allowance: usd("special_allowance_minor", year.special_allowance),
                depreciation: usd("depreciation_minor", year.regular),
                total: usd("total_minor", year.total()),
                accumulated: usd("accumulated_minor", deductions.accumulated(year.year)),
            })
            .collect(),
        facts: facts.clone(),
    })
}

fn usd(key: &'static str, amount: i64) -> MoneyField {
    MoneyField::from_minor(key, amount, Currency::USD)
}

#[derive(Debug, Serialize)]
pub(crate) struct TaxView {
    asset_id: FixedAssetId,
    name: String,
    revision: u32,
    /// Whether tax depreciation is what the ledger records for this asset.
    tax_basis_books: bool,
    facts: TaxFacts,
    convention: &'static str,
    schedule: Vec<ScheduleRow>,
}

#[derive(Debug, Serialize)]
pub(crate) struct ScheduleRow {
    tax_year: i32,
    recovery_year: usize,
    rate_percent: String,
    #[serde(flatten)]
    section_179: MoneyField,
    #[serde(flatten)]
    special_allowance: MoneyField,
    #[serde(flatten)]
    depreciation: MoneyField,
    #[serde(flatten)]
    total: MoneyField,
    #[serde(flatten)]
    accumulated: MoneyField,
}

impl TaxView {
    pub(crate) fn csv_rows(&self) -> impl Iterator<Item = ScheduleCsvRow> {
        self.schedule.iter().map(|row| ScheduleCsvRow {
            asset_id: self.asset_id.to_string(),
            tax_year: row.tax_year,
            recovery_year: row.recovery_year,
            rate_percent: row.rate_percent.clone(),
            section_179_minor: row.section_179.minor_units(),
            special_allowance_minor: row.special_allowance.minor_units(),
            depreciation_minor: row.depreciation.minor_units(),
            total_minor: row.total.minor_units(),
            accumulated_minor: row.accumulated.minor_units(),
        })
    }
}

#[derive(Serialize)]
pub(crate) struct ScheduleCsvRow {
    asset_id: String,
    tax_year: i32,
    recovery_year: usize,
    rate_percent: String,
    section_179_minor: i128,
    special_allowance_minor: i128,
    depreciation_minor: i128,
    total_minor: i128,
    accumulated_minor: i128,
}

impl fmt::Display for TaxView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{}  {}  {}  {} convention  placed in service {}",
            self.asset_id,
            self.name,
            self.facts.class.label(),
            self.convention,
            self.facts.placed_in_service
        )?;
        for row in &self.schedule {
            writeln!(
                f,
                "{}  year {}  {}%  section 179 {}  special allowance {}  depreciation {}  accumulated {}",
                row.tax_year,
                row.recovery_year,
                row.rate_percent,
                row.section_179.decimal(),
                row.special_allowance.decimal(),
                row.depreciation.decimal(),
                row.accumulated.decimal()
            )?;
        }
        Ok(())
    }
}

/// One tax depreciation journal posted by [`post`].
#[derive(Debug, Serialize)]
pub(crate) struct PostedCharge {
    asset_id: FixedAssetId,
    name: String,
    tax_year: u16,
    date: NaiveDate,
    #[serde(flatten)]
    amount: MoneyField,
    #[serde(flatten)]
    section_179: MoneyField,
    transaction_id: TransactionId,
}

#[derive(Serialize)]
pub(crate) struct PostedChargeCsvRow {
    asset_id: String,
    tax_year: u16,
    date: NaiveDate,
    amount_minor: i128,
    section_179_minor: i128,
    transaction_id: TransactionId,
}

impl PostedCharge {
    pub(crate) fn csv_row(&self) -> PostedChargeCsvRow {
        PostedChargeCsvRow {
            asset_id: self.asset_id.to_string(),
            tax_year: self.tax_year,
            date: self.date,
            amount_minor: self.amount.minor_units(),
            section_179_minor: self.section_179.minor_units(),
            transaction_id: self.transaction_id,
        }
    }
}

impl fmt::Display for PostedCharge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}  {}  {}  {} USD  transaction #{}",
            self.date,
            self.asset_id,
            self.name,
            self.amount.decimal(),
            self.transaction_id
        )
    }
}

/// Bring every tax-basis asset's ledger balance to its calculated tax
/// depreciation at the end of a year. Repeating it posts nothing more.
pub(crate) fn post(
    grant: Granted<'_, Post>,
    slug: CompanySlug,
    year: DepreciationYear,
    section_179_account: Option<&AccountCode>,
) -> Result<Vec<PostedCharge>, CliError> {
    grant.mutate("sp_fixed_asset_tax_post", |tx, actor| {
        let writer = Writer {
            tx,
            actor,
            company: Company::bind(tx.read(), slug)?,
        };
        if let Some(account) = section_179_account {
            require_account(&writer.company, account, &[AccountType::Expense])?;
        }
        let portfolio = Portfolio::load(&writer.company)?;
        // The worksheet applies the company-wide election and limit checks.
        worksheet::build(&portfolio, year, Section179Income::default())?;
        let mut posted = Vec::new();
        for holding in portfolio.tax_basis_in(year.calendar()) {
            let Some(change) = holding.change_for(&portfolio, year)? else {
                continue;
            };
            let Some(journal) = writer.post_tax_charge(
                &holding.asset,
                &holding.charges,
                (year.0, year.last_day()?),
                change,
                section_179_account,
            )?
            else {
                continue;
            };
            posted.push(PostedCharge {
                asset_id: journal.asset_id,
                name: holding.asset.terms.name.to_string(),
                tax_year: journal.tax_year,
                date: journal.date,
                amount: usd("amount", journal.amount),
                section_179: usd("section_179", journal.section_179),
                transaction_id: journal.transaction_id,
            });
        }
        Ok(posted)
    })
}

/// Depreciation still to be posted for one asset and year.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    amount: i64,
    section_179: i64,
}

impl Holding {
    /// Difference between the calculated and posted depreciation for a year.
    fn change_for(
        &self,
        portfolio: &Portfolio,
        year: DepreciationYear,
    ) -> Result<Option<Change>, CliError> {
        let deductions = self.tax_deductions(portfolio)?;
        let calendar = year.calendar();
        let earlier = calendar - 1;
        let id = &self.asset.id;
        if self.posted_through(earlier) != deductions.accumulated(earlier) {
            return Err(invalid(format!(
                "asset {id} has unposted tax depreciation for {earlier} or before; post {earlier} first"
            )));
        }
        let change = Change {
            amount: deductions.accumulated(calendar) - self.posted_through(calendar),
            section_179: deductions
                .in_year(calendar)
                .map_or(0, |deduction| deduction.section_179)
                - self.posted_section_179(year.0),
        };
        let disposed = self
            .disposed_on()
            .is_some_and(|date| date.year() <= calendar);
        if change.amount == 0 && (change.section_179 == 0 || disposed) {
            return Ok(None);
        }
        if disposed {
            return Err(invalid(format!(
                "asset {id} was disposed of with different tax depreciation, usually because a later change moved its convention; correct the gain or loss with a manual journal"
            )));
        }
        Ok(Some(change))
    }

    fn tax_deductions(&self, portfolio: &Portfolio) -> Result<portfolio::Deductions, CliError> {
        let facts = self.facts.as_ref().ok_or_else(|| {
            invalid(format!(
                "asset {} is kept on the tax basis but has no tax facts; record them with fixed-asset tax-set",
                self.asset.id
            ))
        })?;
        self.deductions(portfolio.convention(facts))
    }
}

impl Writer<'_> {
    /// Journal one change. Moving an amount between section 179 and other
    /// depreciation needs no journal when both use the same account.
    fn post_tax_charge(
        &self,
        asset: &Asset,
        earlier: &[TaxCharge],
        (tax_year, date): (u16, NaiveDate),
        change: Change,
        section_179_account: Option<&AccountCode>,
    ) -> Result<Option<TaxCharge>, CliError> {
        let same_year = || earlier.iter().filter(|charge| charge.tax_year == tax_year);
        // A correction returns section 179 to the account that received it.
        let section_179_account = if change.section_179 == 0 {
            None
        } else {
            section_179_account.cloned().or_else(|| {
                same_year()
                    .rev()
                    .find_map(|charge| charge.section_179_account.clone())
            })
        }
        .filter(|account| *account != asset.terms.accounts.expense);
        let entries = charge_lines(&asset.terms, change, section_179_account.as_ref())?;
        if entries.is_empty() {
            return Ok(None);
        }
        let transaction_id = self.post(
            &asset.terms,
            date,
            &entries,
            &format!(
                "asset-tax:{}:{tax_year}:{}",
                asset.id,
                same_year().count() + 1
            ),
            "Tax depreciation",
        )?;
        let journal = TaxCharge {
            asset_id: asset.id.clone(),
            transaction_id,
            tax_year,
            date,
            amount: change.amount,
            section_179: change.section_179,
            section_179_account,
        };
        audit::fixed_assets::store_tax_charge(self.tx, self.actor, self.company.slug(), &journal)?;
        Ok(Some(journal))
    }

    /// Settle a tax-basis asset's depreciation as of its disposal date and
    /// return the movements to carry into the disposal journal.
    pub(super) fn close_tax_basis(
        &self,
        asset: &Asset,
        date: NaiveDate,
    ) -> Result<Vec<Movement>, CliError> {
        let year = u16::try_from(date.year())
            .map_err(|_| invalid("disposal date is outside the supported calendar"))
            .and_then(DepreciationYear::try_from)?;
        let mut portfolio = Portfolio::load(&self.company)?;
        portfolio.dispose(&asset.id, date);
        let holding = portfolio
            .find(&asset.id)
            .ok_or_else(|| CliError::NotFound(format!("asset {} not found", asset.id)))?;
        let deductions = holding.tax_deductions(&portfolio)?;
        let earlier = year.calendar() - 1;
        if holding.posted_through(earlier) != deductions.accumulated(earlier) {
            return Err(invalid(format!(
                "asset {} has unposted tax depreciation for {earlier} or before; post {earlier} first",
                asset.id
            )));
        }
        let mut charges = holding.charges.clone();
        // Year-end charges already posted on or after the disposal date come
        // out on their own dates, so every later balance is right.
        let mut late = BTreeMap::<(u16, NaiveDate), Change>::new();
        for charge in charges.iter().filter(|charge| charge.date >= date) {
            let total = late
                .entry((charge.tax_year, charge.date))
                .or_insert(Change {
                    amount: 0,
                    section_179: 0,
                });
            total.amount -= charge.amount;
            total.section_179 -= charge.section_179;
        }
        for (period, change) in late {
            charges.extend(self.post_tax_charge(asset, &charges, period, change, None)?);
        }
        let final_year = Change {
            amount: deductions.accumulated(year.calendar()) - deductions.accumulated(earlier),
            section_179: 0,
        };
        charges.extend(self.post_tax_charge(asset, &charges, (year.0, date), final_year, None)?);
        Ok(charges.iter().map(Movement::from).collect())
    }
}

/// Signed debits by account, as journal lines.
fn charge_lines(
    terms: &Terms,
    change: Change,
    section_179_account: Option<&AccountCode>,
) -> Result<Vec<PostEntryParams>, CliError> {
    let separate = if section_179_account.is_some() {
        change.section_179
    } else {
        0
    };
    let debits = [
        (Some(&terms.accounts.expense), change.amount - separate),
        (section_179_account, separate),
        (Some(&terms.accounts.accumulated), -change.amount),
    ];
    debits
        .into_iter()
        .filter_map(|(account, amount)| Some((account?, amount)))
        .filter(|(_, amount)| *amount != 0)
        .map(|(account, amount)| {
            let side = if amount > 0 {
                DebitOrCredit::Debit
            } else {
                DebitOrCredit::Credit
            };
            line(account, side, amount.abs())
        })
        .collect()
}
