//! A company's registered assets with the facts that connect them.
//!
//! The mid-quarter test looks at every asset placed in service in a year, so
//! one asset's depreciation cannot be calculated alone.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, NaiveDate};

use super::{
    TaxCharge, charges,
    facts::{SpecialAllowance, TaxClass, TaxFacts},
    invalid, limits, records,
    schedule::{self, YearDeduction},
    tables::Convention,
};
use crate::{
    db::{
        companies::Company,
        fixed_assets::{
            Asset, FixedAssetId, Movement, MovementKind, movements_by_asset,
            register_view::read_assets,
        },
    },
    error::CliError,
};

/// One registered asset, its current tax facts and its ledger history.
pub(super) struct Holding {
    pub(super) asset: Asset,
    pub(super) revision: u32,
    pub(super) facts: Option<TaxFacts>,
    pub(super) charges: Vec<TaxCharge>,
    history: Vec<Movement>,
    disposal: Option<(NaiveDate, i64)>,
}

/// Basis placed in service in one year, for the 40% mid-quarter test.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct QuarterTest {
    pub(super) total: i64,
    pub(super) last_quarter: i64,
}

impl QuarterTest {
    pub(super) fn convention(self) -> Convention {
        if i128::from(self.last_quarter) * 100 > i128::from(self.total) * 40 {
            Convention::MidQuarter
        } else {
            Convention::HalfYear
        }
    }
}

pub(super) struct Portfolio {
    pub(super) holdings: Vec<Holding>,
    pub(super) tests: BTreeMap<i32, QuarterTest>,
}

impl Portfolio {
    pub(super) fn load(company: &Company<'_>) -> Result<Self, CliError> {
        let mut facts: BTreeMap<String, _> = records(company)?
            .into_iter()
            .map(|record| (record.asset_id.to_string(), record))
            .collect();
        let mut posted = BTreeMap::<String, Vec<TaxCharge>>::new();
        for charge in charges(company, None)? {
            posted
                .entry(charge.asset_id.to_string())
                .or_default()
                .push(charge);
        }
        let mut histories = movements_by_asset(company, None)?;
        let holdings = read_assets(company, None)?
            .into_iter()
            .map(|asset| {
                let id = asset.id.to_string();
                let history = histories.remove(&id).unwrap_or_default();
                let record = facts.remove(&id);
                Holding {
                    revision: record.as_ref().map_or(0, |record| record.revision),
                    facts: record.map(|record| record.facts),
                    charges: posted.remove(&id).unwrap_or_default(),
                    disposal: history
                        .iter()
                        .find(|item| item.kind == MovementKind::Disposal)
                        .map(|item| (item.date, item.amount)),
                    history,
                    asset,
                }
            })
            .collect();
        let mut portfolio = Self {
            holdings,
            tests: BTreeMap::new(),
        };
        portfolio.run_tests();
        Ok(portfolio)
    }

    fn run_tests(&mut self) {
        self.tests.clear();
        for holding in &self.holdings {
            let Some(facts) = &holding.facts else {
                continue;
            };
            let year = facts.service_year();
            if facts.class.is_real_property()
                || holding
                    .disposed_on()
                    .is_some_and(|date| date.year() == year)
            {
                continue;
            }
            // Section 179 and personal use reduce this basis. The special
            // allowance does not.
            let basis = facts.business_basis() - facts.section_179_minor;
            let test = self.tests.entry(year).or_default();
            test.total += basis;
            if facts.placed_in_service.month() >= 10 {
                test.last_quarter += basis;
            }
        }
    }

    pub(super) fn convention(&self, facts: &TaxFacts) -> Convention {
        if facts.class.is_real_property() {
            return Convention::MidMonth;
        }
        facts
            .prior
            .as_ref()
            .and_then(|prior| prior.convention)
            .map_or_else(
                || {
                    self.tests
                        .get(&facts.service_year())
                        .copied()
                        .unwrap_or_default()
                        .convention()
                },
                Into::into,
            )
    }

    pub(super) fn find(&self, id: &FixedAssetId) -> Option<&Holding> {
        self.holdings.iter().find(|holding| holding.asset.id == *id)
    }

    /// Treat an asset as disposed of on a date before its journal is posted.
    pub(super) fn dispose(&mut self, id: &FixedAssetId, date: NaiveDate) {
        for holding in &mut self.holdings {
            if holding.asset.id == *id {
                holding.disposal = Some((date, 0));
            }
        }
        self.run_tests();
    }

    /// Assets whose ledger carries tax depreciation, in service by a year end.
    pub(super) fn tax_basis_in(&self, year: i32) -> impl Iterator<Item = &Holding> {
        self.holdings.iter().filter(move |holding| {
            holding.asset.terms.is_tax_basis() && holding.in_service_year() <= year
        })
    }

    /// Elections cover a whole property class, or for the 40% election every
    /// class, so assets placed in service in one year have to agree.
    pub(super) fn check_elections(&self, year: i32) -> Result<(), CliError> {
        let mut elected_out = BTreeMap::<TaxClass, &FixedAssetId>::new();
        let mut taken = BTreeMap::<TaxClass, &FixedAssetId>::new();
        let mut full = None;
        let mut forty = None;
        for holding in &self.holdings {
            let id = &holding.asset.id;
            let Some(facts) = holding
                .facts
                .as_ref()
                .filter(|facts| facts.service_year() == year)
            else {
                continue;
            };
            match facts.special_allowance {
                SpecialAllowance::ElectOut => {
                    elected_out.insert(facts.class, id);
                }
                SpecialAllowance::Allowed | SpecialAllowance::Elect40 => {
                    taken.insert(facts.class, id);
                    if facts.special_allowance == SpecialAllowance::Elect40 {
                        forty = Some(id);
                    } else if facts.acquired_on > limits::PHASE_DOWN_ENDS {
                        full = Some(id);
                    }
                }
                SpecialAllowance::NotQualified => {}
            }
        }
        for (class, out) in elected_out {
            if let Some(claimed) = taken.get(&class) {
                return Err(invalid(format!(
                    "electing out of the special allowance covers all {} property placed in service in {year}, but asset {out} elects out and asset {claimed} takes it",
                    class.label()
                )));
            }
        }
        if let (Some(full), Some(forty)) = (full, forty) {
            return Err(invalid(format!(
                "the 40% election covers all property acquired after January 19, 2025 and placed in service in {year}, but asset {forty} uses 40% and asset {full} uses 100%"
            )));
        }
        Ok(())
    }

    /// Assets held in a year that have no tax facts.
    pub(super) fn without_facts(&self, year: i32) -> BTreeSet<String> {
        self.holdings
            .iter()
            .filter(|holding| holding.facts.is_none() && holding.held_in(year))
            .map(|holding| holding.asset.id.to_string())
            .collect()
    }
}

impl Holding {
    pub(super) fn disposed_on(&self) -> Option<NaiveDate> {
        self.disposal.map(|(date, _)| date)
    }

    pub(super) fn proceeds(&self) -> i64 {
        self.disposal.map_or(0, |(_, amount)| amount)
    }

    fn in_service_year(&self) -> i32 {
        self.facts.as_ref().map_or_else(
            || self.asset.terms.in_service.year(),
            TaxFacts::service_year,
        )
    }

    /// Whether the asset was in service and in these books at any time in a
    /// calendar year.
    pub(super) fn held_in(&self, year: i32) -> bool {
        self.in_service_year() <= year
            && self.asset.terms.recorded_on().year() <= year
            && self.disposed_on().is_none_or(|date| date.year() >= year)
    }

    /// Accumulated depreciation in the ledger at a year end.
    pub(super) fn posted_through(&self, year: i32) -> i64 {
        self.asset.terms.opening_depreciation_minor
            + self
                .history
                .iter()
                .filter(|item| item.kind != MovementKind::Disposal && item.date.year() <= year)
                .map(|item| item.amount)
                .sum::<i64>()
    }

    pub(super) fn posted_section_179(&self, year: u16) -> i64 {
        self.charges
            .iter()
            .filter(|charge| charge.tax_year == year)
            .map(|charge| charge.section_179)
            .sum()
    }

    pub(super) fn deductions(&self, convention: Convention) -> Result<Deductions, CliError> {
        let facts = self
            .facts
            .as_ref()
            .ok_or_else(|| invalid(format!("asset {} has no tax facts", self.asset.id)))?;
        let years = schedule::deductions(facts, convention, self.disposed_on())?;
        Ok(Deductions::after_prior(facts, years))
    }
}

/// Deductions still to be claimed after any prior returns.
pub(super) struct Deductions {
    prior: i64,
    pub(super) years: Vec<YearDeduction>,
}

impl Deductions {
    fn after_prior(facts: &TaxFacts, mut years: Vec<YearDeduction>) -> Self {
        let Some(prior) = &facts.prior else {
            return Self { prior: 0, years };
        };
        years.retain(|deduction| deduction.year > i32::from(prior.through_year));
        // Amounts already claimed can differ from the table by rounding or by
        // more. Depreciation never exceeds the basis either way.
        let mut left = facts.basis.minor_units() - prior.depreciation_minor;
        for deduction in &mut years {
            deduction.regular = deduction.regular.min(left);
            left -= deduction.regular;
        }
        Self {
            prior: prior.depreciation_minor,
            years,
        }
    }

    pub(super) fn in_year(&self, year: i32) -> Option<&YearDeduction> {
        self.years.iter().find(|deduction| deduction.year == year)
    }

    pub(super) fn accumulated(&self, year: i32) -> i64 {
        self.prior
            + self
                .years
                .iter()
                .filter(|deduction| deduction.year <= year)
                .map(YearDeduction::total)
                .sum::<i64>()
    }
}
