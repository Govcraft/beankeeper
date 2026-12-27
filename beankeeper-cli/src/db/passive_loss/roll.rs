//! Carry every activity's losses forward, one tax year at a time.

use std::collections::BTreeMap;

use beankeeper::types::{AccountCode, AccountType};

use super::{
    activity::{self, ActivityResult, ItemAmounts, Treatment, is_rental_activity},
    limit::{self, Form8582, LossKind, Losses, Part, Row},
    sheet::{
        self, ActivitySheet, FormRow, FormSheet, ItemLine, PassiveFinding, PassiveFindingKind,
        PassiveTotals, PassiveWorksheet,
    },
    terms::{
        ActivityFacts, ActivityItem, ActivityKind, FilingStatus, HomeCarryover, LossSource,
        Participation, PassiveActivity, PassiveSetup, PassiveYearFacts,
    },
};
use crate::{
    db::{
        fixed_assets::tax::{AssetYear, UsePercent},
        tax_facts::{
            FactYear,
            cents::{Cents, minor},
            ledger::AccountNet,
        },
    },
    error::CliError,
};

const SOURCES: &[&str] = &[
    "https://www.irs.gov/instructions/i8582",
    "https://www.irs.gov/publications/p925",
    "https://www.irs.gov/publications/p527",
    "https://www.irs.gov/instructions/i1040se",
    "https://www.ecfr.gov/current/title-26/section-1.469-1T",
];

/// What one activity carries into a year.
#[derive(Debug, Clone, Default)]
pub(super) struct Carried {
    losses: Losses,
    home: HomeCarryover,
}

impl Carried {
    fn total(&self) -> Cents {
        self.losses.values().sum()
    }

    fn is_empty(&self) -> bool {
        self.losses.is_empty() && self.home == HomeCarryover::default()
    }
}

/// Carried amounts in the order of the setup's activities.
pub(super) fn opening(setup: &PassiveSetup) -> Vec<Carried> {
    setup
        .activities
        .iter()
        .map(|activity| Carried {
            losses: activity
                .suspended
                .iter()
                .map(|loss| {
                    let kind = LossKind {
                        source: loss.source,
                        active: loss.active_participation,
                    };
                    (kind, loss.amount_minor.into())
                })
                .collect(),
            home: activity.home_carryover,
        })
        .collect()
}

/// Everything read from the ledger for one year.
pub(super) struct Books {
    pub(super) activity: Vec<AccountNet>,
    pub(super) foreign: Vec<AccountCode>,
    pub(super) assets: Vec<AssetYear>,
}

/// One activity on its way through Form 8582.
struct Entry<'a> {
    activity: &'a PassiveActivity,
    facts: Option<&'a ActivityFacts>,
    treatment: Treatment,
    result: ActivityResult,
    carried: Cents,
    /// Income, losses and carried losses that skip the form.
    nonpassive: Cents,
    /// Losses kept for next year without passing through the form.
    frozen: Losses,
}

pub(super) struct YearRoll<'a> {
    setup: &'a PassiveSetup,
    year: FactYear,
    facts: Option<&'a PassiveYearFacts>,
    books: &'a Books,
    unresolved: Vec<PassiveFinding>,
    notices: Vec<PassiveFinding>,
}

impl<'a> YearRoll<'a> {
    pub(super) fn new(
        setup: &'a PassiveSetup,
        year: FactYear,
        facts: Option<&'a PassiveYearFacts>,
        books: &'a Books,
    ) -> Self {
        Self {
            setup,
            year,
            facts,
            books,
            unresolved: Vec::new(),
            notices: Vec::new(),
        }
    }

    /// Compute the year and what each activity carries out of it.
    pub(super) fn compute(
        mut self,
        carried: &[Carried],
    ) -> Result<(PassiveWorksheet, Vec<Carried>), CliError> {
        self.check_books()?;
        let nets: BTreeMap<AccountCode, Cents> = self
            .books
            .activity
            .iter()
            .map(|row| (row.code.clone(), row.net))
            .collect();
        let mut rows = Vec::new();
        let mut entries = Vec::new();
        for (index, (activity, carried)) in self.setup.activities.iter().zip(carried).enumerate() {
            let entry = self.enter((index, activity), carried, &nets, &mut rows)?;
            self.check_activity(&entry, carried)?;
            entries.push(entry);
        }
        let status = self
            .facts
            .map_or(FilingStatus::Single, |facts| facts.filing_status);
        let form = limit::complete(rows, status, self.modified_agi(&entries));
        if self.facts.is_some()
            && form
                .special
                .is_some_and(|special| special.modified_agi.is_none())
        {
            self.unresolved.push(PassiveFinding::new(
                PassiveFindingKind::ModifiedAgiMissing,
                self.year,
                "the special allowance for rental real estate depends on other_modified_agi_minor \
                 in the year's facts",
            ));
        }
        self.finish(&entries, &form)
    }

    fn find(
        &self,
        kind: PassiveFindingKind,
        activity: &PassiveActivity,
        detail: impl Into<String>,
    ) -> PassiveFinding {
        PassiveFinding::new(kind, self.year, detail).activity(&activity.id)
    }

    fn check_books(&mut self) -> Result<(), CliError> {
        if self.facts.is_none() {
            self.unresolved.push(PassiveFinding::new(
                PassiveFindingKind::YearFactsMissing,
                self.year,
                format!(
                    "record the filing status and activity facts for {}",
                    self.year
                ),
            ));
        }
        let owner = |code: &AccountCode| {
            self.setup
                .activities
                .iter()
                .find(|activity| activity.accounts.iter().any(|row| &row.account == code))
        };
        for code in &self.books.foreign {
            if let Some(activity) = owner(code) {
                self.unresolved.push(
                    self.find(
                        PassiveFindingKind::ForeignCurrency,
                        activity,
                        "this account moved in another currency; add the US dollar amount as an \
                         adjustment in a separate activity account",
                    )
                    .account(code),
                );
            }
        }
        for row in &self.books.activity {
            let reported = matches!(row.kind, AccountType::Revenue | AccountType::Expense);
            if reported
                && row.net != 0
                && owner(&row.code).is_none()
                && !self.setup.outside_accounts.contains(&row.code)
            {
                self.unresolved.push(
                    PassiveFinding::new(
                        PassiveFindingKind::UnassignedAccount,
                        self.year,
                        format!(
                            "{} belongs to no activity; assign it, or list it in outside_accounts",
                            row.name
                        ),
                    )
                    .account(&row.code)
                    .amount(row.net)?,
                );
            }
        }
        Ok(())
    }

    /// Classify one activity and add its passive part to the form.
    fn enter(
        &self,
        (index, activity): (usize, &'a PassiveActivity),
        carried: &Carried,
        nets: &BTreeMap<AccountCode, Cents>,
        rows: &mut Vec<Row>,
    ) -> Result<Entry<'a>, CliError> {
        let facts = self.facts.and_then(|facts| facts.activity(&activity.id));
        let treatment = Treatment::of(activity, facts, self.facts);
        let result = activity::result(activity, facts, treatment, nets, carried.home)?;
        let (net, prior) = (result.net(), carried.total());
        let disposed = facts.is_some_and(|facts| facts.entirely_disposed);
        let mut entry = Entry {
            activity,
            facts,
            treatment,
            result,
            carried: prior,
            nonpassive: 0,
            frozen: Losses::new(),
        };
        if treatment.is_outside_limits() {
            // Section 469(j)(10) leaves the year out, so earlier losses wait.
            entry.nonpassive = net;
            entry.frozen.clone_from(&carried.losses);
            return Ok(entry);
        }
        if disposed && (treatment.is_nonpassive() || net < prior) {
            // Section 469(g)(1) allows every loss of an activity that is gone.
            entry.nonpassive = net - prior;
            return Ok(entry);
        }
        // Active participation counts only while the property is a rental
        // activity, and a loss keeps that origin until it is allowed.
        let active = activity.kind == ActivityKind::RentalRealEstate
            && facts.is_some_and(|facts| {
                facts.participation != Participation::None
                    && is_rental_activity(activity.kind, facts.customer_use)
            });
        let status = self.facts.map(|facts| facts.filing_status);
        let part = if active && status.is_some_and(limit::allows_special_allowance) {
            Part::Iv
        } else {
            Part::V
        };
        let recharacterized = facts.is_some_and(|facts| facts.nonpassive_income_reason.is_some());
        let mut row = Row {
            activity: index,
            part,
            income: BTreeMap::new(),
            current: Losses::new(),
            prior: carried.losses.clone(),
        };
        let absorbing = treatment.is_nonpassive() || (recharacterized && net > 0);
        if absorbing {
            // A former passive activity, or recharacterized income: only the
            // income that earlier losses can absorb stays on the form.
            let absorbed = net.clamp(0, prior);
            entry.nonpassive = net - absorbed;
            if absorbed > 0 {
                row.income.insert(LossSource::Operations, absorbed);
            }
        } else {
            for (source, amount) in [
                (LossSource::Operations, entry.result.operations),
                (LossSource::PropertySale, entry.result.property_sale),
            ] {
                if amount > 0 {
                    row.income.insert(source, amount);
                } else if amount < 0 {
                    row.current.insert(LossKind { source, active }, -amount);
                }
            }
        }
        rows.extend(split_prior(row, absorbing));
        Ok(entry)
    }

    /// Line 6: other income, plus the activities that are not passive.
    fn modified_agi(&self, entries: &[Entry<'_>]) -> Option<Cents> {
        let activities: Cents = entries
            .iter()
            // Losses allowed to real estate professionals are added back.
            .filter(|entry| {
                entry.nonpassive > 0 || entry.treatment != Treatment::RealEstateProfessional
            })
            .map(|entry| entry.nonpassive)
            .sum();
        let other = self.facts?.other_modified_agi_minor?;
        Some(Cents::from(other) + activities)
    }

    fn check_activity(&mut self, entry: &Entry<'_>, carried: &Carried) -> Result<(), CliError> {
        let activity = entry.activity;
        if entry.result.items.is_empty() && carried.is_empty() {
            return Ok(());
        }
        let Some(facts) = entry.facts else {
            if self.facts.is_some() {
                self.unresolved.push(self.find(
                    PassiveFindingKind::ActivityFactsMissing,
                    activity,
                    format!(
                        "record how the owner took part in {} during {}",
                        activity.name, self.year
                    ),
                ));
            }
            return Ok(());
        };
        let outside = entry.treatment.is_outside_limits();
        if activity.kind.is_rental() && facts.customer_use.is_none() && !outside {
            self.unresolved.push(self.find(
                PassiveFindingKind::CustomerUseMissing,
                activity,
                "give customer_use: an average stay of 7 days or less makes this a business and \
                 rules out the special allowance",
            ));
        }
        if entry.result.needs_itemized {
            self.unresolved.push(self.find(
                PassiveFindingKind::ItemizedAmountMissing,
                activity,
                "interest, taxes and direct costs exceed the rent of a dwelling used as a home; \
                 give dwelling_days.itemized_minor, or 0 with the standard deduction",
            ));
        }
        if outside && facts.entirely_disposed && !carried.losses.is_empty() {
            self.unresolved.push(
                self.find(
                    PassiveFindingKind::HomeDisposed,
                    activity,
                    "sold in a year of use as a home while passive losses were suspended; ask a \
                     tax preparer how to release them",
                )
                .amount(carried.total())?,
            );
        }
        self.notice_treatment(entry, facts);
        self.check_depreciation(entry, facts)
    }

    fn notice_treatment(&mut self, entry: &Entry<'_>, facts: &ActivityFacts) {
        let activity = entry.activity;
        let (kind, detail) = match entry.treatment {
            Treatment::HomeUse => (
                PassiveFindingKind::HomeUse,
                "personal use makes this dwelling a home: costs are limited to its rent, and the \
                 passive loss rules do not apply this year",
            ),
            Treatment::Unreported => (
                PassiveFindingKind::Unreported,
                "a home rented for fewer than 15 days: neither the rent nor the rental costs are \
                 reported, but a sale of the home still is",
            ),
            _ if activity.kind.is_rental()
                && !is_rental_activity(activity.kind, facts.customer_use) =>
            {
                (
                    PassiveFindingKind::NotRentalActivity,
                    "short stays or the services provided make this a business instead of a rental \
                     activity, so the special allowance does not apply",
                )
            }
            _ => return,
        };
        let finding = self.find(kind, activity, detail);
        self.notices.push(finding);
    }

    /// Compare the activity's depreciation accounts with the asset register.
    fn check_depreciation(
        &mut self,
        entry: &Entry<'_>,
        facts: &ActivityFacts,
    ) -> Result<(), CliError> {
        let activity = entry.activity;
        if entry.treatment == Treatment::Unreported {
            return Ok(());
        }
        let books = self.books;
        for asset in &books.assets {
            let Some(row) = activity
                .accounts
                .iter()
                .find(|row| row.account == asset.expense_account)
            else {
                continue;
            };
            if asset.unposted != 0 {
                self.unresolved.push(
                    self.find(
                        PassiveFindingKind::DepreciationUnposted,
                        activity,
                        format!(
                            "{} has tax depreciation to post; run fixed-asset tax-post --year {}",
                            asset.name, self.year
                        ),
                    )
                    .account(&row.account)
                    .amount(asset.unposted.into())?,
                );
            }
            let expected = facts
                .dwelling_days
                .filter(|days| days.personal > 0 && !row.rental_only)
                .map(|days| UsePercent::of_days(days.rented, days.rented + days.personal));
            if let Some(expected) = expected
                && asset.business_use != expected
            {
                self.unresolved.push(
                    self.find(
                        PassiveFindingKind::DepreciationShare,
                        activity,
                        format!(
                            "{} depreciates with {} percent rental use, but the days give \
                             {expected}; set business use {}={expected} with fixed-asset tax-set",
                            asset.name, asset.business_use, self.year
                        ),
                    )
                    .account(&row.account),
                );
            }
            if asset.book_life
                && !facts
                    .adjustments
                    .iter()
                    .any(|row| row.item == ActivityItem::Depreciation)
            {
                self.notices.push(
                    self.find(
                        PassiveFindingKind::BookDepreciation,
                        activity,
                        format!(
                            "the ledger depreciates {} over a book life; adjust depreciation to \
                             the fixed-asset tax-worksheet amount if it differs",
                            asset.name
                        ),
                    )
                    .account(&row.account),
                );
            }
        }
        let total = |item| {
            let row = entry.result.items.get(&item);
            row.map_or(0, |row: &ItemAmounts| row.total)
        };
        if activity.kind == ActivityKind::RentalRealEstate
            && total(ActivityItem::Rents) > 0
            && total(ActivityItem::Depreciation) == 0
        {
            self.notices.push(self.find(
                PassiveFindingKind::NoDepreciation,
                activity,
                "rent without depreciation; register the building and its tax facts, unless it is \
                 fully depreciated",
            ));
        }
        Ok(())
    }

    fn finish(
        self,
        entries: &[Entry<'_>],
        form: &Form8582,
    ) -> Result<(PassiveWorksheet, Vec<Carried>), CliError> {
        let mut activities = Vec::new();
        let mut state = Vec::new();
        let mut form_rows = Vec::new();
        let mut totals = BTreeMap::<ActivityItem, ItemAmounts>::new();
        let mut sums = [0; 3];
        for (index, entry) in entries.iter().enumerate() {
            let mut after = entry.nonpassive;
            let mut suspended = entry.frozen.clone();
            for result in form
                .rows
                .iter()
                .filter(|result| result.row.activity == index)
            {
                after += result.row.net_income() - result.allowed();
                for (kind, amount) in &result.suspended {
                    *suspended.entry(*kind).or_default() += amount;
                }
                form_rows.push(FormRow::new(&entry.activity.id, result)?);
            }
            for (item, amounts) in &entry.result.items {
                let total = totals.entry(*item).or_default();
                total.total += amounts.total;
                total.personal += amounts.personal;
                total.reported += amounts.reported;
            }
            let unallowed: Cents = suspended.values().sum();
            for (sum, amount) in sums.iter_mut().zip([entry.result.net(), after, unallowed]) {
                *sum += amount;
            }
            activities.push(self.activity_sheet(entry, after, &suspended)?);
            state.push(Carried {
                losses: suspended,
                home: entry.result.carryover,
            });
        }
        let [before, after, suspended] = sums;
        let worksheet = PassiveWorksheet {
            year: self.year,
            currency: "USD",
            complete: self.unresolved.is_empty(),
            filing_status: self.facts.map(|facts| facts.filing_status),
            totals: PassiveTotals {
                personal_minor: minor(totals.values().map(|row| row.personal).sum())?,
                items: self.item_lines(&totals)?,
                net_before_limits_minor: minor(before)?,
                net_after_limits_minor: minor(after)?,
                suspended_minor: minor(suspended)?,
            },
            activities,
            form_8582: FormSheet {
                lines: sheet::form_lines(form)?,
                activities: form_rows,
            },
            unresolved: self.unresolved,
            notices: self.notices,
            sources: SOURCES,
        };
        Ok((worksheet, state))
    }

    fn activity_sheet(
        &self,
        entry: &Entry<'_>,
        after: Cents,
        suspended: &Losses,
    ) -> Result<ActivitySheet, CliError> {
        let result = &entry.result;
        let gross = result.operations.max(0) + result.property_sale.max(0);
        Ok(ActivitySheet {
            activity: entry.activity.id.clone(),
            name: entry.activity.name.clone(),
            kind: entry.activity.kind,
            treatment: entry.treatment,
            items: self.item_lines(&result.items)?,
            home_carryover_used_minor: minor(result.carryover_used)?,
            operations_minor: minor(result.operations)?,
            property_sale_minor: minor(result.property_sale)?,
            net_before_limits_minor: minor(result.net())?,
            carried_in_minor: minor(entry.carried)?,
            allowed_loss_minor: minor(gross - after)?,
            net_after_limits_minor: minor(after)?,
            suspended_minor: minor(suspended.values().sum())?,
            suspended: sheet::carried(suspended)?,
            home_limit: result.home_limit.clone(),
            home_carryover: Some(result.carryover)
                .filter(|carryover| *carryover != HomeCarryover::default()),
        })
    }

    fn item_lines(
        &self,
        items: &BTreeMap<ActivityItem, ItemAmounts>,
    ) -> Result<Vec<ItemLine>, CliError> {
        items
            .iter()
            .map(|(item, amounts)| {
                Ok(ItemLine {
                    item: *item,
                    schedule_e_line: item.schedule_e_line(self.year),
                    total_minor: minor(amounts.total)?,
                    personal_minor: minor(amounts.personal)?,
                    deductible_minor: minor(amounts.reported)?,
                })
            })
            .collect()
    }
}

/// Put carried losses that arose without active participation on their own row
/// in Part V, as the instructions for Part IV column (c) require.
fn split_prior(mut row: Row, absorbing: bool) -> Vec<Row> {
    let (here, elsewhere): (Losses, Losses) = row
        .prior
        .into_iter()
        .partition(|(kind, _)| row.part == Part::V || kind.active);
    row.prior = here;
    let mut other = Row {
        activity: row.activity,
        part: Part::V,
        income: BTreeMap::new(),
        current: Losses::new(),
        prior: elsewhere,
    };
    // Income kept on the form only to absorb earlier losses follows them.
    let spare = row.net_income() - row.carried();
    if absorbing && spare > 0 {
        row.income = BTreeMap::from([(LossSource::Operations, row.carried())]);
        other.income = BTreeMap::from([(LossSource::Operations, spare)]);
    }
    [row, other]
        .into_iter()
        .filter(|row| row.net_income() + row.net_loss() + row.carried() > 0)
        .collect()
}
