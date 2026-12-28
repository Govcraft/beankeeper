//! Validated facts about passive activities that the journal cannot supply.

use std::collections::BTreeSet;

use beankeeper::types::AccountCode;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    db::{
        ids::TransactionId,
        tax_facts::{FactKey, FactYear, cents::MAX_MINOR, invalid, require_amount, require_text},
    },
    error::CliError,
};

/// Days in the longest calendar year.
const MAX_DAYS: u16 = 366;
/// Largest number of days that all stays of a year can add up to.
const MAX_STAY_DAYS: u32 = 10_000_000;

/// What an activity does. Properties that are managed as one economic unit can
/// be one activity if the return groups them that way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "`rental_real_estate` (houses, apartments, commercial space, and short stays such as Airbnb), `other_rental` (equipment, vehicles) or `business` (any other trade or business, including one held through a partnership or S corporation)."
)]
pub enum ActivityKind {
    RentalRealEstate,
    OtherRental,
    Business,
}

impl ActivityKind {
    pub(super) const fn is_rental(self) -> bool {
        matches!(self, Self::RentalRealEstate | Self::OtherRental)
    }
}

/// Schedule E category of an amount.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Category, following Schedule E: `rents` (gross, before platform fees), `advertising`, `auto_travel`, `cleaning_maintenance`, `commissions` (such as platform host fees), `insurance`, `professional_fees`, `management_fees`, `mortgage_interest` (paid to banks), `other_interest`, `repairs`, `supplies`, `taxes`, `utilities`, `depreciation`, `other_expenses`, `other_income` (income that is not rent, such as business receipts or a net Schedule K-1 amount) or `property_sale` (Form 4797 gain or loss on selling property used in the activity)."
)]
pub enum ActivityItem {
    Rents,
    OtherIncome,
    Advertising,
    AutoTravel,
    CleaningMaintenance,
    Commissions,
    Insurance,
    ProfessionalFees,
    ManagementFees,
    MortgageInterest,
    OtherInterest,
    Repairs,
    Supplies,
    Taxes,
    Utilities,
    Depreciation,
    OtherExpenses,
    PropertySale,
}

impl ActivityItem {
    /// Receipts of the activity, as opposed to costs and sale results.
    pub(super) const fn is_income(self) -> bool {
        matches!(self, Self::Rents | Self::OtherIncome)
    }

    pub(super) const fn is_cost(self) -> bool {
        !self.is_income() && !matches!(self, Self::PropertySale)
    }

    /// Schedule E (Form 1040) Part I line of the year's form.
    pub(super) fn schedule_e_line(self, year: FactYear) -> Option<&'static str> {
        Some(match self {
            Self::Rents => "3",
            Self::Advertising => "5",
            Self::AutoTravel => "6",
            Self::CleaningMaintenance => "7",
            Self::Commissions => "8",
            Self::Insurance => "9",
            Self::ProfessionalFees => "10",
            Self::ManagementFees => "11",
            Self::MortgageInterest => "12",
            Self::OtherInterest if u16::from(year) < 2026 => "13",
            Self::OtherInterest => "13b",
            Self::Repairs => "14",
            Self::Supplies => "15",
            Self::Taxes => "16",
            Self::Utilities => "17",
            Self::Depreciation => "18",
            Self::OtherExpenses => "19",
            Self::OtherIncome | Self::PropertySale => return None,
        })
    }
}

/// A revenue or expense account that belongs to one activity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivityAccount {
    /// Revenue or expense account code. Give each property its own accounts.
    #[schemars(with = "String")]
    pub account: AccountCode,
    /// Category of the account's activity.
    pub item: ActivityItem,
    /// True for a cost of renting alone, such as host fees or advertising. It
    /// stays fully deductible when the owner also uses the dwelling. False, the
    /// default, divides the cost by days. Depreciation is never divided here:
    /// give the asset its rental share with `fixed_asset_tax_set`, and use true
    /// only for assets that no one uses personally.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rental_only: bool,
}

/// Part of a return on which a loss arose.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "`operations` (rent or business income less costs) or `property_sale` (Form 4797)."
)]
pub enum LossSource {
    #[default]
    Operations,
    PropertySale,
}

/// A passive loss that earlier returns did not allow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CarriedLoss {
    /// Unallowed loss as a positive number of cents, from the prior Form 8582
    /// Part VII column (c).
    #[schemars(range(min = 1))]
    pub amount_minor: i64,
    /// True when the loss arose from rental real estate in a year the owner
    /// actively participated. Only such a loss can use the special allowance.
    pub active_participation: bool,
    /// Where the loss arose. Defaults to `operations`.
    #[serde(default)]
    pub source: LossSource,
}

/// Rental costs above rent, carried from a year the owner used the dwelling as
/// a home.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HomeCarryover {
    /// Operating expenses in cents, from the prior Publication 527 Worksheet
    /// 5-1 line 7a. Defaults to 0.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub operating_minor: i64,
    /// Depreciation in cents, from line 7b. Defaults to 0.
    #[serde(default)]
    #[schemars(range(min = 0))]
    pub depreciation_minor: i64,
}

impl HomeCarryover {
    const fn is_empty(&self) -> bool {
        self.operating_minor == 0 && self.depreciation_minor == 0
    }
}

/// One property or business, with its accounts and the losses it carries into
/// the first tracked year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassiveActivity {
    /// Key used for this activity in later calls, such as elm-street.
    pub id: FactKey,
    /// Name shown on the worksheet, such as the property's address.
    pub name: String,
    pub kind: ActivityKind,
    /// Accounts that record only this activity. Leave empty for an activity
    /// kept outside this ledger and give its result as yearly adjustments.
    #[serde(default)]
    pub accounts: Vec<ActivityAccount>,
    /// Passive losses unallowed before the first tracked year. Defaults to
    /// none.
    #[serde(default)]
    pub suspended: Vec<CarriedLoss>,
    /// Costs carried from earlier years of use as a home. Defaults to none.
    #[serde(default, skip_serializing_if = "HomeCarryover::is_empty")]
    pub home_carryover: HomeCarryover,
}

impl PassiveActivity {
    fn validate(&self) -> Result<(), CliError> {
        let id = &self.id;
        require_text(&self.name, "activity name")?;
        let mut sources = BTreeSet::new();
        for loss in &self.suspended {
            require_amount(loss.amount_minor, 1, "suspended loss")?;
            if !sources.insert((loss.active_participation, loss.source)) {
                return Err(invalid(format!(
                    "activity {id} lists the same kind of suspended loss twice"
                )));
            }
            if loss.active_participation && self.kind != ActivityKind::RentalRealEstate {
                return Err(invalid(format!(
                    "activity {id} is not rental real estate, so its suspended loss cannot come \
                     from active participation"
                )));
            }
        }
        require_amount(self.home_carryover.operating_minor, 0, "home carryover")?;
        require_amount(self.home_carryover.depreciation_minor, 0, "home carryover")?;
        if !self.home_carryover.is_empty() && self.kind != ActivityKind::RentalRealEstate {
            return Err(invalid(format!(
                "activity {id} is not rental real estate, so it has no home carryover"
            )));
        }
        for row in &self.accounts {
            if row.rental_only && !row.item.is_cost() {
                return Err(invalid(format!(
                    "account {} is not a cost, so it cannot be rental_only",
                    row.account
                )));
            }
        }
        Ok(())
    }
}

/// Every activity whose losses the passive activity rules may limit. Money
/// fields are integers in cents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassiveSetup {
    /// First calendar tax year to compute, 2025 or 2026. Suspended losses are
    /// as of January 1 of this year.
    pub first_year: FactYear,
    /// Every property and business on the return. Include passive activities
    /// kept elsewhere, because gains of one absorb losses of another.
    #[schemars(length(min = 1))]
    pub activities: Vec<PassiveActivity>,
    /// Revenue and expense accounts that belong to no activity, such as bank
    /// interest or personal costs. Defaults to none.
    #[serde(default)]
    #[schemars(with = "Vec<String>")]
    pub outside_accounts: Vec<AccountCode>,
    /// IDs of posted transactions to leave out, such as year-end closing
    /// entries. Defaults to none.
    #[serde(default)]
    pub excluded_transactions: Vec<TransactionId>,
}

impl PassiveSetup {
    pub(super) fn activity(&self, id: &FactKey) -> Option<&PassiveActivity> {
        self.activities.iter().find(|activity| &activity.id == id)
    }

    /// Check every rule that needs no ledger access.
    pub(super) fn validate(&self) -> Result<(), CliError> {
        if self.activities.is_empty() {
            return Err(invalid("passive losses need at least one activity"));
        }
        let mut ids = BTreeSet::new();
        let mut accounts = BTreeSet::new();
        for activity in &self.activities {
            if !ids.insert(&activity.id) {
                return Err(invalid(format!("activity {} is listed twice", activity.id)));
            }
            activity.validate()?;
        }
        let used = self
            .activities
            .iter()
            .flat_map(|activity| activity.accounts.iter().map(|row| &row.account))
            .chain(&self.outside_accounts);
        for account in used {
            if !accounts.insert(account) {
                return Err(invalid(format!(
                    "account {account} is listed twice; give each activity its own accounts"
                )));
            }
        }
        Ok(())
    }
}

/// Filing status, as far as the passive loss rules depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "`single`, `head_of_household`, `married_joint`, `surviving_spouse`, `married_separate_apart` (lived apart from the spouse all year) or `married_separate_together` (lived together at any time in the year, which rules out the special allowance)."
)]
pub enum FilingStatus {
    Single,
    HeadOfHousehold,
    MarriedJoint,
    SurvivingSpouse,
    MarriedSeparateApart,
    MarriedSeparateTogether,
}

/// How far the owner took part in an activity during the year.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "`material` (meets one of the material participation tests, such as more than 500 hours), `active` (rental real estate only: owned at least 10% and made management decisions such as approving tenants, rents or repairs) or `none`."
)]
pub enum Participation {
    None,
    Active,
    Material,
}

/// Personal services provided with the property.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "`ordinary` (cleaning between stays, repairs, utilities), `significant` (such as daily cleaning or meals) or `extraordinary` (use of the property is incidental to the services, as in a hospital)."
)]
pub enum GuestServices {
    #[default]
    Ordinary,
    Significant,
    Extraordinary,
}

/// How long customers use the property at a time. An average of 7 days or less
/// makes it a business instead of a rental, and the special allowance for
/// rental real estate no longer applies. Set `kind` to `long_term` or `stays`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum CustomerUse {
    /// Every tenancy lasts more than 30 days on average.
    LongTerm {},
    /// Short stays, such as bookings on Airbnb.
    Stays {
        /// Total days in all rental periods of the year.
        #[schemars(range(min = 1))]
        days: u32,
        /// Number of separate rental periods, such as bookings.
        #[schemars(range(min = 1))]
        stays: u32,
        /// Services provided to guests. Defaults to `ordinary`.
        #[serde(default)]
        services: GuestServices,
    },
}

/// Days a dwelling was rented and used by its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DwellingDays {
    /// Days rented at a fair price, even if the owner or family stayed then.
    /// Days that were only available for rent do not count.
    #[schemars(range(max = 366))]
    pub rented: u16,
    /// Other days of personal use by the owner, family, or anyone paying less
    /// than a fair price. Days spent mainly on repairs do not count.
    #[schemars(range(max = 366))]
    pub personal: u16,
    /// Rental part of the mortgage interest and property taxes that Schedule A
    /// would allow if the home were not rented, in cents. Use 0 with the
    /// standard deduction. Needed only when the worksheet asks for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0))]
    pub itemized_minor: Option<i64>,
}

impl DwellingDays {
    /// Used as a home: more than 14 days, or 10% of the rented days if more.
    pub(super) fn is_home(self) -> bool {
        self.personal > 14 && u32::from(self.personal) * 10 > u32::from(self.rented)
    }
}

/// A tax figure of one activity that the ledger does not hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivityAdjustment {
    pub item: ActivityItem,
    /// Change in cents. Positive raises income; negative is a cost or loss.
    /// Give only the rental part, because adjustments are not divided by days.
    pub amount_minor: i64,
    /// Where the figure comes from, such as Schedule K-1 box 2.
    pub note: String,
}

/// One activity's facts for the year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ActivityFacts {
    /// Key of the activity in the setup.
    pub activity: FactKey,
    pub participation: Participation,
    /// Rentals only: how long customers stay. A rental without it leaves the
    /// worksheet incomplete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub customer_use: Option<CustomerUse>,
    /// Rental real estate only: days rented and used personally. Needed when
    /// the owner or family stayed there. Defaults to no personal use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dwelling_days: Option<DwellingDays>,
    /// Tax figures missing from the ledger. Defaults to none.
    #[serde(default)]
    pub adjustments: Vec<ActivityAdjustment>,
    /// Why net income from this activity counts as nonpassive although its
    /// losses stay passive, for example property rented to a business the
    /// owner materially participates in, or land with little depreciable
    /// property. Omit it otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonpassive_income_reason: Option<String>,
    /// True when the entire activity was sold this year to an unrelated buyer
    /// and all gain or loss is taxed this year. It releases suspended losses.
    /// Defaults to false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub entirely_disposed: bool,
}

/// Owner and activity facts for one calendar year. Money fields are integers in
/// cents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PassiveYearFacts {
    /// Calendar tax year these facts belong to, 2025 or 2026.
    pub year: FactYear,
    pub filing_status: FilingStatus,
    /// Modified adjusted gross income in cents from everything except the
    /// activities in the setup, such as wages, interest and pensions. Leave out
    /// taxable social security, and do not subtract IRA contributions, student
    /// loan interest or half of self-employment tax. The worksheet adds the
    /// activities itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_modified_agi_minor: Option<i64>,
    /// True when the owner is a real estate professional: more than 750 hours
    /// and more than half of all working time in real property businesses with
    /// material participation. Defaults to false.
    #[serde(default)]
    pub real_estate_professional: bool,
    /// Facts of each activity that was owned during the year.
    pub activities: Vec<ActivityFacts>,
}

impl PassiveYearFacts {
    pub(super) fn activity(&self, id: &FactKey) -> Option<&ActivityFacts> {
        self.activities.iter().find(|row| &row.activity == id)
    }

    /// Check the facts against the company's current setup.
    pub(super) fn validate(&self, setup: &PassiveSetup) -> Result<(), CliError> {
        let year = self.year;
        if year < setup.first_year {
            return Err(invalid(format!(
                "tax year {year} is before the first tracked year {}",
                setup.first_year
            )));
        }
        if let Some(amount) = self.other_modified_agi_minor {
            require_amount(amount, -MAX_MINOR, "modified adjusted gross income")?;
        }
        let mut ids = BTreeSet::new();
        for row in &self.activities {
            let activity = setup
                .activity(&row.activity)
                .ok_or_else(|| invalid(format!("activity {} is not in the setup", row.activity)))?;
            if !ids.insert(&row.activity) {
                return Err(invalid(format!(
                    "activity {} is listed twice",
                    row.activity
                )));
            }
            row.validate(activity.kind, year)?;
        }
        Ok(())
    }
}

impl ActivityFacts {
    fn validate(&self, kind: ActivityKind, year: FactYear) -> Result<(), CliError> {
        let id = &self.activity;
        if self.participation == Participation::Active && kind != ActivityKind::RentalRealEstate {
            return Err(invalid(format!(
                "activity {id} is not rental real estate, so active participation has no effect; \
                 use none or material"
            )));
        }
        if self.customer_use.is_some() && !kind.is_rental() {
            return Err(invalid(format!(
                "activity {id} is not a rental, so it takes no customer_use"
            )));
        }
        if let Some(CustomerUse::Stays { days, stays, .. }) = self.customer_use
            && (stays == 0 || days < stays || days > MAX_STAY_DAYS)
        {
            return Err(invalid(format!(
                "activity {id} needs at least one stay and at least one day for each stay"
            )));
        }
        if let Some(days) = self.dwelling_days {
            if kind != ActivityKind::RentalRealEstate {
                return Err(invalid(format!(
                    "activity {id} is not rental real estate, so it takes no dwelling_days"
                )));
            }
            let in_year = if u16::from(year).is_multiple_of(4) {
                MAX_DAYS
            } else {
                MAX_DAYS - 1
            };
            if u32::from(days.rented) + u32::from(days.personal) > u32::from(in_year) {
                return Err(invalid(format!(
                    "activity {id} has {} rented and {} personal days, more than the {in_year} \
                     days of {year}; count each day once",
                    days.rented, days.personal
                )));
            }
            require_amount(
                days.itemized_minor.unwrap_or_default(),
                0,
                "itemized interest and taxes",
            )?;
        }
        if let Some(reason) = &self.nonpassive_income_reason {
            require_text(reason, "reason for nonpassive income")?;
        }
        for row in &self.adjustments {
            require_amount(row.amount_minor, -MAX_MINOR, "adjustment")?;
            require_text(&row.note, "adjustment note")?;
        }
        Ok(())
    }
}
