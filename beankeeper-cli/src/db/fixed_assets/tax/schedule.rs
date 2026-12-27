//! Year-by-year tax depreciation for one asset.

use chrono::{Datelike, NaiveDate};

use super::{
    facts::TaxFacts,
    limits,
    tables::{Convention, Rates},
};
use crate::error::CliError;

/// Rates are thousandths of one percent.
const RATE_SCALE: i128 = 100_000;
/// Conventions place events at the middle of a month, so a year has 24 steps.
const HALF_MONTHS: u32 = 24;

/// Multiply and divide a nonnegative amount, rounding half a cent up.
pub(super) fn scaled(amount: i64, numerator: i128, denominator: i128) -> i64 {
    let product = i128::from(amount) * numerator;
    i64::try_from((product * 2 + denominator) / (denominator * 2)).unwrap_or(i64::MAX)
}

/// The deduction for one asset in one calendar tax year, in cents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct YearDeduction {
    pub(super) year: i32,
    /// Recovery year counted from one.
    pub(super) recovery_year: usize,
    /// Published table rate, before any partial year on disposal.
    pub(super) rate: u32,
    pub(super) section_179: i64,
    pub(super) special_allowance: i64,
    pub(super) regular: i64,
}

impl YearDeduction {
    pub(super) const fn total(&self) -> i64 {
        self.section_179 + self.special_allowance + self.regular
    }
}

/// Half-months from January 1 to the point where an event counts.
fn midpoint(convention: Convention, date: NaiveDate) -> u32 {
    match convention {
        Convention::HalfYear => 12,
        Convention::MidQuarter => date.month0() / 3 * 6 + 3,
        Convention::MidMonth => date.month0() * 2 + 1,
    }
}

/// Recovery terms after the convention is known.
struct Recovery<'a> {
    facts: &'a TaxFacts,
    rates: Rates,
    /// Half-months of the final recovery year that belong to the period.
    final_span: u32,
    /// Disposal year and the half-months held in it.
    disposal: Option<(i32, u32)>,
}

impl<'a> Recovery<'a> {
    fn new(
        facts: &'a TaxFacts,
        convention: Convention,
        disposed: Option<NaiveDate>,
    ) -> Result<Self, CliError> {
        let rates = Rates::select(
            facts.class,
            facts.straight_line,
            convention,
            facts.placed_in_service.month0() as usize,
        );
        let end = midpoint(convention, facts.placed_in_service) + 2 * facts.class.recovery_months();
        let whole_years = u32::try_from(rates.years() - 1)
            .map_err(|_| CliError::Database("recovery period is out of range".into()))?;
        Ok(Self {
            facts,
            rates,
            final_span: end - HALF_MONTHS * whole_years,
            disposal: disposed.map(|date| (date.year(), midpoint(convention, date))),
        })
    }

    fn year(&self, recovery_year: usize) -> i32 {
        let offset = i32::try_from(recovery_year).unwrap_or(i32::MAX);
        self.facts.service_year().saturating_add(offset - 1)
    }

    fn held_in(&self, year: i32) -> bool {
        self.disposal.is_none_or(|(disposed, _)| year <= disposed)
    }

    /// Part of the published rate that applies, which is less than one only in
    /// the year of disposal.
    fn portion(&self, recovery_year: usize) -> (u32, u32) {
        let Some((_, held)) = self
            .disposal
            .filter(|(disposed, _)| *disposed == self.year(recovery_year))
        else {
            return (1, 1);
        };
        let span = if recovery_year == self.rates.years() {
            self.final_span
        } else {
            HALF_MONTHS
        };
        (held.min(span), span)
    }

    fn charge(&self, basis: i64, recovery_year: usize) -> i64 {
        let (held, span) = self.portion(recovery_year);
        scaled(
            basis,
            i128::from(self.rates.get(recovery_year)) * i128::from(held),
            RATE_SCALE * i128::from(span),
        )
    }

    /// Whether this is the full final year, which recovers what rounding left.
    fn completes(&self, recovery_year: usize) -> bool {
        let (held, span) = self.portion(recovery_year);
        recovery_year == self.rates.years() && held == span
    }
}

/// Calculate every deduction from service to full recovery or disposal.
///
/// Property placed in service and disposed of in one tax year gets none.
pub(super) fn deductions(
    facts: &TaxFacts,
    convention: Convention,
    disposed: Option<NaiveDate>,
) -> Result<Vec<YearDeduction>, CliError> {
    if disposed.is_some_and(|date| date.year() <= facts.service_year()) {
        return Ok(Vec::new());
    }
    let recovery = Recovery::new(facts, convention, disposed)?;
    if facts.is_passenger_auto() {
        automobile(&recovery)
    } else {
        ordinary(&recovery)
    }
}

fn ordinary(recovery: &Recovery<'_>) -> Result<Vec<YearDeduction>, CliError> {
    let facts = recovery.facts;
    let section_179 = facts.section_179_minor;
    let after_179 = facts.business_basis() - section_179;
    let special = scaled(after_179, i128::from(facts.allowance_percent()?), 100);
    let constant = facts.business_use.is_constant();
    let mut remaining = after_179 - special;
    let basis = remaining;
    let mut years = Vec::new();
    for recovery_year in 1..=recovery.rates.years() {
        let year = recovery.year(recovery_year);
        if !recovery.held_in(year) {
            break;
        }
        let regular = if !constant {
            let share = facts
                .business_use
                .in_year(year)
                .of(facts.basis.minor_units());
            recovery.charge(share, recovery_year)
        } else if recovery.completes(recovery_year) {
            remaining
        } else {
            recovery.charge(basis, recovery_year).min(remaining)
        };
        remaining -= regular;
        let first = recovery_year == 1;
        years.push(YearDeduction {
            year,
            recovery_year,
            rate: recovery.rates.get(recovery_year),
            section_179: if first { section_179 } else { 0 },
            special_allowance: if first { special } else { 0 },
            regular,
        });
    }
    Ok(years)
}

/// Apply the section 280F limits as if business use were 100%, then take the
/// business share of each year. Basis the limits hold back is deducted after
/// the recovery period, up to the limit for later years.
fn automobile(recovery: &Recovery<'_>) -> Result<Vec<YearDeduction>, CliError> {
    let facts = recovery.facts;
    let cost = facts.basis.minor_units();
    let limits = limits::automobile(facts.service_year())
        .ok_or_else(|| super::invalid("no automobile limits for the placed-in-service year"))?;
    let percent = facts.allowance_percent()?;
    let after_179 = cost - facts.section_179_minor;
    let special = scaled(after_179, i128::from(percent), 100);
    let first_limit = limits.first_year(percent > 0);
    // Rev. Proc. 2019-13: with a 100% allowance and no section 179, later years
    // apply the table to the cost left after the first-year limit.
    let safe_harbor = percent == 100 && facts.section_179_minor == 0 && cost > first_limit;
    let basis = if safe_harbor {
        cost - first_limit
    } else {
        after_179 - special
    };

    let mut unrecovered = cost;
    let mut tabled = 0;
    let mut years = Vec::new();
    for recovery_year in 1.. {
        let year = recovery.year(recovery_year);
        if unrecovered == 0 || !recovery.held_in(year) {
            break;
        }
        let limit = limits.for_year(recovery_year, percent > 0);
        let (section_179, special_allowance, regular) = if recovery_year == 1 {
            let special = special.min(limit - facts.section_179_minor);
            let left = limit - facts.section_179_minor - special;
            let table = if safe_harbor {
                0
            } else {
                recovery.charge(basis, recovery_year)
            };
            tabled += table;
            (facts.section_179_minor, special, table.min(left))
        } else if recovery_year <= recovery.rates.years() {
            let table = if !safe_harbor && recovery.completes(recovery_year) {
                basis - tabled
            } else {
                recovery.charge(basis, recovery_year)
            };
            tabled += table;
            (0, 0, table.min(limit))
        } else if recovery.portion(recovery_year) == (1, 1) {
            (0, 0, unrecovered.min(limit))
        } else {
            // The vehicle left service, so nothing more is deducted.
            break;
        };
        unrecovered -= section_179 + special_allowance + regular;
        let share = facts.business_use.in_year(year);
        years.push(YearDeduction {
            year,
            recovery_year,
            rate: recovery.rates.get(recovery_year),
            section_179: share.of(section_179),
            special_allowance: share.of(special_allowance),
            regular: share.of(regular),
        });
    }
    Ok(years)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::fixed_assets::tax::facts::{
        BusinessUse, SpecialAllowance, TaxClass, UsePercent, Vehicle,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn facts(class: TaxClass, dollars: i64, placed: &str) -> Result<TaxFacts, CliError> {
        let date = placed
            .parse()
            .map_err(|error| CliError::Validation(format!("{error}")))?;
        Ok(TaxFacts {
            class,
            straight_line: false,
            acquired_on: date,
            placed_in_service: date,
            basis: (dollars * 100).try_into()?,
            business_use: BusinessUse::default(),
            section_179_minor: 0,
            special_allowance: SpecialAllowance::NotQualified,
            vehicle: None,
            prior: None,
        })
    }

    fn totals(
        facts: &TaxFacts,
        convention: Convention,
        disposed: Option<&str>,
    ) -> Result<Vec<i64>, Box<dyn std::error::Error>> {
        facts.check()?;
        let disposed = disposed.map(str::parse).transpose()?;
        Ok(deductions(facts, convention, disposed)?
            .iter()
            .map(YearDeduction::total)
            .collect())
    }

    #[test]
    fn publication_946_table_examples() -> TestResult {
        // Chapter 4, Using the MACRS Percentage Tables, example 1.
        let building = facts(TaxClass::NonresidentialReal, 100_000, "2025-03-10")?;
        assert_eq!(
            totals(&building, Convention::MidMonth, None)?[..3],
            [203_300, 256_400, 256_400]
        );
        // Example 2, with the mid-quarter convention for all three assets.
        for (class, dollars, placed, expected) in [
            (TaxClass::SevenYear, 4_000, "2025-01-10", [100_000, 85_720]),
            (TaxClass::SevenYear, 1_000, "2025-09-10", [10_710, 25_510]),
            (TaxClass::FiveYear, 5_000, "2025-10-10", [25_000, 190_000]),
        ] {
            assert_eq!(
                totals(
                    &facts(class, dollars, placed)?,
                    Convention::MidQuarter,
                    None
                )?[..2],
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn publication_946_disposal_examples() -> TestResult {
        let machine = facts(TaxClass::FiveYear, 10_000, "2022-12-02")?;
        assert_eq!(
            totals(&machine, Convention::MidQuarter, Some("2025-04-06"))?,
            [50_000, 380_000, 228_000, 51_300]
        );
        // Residential rental sold in March after 2.5 of 12 months.
        let rental = facts(TaxClass::ResidentialRental, 100_000, "2023-07-02")?;
        assert_eq!(
            totals(&rental, Convention::MidMonth, Some("2025-03-02"))?,
            [166_700, 363_600, 75_750]
        );
        Ok(())
    }

    #[test]
    fn half_year_disposal_halves_every_year_but_the_last() -> TestResult {
        let machine = facts(TaxClass::FiveYear, 10_000, "2021-05-01")?;
        let sold = |date| totals(&machine, Convention::HalfYear, Some(date));
        assert_eq!(sold("2021-12-31")?, [] as [i64; 0]);
        assert_eq!(sold("2022-01-02")?, [200_000, 160_000]);
        // The sixth year holds only half a year of recovery, so a sale in it
        // still deducts the whole published rate.
        assert_eq!(sold("2026-01-02")?.iter().sum::<i64>(), 1_000_000);
        Ok(())
    }

    #[test]
    fn mid_quarter_sale_in_the_last_year_stops_at_the_quarter() -> TestResult {
        // Placed in the fourth quarter, so the last year runs 21 half-months.
        let machine = facts(TaxClass::FiveYear, 10_000, "2021-11-01")?;
        let sold = totals(&machine, Convention::MidQuarter, Some("2026-02-01"))?;
        assert_eq!(sold.last(), Some(&13_686));
        let sold = totals(&machine, Convention::MidQuarter, Some("2026-12-01"))?;
        assert_eq!(sold.last(), Some(&95_800));
        Ok(())
    }

    #[test]
    fn odd_cents_recover_the_exact_basis() -> TestResult {
        for class in [
            TaxClass::ThreeYear,
            TaxClass::SevenYear,
            TaxClass::TwentyYear,
            TaxClass::QualifiedImprovement,
        ] {
            let mut asset = facts(class, 1, "2025-08-20")?;
            asset.basis = 1_234_567.try_into()?;
            for convention in [Convention::HalfYear, Convention::MidQuarter] {
                let years = totals(&asset, convention, None)?;
                assert_eq!(years.iter().sum::<i64>(), 1_234_567);
            }
        }
        for month in 1..=12 {
            let mut rental = facts(
                TaxClass::ResidentialRental,
                1,
                &format!("2025-{month:02}-28"),
            )?;
            rental.basis = 24_681_357.try_into()?;
            let years = totals(&rental, Convention::MidMonth, None)?;
            assert_eq!(years.iter().sum::<i64>(), 24_681_357);
            assert_eq!(years.len(), if month <= 6 { 28 } else { 29 });
        }
        Ok(())
    }

    #[test]
    fn section_179_and_allowance_reduce_the_basis_in_order() -> TestResult {
        let mut machine = facts(TaxClass::SevenYear, 100_000, "2025-06-01")?;
        machine.section_179_minor = 2_000_000;
        machine.special_allowance = SpecialAllowance::Elect40;
        let years = deductions(&machine, Convention::HalfYear, None)?;
        assert_eq!(years[0].section_179, 2_000_000);
        assert_eq!(years[0].special_allowance, 3_200_000);
        assert_eq!(years[0].regular, 685_920);
        assert_eq!(years[1].regular, 1_175_520);
        machine.special_allowance = SpecialAllowance::Allowed;
        assert_eq!(
            totals(&machine, Convention::HalfYear, None)?,
            [10_000_000, 0, 0, 0, 0, 0, 0, 0]
        );
        Ok(())
    }

    #[test]
    fn automobile_safe_harbor_matches_revenue_procedure_2019_13() -> TestResult {
        let mut car = facts(TaxClass::FiveYear, 60_000, "2018-05-01")?;
        car.vehicle = Some(Vehicle::PassengerAuto);
        car.special_allowance = SpecialAllowance::Allowed;
        assert_eq!(
            totals(&car, Convention::HalfYear, None)?,
            [
                1_800_000, 1_344_000, 806_400, 483_840, 483_840, 241_920, 576_000, 264_000
            ]
        );
        // Example 2: section 179 leaves the safe harbor, so the excess waits.
        car.section_179_minor = 1_800_000;
        assert_eq!(
            totals(&car, Convention::HalfYear, None)?[..8],
            [1_800_000, 0, 0, 0, 0, 0, 576_000, 576_000]
        );
        Ok(())
    }

    #[test]
    fn automobile_without_allowance_uses_the_lower_first_limit() -> TestResult {
        // Publication 946, chapter 5: a $14,500 car placed in service in April.
        let mut car = facts(TaxClass::FiveYear, 14_500, "2025-04-15")?;
        car.vehicle = Some(Vehicle::PassengerAuto);
        car.special_allowance = SpecialAllowance::ElectOut;
        assert_eq!(totals(&car, Convention::HalfYear, None)?[0], 290_000);
        car.basis = 8_000_000.try_into()?;
        assert_eq!(
            totals(&car, Convention::HalfYear, None)?[..4],
            [1_220_000, 1_960_000, 1_180_000, 706_000]
        );
        car.business_use.percent = "75".parse()?;
        assert_eq!(
            totals(&car, Convention::HalfYear, None)?[..2],
            [915_000, 1_470_000]
        );
        Ok(())
    }

    #[test]
    fn changing_business_use_applies_each_years_share() -> TestResult {
        let mut rental = facts(TaxClass::ResidentialRental, 200_000, "2025-01-05")?;
        rental.business_use.percent = "80".parse()?;
        rental
            .business_use
            .by_year
            .insert(2026, "50".parse::<UsePercent>()?);
        assert_eq!(
            totals(&rental, Convention::MidMonth, None)?[..3],
            [557_600, 363_600, 581_760]
        );
        Ok(())
    }

    #[test]
    fn unsupported_facts_are_refused() -> TestResult {
        let mut car = facts(TaxClass::FiveYear, 30_000, "2025-04-15")?;
        car.vehicle = Some(Vehicle::PassengerAuto);
        car.business_use.percent = "50".parse()?;
        assert!(car.check().is_err());
        car.business_use.percent = UsePercent::WHOLE;
        car.section_179_minor = 1_220_001;
        assert!(car.check().is_err());
        let mut suv = facts(TaxClass::FiveYear, 90_000, "2025-04-15")?;
        suv.vehicle = Some(Vehicle::HeavySuv);
        suv.section_179_minor = 3_130_000;
        suv.check()?;
        suv.section_179_minor += 1;
        assert!(suv.check().is_err());
        let mut rental = facts(TaxClass::ResidentialRental, 200_000, "2025-01-05")?;
        rental.special_allowance = SpecialAllowance::Allowed;
        assert!(rental.check().is_err());
        assert!(
            facts(TaxClass::QualifiedImprovement, 1, "2017-12-31")?
                .check()
                .is_err()
        );
        Ok(())
    }
}
