//! Validated tax facts and elections for one asset.

use std::{cmp::Ordering, collections::BTreeMap, fmt, str::FromStr};

use chrono::{Datelike, NaiveDate};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{
    invalid,
    limits::{self, PRIOR_RULES_END},
    tables::Convention,
};
use crate::{db::amounts::PositiveMinorUnits, error::CliError};

/// MACRS property class. The rental and real property classes use the
/// mid-month convention, and the `-ads` classes use the alternative
/// depreciation system.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    JsonSchema,
    clap::ValueEnum,
)]
pub(crate) enum TaxClass {
    #[serde(rename = "3-year")]
    #[value(name = "3-year")]
    ThreeYear,
    #[serde(rename = "5-year")]
    #[value(name = "5-year")]
    FiveYear,
    #[serde(rename = "7-year")]
    #[value(name = "7-year")]
    SevenYear,
    #[serde(rename = "10-year")]
    #[value(name = "10-year")]
    TenYear,
    #[serde(rename = "15-year")]
    #[value(name = "15-year")]
    FifteenYear,
    #[serde(rename = "20-year")]
    #[value(name = "20-year")]
    TwentyYear,
    #[serde(rename = "qualified-improvement")]
    QualifiedImprovement,
    #[serde(rename = "residential-rental")]
    ResidentialRental,
    #[serde(rename = "nonresidential-real")]
    NonresidentialReal,
    #[serde(rename = "residential-rental-ads")]
    ResidentialRentalAds,
    #[serde(rename = "nonresidential-real-ads")]
    NonresidentialRealAds,
}

impl TaxClass {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::ThreeYear => "3-year",
            Self::FiveYear => "5-year",
            Self::SevenYear => "7-year",
            Self::TenYear => "10-year",
            Self::FifteenYear => "15-year",
            Self::TwentyYear => "20-year",
            Self::QualifiedImprovement => "qualified-improvement",
            Self::ResidentialRental => "residential-rental",
            Self::NonresidentialReal => "nonresidential-real",
            Self::ResidentialRentalAds => "residential-rental-ads",
            Self::NonresidentialRealAds => "nonresidential-real-ads",
        }
    }

    pub(super) const fn recovery_months(self) -> u32 {
        match self {
            Self::ThreeYear => 36,
            Self::FiveYear => 60,
            Self::SevenYear => 84,
            Self::TenYear => 120,
            Self::FifteenYear | Self::QualifiedImprovement => 180,
            Self::TwentyYear => 240,
            Self::ResidentialRental => 330,
            Self::NonresidentialReal => 468,
            Self::ResidentialRentalAds => 360,
            Self::NonresidentialRealAds => 480,
        }
    }

    /// Whether the mid-month convention applies.
    pub(super) const fn is_real_property(self) -> bool {
        matches!(
            self,
            Self::ResidentialRental
                | Self::NonresidentialReal
                | Self::ResidentialRentalAds
                | Self::NonresidentialRealAds
        )
    }

    const fn allows_section_179(self) -> bool {
        !matches!(
            self,
            Self::ResidentialRental | Self::ResidentialRentalAds | Self::NonresidentialRealAds
        )
    }

    /// Earliest placed-in-service date the class's table covers.
    const fn first_day(self) -> Option<NaiveDate> {
        match self {
            Self::NonresidentialReal => NaiveDate::from_ymd_opt(1993, 5, 13),
            Self::QualifiedImprovement | Self::ResidentialRentalAds => {
                NaiveDate::from_ymd_opt(2018, 1, 1)
            }
            _ => NaiveDate::from_ymd_opt(1987, 1, 1),
        }
    }
}

/// How the special depreciation allowance ("bonus") applies to an asset.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
pub(crate) enum SpecialAllowance {
    /// Take the statutory percentage for the acquisition and service dates.
    #[serde(rename = "allowed")]
    Allowed,
    /// The owner elected out for this property class and tax year.
    #[serde(rename = "elect-out")]
    ElectOut,
    /// The owner elected 40% instead of 100% for tax year 2025.
    #[serde(rename = "elect-40")]
    #[value(name = "elect-40")]
    Elect40,
    /// The asset is not qualified property.
    #[serde(rename = "not-qualified")]
    NotQualified,
}

/// Vehicles with their own deduction limits.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
pub(crate) enum Vehicle {
    /// Rated at 6,000 pounds or less, so the yearly automobile limits apply.
    #[serde(rename = "passenger-auto")]
    PassengerAuto,
    /// Sport utility vehicle over 6,000 and up to 14,000 pounds, with a
    /// lower section 179 limit.
    #[serde(rename = "heavy-suv")]
    HeavySuv,
}

/// Convention already used on a return filed before the asset was added.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
pub(crate) enum FiledConvention {
    #[serde(rename = "half-year")]
    HalfYear,
    #[serde(rename = "mid-quarter")]
    MidQuarter,
}

impl From<FiledConvention> for Convention {
    fn from(filed: FiledConvention) -> Self {
        match filed {
            FiledConvention::HalfYear => Self::HalfYear,
            FiledConvention::MidQuarter => Self::MidQuarter,
        }
    }
}

/// Business and investment use from 0 to 100 percent, to two decimals, or as
/// rented days over days used, such as 120/134.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct UsePercent {
    part: u16,
    /// Days used, or [`Self::HUNDREDTHS`] for a percentage.
    whole: u16,
}

impl UsePercent {
    /// Hundredths of a percent in 100 percent.
    const HUNDREDTHS: u16 = 10_000;
    pub(super) const WHOLE: Self = Self::percent(Self::HUNDREDTHS);
    const HALF: Self = Self::percent(5_000);

    const fn percent(part: u16) -> Self {
        Self {
            part,
            whole: Self::HUNDREDTHS,
        }
    }

    /// The share of days a dwelling was rented among the days it was used.
    pub(in crate::db) const fn of_days(rented: u16, used: u16) -> Self {
        Self {
            part: rented,
            whole: used,
        }
    }

    /// The business share of an amount, rounded to the nearest cent.
    pub(super) fn of(self, amount: i64) -> i64 {
        super::schedule::scaled(amount, i128::from(self.part), i128::from(self.whole))
    }
}

/// Equal shares can be written differently, such as 50 and 60/120.
impl Ord for UsePercent {
    fn cmp(&self, other: &Self) -> Ordering {
        let cross = |left: u16, right: u16| u32::from(left) * u32::from(right);
        cross(self.part, other.whole).cmp(&cross(other.part, self.whole))
    }
}

impl PartialOrd for UsePercent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for UsePercent {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for UsePercent {}

impl Default for UsePercent {
    fn default() -> Self {
        Self::WHOLE
    }
}

impl fmt::Display for UsePercent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.whole != Self::HUNDREDTHS {
            return write!(f, "{}/{}", self.part, self.whole);
        }
        let (whole, part) = (self.part / 100, self.part % 100);
        if part == 0 {
            write!(f, "{whole}")
        } else {
            write!(f, "{whole}.{part:02}")
        }
    }
}

impl FromStr for UsePercent {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let error = || {
            invalid(
                "business use must be a percentage from 0 to 100, such as 62.5, or rented days \
                 over days used, such as 120/134",
            )
        };
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        if let Some((rented, used)) = raw.split_once('/') {
            if !digits(rented) || !digits(used) {
                return Err(error());
            }
            let rented = rented.parse::<u16>().map_err(|_| error())?;
            let used = used.parse::<u16>().map_err(|_| error())?;
            return if (1..=366).contains(&used) && rented <= used {
                Ok(Self::of_days(rented, used))
            } else {
                Err(error())
            };
        }
        let (whole, part) = raw.split_once('.').unwrap_or((raw, "0"));
        if !digits(whole) || !digits(part) || part.len() > 2 {
            return Err(error());
        }
        let whole = whole.parse::<u16>().map_err(|_| error())?;
        let part = format!("{part:0<2}").parse::<u16>().map_err(|_| error())?;
        whole
            .checked_mul(100)
            .and_then(|value| value.checked_add(part))
            .filter(|value| *value <= Self::HUNDREDTHS)
            .map(Self::percent)
            .ok_or_else(error)
    }
}

impl TryFrom<String> for UsePercent {
    type Error = CliError;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<UsePercent> for String {
    fn from(value: UsePercent) -> Self {
        value.to_string()
    }
}

/// Business use that replaces the asset's usual percentage in one tax year.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct YearUse {
    pub(crate) year: u16,
    pub(crate) percent: UsePercent,
}

impl FromStr for YearUse {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (year, percent) = raw
            .split_once('=')
            .ok_or_else(|| invalid("yearly business use must look like 2026=60"))?;
        Ok(Self {
            year: year
                .parse()
                .map_err(|_| invalid("yearly business use must start with a tax year"))?,
            percent: percent.parse()?,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct BusinessUse {
    pub(crate) percent: UsePercent,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) by_year: BTreeMap<u16, UsePercent>,
}

impl BusinessUse {
    pub(super) fn in_year(&self, year: i32) -> UsePercent {
        u16::try_from(year)
            .ok()
            .and_then(|year| self.by_year.get(&year))
            .copied()
            .unwrap_or(self.percent)
    }

    pub(super) fn is_constant(&self) -> bool {
        self.by_year.values().all(|value| *value == self.percent)
    }

    fn always_over_half(&self) -> bool {
        self.percent > UsePercent::HALF
            && self.by_year.values().all(|value| *value > UsePercent::HALF)
    }
}

/// Depreciation claimed on returns before this ledger took over the asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PriorDepreciation {
    pub(crate) through_year: u16,
    pub(crate) depreciation_minor: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) convention: Option<FiledConvention>,
}

/// The tax facts and elections for one registered asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TaxFacts {
    pub(crate) class: TaxClass,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) straight_line: bool,
    /// Acquisition or binding contract date, which sets the allowance.
    pub(crate) acquired_on: NaiveDate,
    pub(crate) placed_in_service: NaiveDate,
    /// Depreciable cost or other basis, without land.
    pub(crate) basis: PositiveMinorUnits,
    pub(crate) business_use: BusinessUse,
    #[serde(default)]
    pub(crate) section_179_minor: i64,
    pub(crate) special_allowance: SpecialAllowance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) vehicle: Option<Vehicle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) prior: Option<PriorDepreciation>,
}

impl TaxFacts {
    pub(super) fn service_year(&self) -> i32 {
        self.placed_in_service.year()
    }

    pub(super) const fn is_passenger_auto(&self) -> bool {
        matches!(self.vehicle, Some(Vehicle::PassengerAuto))
    }

    /// First-year business share of the basis.
    pub(super) fn business_basis(&self) -> i64 {
        self.business_use
            .in_year(self.service_year())
            .of(self.basis.minor_units())
    }

    pub(super) fn allowance_percent(&self) -> Result<u32, CliError> {
        limits::allowance_percent(
            self.special_allowance,
            self.acquired_on,
            self.service_year(),
        )
    }

    /// Check every fact that does not depend on other assets.
    pub(super) fn check(&self) -> Result<(), CliError> {
        self.check_dates()?;
        self.check_elections()?;
        self.check_vehicle()?;
        self.check_prior()
    }

    fn check_dates(&self) -> Result<(), CliError> {
        if self.acquired_on > self.placed_in_service {
            return Err(invalid(
                "the tax acquisition date cannot follow the placed-in-service date",
            ));
        }
        if self
            .class
            .first_day()
            .is_none_or(|first| self.placed_in_service < first)
        {
            return Err(invalid(format!(
                "the {} table does not cover property placed in service on {}",
                self.class.label(),
                self.placed_in_service
            )));
        }
        Ok(())
    }

    fn check_elections(&self) -> Result<(), CliError> {
        if self.straight_line
            && (self.class.is_real_property() || self.class == TaxClass::QualifiedImprovement)
        {
            return Err(invalid(format!(
                "{} property is always straight line, so omit the election",
                self.class.label()
            )));
        }
        let percent = self.allowance_percent()?;
        if self.class.is_real_property() && self.special_allowance != SpecialAllowance::NotQualified
        {
            return Err(invalid(format!(
                "{} property does not qualify for the special allowance; use not-qualified",
                self.class.label()
            )));
        }
        if self.section_179_minor < 0 || self.section_179_minor > self.business_basis() {
            return Err(invalid(
                "section 179 must be between zero and the first-year business basis",
            ));
        }
        if self.section_179_minor > 0 {
            if !self.class.allows_section_179() {
                return Err(invalid(format!(
                    "{} property does not qualify for section 179",
                    self.class.label()
                )));
            }
            if !self.business_use.always_over_half() {
                return Err(invalid(
                    "section 179 requires more than 50% business use in every year; recapture is not calculated",
                ));
            }
        }
        if !self.business_use.is_constant()
            && (self.section_179_minor > 0 || (percent > 0 && !self.is_passenger_auto()))
        {
            return Err(invalid(
                "changing business use is not calculated for an asset with section 179 or a special allowance",
            ));
        }
        if self.business_basis() == 0 {
            return Err(invalid(
                "the asset needs some business use in the year it was placed in service",
            ));
        }
        Ok(())
    }

    fn check_vehicle(&self) -> Result<(), CliError> {
        let Some(vehicle) = self.vehicle else {
            return Ok(());
        };
        if self.class != TaxClass::FiveYear {
            return Err(invalid("vehicles with yearly limits are 5-year property"));
        }
        if !self.business_use.always_over_half() {
            return Err(invalid(
                "a vehicle used 50% or less for business needs the alternative system and possible recapture, which are not calculated",
            ));
        }
        match vehicle {
            Vehicle::HeavySuv => {
                if u16::try_from(self.service_year())
                    .ok()
                    .and_then(limits::section_179)
                    .is_some_and(|limit| self.section_179_minor > limit.sport_utility_vehicle)
                {
                    return Err(invalid(
                        "section 179 exceeds the sport utility vehicle limit for the year",
                    ));
                }
            }
            Vehicle::PassengerAuto => {
                let limit = limits::automobile(self.service_year())
                    .filter(|_| self.acquired_on > PRIOR_RULES_END)
                    .ok_or_else(|| {
                        invalid(
                            "automobile limits cover vehicles acquired after September 27, 2017 and placed in service from 2018 through 2026",
                        )
                    })?
                    .first_year(self.allowance_percent()? > 0);
                if self.section_179_minor > limit {
                    return Err(invalid(
                        "section 179 exceeds the first-year automobile limit",
                    ));
                }
                if self.section_179_minor > 0 && self.business_use != BusinessUse::default() {
                    return Err(invalid(
                        "section 179 on a passenger automobile is calculated only at 100% business use",
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_prior(&self) -> Result<(), CliError> {
        let Some(prior) = &self.prior else {
            return Ok(());
        };
        if i32::from(prior.through_year) < self.service_year() {
            return Err(invalid(
                "prior depreciation cannot end before the placed-in-service year",
            ));
        }
        if prior.depreciation_minor < 0 || prior.depreciation_minor > self.basis.minor_units() {
            return Err(invalid(
                "prior depreciation must be between zero and the tax basis",
            ));
        }
        if self.class.is_real_property() == prior.convention.is_some() {
            return Err(invalid(if self.class.is_real_property() {
                "real property always uses the mid-month convention, so omit the prior convention"
            } else {
                "prior depreciation needs the convention from the filed return: half-year or mid-quarter"
            }));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn business_use_reads_and_writes_exact_percentages() -> Result<(), CliError> {
        for (raw, shown, share) in [
            ("100", "100", 1_001),
            ("62.5", "62.50", 626),
            ("33.33", "33.33", 334),
            ("0", "0", 0),
            ("120/134", "120/134", 896),
            ("67/134", "67/134", 501),
        ] {
            let percent = raw.parse::<UsePercent>()?;
            assert_eq!(percent.to_string(), shown);
            assert_eq!(percent.of(1_001), share);
        }
        for raw in [
            "", "-1", "100.01", "1.234", "1.", ".5", "ten", "5/4", "0/0", "1/367", "1/", "/9",
        ] {
            assert!(raw.parse::<UsePercent>().is_err(), "{raw}");
        }
        assert_eq!("50".parse::<UsePercent>()?, "67/134".parse()?);
        Ok(())
    }
}
