//! Validated basis facts that a company's journal cannot supply by itself.

use std::{collections::BTreeSet, fmt, str::FromStr};

use beankeeper::types::AccountCode;
use chrono::NaiveDate;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::form_1065::Form1065Line;
use crate::{db::ids::TransactionId, error::CliError};

/// Largest single amount accepted, so that exact proration cannot overflow.
pub(super) const MAX_MINOR: i64 = 10_000_000_000_000_000;
const MAX_UNITS: u64 = 1_000_000_000;

pub(super) fn invalid(message: impl Into<String>) -> CliError {
    CliError::Validation(message.into())
}

/// Calendar tax year whose basis rules were checked against IRS sources: 2025
/// or 2026.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "u16", into = "u16")]
pub struct BasisYear(#[schemars(range(min = 2025, max = 2026))] u16);

impl BasisYear {
    pub(super) const LAST: u16 = 2026;

    /// First and last day of the calendar tax year.
    pub(super) fn range(self) -> Result<(NaiveDate, NaiveDate), CliError> {
        let year = i32::from(self.0);
        NaiveDate::from_ymd_opt(year, 1, 1)
            .zip(NaiveDate::from_ymd_opt(year, 12, 31))
            .ok_or_else(|| invalid("tax year is outside the calendar range"))
    }

    /// Every supported year from this one through `last`.
    pub(super) fn through(self, last: Self) -> impl Iterator<Item = Self> {
        (self.0..=last.0).map(Self)
    }
}

impl TryFrom<u16> for BasisYear {
    type Error = CliError;

    fn try_from(raw: u16) -> Result<Self, Self::Error> {
        if (2025..=Self::LAST).contains(&raw) {
            Ok(Self(raw))
        } else {
            Err(invalid(format!(
                "owner basis supports tax years 2025 and 2026, not {raw}"
            )))
        }
    }
}

impl From<BasisYear> for u16 {
    fn from(year: BasisYear) -> Self {
        year.0
    }
}

impl FromStr for BasisYear {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.parse::<u16>()
            .map_err(|_| invalid("tax year must be four digits"))?
            .try_into()
    }
}

impl fmt::Display for BasisYear {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Short lowercase key of an owner or loan, such as alice or note-1: 1 to 40
/// letters, digits or hyphens, starting with a letter or digit.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct BasisKey(String);

impl TryFrom<String> for BasisKey {
    type Error = CliError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        let valid = (1..=40).contains(&raw.len())
            && !raw.starts_with('-')
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if valid {
            Ok(Self(raw))
        } else {
            Err(invalid(format!(
                "key {raw:?} must be 1 to 40 lowercase letters, digits or hyphens"
            )))
        }
    }
}

impl From<BasisKey> for String {
    fn from(key: BasisKey) -> Self {
        key.0
    }
}

impl fmt::Display for BasisKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Which item of the owner's Schedule K-1 an amount belongs to. `book_only`
/// is accepted for account treatments alone and leaves the account out of the
/// tax figures.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Schedule K-1 item: `ordinary_income` (trade or business income and expenses), `business_interest` (interest expense deducted in ordinary income, tracked because partners limit it as its own loss class), `rental_real_estate`, `other_rental`, `interest`, `dividends`, `royalties`, `short_term_capital_gain`, `long_term_capital_gain`, `section_1231_gain`, `other_income`, `tax_exempt_income`, `section_179`, `charitable_contributions`, `investment_interest`, `section_59e2`, `other_deductions`, `foreign_taxes`, `nondeductible_expenses`, `tax_exempt_expenses` (nondeductible costs of earning tax-exempt income) or `book_only` (account treatments only: leave the account out, for example book depreciation replaced by tax depreciation)."
)]
pub enum BasisItem {
    OrdinaryIncome,
    BusinessInterest,
    RentalRealEstate,
    OtherRental,
    Interest,
    Dividends,
    Royalties,
    ShortTermCapitalGain,
    LongTermCapitalGain,
    #[serde(rename = "section_1231_gain")]
    Section1231Gain,
    OtherIncome,
    TaxExemptIncome,
    #[serde(rename = "section_179")]
    Section179,
    CharitableContributions,
    InvestmentInterest,
    #[serde(rename = "section_59e2")]
    Section59e2,
    OtherDeductions,
    ForeignTaxes,
    NondeductibleExpenses,
    TaxExemptExpenses,
    BookOnly,
}

impl BasisItem {
    /// Reduces basis without being deductible.
    pub(super) const fn is_nondeductible(self) -> bool {
        matches!(self, Self::NondeductibleExpenses | Self::TaxExemptExpenses)
    }

    /// Part of ordinary business income on page 1 of the return.
    pub(super) const fn is_ordinary(self) -> bool {
        matches!(self, Self::OrdinaryIncome | Self::BusinessInterest)
    }

    /// Belongs in the other adjustments account rather than the AAA.
    pub(super) const fn is_tax_exempt(self) -> bool {
        matches!(self, Self::TaxExemptIncome | Self::TaxExemptExpenses)
    }
}

fn require_real_item(item: BasisItem, place: &str) -> Result<(), CliError> {
    if item == BasisItem::BookOnly {
        return Err(invalid(format!("{place} cannot use book_only")));
    }
    Ok(())
}

fn require_amount(amount: i64, minimum: i64, name: &str) -> Result<(), CliError> {
    if (minimum..=MAX_MINOR).contains(&amount) {
        return Ok(());
    }
    Err(invalid(if minimum < 0 {
        format!("{name} is outside the supported range")
    } else {
        format!("{name} must be zero or more cents, within the supported range")
    }))
}

fn require_text(text: &str, name: &str) -> Result<(), CliError> {
    if text.trim().is_empty() || text.chars().count() > 200 || text.chars().any(char::is_control) {
        return Err(invalid(format!(
            "{name} must be 1 to 200 printable characters"
        )));
    }
    Ok(())
}

/// How the business is taxed, with the corporate accounts an S corporation
/// carries into the first tracked year. Set `kind` to `s_corporation` or
/// `partnership`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum BasisEntity {
    /// Files Form 1120-S. Owners get a Form 7203 stock and debt basis and the
    /// corporation gets a Schedule M-2 roll-forward.
    SCorporation {
        /// Accumulated adjustments account in cents at the start of the first
        /// tracked year, from the prior Schedule M-2 line 8 column (a). It can
        /// be negative. Defaults to 0.
        #[serde(default)]
        accumulated_adjustments_minor: i64,
        /// Other adjustments account in cents at the start of the first
        /// tracked year, from the prior Schedule M-2 column (d). Defaults to 0.
        #[serde(default)]
        other_adjustments_minor: i64,
        /// Accumulated earnings and profits in cents left from C corporation
        /// years, from the prior Schedule M-2 column (c). Defaults to 0.
        #[serde(default)]
        #[schemars(range(min = 0))]
        earnings_and_profits_minor: i64,
    },
    /// Files Form 1065. Owners get an outside basis that includes their share
    /// of partnership liabilities.
    Partnership {},
}

impl BasisEntity {
    pub(super) const fn is_partnership(&self) -> bool {
        matches!(self, Self::Partnership {})
    }
}

/// Units held from a date until the owner's next listed date.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Interest {
    /// First day these units count, as YYYY-MM-DD. The seller is still treated
    /// as the holder on the day of a sale, so use the next day.
    #[schemars(with = "String")]
    pub from: NaiveDate,
    /// Shares held, or profit-sharing units for a partnership. Only the ratio
    /// to the other owners matters, so 50 and 50 works for equal halves. Use 0
    /// once the owner has left.
    #[schemars(range(max = 1_000_000_000))]
    pub units: u64,
}

/// A loss or deduction carried in because earlier basis was too low.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuspendedLoss {
    /// Item the loss keeps its character as, such as `ordinary_income`.
    pub item: BasisItem,
    /// Suspended amount as a positive number of cents.
    #[schemars(range(min = 1))]
    pub amount_minor: i64,
}

/// Whether a shareholder loan is evidenced in writing: `formal_note` or
/// `open_account` (advances with no written instrument).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoanKind {
    FormalNote,
    OpenAccount,
}

/// Money an S corporation shareholder personally lent the corporation. Bank
/// loans the shareholder only guarantees give no debt basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShareholderLoan {
    /// Key of this loan, such as note-1, unique for the owner.
    pub id: BasisKey,
    /// `formal_note` for a written note, or `open_account` for undocumented
    /// advances.
    pub kind: LoanKind,
    /// Liability account code that holds only this loan's principal. Credits
    /// are read as advances and debits as principal repayments.
    #[schemars(with = "String")]
    pub account: AccountCode,
    /// Principal owed in cents at the start of the first tracked year. Use 0
    /// for a loan made later. Defaults to 0.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub opening_balance_minor: i64,
    /// Debt basis in cents at the start of the first tracked year. It is lower
    /// than the principal when earlier losses used it. Defaults to 0.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub opening_basis_minor: i64,
}

/// What a guaranteed payment pays for: `services`, `capital` (use of the
/// partner's capital) or `health_insurance` (medical insurance premiums paid
/// for the partner or the partner's family).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GuaranteedPaymentKind {
    Services,
    Capital,
    HealthInsurance,
}

/// Guaranteed payments to one partner, deducted on Form 1065 line 10.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuaranteedPayments {
    /// Expense account code that records only this partner's guaranteed
    /// payments of this kind.
    #[schemars(with = "String")]
    pub account: AccountCode,
    /// What the payments are for.
    pub kind: GuaranteedPaymentKind,
}

/// How self-employment tax treats a partner: `general` (individual general
/// partner or LLC member-manager), `limited` (individual limited partner) or
/// `not_individual` (corporation, partnership, estate, trust, exempt
/// organization or IRA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartnerRole {
    General,
    Limited,
    NotIndividual,
}

/// One shareholder or partner, with the basis carried into the first tracked
/// year and the accounts that record this owner's money.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BasisOwner {
    /// Key used for this owner in later calls, such as partner-a.
    pub id: BasisKey,
    /// Name shown on the worksheet.
    pub name: String,
    /// Units held over time, oldest first. Start with the owner's first day,
    /// or any earlier date. The earliest date of all owners starts the
    /// business's first tax year.
    #[schemars(length(min = 1))]
    pub interests: Vec<Interest>,
    /// Stock basis (S corporation) or outside basis (partnership) in cents at
    /// the start of the first tracked year. A partner's figure includes the
    /// share of partnership liabilities given in `opening_liabilities_minor`.
    #[schemars(range(min = 0))]
    pub opening_basis_minor: i64,
    /// Partnership only: this partner's share of partnership liabilities in
    /// cents at the start of the first tracked year, already included in
    /// `opening_basis_minor`. Defaults to 0.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub opening_liabilities_minor: i64,
    /// Losses and deductions suspended for lack of basis before the first
    /// tracked year. Defaults to none.
    #[serde(default)]
    pub suspended: Vec<SuspendedLoss>,
    /// Equity account codes that record only this owner's capital
    /// contributions. Defaults to none.
    #[serde(default)]
    #[schemars(with = "Vec<String>")]
    pub contribution_accounts: Vec<AccountCode>,
    /// Equity account codes that record only this owner's draws or
    /// distributions. Defaults to none.
    #[serde(default)]
    #[schemars(with = "Vec<String>")]
    pub distribution_accounts: Vec<AccountCode>,
    /// S corporation only: loans this shareholder made to the corporation.
    /// Defaults to none.
    #[serde(default)]
    pub loans: Vec<ShareholderLoan>,
    /// S corporation only: first tax year of an election under Regulations
    /// section 1.1367-1(g) to deduct losses before nondeductible expenses
    /// reduce basis. Omit when no election was filed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub losses_first_from: Option<BasisYear>,
    /// Partnership only: how self-employment tax treats this partner. The Form
    /// 1065 report needs it. Ask when the operating agreement does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<PartnerRole>,
    /// Partnership only: tax-basis capital account in cents at the start of the
    /// first tracked year, from the prior Schedule K-1 item L. It can be
    /// negative. Defaults to `opening_basis_minor` less
    /// `opening_liabilities_minor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening_capital_minor: Option<i64>,
    /// Partnership only: accounts that record this partner's guaranteed
    /// payments. Defaults to none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guaranteed_payments: Vec<GuaranteedPayments>,
}

/// Tax treatment of one ledger account. Revenue and expense accounts that are
/// not listed count as ordinary business income and are named on the worksheet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AccountTreatment {
    /// Revenue or expense account code. With `book_only` it can also be an
    /// equity account that holds no owner's money.
    #[schemars(with = "String")]
    pub account: AccountCode,
    /// Schedule K-1 item the account's activity belongs to.
    pub item: BasisItem,
    /// Whole percentage of the account that is not deductible, such as 50 for
    /// business meals. The rest keeps `item`. Omit it when the account is
    /// fully deductible.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 99))]
    pub nondeductible_percent: Option<u8>,
    /// Partnership only: Form 1065 page 1 line of an `ordinary_income` or
    /// `business_interest` account. Business interest defaults to line 15.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<Form1065Line>,
}

/// Only ordinary business income and its interest appear on page 1.
fn require_page_one(
    line: Option<Form1065Line>,
    item: BasisItem,
    partnership: bool,
) -> Result<(), CliError> {
    if line.is_none() || partnership && item.is_ordinary() {
        return Ok(());
    }
    Err(invalid(
        "a Form 1065 line needs a partnership and the item ordinary_income or business_interest",
    ))
}

/// Owners, opening tax balances and account treatments for one company. Money
/// fields are integers in cents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BasisSetup {
    /// S corporation or partnership, with the corporation's opening accounts.
    pub entity: BasisEntity,
    /// First calendar tax year to compute, 2025 or 2026. Every opening figure
    /// is as of January 1 of this year.
    pub first_year: BasisYear,
    /// Every shareholder or partner.
    #[schemars(length(min = 1))]
    pub owners: Vec<BasisOwner>,
    /// Treatments for accounts that are not plain ordinary income or expense.
    /// Defaults to none.
    #[serde(default)]
    pub accounts: Vec<AccountTreatment>,
    /// IDs of posted transactions to leave out of every year's activity: opening
    /// balance journals dated in a tracked year, which the opening figures
    /// already cover, and year-end closing entries. Liability balances still
    /// include them. Defaults to none.
    #[serde(default)]
    pub excluded_transactions: Vec<TransactionId>,
}

impl BasisSetup {
    pub(super) fn owner(&self, id: &BasisKey) -> Option<&BasisOwner> {
        self.owners.iter().find(|owner| &owner.id == id)
    }

    /// Every account that holds one owner's money.
    pub(super) fn owner_accounts(&self) -> impl Iterator<Item = &AccountCode> {
        self.owners.iter().flat_map(BasisOwner::accounts)
    }

    /// First day of the tax year. A business formed during the year has a short
    /// first tax year.
    pub(super) fn first_day(&self, january: NaiveDate, end: NaiveDate) -> NaiveDate {
        self.owners
            .iter()
            .flat_map(|owner| &owner.interests)
            .map(|interest| interest.from)
            .min()
            .filter(|date| *date <= end)
            .map_or(january, |date| date.max(january))
    }

    pub(super) fn pays_guaranteed(&self, account: &AccountCode) -> bool {
        self.owners
            .iter()
            .flat_map(|owner| &owner.guaranteed_payments)
            .any(|row| &row.account == account)
    }

    /// Units each owner holds at the end of a day.
    pub(super) fn units(&self, date: NaiveDate) -> Vec<u64> {
        self.owners.iter().map(|owner| owner.units(date)).collect()
    }

    pub(super) fn treatment(&self, account: &AccountCode) -> Option<&AccountTreatment> {
        self.accounts.iter().find(|row| &row.account == account)
    }

    /// Check every rule that needs no ledger access.
    pub(super) fn validate(&self) -> Result<(), CliError> {
        if let BasisEntity::SCorporation {
            accumulated_adjustments_minor,
            other_adjustments_minor,
            earnings_and_profits_minor,
        } = self.entity
        {
            require_amount(
                accumulated_adjustments_minor,
                -MAX_MINOR,
                "accumulated adjustments account",
            )?;
            require_amount(
                other_adjustments_minor,
                -MAX_MINOR,
                "other adjustments account",
            )?;
            require_amount(earnings_and_profits_minor, 0, "earnings and profits")?;
        }
        if self.owners.is_empty() {
            return Err(invalid("owner basis needs at least one owner"));
        }
        let mut owners = BTreeSet::new();
        let mut accounts = BTreeSet::new();
        for owner in &self.owners {
            if !owners.insert(&owner.id) {
                return Err(invalid(format!("owner {} is listed twice", owner.id)));
            }
            owner.validate(self.entity.is_partnership())?;
            let guaranteed = owner.guaranteed_payments.iter().map(|row| &row.account);
            for account in owner.accounts().chain(guaranteed) {
                if !accounts.insert(account) {
                    return Err(invalid(format!(
                        "account {account} has two owner basis uses; give each owner's \
                         contributions, distributions, loans and guaranteed payments separate accounts"
                    )));
                }
            }
        }
        for row in &self.accounts {
            if !accounts.insert(&row.account) {
                return Err(invalid(format!(
                    "account {} has two owner basis uses",
                    row.account
                )));
            }
            require_page_one(row.line, row.item, self.entity.is_partnership())?;
            if let Some(percent) = row.nondeductible_percent
                && (!(1..=99).contains(&percent)
                    || row.item.is_nondeductible()
                    || row.item == BasisItem::BookOnly)
            {
                return Err(invalid(format!(
                    "account {} needs a nondeductible percentage from 1 to 99 and a deductible item",
                    row.account
                )));
            }
        }
        Ok(())
    }
}

impl BasisOwner {
    pub(super) fn accounts(&self) -> impl Iterator<Item = &AccountCode> {
        self.contribution_accounts
            .iter()
            .chain(&self.distribution_accounts)
            .chain(self.loans.iter().map(|loan| &loan.account))
    }

    fn units(&self, date: NaiveDate) -> u64 {
        self.interests
            .iter()
            .rfind(|row| row.from <= date)
            .map_or(0, |row| row.units)
    }

    fn validate(&self, partnership: bool) -> Result<(), CliError> {
        let id = &self.id;
        require_text(&self.name, "owner name")?;
        require_amount(self.opening_basis_minor, 0, "opening basis")?;
        require_amount(self.opening_liabilities_minor, 0, "opening liabilities")?;
        if self.interests.is_empty()
            || !self
                .interests
                .is_sorted_by(|earlier, later| earlier.from < later.from)
        {
            return Err(invalid(format!(
                "owner {id} needs interests in ascending date order"
            )));
        }
        if self.interests.iter().any(|row| row.units > MAX_UNITS) {
            return Err(invalid(format!("owner {id} holds too many units")));
        }
        let mut items = BTreeSet::new();
        for loss in &self.suspended {
            require_real_item(loss.item, "a suspended loss")?;
            require_amount(loss.amount_minor, 1, "suspended loss")?;
            if loss.item == BasisItem::TaxExemptIncome || !items.insert(loss.item) {
                return Err(invalid(format!(
                    "owner {id} has a repeated or impossible suspended item"
                )));
            }
        }
        if let Some(capital) = self.opening_capital_minor {
            require_amount(capital, -MAX_MINOR, "opening capital")?;
        }
        if partnership {
            if !self.loans.is_empty() || self.losses_first_from.is_some() {
                return Err(invalid(format!(
                    "partner {id} cannot have shareholder loans or the section 1.1367-1(g) election; \
                     a partner's loan is a partnership liability in the year's facts"
                )));
            }
            return Ok(());
        }
        if self.role.is_some()
            || self.opening_capital_minor.is_some()
            || !self.guaranteed_payments.is_empty()
        {
            return Err(invalid(format!(
                "shareholder {id} cannot have a partner role, a tax capital account or \
                 guaranteed payments"
            )));
        }
        if self.opening_liabilities_minor != 0 {
            return Err(invalid(format!(
                "shareholder {id} cannot share corporate liabilities; record money lent \
                 personally under loans"
            )));
        }
        if self.losses_first_from.is_none()
            && self
                .suspended
                .iter()
                .any(|loss| loss.item.is_nondeductible())
        {
            return Err(invalid(format!(
                "shareholder {id} can carry nondeductible expenses only under a section \
                 1.1367-1(g) election"
            )));
        }
        let mut loans = BTreeSet::new();
        for loan in &self.loans {
            require_amount(loan.opening_balance_minor, 0, "opening loan balance")?;
            require_amount(loan.opening_basis_minor, 0, "opening debt basis")?;
            if loan.opening_basis_minor > loan.opening_balance_minor {
                return Err(invalid(format!(
                    "loan {} has more debt basis than principal",
                    loan.id
                )));
            }
            if !loans.insert(&loan.id) {
                return Err(invalid(format!("loan {} is listed twice", loan.id)));
            }
        }
        Ok(())
    }
}

/// A tax figure for the year that the ledger does not hold, such as tax
/// depreciation in excess of the books or a separately stated gain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct YearAdjustment {
    /// Schedule K-1 item to adjust, for the whole business.
    pub item: BasisItem,
    /// Change in cents. Positive raises income; negative is a deduction, loss
    /// or expense, for example -125000 for 1,250.00 of tax depreciation.
    pub amount_minor: i64,
    /// Where the figure comes from, such as Form 4562 line 22.
    pub note: String,
    /// Partnership only: Form 1065 page 1 line of an `ordinary_income` or
    /// `business_interest` adjustment. Business interest defaults to line 15.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<Form1065Line>,
}

/// An owner's part of a recourse liability.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RiskShare {
    /// Key of the partner who would have to pay.
    pub owner: BasisKey,
    /// Relative part of the loss this partner bears. A sole guarantor has 1 and
    /// is the only one listed.
    #[schemars(range(min = 1, max = 1_000_000_000))]
    pub units: u64,
}

/// How partners share a liability at year end. Set `kind` to `recourse`,
/// `nonrecourse` or `excluded`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum LiabilitySharing {
    /// One or more partners, or persons related to them, bear the economic risk
    /// of loss, for example through a personal guarantee.
    Recourse {
        /// Partners who bear the loss, with their relative parts.
        #[schemars(length(min = 1))]
        bearers: Vec<RiskShare>,
    },
    /// No partner bears the risk of loss. Shared in proportion to the units
    /// held on December 31.
    Nonrecourse {},
    /// Does not count for basis, such as accrued expenses or accounts payable
    /// of a cash-basis partnership.
    Excluded {
        /// Why the liability does not count.
        reason: String,
    },
}

/// Year-end treatment of one partnership liability account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PartnershipLiability {
    /// Liability account code. Its December 31 balance is read from the ledger.
    #[schemars(with = "String")]
    pub account: AccountCode,
    /// How the partners share the balance on December 31 of this year.
    pub sharing: LiabilitySharing,
}

/// An owner's amount of a specially allocated item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AllocatedAmount {
    /// Key of the partner.
    pub owner: BasisKey,
    /// This partner's amount in cents, with the same sign rule as
    /// adjustments: positive is income, negative a deduction, loss or expense.
    pub amount_minor: i64,
}

/// Partner shares of one item that do not follow the units held.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpecialAllocation {
    /// Schedule K-1 item being allocated. `ordinary_income` is the box 1 figure
    /// after business interest; `business_interest` is the interest within it.
    pub item: BasisItem,
    /// Each partner's amount. Together they must equal the partnership's total
    /// for the item. Partners left out get 0.
    #[schemars(length(min = 1))]
    pub shares: Vec<AllocatedAmount>,
}

/// Basis changes of one owner that bypass the mapped accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OwnerAdjustment {
    /// Key of the owner.
    pub owner: BasisKey,
    /// Cents of basis from stock or a partnership interest acquired this year
    /// outside the business, such as the price paid to another owner. Defaults
    /// to 0.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub acquired_minor: i64,
    /// Cents of other items that increase basis. Defaults to 0.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub other_increase_minor: i64,
    /// Cents of other items that decrease basis, such as the basis of shares
    /// sold. Defaults to 0.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub other_decrease_minor: i64,
    /// Partnership only: change in cents of this partner's tax-basis capital
    /// account, for Schedule K-1 item L. A buyer takes over the seller's capital
    /// account, not the price paid. Use 0 when capital does not change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capital_minor: Option<i64>,
    /// What the change is and where the figure comes from.
    pub note: String,
}

/// Tax facts for one calendar year that the ledger does not hold. Money fields
/// are integers in cents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BasisYearFacts {
    /// Calendar tax year these facts belong to, 2025 or 2026.
    pub year: BasisYear,
    /// Business-level tax figures missing from the ledger. Defaults to none.
    #[serde(default)]
    pub adjustments: Vec<YearAdjustment>,
    /// Partnership only: how partners share each liability at year end. A
    /// liability account with a balance and no entry leaves the worksheet
    /// incomplete. Defaults to none.
    #[serde(default)]
    pub liabilities: Vec<PartnershipLiability>,
    /// Partnership only: items not shared by units. Required for every item in
    /// a year when partner units change. Defaults to none.
    #[serde(default)]
    pub allocations: Vec<SpecialAllocation>,
    /// Owner-level basis changes outside the mapped accounts. Defaults to none.
    #[serde(default)]
    pub owners: Vec<OwnerAdjustment>,
    /// S corporation only: true when the corporation elected under section
    /// 1368(e)(3) to distribute earnings and profits before the accumulated
    /// adjustments account this year. Defaults to false.
    #[serde(default)]
    pub earnings_and_profits_first: bool,
}

impl BasisYearFacts {
    pub(super) const fn empty(year: BasisYear) -> Self {
        Self {
            year,
            adjustments: Vec::new(),
            liabilities: Vec::new(),
            allocations: Vec::new(),
            owners: Vec::new(),
            earnings_and_profits_first: false,
        }
    }

    pub(super) fn owner(&self, id: &BasisKey) -> Option<&OwnerAdjustment> {
        self.owners.iter().find(|row| &row.owner == id)
    }

    /// Check the facts against the company's current basis setup.
    pub(super) fn validate(&self, setup: &BasisSetup) -> Result<(), CliError> {
        let year = self.year;
        if year < setup.first_year {
            return Err(invalid(format!(
                "tax year {year} is before the first tracked year {}",
                setup.first_year
            )));
        }
        for row in &self.adjustments {
            require_real_item(row.item, "an adjustment")?;
            require_amount(row.amount_minor, -MAX_MINOR, "adjustment")?;
            require_text(&row.note, "adjustment note")?;
            require_page_one(row.line, row.item, setup.entity.is_partnership())?;
        }
        let known = |id: &BasisKey| {
            setup
                .owner(id)
                .map(|_| ())
                .ok_or_else(|| invalid(format!("owner {id} is not in the basis setup")))
        };
        let mut owners = BTreeSet::new();
        for row in &self.owners {
            known(&row.owner)?;
            require_amount(row.acquired_minor, 0, "acquired basis")?;
            require_amount(row.other_increase_minor, 0, "other increase")?;
            require_amount(row.other_decrease_minor, 0, "other decrease")?;
            require_text(&row.note, "owner adjustment note")?;
            if let Some(capital) = row.capital_minor {
                require_amount(capital, -MAX_MINOR, "capital change")?;
                if !setup.entity.is_partnership() {
                    return Err(invalid("only a partner has a tax capital account"));
                }
            }
            if !owners.insert(&row.owner) {
                return Err(invalid(format!("owner {} is listed twice", row.owner)));
            }
        }
        if setup.entity.is_partnership() {
            if self.earnings_and_profits_first {
                return Err(invalid(
                    "only an S corporation can elect to distribute earnings and profits first",
                ));
            }
        } else if !self.liabilities.is_empty() || !self.allocations.is_empty() {
            return Err(invalid(
                "an S corporation has no liability sharing or special allocations",
            ));
        }
        self.validate_liabilities(known)?;
        self.validate_allocations(known)
    }

    fn validate_liabilities(
        &self,
        known: impl Fn(&BasisKey) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        let mut accounts = BTreeSet::new();
        for row in &self.liabilities {
            if !accounts.insert(&row.account) {
                return Err(invalid(format!(
                    "liability account {} is listed twice",
                    row.account
                )));
            }
            match &row.sharing {
                LiabilitySharing::Recourse { bearers } => {
                    let mut owners = BTreeSet::new();
                    for bearer in bearers {
                        known(&bearer.owner)?;
                        if !(1..=MAX_UNITS).contains(&bearer.units) || !owners.insert(&bearer.owner)
                        {
                            return Err(invalid(format!(
                                "liability {} needs one positive share per partner",
                                row.account
                            )));
                        }
                    }
                    if bearers.is_empty() {
                        return Err(invalid(format!(
                            "recourse liability {} needs the partners who bear the loss",
                            row.account
                        )));
                    }
                }
                LiabilitySharing::Nonrecourse {} => (),
                LiabilitySharing::Excluded { reason } => {
                    require_text(reason, "exclusion reason")?;
                }
            }
        }
        Ok(())
    }

    fn validate_allocations(
        &self,
        known: impl Fn(&BasisKey) -> Result<(), CliError>,
    ) -> Result<(), CliError> {
        let mut items = BTreeSet::new();
        for row in &self.allocations {
            require_real_item(row.item, "an allocation")?;
            if row.shares.is_empty() || !items.insert(row.item) {
                return Err(invalid(
                    "allocate each item once and name at least one partner",
                ));
            }
            let mut owners = BTreeSet::new();
            for share in &row.shares {
                known(&share.owner)?;
                require_amount(share.amount_minor, -MAX_MINOR, "allocated amount")?;
                let impossible = match row.item {
                    BasisItem::TaxExemptIncome => share.amount_minor < 0,
                    item => {
                        (item.is_nondeductible() || item == BasisItem::BusinessInterest)
                            && share.amount_minor > 0
                    }
                };
                if impossible {
                    return Err(invalid(
                        "allocate expenses and interest as negative cents and tax-exempt income as positive cents",
                    ));
                }
                if !owners.insert(&share.owner) {
                    return Err(invalid(format!(
                        "partner {} has two amounts for one item",
                        share.owner
                    )));
                }
            }
        }
        Ok(())
    }
}
