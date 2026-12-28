//! One activity's result for the year before the passive loss limits, and how
//! the rules classify it.

use std::collections::BTreeMap;

use beankeeper::types::AccountCode;

use super::{
    limit::allows_special_allowance,
    terms::{
        ActivityFacts, ActivityItem, ActivityKind, CustomerUse, DwellingDays, GuestServices,
        HomeCarryover, Participation, PassiveActivity, PassiveYearFacts,
    },
};
use crate::{
    db::tax_facts::{
        cents::{Cents, minor, ratio, split},
        lines::{Line, Lines},
    },
    error::CliError,
};

/// How the passive loss rules treat an activity this year.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Treatment {
    /// Form 8582 Part IV: rental real estate with active participation.
    ActiveRental,
    /// Form 8582 Part V: any other passive activity.
    Passive,
    /// A business, or a rental with short stays, with material participation.
    MaterialParticipation,
    /// Rental real estate of a real estate professional who materially
    /// participates.
    RealEstateProfessional,
    /// A dwelling also used as a home, limited to its rent by section 280A.
    HomeUse,
    /// A home rented for fewer than 15 days. Its rent and rental costs are not
    /// reported, but a sale is.
    Unreported,
}

impl Treatment {
    pub(super) fn of(
        activity: &PassiveActivity,
        facts: Option<&ActivityFacts>,
        year: Option<&PassiveYearFacts>,
    ) -> Self {
        let (Some(facts), Some(year)) = (facts, year) else {
            return Self::Passive;
        };
        if let Some(days) = facts.dwelling_days
            && days.is_home()
        {
            return if days.rented < 15 {
                Self::Unreported
            } else {
                Self::HomeUse
            };
        }
        let material = facts.participation == Participation::Material;
        if !is_rental_activity(activity.kind, facts.customer_use) {
            return if material {
                Self::MaterialParticipation
            } else {
                Self::Passive
            };
        }
        if activity.kind != ActivityKind::RentalRealEstate {
            return Self::Passive;
        }
        if material && year.real_estate_professional {
            Self::RealEstateProfessional
        } else if facts.participation == Participation::None
            || !allows_special_allowance(year.filing_status)
        {
            Self::Passive
        } else {
            Self::ActiveRental
        }
    }

    /// Losses are deductible without Form 8582.
    pub(super) const fn is_nonpassive(self) -> bool {
        matches!(
            self,
            Self::MaterialParticipation | Self::RealEstateProfessional
        )
    }

    /// The passive loss rules skip the activity for the year.
    pub(super) const fn is_outside_limits(self) -> bool {
        matches!(self, Self::HomeUse | Self::Unreported)
    }
}

/// Temporary Regulations section 1.469-1T(e)(3)(ii): short stays, or longer
/// ones with enough services, are not a rental activity.
pub(super) fn is_rental_activity(kind: ActivityKind, customer_use: Option<CustomerUse>) -> bool {
    kind.is_rental()
        && match customer_use {
            None | Some(CustomerUse::LongTerm {}) => true,
            Some(CustomerUse::Stays {
                days,
                stays,
                services,
            }) => {
                let average_above = |limit: u64| u64::from(days) > u64::from(stays) * limit;
                match services {
                    GuestServices::Ordinary => average_above(7),
                    GuestServices::Significant => average_above(30),
                    GuestServices::Extraordinary => false,
                }
            }
        }
}

/// How much of a cost the rental can deduct.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Share {
    /// Shared with the owner's personal use, so divided by days.
    ByDays,
    /// Already limited to the rental part.
    Stated,
    /// Caused by renting alone.
    RentalOnly,
}

/// One category with its amounts as Schedule E shows them: income and costs
/// are both positive.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ItemAmounts {
    pub(super) total: Cents,
    /// Personal part, which is not deductible.
    pub(super) personal: Cents,
    /// Amount that enters the activity's result.
    pub(super) reported: Cents,
}

/// An activity's result before the passive loss limits.
#[derive(Debug, Clone)]
pub(super) struct ActivityResult {
    pub(super) items: BTreeMap<ActivityItem, ItemAmounts>,
    /// Rent and other income less costs.
    pub(super) operations: Cents,
    pub(super) property_sale: Cents,
    /// Publication 527 Worksheet 5-1, when the dwelling was a home.
    pub(super) home_limit: Option<Vec<Line>>,
    /// Costs above rent that wait for later rent of the same dwelling.
    pub(super) carryover: HomeCarryover,
    /// Carried costs deducted this year.
    pub(super) carryover_used: Cents,
    /// Whether the result depends on what Schedule A would allow.
    pub(super) needs_itemized: bool,
}

impl ActivityResult {
    pub(super) const fn net(&self) -> Cents {
        self.operations + self.property_sale
    }
}

type Amounts = BTreeMap<(ActivityItem, Share), Cents>;

/// Work out an activity's result from posted activity and adjustments.
pub(super) fn result(
    activity: &PassiveActivity,
    facts: Option<&ActivityFacts>,
    treatment: Treatment,
    nets: &BTreeMap<AccountCode, Cents>,
    carried: HomeCarryover,
) -> Result<ActivityResult, CliError> {
    let amounts = amounts(activity, facts, nets);
    let days = facts.and_then(|facts| facts.dwelling_days);
    let personal = personal_parts(&amounts, days, treatment);
    let mut items = BTreeMap::<ActivityItem, ItemAmounts>::new();
    let mut rental = Amounts::new();
    for (key, amount) in &amounts {
        let personal = personal.get(key).copied().unwrap_or_default();
        // Section 280A(g) leaves out the rental use, not a sale of the home.
        let left_out = treatment == Treatment::Unreported && key.0 != ActivityItem::PropertySale;
        let reported = if left_out { 0 } else { amount - personal };
        let row = items.entry(key.0).or_default();
        row.total += amount;
        row.personal += personal;
        row.reported += reported;
        rental.insert(*key, reported);
    }
    items.retain(|_, row| *row != ItemAmounts::default());
    let mut result = ActivityResult {
        operations: 0,
        property_sale: items
            .get(&ActivityItem::PropertySale)
            .map_or(0, |row| row.reported),
        items,
        home_limit: None,
        carryover: carried,
        carryover_used: 0,
        needs_itemized: false,
    };
    match (treatment, days) {
        (Treatment::HomeUse, Some(days)) => result.limit_to_rent(&rental, days)?,
        (Treatment::Unreported, _) => {}
        _ => {
            let before = result.income() - result.costs();
            result.use_carryover(before.max(0))?;
        }
    }
    result.operations = result.income() - result.costs() - result.carryover_used;
    Ok(result)
}

fn amounts(
    activity: &PassiveActivity,
    facts: Option<&ActivityFacts>,
    nets: &BTreeMap<AccountCode, Cents>,
) -> Amounts {
    let mut amounts = Amounts::new();
    // Credits are positive in the ledger, while Schedule E shows costs so.
    let shown = |item: ActivityItem, net: Cents| if item.is_cost() { -net } else { net };
    for row in &activity.accounts {
        let Some(net) = nets.get(&row.account) else {
            continue;
        };
        let share = if row.rental_only {
            Share::RentalOnly
        } else if row.item.is_cost() && row.item != ActivityItem::Depreciation {
            Share::ByDays
        } else {
            Share::Stated
        };
        *amounts.entry((row.item, share)).or_default() += shown(row.item, *net);
    }
    for row in facts.iter().flat_map(|facts| &facts.adjustments) {
        *amounts.entry((row.item, Share::Stated)).or_default() +=
            shown(row.item, row.amount_minor.into());
    }
    amounts
}

/// Divide shared costs by days. The personal total is rounded once and spread
/// over the categories, so their parts always add up to it.
fn personal_parts(amounts: &Amounts, days: Option<DwellingDays>, treatment: Treatment) -> Amounts {
    let shared = amounts
        .iter()
        .filter(|((_, share), _)| *share == Share::ByDays);
    if treatment == Treatment::Unreported {
        return amounts
            .iter()
            .filter(|((item, _), _)| item.is_cost())
            .map(|(key, amount)| (*key, *amount))
            .collect();
    }
    let Some(days) = days.filter(|days| days.personal > 0) else {
        return Amounts::new();
    };
    let used = Cents::from(days.rented) + Cents::from(days.personal);
    // Refunds can leave a category negative, so each sign is divided alone.
    let (costs, refunds): (Vec<_>, Vec<_>) = shared
        .map(|(key, amount)| (*key, *amount))
        .partition(|(_, amount)| *amount >= 0);
    [costs, refunds]
        .into_iter()
        .flat_map(|rows| {
            let weights: Vec<Cents> = rows.iter().map(|(_, amount)| amount.abs()).collect();
            let total: Cents = rows.iter().map(|(_, amount)| amount).sum();
            let parts = split(ratio(total, days.personal.into(), used), &weights);
            rows.into_iter().map(|(key, _)| key).zip(parts)
        })
        .collect()
}

impl ActivityResult {
    fn income(&self) -> Cents {
        self.sum(ActivityItem::is_income)
    }

    fn costs(&self) -> Cents {
        self.sum(ActivityItem::is_cost)
    }

    fn sum(&self, include: impl Fn(ActivityItem) -> bool) -> Cents {
        self.items
            .iter()
            .filter(|(item, _)| include(**item))
            .map(|(_, row)| row.reported)
            .sum()
    }

    /// Deduct carried costs up to an amount of rent, operating costs first.
    fn use_carryover(&mut self, room: Cents) -> Result<(), CliError> {
        let operating = room.min(self.carryover.operating_minor.into());
        let depreciation = (room - operating).min(self.carryover.depreciation_minor.into());
        self.carryover.operating_minor -= minor(operating)?;
        self.carryover.depreciation_minor -= minor(depreciation)?;
        self.carryover_used += operating + depreciation;
        Ok(())
    }

    /// Lower a set of costs in proportion until `excess` is taken out.
    fn lower(&mut self, weights: &BTreeMap<ActivityItem, Cents>, excess: Cents) {
        let parts = split(excess, &weights.values().copied().collect::<Vec<_>>());
        for (item, part) in weights.keys().zip(parts) {
            if let Some(row) = self.items.get_mut(item) {
                row.reported -= part;
            }
        }
    }

    /// Section 280A(c)(5), following Publication 527 Worksheet 5-1 Part II.
    fn limit_to_rent(&mut self, rental: &Amounts, days: DwellingDays) -> Result<(), CliError> {
        let interest_or_tax =
            |item| matches!(item, ActivityItem::MortgageInterest | ActivityItem::Taxes);
        let mut direct = 0;
        let mut operating = BTreeMap::<ActivityItem, Cents>::new();
        let mut depreciation = 0;
        for ((item, share), amount) in rental.iter().filter(|((item, _), _)| item.is_cost()) {
            if *share == Share::RentalOnly {
                direct += amount;
            } else if *item == ActivityItem::Depreciation {
                depreciation += amount;
            } else {
                *operating.entry(*item).or_default() += amount;
            }
        }
        let personal_deductions: BTreeMap<ActivityItem, Cents> = operating
            .iter()
            .filter(|(item, _)| interest_or_tax(**item))
            .map(|(item, amount)| (*item, (*amount).max(0)))
            .collect();
        let itemizable: Cents = personal_deductions.values().sum();
        let income = self.income();
        self.needs_itemized = days.itemized_minor.is_none() && direct + itemizable > income;
        let itemized = Cents::from(days.itemized_minor.unwrap_or_default()).min(itemizable);
        let parts = split(
            itemized,
            &personal_deductions.values().copied().collect::<Vec<_>>(),
        );
        for (item, part) in personal_deductions.keys().zip(parts) {
            *operating.entry(*item).or_default() -= part;
        }

        let carried = self.carryover;
        let after_direct = (income - itemized - direct).max(0);
        let current: Cents = operating.values().sum();
        let operating_total = current + Cents::from(carried.operating_minor);
        let operating_allowed = after_direct.min(operating_total);
        let after_operating = after_direct - operating_allowed;
        let depreciation_total = depreciation + Cents::from(carried.depreciation_minor);
        let depreciation_allowed = after_operating.min(depreciation_total);

        // This year's costs come first; what they leave goes to carried ones.
        let current_allowed = current.min(operating_allowed);
        let depreciation_now = depreciation.min(depreciation_allowed);
        operating.retain(|_, amount| *amount > 0);
        self.lower(&operating, current - current_allowed);
        let excess = depreciation - depreciation_now;
        self.lower(&BTreeMap::from([(ActivityItem::Depreciation, 1)]), excess);
        self.carryover_used =
            operating_allowed - current_allowed + depreciation_allowed - depreciation_now;
        self.carryover = HomeCarryover {
            operating_minor: minor(operating_total - operating_allowed)?,
            depreciation_minor: minor(depreciation_total - depreciation_allowed)?,
        };

        let mut lines = Lines::default();
        lines.add("1", "Rents received", income)?;
        lines.add("2e", "Fully deductible rental expenses", itemized + direct)?;
        lines.add("3", "Rent left after line 2e", after_direct)?;
        lines.add(
            "4d",
            "Operating expenses carried from last year",
            carried.operating_minor.into(),
        )?;
        lines.add("4e", "Operating expenses", operating_total)?;
        lines.add("4f", "Allowable operating expenses", operating_allowed)?;
        lines.add("5", "Rent left after line 4f", after_operating)?;
        lines.add(
            "6c",
            "Depreciation carried from last year",
            carried.depreciation_minor.into(),
        )?;
        lines.add("6d", "Depreciation", depreciation_total)?;
        lines.add("6e", "Allowable depreciation", depreciation_allowed)?;
        lines.add(
            "7a",
            "Operating expenses carried to next year",
            operating_total - operating_allowed,
        )?;
        lines.add(
            "7b",
            "Depreciation carried to next year",
            depreciation_total - depreciation_allowed,
        )?;
        self.home_limit = Some(lines.0);
        Ok(())
    }
}
