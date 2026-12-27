//! Company-wide tax depreciation worksheet for one calendar year.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use beankeeper::types::Currency;
use chrono::{Datelike, Months, NaiveDate};
use serde::Serialize;

use super::{
    DepreciationYear,
    facts::{SpecialAllowance, TaxClass, TaxFacts, UsePercent},
    invalid, limits,
    portfolio::{Deductions, Holding, Portfolio},
    schedule::YearDeduction,
    usd,
};
use crate::{
    db::{companies::Company, fixed_assets::FixedAssetId},
    error::CliError,
    output::amounts::MoneyField,
};

/// Return figures that limit the section 179 deduction and come from outside
/// the ledger.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Section179Income {
    /// Taxable business income before section 179. Without it no income limit
    /// is applied.
    pub(crate) business_income_minor: Option<i64>,
    /// Disallowed deduction carried in from the previous year.
    pub(crate) carryover_minor: i64,
}

/// Calculate one tax year for every asset with tax facts.
pub(crate) fn worksheet(
    company: &Company<'_>,
    year: DepreciationYear,
    income: Section179Income,
) -> Result<Worksheet, CliError> {
    build(&Portfolio::load(company)?, year, income)
}

pub(super) fn build(
    portfolio: &Portfolio,
    year: DepreciationYear,
    income: Section179Income,
) -> Result<Worksheet, CliError> {
    let calendar = year.calendar();
    portfolio.check_elections(calendar)?;
    let mut assets = Vec::new();
    let mut disposals = Vec::new();
    let mut totals = Totals::default();
    let mut lines = BTreeMap::new();
    for holding in &portfolio.holdings {
        let Some(facts) = holding.facts.as_ref().filter(|_| holding.held_in(calendar)) else {
            continue;
        };
        if let Some(prior) = &facts.prior
            && i32::from(prior.through_year) >= calendar
        {
            return Err(invalid(format!(
                "asset {} has prior depreciation through {}, so {year} was already filed for it",
                holding.asset.id, prior.through_year
            )));
        }
        let convention = portfolio.convention(facts);
        let deductions = holding.deductions(convention)?;
        let deduction = deductions.in_year(calendar);
        if let Some(deduction) = deduction {
            add_form_lines(&mut lines, facts, deduction, calendar);
        }
        let disposed = holding.disposed_on().filter(|date| date.year() == calendar);
        let line = AssetLine::new(holding, facts, convention.label(), &deductions, calendar);
        totals.add_asset(&line, disposed.is_some());
        assets.push(line);
        if let Some(date) = disposed {
            let disposal = Disposal::new(holding, facts, &deductions, date)?;
            totals.add_disposal(&disposal);
            disposals.push(disposal);
        }
    }
    let section_179 = Section179::new(portfolio, year, totals.section_179, income)?;
    lines.insert("12", section_179.deduction.minor_units());
    lines.retain(|_, amount| *amount != 0);
    Ok(Worksheet {
        tax_year: year,
        currency: Currency::USD,
        conventions: conventions(portfolio, &assets, calendar),
        totals: totals.view(&section_179),
        section_179,
        form_4562: lines
            .into_iter()
            .map(|(line, amount)| FormLine {
                line,
                amount: MoneyField::from_minor("amount_minor", amount, Currency::USD),
            })
            .collect(),
        assets,
        disposals,
        assets_without_tax_facts: portfolio.without_facts(calendar),
    })
}

/// Rates are thousandths of a percent.
pub(super) fn rate_percent(rate: u32) -> String {
    format!("{}.{:03}", rate / 1000, rate % 1000)
}

#[derive(Debug, Serialize)]
pub(crate) struct Worksheet {
    tax_year: DepreciationYear,
    currency: Currency,
    conventions: Vec<ConventionTest>,
    assets: Vec<AssetLine>,
    disposals: Vec<Disposal>,
    section_179: Section179,
    /// Nonzero Form 4562 amounts by 2025 and 2026 line number.
    form_4562: Vec<FormLine>,
    pub(crate) totals: TotalsView,
    assets_without_tax_facts: BTreeSet<String>,
}

#[derive(Debug, Serialize)]
struct FormLine {
    line: &'static str,
    #[serde(flatten)]
    amount: MoneyField,
}

fn add_form_lines(
    lines: &mut BTreeMap<&'static str, i128>,
    facts: &TaxFacts,
    deduction: &YearDeduction,
    year: i32,
) {
    let (special, regular) = if facts.vehicle.is_some() {
        ("25", "26")
    } else if facts.service_year() < year {
        ("14", "17")
    } else {
        ("14", first_year_line(facts.class))
    };
    *lines.entry(special).or_default() += i128::from(deduction.special_allowance);
    *lines.entry(regular).or_default() += i128::from(deduction.regular);
}

const fn first_year_line(class: TaxClass) -> &'static str {
    match class {
        TaxClass::ThreeYear => "19a",
        TaxClass::FiveYear => "19b",
        TaxClass::SevenYear => "19c",
        TaxClass::TenYear => "19d",
        TaxClass::FifteenYear | TaxClass::QualifiedImprovement => "19e",
        TaxClass::TwentyYear => "19f",
        TaxClass::ResidentialRental => "19i",
        TaxClass::NonresidentialReal => "19j",
        TaxClass::ResidentialRentalAds => "20c",
        TaxClass::NonresidentialRealAds => "20d",
    }
}

/// Mid-quarter test evidence for one placed-in-service year.
#[derive(Debug, Serialize)]
struct ConventionTest {
    placed_in_service_year: i32,
    convention: &'static str,
    #[serde(flatten)]
    basis: MoneyField,
    #[serde(flatten)]
    last_quarter: MoneyField,
}

fn conventions(portfolio: &Portfolio, assets: &[AssetLine], year: i32) -> Vec<ConventionTest> {
    let service_years: BTreeSet<_> = assets
        .iter()
        .map(|asset| asset.placed_in_service.year())
        .collect();
    portfolio
        .tests
        .iter()
        .filter(|(placed, _)| **placed <= year && service_years.contains(placed))
        .map(|(placed, test)| ConventionTest {
            placed_in_service_year: *placed,
            convention: test.convention().label(),
            basis: usd("basis_minor", test.total),
            last_quarter: usd("last_quarter_basis_minor", test.last_quarter),
        })
        .collect()
}

#[derive(Debug, Serialize)]
struct AssetLine {
    asset_id: FixedAssetId,
    name: String,
    class: TaxClass,
    convention: &'static str,
    placed_in_service: NaiveDate,
    disposed_on: Option<NaiveDate>,
    recovery_year: Option<usize>,
    rate_percent: Option<String>,
    business_use_percent: UsePercent,
    special_allowance_choice: SpecialAllowance,
    /// Whether the ledger records tax depreciation for this asset.
    tax_basis_books: bool,
    #[serde(flatten)]
    basis: MoneyField,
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
    #[serde(flatten)]
    ledger_accumulated: MoneyField,
    /// Calculated less ledger depreciation. For tax-basis books this is what
    /// remains to be posted.
    #[serde(flatten)]
    difference: MoneyField,
}

impl AssetLine {
    fn new(
        holding: &Holding,
        facts: &TaxFacts,
        convention: &'static str,
        deductions: &Deductions,
        year: i32,
    ) -> Self {
        let deduction = deductions.in_year(year);
        let part = |select: fn(&YearDeduction) -> i64| deduction.map_or(0, select);
        let accumulated = deductions.accumulated(year);
        let ledger = holding.posted_through(year);
        Self {
            asset_id: holding.asset.id.clone(),
            name: holding.asset.terms.name.to_string(),
            class: facts.class,
            convention,
            placed_in_service: facts.placed_in_service,
            disposed_on: holding.disposed_on().filter(|date| date.year() == year),
            recovery_year: deduction.map(|item| item.recovery_year),
            rate_percent: deduction.map(|item| rate_percent(item.rate)),
            business_use_percent: facts.business_use.in_year(year),
            special_allowance_choice: facts.special_allowance,
            tax_basis_books: holding.asset.terms.is_tax_basis(),
            basis: usd("tax_basis_minor", facts.basis.minor_units()),
            section_179: usd("section_179_minor", part(|item| item.section_179)),
            special_allowance: usd(
                "special_allowance_minor",
                part(|item| item.special_allowance),
            ),
            depreciation: usd("depreciation_minor", part(|item| item.regular)),
            total: usd("total_minor", part(YearDeduction::total)),
            accumulated: usd("accumulated_minor", accumulated),
            ledger_accumulated: usd("ledger_accumulated_minor", ledger),
            difference: usd("ledger_difference_minor", accumulated - ledger),
        }
    }
}

/// Tax gain or loss on an asset sold, scrapped or otherwise retired.
#[derive(Debug, Serialize)]
struct Disposal {
    asset_id: FixedAssetId,
    name: String,
    disposed_on: NaiveDate,
    held_over_one_year: bool,
    #[serde(flatten)]
    proceeds: MoneyField,
    #[serde(flatten)]
    adjusted_basis: MoneyField,
    #[serde(flatten)]
    gain: MoneyField,
    /// Depreciation recapture, which is ordinary income.
    #[serde(flatten)]
    section_1245: MoneyField,
    /// Gain or loss on property held for one year or less.
    #[serde(flatten)]
    short_term: MoneyField,
    #[serde(flatten)]
    section_1231: MoneyField,
    /// Part of the section 1231 gain that is taxed at up to 25%.
    #[serde(flatten)]
    unrecaptured_1250: MoneyField,
    /// Why the character of the gain needs a preparer, when it does.
    needs_review: Option<&'static str>,
}

/// How a gain divides between the parts of Form 4797.
#[derive(Default)]
struct Character {
    section_1245: i64,
    short_term: i64,
    section_1231: i64,
    unrecaptured_1250: i64,
    needs_review: Option<&'static str>,
}

impl Character {
    fn new(facts: &TaxFacts, gain: i64, accumulated: i64, held_over_one_year: bool) -> Self {
        if !facts.business_use.is_constant() {
            return Self::review("business use changed between years");
        }
        if !held_over_one_year {
            return Self {
                short_term: gain,
                ..Self::default()
            };
        }
        if gain <= 0 {
            return Self {
                section_1231: gain,
                ..Self::default()
            };
        }
        match facts.class {
            TaxClass::ThreeYear | TaxClass::FiveYear | TaxClass::SevenYear | TaxClass::TenYear => {
                let recapture = gain.min(accumulated);
                Self {
                    section_1245: recapture,
                    section_1231: gain - recapture,
                    ..Self::default()
                }
            }
            TaxClass::ResidentialRental
            | TaxClass::NonresidentialReal
            | TaxClass::ResidentialRentalAds
            | TaxClass::NonresidentialRealAds
                if facts.section_179_minor == 0 =>
            {
                Self {
                    section_1231: gain,
                    unrecaptured_1250: gain.min(accumulated),
                    ..Self::default()
                }
            }
            _ => Self::review(
                "recapture depends on whether the asset is section 1245 or section 1250 property",
            ),
        }
    }

    fn review(reason: &'static str) -> Self {
        Self {
            needs_review: Some(reason),
            ..Self::default()
        }
    }
}

impl Disposal {
    fn new(
        holding: &Holding,
        facts: &TaxFacts,
        deductions: &Deductions,
        date: NaiveDate,
    ) -> Result<Self, CliError> {
        let share = facts.business_use.in_year(date.year());
        let accumulated = deductions.accumulated(date.year());
        let proceeds = share.of(holding.proceeds());
        let adjusted_basis = share.of(facts.basis.minor_units()) - accumulated;
        let gain = proceeds - adjusted_basis;
        let held_over_one_year = holding
            .asset
            .terms
            .acquired_on
            .min(facts.placed_in_service)
            .checked_add_months(Months::new(12))
            .ok_or_else(|| invalid("acquisition date is outside the supported calendar"))?
            < date;
        let character = Character::new(facts, gain, accumulated, held_over_one_year);
        Ok(Self {
            asset_id: holding.asset.id.clone(),
            name: holding.asset.terms.name.to_string(),
            disposed_on: date,
            held_over_one_year,
            proceeds: usd("proceeds_minor", proceeds),
            adjusted_basis: usd("adjusted_basis_minor", adjusted_basis),
            gain: usd("gain_minor", gain),
            section_1245: usd("section_1245_ordinary_minor", character.section_1245),
            short_term: usd("short_term_ordinary_minor", character.short_term),
            section_1231: usd("section_1231_minor", character.section_1231),
            unrecaptured_1250: usd(
                "unrecaptured_section_1250_minor",
                character.unrecaptured_1250,
            ),
            needs_review: character.needs_review,
        })
    }
}

/// Form 4562 Part I.
#[derive(Debug, Serialize)]
pub(crate) struct Section179 {
    #[serde(flatten)]
    elected: MoneyField,
    /// Business cost of property placed in service that can count toward the
    /// phase-out.
    #[serde(flatten)]
    property_cost: MoneyField,
    /// Dollar limit after the phase-out.
    #[serde(flatten)]
    limit: MoneyField,
    #[serde(flatten)]
    carryover_in: MoneyField,
    income_limit_applied: bool,
    #[serde(flatten)]
    deduction: MoneyField,
    #[serde(flatten)]
    carryover_out: MoneyField,
}

impl Section179 {
    fn new(
        portfolio: &Portfolio,
        year: DepreciationYear,
        elected: i64,
        income: Section179Income,
    ) -> Result<Self, CliError> {
        let limits = limits::section_179(year.0)
            .ok_or_else(|| invalid("no section 179 limits for the tax year"))?;
        if income.carryover_minor < 0 || income.business_income_minor.is_some_and(|value| value < 0)
        {
            return Err(invalid(
                "section 179 carryover and business income cannot be negative; use 0 for a loss",
            ));
        }
        let property_cost: i64 = portfolio
            .holdings
            .iter()
            .filter_map(|holding| holding.facts.as_ref())
            .filter(|facts| {
                facts.service_year() == year.calendar()
                    && (!facts.class.is_real_property() || facts.section_179_minor > 0)
            })
            .map(TaxFacts::business_basis)
            .sum();
        let phase_out = (property_cost - limits.phase_out_threshold).max(0);
        let limit = (limits.maximum - phase_out).max(0);
        if elected > limit {
            return Err(invalid(format!(
                "section 179 elections of {} exceed the {year} limit of {}; lower an election with fixed-asset tax-set",
                usd("elected", elected).decimal(),
                usd("limit", limit).decimal()
            )));
        }
        let available = elected
            .checked_add(income.carryover_minor)
            .ok_or_else(|| invalid("section 179 amounts are too large"))?;
        let deduction = available
            .min(limit)
            .min(income.business_income_minor.unwrap_or(i64::MAX));
        Ok(Self {
            elected: usd("elected_minor", elected),
            property_cost: usd("property_cost_minor", property_cost),
            limit: usd("dollar_limit_minor", limit),
            carryover_in: usd("carryover_in_minor", income.carryover_minor),
            income_limit_applied: income.business_income_minor.is_some(),
            deduction: usd("deduction_minor", deduction),
            carryover_out: usd("carryover_out_minor", available - deduction),
        })
    }
}

#[derive(Default)]
struct Totals {
    section_179: i64,
    special_allowance: i64,
    depreciation: i64,
    cost: i64,
    accumulated: i64,
    ledger_difference: i64,
    section_1245: i64,
    short_term: i64,
    section_1231: i64,
    unrecaptured_1250: i64,
    unclassified: i64,
}

/// Year totals. Balances cover assets still held on December 31.
#[derive(Debug, Serialize)]
pub(crate) struct TotalsView {
    /// Section 179 deduction after limits. Partnerships and S corporations
    /// report it to owners separately from ordinary income.
    #[serde(flatten)]
    pub(crate) section_179: MoneyField,
    #[serde(flatten)]
    pub(crate) special_allowance: MoneyField,
    #[serde(flatten)]
    pub(crate) depreciation: MoneyField,
    /// Special allowance and regular depreciation together.
    #[serde(flatten)]
    pub(crate) excluding_section_179: MoneyField,
    #[serde(flatten)]
    pub(crate) year_end_cost: MoneyField,
    #[serde(flatten)]
    pub(crate) year_end_accumulated: MoneyField,
    #[serde(flatten)]
    pub(crate) ledger_difference: MoneyField,
    /// Ordinary gain from recapture and from property held one year or less.
    #[serde(flatten)]
    pub(crate) ordinary_gain: MoneyField,
    #[serde(flatten)]
    pub(crate) section_1231: MoneyField,
    #[serde(flatten)]
    pub(crate) unrecaptured_1250: MoneyField,
    /// Gain on disposals that need a preparer to classify.
    #[serde(flatten)]
    pub(crate) needs_review: MoneyField,
}

fn cents(field: MoneyField) -> i64 {
    i64::try_from(field.minor_units()).unwrap_or(i64::MAX)
}

impl Totals {
    fn add_asset(&mut self, line: &AssetLine, disposed: bool) {
        self.section_179 += cents(line.section_179);
        self.special_allowance += cents(line.special_allowance);
        self.depreciation += cents(line.depreciation);
        self.ledger_difference += cents(line.difference);
        if !disposed {
            self.cost += cents(line.basis);
            self.accumulated += cents(line.accumulated);
        }
    }

    fn add_disposal(&mut self, disposal: &Disposal) {
        self.section_1245 += cents(disposal.section_1245);
        self.short_term += cents(disposal.short_term);
        self.section_1231 += cents(disposal.section_1231);
        self.unrecaptured_1250 += cents(disposal.unrecaptured_1250);
        if disposal.needs_review.is_some() {
            self.unclassified += cents(disposal.gain);
        }
    }

    fn view(&self, section_179: &Section179) -> TotalsView {
        TotalsView {
            section_179: usd("section_179_minor", cents(section_179.deduction)),
            special_allowance: usd("special_allowance_minor", self.special_allowance),
            depreciation: usd("depreciation_minor", self.depreciation),
            excluding_section_179: usd(
                "excluding_section_179_minor",
                self.special_allowance + self.depreciation,
            ),
            year_end_cost: usd("year_end_cost_minor", self.cost),
            year_end_accumulated: usd("year_end_accumulated_minor", self.accumulated),
            ledger_difference: usd("ledger_difference_minor", self.ledger_difference),
            ordinary_gain: usd("ordinary_gain_minor", self.section_1245 + self.short_term),
            section_1231: usd("section_1231_minor", self.section_1231),
            unrecaptured_1250: usd("unrecaptured_section_1250_minor", self.unrecaptured_1250),
            needs_review: usd("needs_review_gain_minor", self.unclassified),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct WorksheetCsvRow<'a> {
    tax_year: u16,
    asset_id: String,
    name: &'a str,
    class: &'static str,
    convention: &'static str,
    placed_in_service: NaiveDate,
    disposed_on: Option<NaiveDate>,
    tax_basis_minor: i128,
    section_179_minor: i128,
    special_allowance_minor: i128,
    depreciation_minor: i128,
    total_minor: i128,
    accumulated_minor: i128,
    ledger_accumulated_minor: i128,
    ledger_difference_minor: i128,
}

impl Worksheet {
    pub(crate) fn csv_rows(&self) -> impl Iterator<Item = WorksheetCsvRow<'_>> {
        self.assets.iter().map(|asset| WorksheetCsvRow {
            tax_year: self.tax_year.0,
            asset_id: asset.asset_id.to_string(),
            name: &asset.name,
            class: asset.class.label(),
            convention: asset.convention,
            placed_in_service: asset.placed_in_service,
            disposed_on: asset.disposed_on,
            tax_basis_minor: asset.basis.minor_units(),
            section_179_minor: asset.section_179.minor_units(),
            special_allowance_minor: asset.special_allowance.minor_units(),
            depreciation_minor: asset.depreciation.minor_units(),
            total_minor: asset.total.minor_units(),
            accumulated_minor: asset.accumulated.minor_units(),
            ledger_accumulated_minor: asset.ledger_accumulated.minor_units(),
            ledger_difference_minor: asset.difference.minor_units(),
        })
    }
}

impl fmt::Display for Worksheet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "Tax depreciation for {}", self.tax_year)?;
        for asset in &self.assets {
            writeln!(
                f,
                "{}  {}  {}  {}  section 179 {}  special allowance {}  depreciation {}  accumulated {}",
                asset.asset_id,
                asset.name,
                asset.class.label(),
                asset.convention,
                asset.section_179.decimal(),
                asset.special_allowance.decimal(),
                asset.depreciation.decimal(),
                asset.accumulated.decimal()
            )?;
        }
        for disposal in &self.disposals {
            write!(
                f,
                "{}  {}  disposed {}  gain {}",
                disposal.asset_id,
                disposal.name,
                disposal.disposed_on,
                disposal.gain.decimal()
            )?;
            for (label, amount) in [
                ("section 1245", disposal.section_1245),
                ("held one year or less", disposal.short_term),
                ("section 1231", disposal.section_1231),
                ("unrecaptured section 1250", disposal.unrecaptured_1250),
            ] {
                if amount.minor_units() != 0 {
                    write!(f, "  {label} {}", amount.decimal())?;
                }
            }
            writeln!(f)?;
            if let Some(reason) = disposal.needs_review {
                writeln!(f, "  Needs review: {reason}")?;
            }
        }
        for line in &self.form_4562 {
            writeln!(f, "Form 4562 line {}  {}", line.line, line.amount.decimal())?;
        }
        writeln!(
            f,
            "Section 179 deduction {}",
            self.totals.section_179.decimal()
        )?;
        writeln!(
            f,
            "Other tax depreciation {}",
            self.totals.excluding_section_179.decimal()
        )?;
        writeln!(
            f,
            "Accumulated at year end {}  difference from ledger {}",
            self.totals.year_end_accumulated.decimal(),
            self.totals.ledger_difference.decimal()
        )?;
        for id in &self.assets_without_tax_facts {
            writeln!(f, "No tax facts recorded for {id}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn character(facts: serde_json::Value, gain: i64, long: bool) -> Result<Character, CliError> {
        let facts: TaxFacts = serde_json::from_value(facts)
            .map_err(|error| invalid(format!("test facts: {error}")))?;
        facts.check()?;
        Ok(Character::new(&facts, gain, 40_000, long))
    }

    fn facts(class: &str) -> serde_json::Value {
        serde_json::json!({
            "class": class, "acquired_on": "2025-02-01", "placed_in_service": "2025-02-01",
            "basis": 100_000, "business_use": {"percent": "100"},
            "special_allowance": "not-qualified"
        })
    }

    fn parts(character: &Character) -> [i64; 4] {
        [
            character.section_1245,
            character.short_term,
            character.section_1231,
            character.unrecaptured_1250,
        ]
    }

    #[test]
    fn gain_follows_the_kind_of_property_and_the_holding_period() -> Result<(), CliError> {
        for (class, gain, long, expected) in [
            ("5-year", 50_000, true, [40_000, 0, 10_000, 0]),
            ("5-year", 30_000, true, [30_000, 0, 0, 0]),
            ("5-year", -5_000, true, [0, 0, -5_000, 0]),
            ("5-year", 50_000, false, [0, 50_000, 0, 0]),
            ("residential-rental", 50_000, true, [0, 0, 50_000, 40_000]),
            ("nonresidential-real", 30_000, true, [0, 0, 30_000, 30_000]),
        ] {
            let result = character(facts(class), gain, long)?;
            assert_eq!(parts(&result), expected, "{class} {gain}");
            assert!(result.needs_review.is_none());
        }
        for class in ["15-year", "qualified-improvement"] {
            let result = character(facts(class), 50_000, true)?;
            assert_eq!(parts(&result), [0; 4]);
            assert!(result.needs_review.is_some(), "{class}");
        }
        Ok(())
    }
}
