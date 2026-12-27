//! Worksheet output: findings, IRS-numbered lines and results in cents.

use beankeeper::types::{AccountCode, AccountType};
use chrono::NaiveDate;
use serde::Serialize;

use super::{
    corporate::{CorporateResult, CorporateYear},
    partner::PartnerResult,
    proration::{Cents, minor},
    shareholder::{LoanResult, LossResult, ShareholderResult},
    terms::{BasisItem, BasisKey, BasisYear, LoanKind},
};
use crate::{db::ids::TransactionId, error::CliError};

/// What a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// Activity in a currency other than US dollars.
    ForeignCurrency,
    /// An equity account moved but belongs to no owner.
    UnmappedEquity,
    /// Nondeductible expenses or tax-exempt income with the opposite sign.
    WrongSign,
    /// Partner amounts that do not add up to the partnership's total.
    AllocationMismatch,
    /// Partner units changed without explicit allocations.
    VaryingInterests,
    /// Units changed without the related stock or interest basis.
    InterestChange,
    /// A contribution account was debited on balance.
    ContributionDebit,
    /// A distribution account was credited on balance.
    DistributionCredit,
    /// A liability balance without a sharing rule.
    LiabilityUnclassified,
    /// More principal repaid than was owed.
    LoanOverpaid,
    /// The loan's roll-forward differs from its ledger balance.
    LoanBalance,
    /// New advances on open account debt already followed as a note.
    OpenAccountAdvance,
    /// Several open accounts, which the tax rules treat as one debt.
    OpenAccountSplit,
    /// Open account debt above 25,000 dollars, followed as a note.
    FollowedAsNote,
    /// Distributions that do not match share ownership.
    DisproportionateDistributions,
    /// Losses deducted before nondeductible expenses by election.
    OrderingElection,
    /// Ordinary income or a deduction without a Form 1065 line.
    LineUnassigned,
    /// A partner without a role for self-employment tax.
    PartnerRole,
    /// An owner adjustment that does not say how tax capital changes.
    CapitalChange,
    /// Tax capital assumed to equal the opening basis less liabilities.
    OpeningCapital,
    /// Opening liability shares without a recourse and nonrecourse split.
    OpeningLiabilities,
}

/// One fact to fix, or to know, before relying on the figures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub kind: FindingKind,
    pub year: BasisYear,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<BasisKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loan: Option<BasisKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub amount_minor: Option<i64>,
    pub detail: String,
}

impl Finding {
    pub(super) fn new(kind: FindingKind, year: BasisYear, detail: impl Into<String>) -> Self {
        Self {
            kind,
            year,
            owner: None,
            account: None,
            loan: None,
            amount_minor: None,
            detail: detail.into(),
        }
    }

    pub(super) fn owner(mut self, owner: &BasisKey) -> Self {
        self.owner = Some(owner.clone());
        self
    }

    pub(super) fn account(mut self, account: &AccountCode) -> Self {
        self.account = Some(account.clone());
        self
    }

    pub(super) fn loan(mut self, loan: &BasisKey) -> Self {
        self.loan = Some(loan.clone());
        self
    }

    pub(super) fn amount(mut self, amount: Cents) -> Result<Self, CliError> {
        self.amount_minor = Some(minor(amount)?);
        Ok(self)
    }
}

/// Business type of the worksheet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    SCorporation,
    Partnership,
}

/// A Schedule K or K-1 amount: income positive, deductions negative.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemAmount {
    pub item: BasisItem,
    pub amount_minor: i64,
}

/// How one ledger account entered the tax figures. Credits are positive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AccountUse {
    pub account: AccountCode,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: AccountType,
    pub item: BasisItem,
    /// True when the account is not in the setup and counts as ordinary.
    pub assumed: bool,
    pub net_minor: i64,
    /// Part of `net_minor` that is not deductible.
    #[serde(skip_serializing_if = "is_zero")]
    pub nondeductible_minor: i64,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
const fn is_zero(amount: &i64) -> bool {
    *amount == 0
}

/// One numbered line of an IRS form or worksheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Line {
    pub line: &'static str,
    pub title: &'static str,
    pub amount_minor: i64,
}

#[derive(Default)]
pub(super) struct Lines(pub(super) Vec<Line>);

impl Lines {
    pub(super) fn add(
        &mut self,
        line: &'static str,
        title: &'static str,
        amount: Cents,
    ) -> Result<(), CliError> {
        self.0.push(Line {
            line,
            title,
            amount_minor: minor(amount)?,
        });
        Ok(())
    }

    /// Add a detail line only when it holds an amount.
    pub(super) fn detail(
        &mut self,
        line: &'static str,
        title: &'static str,
        amount: Cents,
    ) -> Result<(), CliError> {
        if amount == 0 {
            return Ok(());
        }
        // Several items can share a line, such as both kinds of capital gain.
        if let Some(row) = self.0.iter_mut().find(|row| row.line == line) {
            row.amount_minor = minor(Cents::from(row.amount_minor) + amount)?;
            return Ok(());
        }
        self.add(line, title, amount)
    }
}

/// Current, carried, allowed and suspended amounts of one loss class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LossRow {
    pub line: &'static str,
    pub item: BasisItem,
    pub current_minor: i64,
    pub carried_in_minor: i64,
    /// Form 7203 columns (c) and (d) together, or the partner worksheet's
    /// column D.
    pub allowed_minor: i64,
    /// Part of `allowed_minor` that used debt basis.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_from_debt_minor: Option<i64>,
    pub suspended_minor: i64,
}

impl LossRow {
    fn new(row: &LossResult, line: &'static str, debt: bool) -> Result<Self, CliError> {
        Ok(Self {
            line,
            item: row.item,
            current_minor: minor(row.current)?,
            carried_in_minor: minor(row.carried_in)?,
            allowed_minor: minor(row.from_stock + row.from_debt)?,
            allowed_from_debt_minor: debt.then(|| minor(row.from_debt)).transpose()?,
            suspended_minor: minor(row.carried_out())?,
        })
    }
}

/// Character of the gain on a loan repaid above its basis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GainCharacter {
    Capital,
    Ordinary,
}

/// Form 7203 Part II for one loan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LoanSheet {
    pub loan: BasisKey,
    pub kind: LoanKind,
    /// True for open account debt that ended an earlier year above 25,000
    /// dollars.
    pub followed_as_note: bool,
    pub lines: Vec<Line>,
    pub ending_balance_minor: i64,
    pub ending_basis_minor: i64,
    pub gain_minor: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gain_character: Option<GainCharacter>,
}

impl LoanSheet {
    fn new(loan: &LoanResult) -> Result<Self, CliError> {
        let mut lines = Lines(Vec::new());
        let before = loan.opening_balance + loan.advances;
        lines.add(
            "16",
            "Loan balance at the beginning of the year",
            loan.opening_balance,
        )?;
        lines.add("17", "Additional loans", loan.advances)?;
        lines.add("18", "Loan balance before repayment", before)?;
        lines.add("19", "Principal repaid", loan.repayments)?;
        lines.add(
            "20",
            "Loan balance at the end of the year",
            loan.closing_balance(),
        )?;
        lines.add(
            "21",
            "Debt basis at the beginning of the year",
            loan.opening_basis,
        )?;
        lines.add("22", "Additional loans", loan.advances)?;
        lines.add("23", "Debt basis restoration", loan.restored)?;
        lines.add(
            "24",
            "Debt basis before repayment",
            loan.basis_before_repayment(),
        )?;
        lines.add("26", "Nontaxable debt repayment", loan.nontaxable_repayment)?;
        lines.add(
            "27",
            "Debt basis before nondeductible expenses and losses",
            loan.basis_after_repayment(),
        )?;
        lines.add(
            "28",
            "Nondeductible expenses in excess of stock basis",
            loan.nondeductible,
        )?;
        lines.add(
            "29",
            "Debt basis before losses and deductions",
            loan.basis_after_repayment() - loan.nondeductible,
        )?;
        lines.add(
            "30",
            "Allowable losses in excess of stock basis",
            loan.losses,
        )?;
        lines.add(
            "31",
            "Debt basis at the end of the year",
            loan.closing_basis(),
        )?;
        lines.add("34", "Reportable gain on repayment", loan.gain())?;
        Ok(Self {
            loan: loan.id.clone(),
            kind: loan.kind,
            followed_as_note: loan.is_converted(),
            lines: lines.0,
            ending_balance_minor: minor(loan.closing_balance())?,
            ending_basis_minor: minor(loan.closing_basis())?,
            gain_minor: minor(loan.gain())?,
            gain_character: (loan.gain() > 0).then_some(match loan.kind {
                LoanKind::FormalNote => GainCharacter::Capital,
                LoanKind::OpenAccount => GainCharacter::Ordinary,
            }),
        })
    }
}

/// A dated posting that moved an owner's account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerMovement {
    pub transaction_id: TransactionId,
    pub date: NaiveDate,
    pub account: AccountCode,
    /// Credits, such as contributions and advances, are positive.
    pub amount_minor: i64,
}

/// Year-end figures of one owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OwnerResult {
    Shareholder {
        ending_stock_basis_minor: i64,
        ending_debt_basis_minor: i64,
        /// Distributions taxed as dividends out of earnings and profits.
        dividend_minor: i64,
        nondividend_distribution_minor: i64,
        /// Capital gain from distributions above stock basis.
        distribution_gain_minor: i64,
        loan_repayment_gain_minor: i64,
        suspended_loss_minor: i64,
        /// Carried only under a section 1.1367-1(g) election.
        carried_nondeductible_minor: i64,
    },
    Partner {
        /// Outside basis including the share of partnership liabilities.
        ending_outside_basis_minor: i64,
        ending_liability_share_minor: i64,
        distribution_minor: i64,
        /// Gain from money, including relief from liabilities, above basis.
        distribution_gain_minor: i64,
        suspended_loss_minor: i64,
        carried_nondeductible_minor: i64,
    },
}

/// One owner's complete basis computation for the year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OwnerSheet {
    pub owner: BasisKey,
    pub name: String,
    /// Day-weighted share of the year's units, in percent.
    pub ownership_percent: String,
    pub result: OwnerResult,
    /// Schedule K-1 share of each item.
    pub items: Vec<ItemAmount>,
    /// Part I of Form 7203, or the partner basis worksheet.
    pub lines: Vec<Line>,
    pub losses: Vec<LossRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub loans: Vec<LoanSheet>,
    pub movements: Vec<OwnerMovement>,
}

/// Lines, loss rows and loans of either form.
pub(super) struct FormParts {
    pub(super) result: OwnerResult,
    pub(super) lines: Vec<Line>,
    pub(super) losses: Vec<LossRow>,
    pub(super) loans: Vec<LoanSheet>,
}

fn suspended(losses: &[LossResult]) -> Result<i64, CliError> {
    minor(losses.iter().map(LossResult::carried_out).sum())
}

/// Form 7203 line for an income item, with its title.
const fn stock_income(item: BasisItem) -> (&'static str, &'static str) {
    match item {
        BasisItem::OrdinaryIncome | BasisItem::BusinessInterest => {
            ("3a", "Ordinary business income")
        }
        BasisItem::RentalRealEstate => ("3b", "Net rental real estate income"),
        BasisItem::OtherRental => ("3c", "Other net rental income"),
        BasisItem::Interest => ("3d", "Interest income"),
        BasisItem::Dividends => ("3e", "Ordinary dividends"),
        BasisItem::Royalties => ("3f", "Royalties"),
        BasisItem::ShortTermCapitalGain | BasisItem::LongTermCapitalGain => {
            ("3g", "Net capital gains")
        }
        BasisItem::Section1231Gain => ("3h", "Net section 1231 gain"),
        BasisItem::TaxExemptIncome => ("3k", "Tax-exempt income"),
        _ => ("3i", "Other income"),
    }
}

const fn stock_loss(item: BasisItem) -> &'static str {
    match item {
        BasisItem::OrdinaryIncome | BasisItem::BusinessInterest => "35",
        BasisItem::RentalRealEstate => "36",
        BasisItem::OtherRental => "37",
        BasisItem::ShortTermCapitalGain | BasisItem::LongTermCapitalGain => "38",
        BasisItem::Section1231Gain => "39",
        BasisItem::Section179 => "41",
        BasisItem::CharitableContributions => "42",
        BasisItem::InvestmentInterest => "43",
        BasisItem::Section59e2 => "44",
        BasisItem::OtherDeductions => "45",
        BasisItem::ForeignTaxes => "46",
        _ => "40",
    }
}

/// Partner basis worksheet line for an income item, with its title.
const fn partner_income(item: BasisItem) -> (&'static str, &'static str) {
    match item {
        BasisItem::OrdinaryIncome | BasisItem::BusinessInterest => {
            ("4a", "Ordinary business income")
        }
        BasisItem::RentalRealEstate => ("4b", "Net rental real estate income"),
        BasisItem::OtherRental => ("4c", "Other net rental income"),
        BasisItem::Interest => ("4d", "Interest income"),
        BasisItem::Dividends => ("4e", "Ordinary dividends"),
        BasisItem::Royalties => ("4g", "Royalties"),
        BasisItem::ShortTermCapitalGain => ("4h", "Net short-term capital gain"),
        BasisItem::LongTermCapitalGain => ("4i", "Net long-term capital gain"),
        BasisItem::Section1231Gain => ("4j", "Net section 1231 gain"),
        BasisItem::TaxExemptIncome => ("4l", "Tax-exempt income"),
        _ => ("4k", "Other income"),
    }
}

const fn partner_loss(item: BasisItem) -> &'static str {
    match item {
        BasisItem::OrdinaryIncome => "15a",
        BasisItem::RentalRealEstate => "15b",
        BasisItem::OtherRental => "15c",
        BasisItem::ForeignTaxes => "15d",
        BasisItem::ShortTermCapitalGain => "15e",
        BasisItem::LongTermCapitalGain => "15f",
        BasisItem::Section1231Gain => "15g",
        BasisItem::Section179 => "15i",
        BasisItem::CharitableContributions => "15j",
        BasisItem::InvestmentInterest => "15k",
        BasisItem::Section59e2 => "15m",
        BasisItem::OtherDeductions => "15p",
        BasisItem::BusinessInterest => "15q",
        _ => "15h",
    }
}

pub(super) fn shareholder(
    result: &ShareholderResult,
    dividend: Cents,
) -> Result<FormParts, CliError> {
    let mut lines = Lines(Vec::new());
    lines.add(
        "1",
        "Stock basis at the beginning of the year",
        result.opening_stock,
    )?;
    lines.add(
        "2",
        "Capital contributions and stock acquired",
        result.contributions,
    )?;
    for (item, amount) in &result.income {
        let (line, title) = stock_income(*item);
        lines.detail(line, title, *amount)?;
    }
    lines.detail(
        "3m",
        "Other items that increase stock basis",
        result.other_increase,
    )?;
    let increases = result.before_distributions - result.opening_stock - result.contributions;
    lines.add("4", "Total of lines 3a through 3m", increases)?;
    lines.add(
        "5",
        "Stock basis before distributions",
        result.before_distributions,
    )?;
    lines.add(
        "6",
        "Distributions other than dividend distributions",
        result.distributions,
    )?;
    lines.add(
        "7",
        "Stock basis after distributions",
        result.after_distributions,
    )?;
    lines.detail("8a", "Nondeductible expenses", result.nondeductible)?;
    lines.add("9", "Total of lines 8a through 8c", result.nondeductible)?;
    lines.add(
        "10",
        "Stock basis before loss and deduction items",
        result.before_losses,
    )?;
    lines.add(
        "11",
        "Allowable loss and deduction items",
        result.losses_from_stock,
    )?;
    lines.add("12", "Debt basis restoration", result.debt_restored)?;
    lines.add(
        "13",
        "Other items that decrease stock basis",
        result.other_decreases,
    )?;
    lines.add(
        "14",
        "Total of lines 11, 12 and 13",
        result.losses_from_stock + result.debt_restored + result.other_decreases,
    )?;
    lines.add(
        "15",
        "Stock basis at the end of the year",
        result.closing_stock,
    )?;
    Ok(FormParts {
        result: OwnerResult::Shareholder {
            ending_stock_basis_minor: minor(result.closing_stock)?,
            ending_debt_basis_minor: minor(result.closing_debt())?,
            dividend_minor: minor(dividend)?,
            nondividend_distribution_minor: minor(result.distributions)?,
            distribution_gain_minor: minor(result.distribution_gain)?,
            loan_repayment_gain_minor: minor(result.loans.iter().map(LoanResult::gain).sum())?,
            suspended_loss_minor: suspended(&result.losses)?,
            carried_nondeductible_minor: minor(result.carried_nondeductible)?,
        },
        lines: lines.0,
        losses: result
            .losses
            .iter()
            .map(|row| LossRow::new(row, stock_loss(row.item), true))
            .collect::<Result<_, _>>()?,
        loans: result
            .loans
            .iter()
            .map(LoanSheet::new)
            .collect::<Result<_, _>>()?,
    })
}

pub(super) fn partner(result: &PartnerResult) -> Result<FormParts, CliError> {
    let mut lines = Lines(Vec::new());
    lines.add(
        "1",
        "Adjusted basis at the beginning of the year",
        result.opening_basis,
    )?;
    lines.add(
        "2",
        "Partnership interests acquired and contributions",
        result.contributions,
    )?;
    let closing = result.closing_liabilities;
    let change = result.liability_increase - result.liability_decrease;
    lines.add("3a", "Share of liabilities at the end of the year", closing)?;
    lines.add(
        "3b",
        "Share of liabilities at the beginning of the year",
        closing - change,
    )?;
    lines.add("3e", "Increase in liabilities", result.liability_increase)?;
    for (item, amount) in &result.income {
        let (line, title) = partner_income(*item);
        lines.detail(line, title, *amount)?;
    }
    lines.detail("4m", "Other increases to basis", result.other_increase)?;
    lines.detail(
        "4n",
        "Business interest expense",
        result.interest_added_back,
    )?;
    let increases = result.before_distributions
        - result.opening_basis
        - result.contributions
        - result.liability_increase;
    lines.add("4o", "Total of lines 4a through 4n", increases)?;
    lines.add(
        "7",
        "Total basis before decreases",
        result.before_distributions,
    )?;
    lines.add("8d", "Total distributions", result.distributions)?;
    lines.add("9c", "Decrease in liabilities", result.liability_decrease)?;
    lines.add(
        "10",
        "Total distributions and decrease in liabilities",
        result.distributions + result.liability_decrease,
    )?;
    lines.add(
        "11a",
        "Basis after distributions",
        result.after_distributions,
    )?;
    lines.add(
        "11b",
        "Gain on distributions in excess of basis",
        result.distribution_gain,
    )?;
    lines.add(
        "12",
        "Nondeductible expenses that reduce basis",
        result.nondeductible,
    )?;
    lines.add(
        "14",
        "Basis after nondeductible expenses",
        result.before_losses,
    )?;
    lines.detail("15r", "Other decreases to basis", result.other_decrease)?;
    lines.add(
        "16",
        "Allowable deductions and losses",
        result.before_losses - result.closing_basis,
    )?;
    lines.add(
        "18",
        "Adjusted basis at the end of the year",
        result.closing_basis,
    )?;
    Ok(FormParts {
        result: OwnerResult::Partner {
            ending_outside_basis_minor: minor(result.closing_basis)?,
            ending_liability_share_minor: minor(closing)?,
            distribution_minor: minor(result.distributions)?,
            distribution_gain_minor: minor(result.distribution_gain)?,
            suspended_loss_minor: suspended(&result.losses)?,
            carried_nondeductible_minor: minor(result.carried_nondeductible)?,
        },
        lines: lines.0,
        losses: result
            .losses
            .iter()
            .map(|row| LossRow::new(row, partner_loss(row.item), false))
            .collect::<Result<_, _>>()?,
        loans: Vec::new(),
    })
}

/// One Schedule M-2 line in the columns Beankeeper follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CorporateLine {
    pub line: &'static str,
    pub title: &'static str,
    /// Column (a), accumulated adjustments account.
    pub accumulated_adjustments_minor: i64,
    /// Column (c), accumulated earnings and profits.
    pub earnings_and_profits_minor: i64,
    /// Column (d), other adjustments account.
    pub other_adjustments_minor: i64,
}

impl CorporateLine {
    fn new(
        line: &'static str,
        title: &'static str,
        (adjustments, earnings, other): (Cents, Cents, Cents),
    ) -> Result<Self, CliError> {
        Ok(Self {
            line,
            title,
            accumulated_adjustments_minor: minor(adjustments)?,
            earnings_and_profits_minor: minor(earnings)?,
            other_adjustments_minor: minor(other)?,
        })
    }
}

/// Form 1120-S figures that follow from the distributions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CorporateSheet {
    /// Schedule M-2.
    pub schedule_m2: Vec<CorporateLine>,
    /// Schedule K lines 16c, 16d, 16e and 17c.
    pub schedule_k_lines: Vec<Line>,
    /// Distributions above every Schedule M-2 account. They are not entered
    /// there and still reduce stock basis.
    pub distributions_beyond_accounts_minor: i64,
}

pub(super) fn corporate(
    year: &CorporateYear,
    result: &CorporateResult,
    nondeductible: Cents,
    loan_repayments: Cents,
) -> Result<CorporateSheet, CliError> {
    let opening = year.opening;
    let closing = result.closing;
    let schedule_m2 = vec![
        CorporateLine::new(
            "1",
            "Balance at beginning of tax year",
            (
                opening.adjustments,
                opening.earnings_and_profits,
                opening.other_adjustments,
            ),
        )?,
        CorporateLine::new(
            "2",
            "Ordinary income from page 1",
            (year.ordinary_income, 0, 0),
        )?,
        CorporateLine::new(
            "3",
            "Other additions",
            (year.other_additions, 0, year.tax_exempt_income),
        )?,
        CorporateLine::new("4", "Loss from page 1", (-year.ordinary_loss, 0, 0))?,
        CorporateLine::new(
            "5",
            "Other reductions",
            (-year.other_reductions, 0, -year.tax_exempt_expenses),
        )?,
        CorporateLine::new(
            "6",
            "Combine lines 1 through 5",
            (
                result.adjustments_before,
                opening.earnings_and_profits,
                result.other_adjustments_before,
            ),
        )?,
        CorporateLine::new(
            "7",
            "Distributions",
            (
                result.from_adjustments,
                result.dividends,
                result.from_other_adjustments,
            ),
        )?,
        CorporateLine::new(
            "8",
            "Balance at end of tax year",
            (
                closing.adjustments,
                closing.earnings_and_profits,
                closing.other_adjustments,
            ),
        )?,
    ];
    let distributed: Cents = year.distributions.iter().map(|row| row.amount).sum();
    let mut lines = Lines(Vec::new());
    lines.add("16c", "Nondeductible expenses", nondeductible)?;
    lines.add("16d", "Distributions", distributed - result.dividends)?;
    lines.add(
        "16e",
        "Repayment of loans from shareholders",
        loan_repayments,
    )?;
    lines.add(
        "17c",
        "Dividend distributions paid from accumulated earnings and profits",
        result.dividends,
    )?;
    Ok(CorporateSheet {
        schedule_m2,
        schedule_k_lines: lines.0,
        distributions_beyond_accounts_minor: minor(result.beyond_accounts)?,
    })
}

/// A partnership liability on December 31 and each partner's share of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LiabilityUse {
    pub account: AccountCode,
    pub name: String,
    pub balance_minor: i64,
    /// `recourse`, `nonrecourse`, `excluded` or `unclassified`.
    pub sharing: &'static str,
    /// In the order of the setup's owners.
    pub shares_minor: Vec<i64>,
}

/// Owner basis of one company for one calendar tax year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BasisWorksheet {
    pub year: BasisYear,
    pub entity: EntityKind,
    pub currency: &'static str,
    /// False while `unresolved` has entries. The figures are then provisional.
    pub complete: bool,
    /// Facts to settle for this year or an earlier tracked year.
    pub unresolved: Vec<Finding>,
    /// Points for the preparer that need no change here.
    pub notices: Vec<Finding>,
    /// Business totals by Schedule K item.
    pub schedule_k: Vec<ItemAmount>,
    /// Business interest deducted within ordinary income.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub business_interest_minor: Option<i64>,
    pub owners: Vec<OwnerSheet>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub corporation: Option<CorporateSheet>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub liabilities: Vec<LiabilityUse>,
    pub accounts: Vec<AccountUse>,
    pub sources: &'static [&'static str],
}
