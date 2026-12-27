//! Worksheet output: findings, form lines and results in cents.

use beankeeper::types::AccountCode;
use serde::Serialize;

use super::{
    activity::Treatment,
    limit::{Form8582, Losses, Part, RowResult},
    terms::{ActivityItem, ActivityKind, CarriedLoss, FilingStatus, HomeCarryover},
};
use crate::{
    db::tax_facts::{
        FactKey, FactYear,
        cents::{Cents, minor},
        lines::{Line, Lines},
    },
    error::CliError,
};

/// What a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PassiveFindingKind {
    /// Activity in a currency other than US dollars.
    ForeignCurrency,
    /// A revenue or expense account that belongs to no activity.
    UnassignedAccount,
    /// Nothing recorded for the year.
    YearFactsMissing,
    /// Nothing recorded for an activity with amounts this year.
    ActivityFactsMissing,
    /// A rental without the length of its customers' stays.
    CustomerUseMissing,
    /// The special allowance depends on income that was not given.
    ModifiedAgiMissing,
    /// A home's deductions depend on what Schedule A would allow.
    ItemizedAmountMissing,
    /// Tax depreciation that is calculated but not posted.
    DepreciationUnposted,
    /// An asset's business use differs from the days the dwelling was rented.
    DepreciationShare,
    /// A home was sold while passive losses were still suspended.
    HomeDisposed,
    /// The ledger carries a book life, so tax depreciation can differ.
    BookDepreciation,
    /// A rental with rent and no depreciation.
    NoDepreciation,
    /// Short stays or services make a rental a business.
    NotRentalActivity,
    /// A dwelling used as a home, outside the passive loss rules.
    HomeUse,
    /// A home rented for fewer than 15 days.
    Unreported,
}

/// One fact to fix, or to know, before relying on the figures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassiveFinding {
    pub kind: PassiveFindingKind,
    pub year: FactYear,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<FactKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount_minor: Option<i64>,
    pub detail: String,
}

impl PassiveFinding {
    pub(super) fn new(kind: PassiveFindingKind, year: FactYear, detail: impl Into<String>) -> Self {
        Self {
            kind,
            year,
            activity: None,
            account: None,
            amount_minor: None,
            detail: detail.into(),
        }
    }

    pub(super) fn activity(mut self, id: &FactKey) -> Self {
        self.activity = Some(id.clone());
        self
    }

    pub(super) fn account(mut self, account: &AccountCode) -> Self {
        self.account = Some(account.clone());
        self
    }

    pub(super) fn amount(mut self, amount: Cents) -> Result<Self, CliError> {
        self.amount_minor = Some(minor(amount)?);
        Ok(self)
    }
}

/// One category as Schedule E shows it: income and costs are both positive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemLine {
    pub item: ActivityItem,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule_e_line: Option<&'static str>,
    pub total_minor: i64,
    /// Nondeductible part from the owner's personal use.
    pub personal_minor: i64,
    /// Income reported or cost deducted before the passive loss limits.
    pub deductible_minor: i64,
}

/// One activity for the year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActivitySheet {
    pub activity: FactKey,
    pub name: String,
    pub kind: ActivityKind,
    pub treatment: Treatment,
    pub items: Vec<ItemLine>,
    /// Costs carried from years of use as a home and deducted now.
    #[serde(skip_serializing_if = "is_zero")]
    pub home_carryover_used_minor: i64,
    /// Income less costs, as on Schedule E line 21.
    pub operations_minor: i64,
    #[serde(skip_serializing_if = "is_zero")]
    pub property_sale_minor: i64,
    /// Net income or loss before the passive loss limits.
    pub net_before_limits_minor: i64,
    /// Passive losses carried in from earlier years.
    pub carried_in_minor: i64,
    /// Losses deducted this year, including carried ones.
    pub allowed_loss_minor: i64,
    /// Amount that reaches the return after the limits.
    pub net_after_limits_minor: i64,
    /// Passive losses carried to next year.
    pub suspended_minor: i64,
    pub suspended: Vec<CarriedLoss>,
    /// Publication 527 Worksheet 5-1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_limit: Option<Vec<Line>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub home_carryover: Option<HomeCarryover>,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
const fn is_zero(amount: &i64) -> bool {
    *amount == 0
}

/// List suspended losses the way a setup takes them.
pub(super) fn carried(losses: &Losses) -> Result<Vec<CarriedLoss>, CliError> {
    losses
        .iter()
        .map(|(kind, amount)| {
            Ok(CarriedLoss {
                amount_minor: minor(*amount)?,
                active_participation: kind.active,
                source: kind.source,
            })
        })
        .collect()
}

/// One activity in Form 8582 Parts IV through VIII.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FormRow {
    pub activity: FactKey,
    pub part: &'static str,
    pub net_income_minor: i64,
    pub net_loss_minor: i64,
    pub prior_unallowed_minor: i64,
    /// Column (d) as a positive amount, or column (e) as a negative one.
    pub overall_minor: i64,
    /// Part VI column (c).
    pub special_allowance_minor: i64,
    /// Part VII column (c).
    pub unallowed_minor: i64,
    /// Part VIII column (c).
    pub allowed_minor: i64,
}

impl FormRow {
    pub(super) fn new(activity: &FactKey, result: &RowResult) -> Result<Self, CliError> {
        let row = &result.row;
        Ok(Self {
            activity: activity.clone(),
            part: match row.part {
                Part::Iv => "IV",
                Part::V => "V",
            },
            net_income_minor: minor(row.net_income())?,
            net_loss_minor: minor(row.net_loss())?,
            prior_unallowed_minor: minor(row.carried())?,
            overall_minor: minor(row.net_income() - row.net_loss() - row.carried())?,
            special_allowance_minor: minor(result.special_allowance)?,
            unallowed_minor: minor(result.unallowed)?,
            allowed_minor: minor(result.allowed())?,
        })
    }
}

/// Form 8582 with losses as positive amounts, except on lines 1d, 2d and 3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FormSheet {
    pub lines: Vec<Line>,
    pub activities: Vec<FormRow>,
}

pub(super) fn form_lines(form: &Form8582) -> Result<Vec<Line>, CliError> {
    let mut lines = Lines::default();
    let (active, other) = (form.active, form.other);
    lines.add("1a", "Active rentals with net income", active.income)?;
    lines.add("1b", "Active rentals with net loss", active.loss)?;
    lines.add("1c", "Prior years' unallowed losses", active.prior)?;
    lines.add("1d", "Combine lines 1a, 1b and 1c", active.combined())?;
    lines.add("2a", "Other activities with net income", other.income)?;
    lines.add("2b", "Other activities with net loss", other.loss)?;
    lines.add("2c", "Prior years' unallowed losses", other.prior)?;
    lines.add("2d", "Combine lines 2a, 2b and 2c", other.combined())?;
    lines.add("3", "Combine lines 1d and 2d", form.combined())?;
    if form.combined() >= 0 {
        return Ok(lines.0);
    }
    if let Some(special) = form.special {
        lines.add("4", "Smaller loss of line 1d or line 3", special.loss)?;
        lines.add("5", "Income ceiling", special.ceiling)?;
        if let Some(income) = special.modified_agi {
            lines.add("6", "Modified adjusted gross income", income)?;
            if special.room > 0 {
                lines.add("7", "Line 5 less line 6", special.room)?;
                lines.add("8", "Half of line 7, up to the maximum", special.limit)?;
            }
        }
        lines.add("9", "Special allowance", special.allowed)?;
    }
    lines.add(
        "10",
        "Income on lines 1a and 2a",
        active.income + other.income,
    )?;
    lines.add("11", "Total losses allowed", form.allowed())?;
    Ok(lines.0)
}

/// Totals of every activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassiveTotals {
    pub items: Vec<ItemLine>,
    /// Costs not deductible because of personal use, without depreciation.
    pub personal_minor: i64,
    pub net_before_limits_minor: i64,
    pub net_after_limits_minor: i64,
    /// Passive losses carried to next year.
    pub suspended_minor: i64,
}

/// Passive activity losses of one owner for one calendar tax year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PassiveWorksheet {
    pub year: FactYear,
    pub currency: &'static str,
    /// False while `unresolved` has entries. The figures are then provisional.
    pub complete: bool,
    /// Facts to settle for this year or an earlier tracked year.
    pub unresolved: Vec<PassiveFinding>,
    /// Points for the preparer that need no change here.
    pub notices: Vec<PassiveFinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filing_status: Option<FilingStatus>,
    pub totals: PassiveTotals,
    pub activities: Vec<ActivitySheet>,
    pub form_8582: FormSheet,
    pub sources: &'static [&'static str],
}
