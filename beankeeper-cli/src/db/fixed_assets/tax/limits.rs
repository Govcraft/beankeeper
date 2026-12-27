//! Dollar limits and special allowance percentages by calendar year.
//!
//! Sources: Publication 946 (2025) for section 179 in 2025 and 2026 and for
//! passenger automobiles through 2025, Rev. Proc. 2026-15 for automobiles
//! placed in service in 2026, and Notice 2026-11 for property acquired after
//! January 19, 2025.

use chrono::NaiveDate;

use super::facts::SpecialAllowance;
use crate::error::CliError;

/// Calendar tax years with published section 179 limits in this build.
pub(super) const SUPPORTED_YEARS: std::ops::RangeInclusive<u16> = 2025..=2026;

/// Section 179 limits for one tax year, in cents.
#[derive(Debug, Clone, Copy)]
pub(super) struct Section179Limits {
    pub(super) maximum: i64,
    pub(super) phase_out_threshold: i64,
    pub(super) sport_utility_vehicle: i64,
}

pub(super) const fn section_179(year: u16) -> Option<Section179Limits> {
    match year {
        2025 => Some(Section179Limits {
            maximum: 250_000_000,
            phase_out_threshold: 400_000_000,
            sport_utility_vehicle: 3_130_000,
        }),
        2026 => Some(Section179Limits {
            maximum: 256_000_000,
            phase_out_threshold: 409_000_000,
            sport_utility_vehicle: 3_200_000,
        }),
        _ => None,
    }
}

/// Section 280F limits by recovery year for one placed-in-service year.
#[derive(Debug, Clone, Copy)]
pub(super) struct AutomobileLimits {
    first_with_allowance: i64,
    first: i64,
    second: i64,
    third: i64,
    later: i64,
}

impl AutomobileLimits {
    const fn dollars(limits: [i64; 5]) -> Self {
        let [first_with_allowance, first, second, third, later] = limits;
        Self {
            first_with_allowance: first_with_allowance * 100,
            first: first * 100,
            second: second * 100,
            third: third * 100,
            later: later * 100,
        }
    }

    pub(super) const fn first_year(self, special_allowance: bool) -> i64 {
        if special_allowance {
            self.first_with_allowance
        } else {
            self.first
        }
    }

    /// Limit for a recovery year counted from one.
    pub(super) const fn for_year(self, year: usize, special_allowance: bool) -> i64 {
        match year {
            0 | 1 => self.first_year(special_allowance),
            2 => self.second,
            3 => self.third,
            _ => self.later,
        }
    }
}

/// Limits for automobiles acquired after September 27, 2017.
pub(super) const fn automobile(placed_in_service: i32) -> Option<AutomobileLimits> {
    Some(AutomobileLimits::dollars(match placed_in_service {
        2018 => [18_000, 10_000, 16_000, 9_600, 5_760],
        2019 | 2020 => [18_100, 10_100, 16_100, 9_700, 5_760],
        2021 => [18_200, 10_200, 16_400, 9_800, 5_860],
        2022 => [19_200, 11_200, 18_000, 10_800, 6_460],
        2023 => [20_200, 12_200, 19_500, 11_700, 6_960],
        2024 => [20_400, 12_400, 19_800, 11_900, 7_160],
        2025 => [20_200, 12_200, 19_600, 11_800, 7_060],
        2026 => [20_300, 12_300, 19_800, 11_900, 7_160],
        _ => return None,
    }))
}

const fn day(year: i32, month: u32, day: u32) -> NaiveDate {
    match NaiveDate::from_ymd_opt(year, month, day) {
        Some(date) => date,
        None => NaiveDate::MIN,
    }
}

/// Property acquired on or before this date uses the phased-down percentages.
pub(super) const PHASE_DOWN_ENDS: NaiveDate = day(2025, 1, 19);
/// Property acquired on or before this date uses rules this build omits.
pub(super) const PRIOR_RULES_END: NaiveDate = day(2017, 9, 27);

/// Whole-number percentage of the special depreciation allowance.
pub(super) fn allowance_percent(
    choice: SpecialAllowance,
    acquired_on: NaiveDate,
    placed_in_service: i32,
) -> Result<u32, CliError> {
    match choice {
        SpecialAllowance::NotQualified | SpecialAllowance::ElectOut => Ok(0),
        SpecialAllowance::Elect40 => {
            if acquired_on > PHASE_DOWN_ENDS && placed_in_service == 2025 {
                Ok(40)
            } else {
                Err(super::invalid(
                    "the 40% election covers only property acquired after January 19, 2025 and placed in service in 2025",
                ))
            }
        }
        SpecialAllowance::Allowed if acquired_on > PHASE_DOWN_ENDS => Ok(100),
        SpecialAllowance::Allowed if acquired_on > PRIOR_RULES_END => Ok(match placed_in_service {
            ..=2022 => 100,
            2023 => 80,
            2024 => 60,
            2025 => 40,
            2026 => 20,
            _ => 0,
        }),
        SpecialAllowance::Allowed => Err(super::invalid(
            "special allowance percentages are not built in for property acquired before September 28, 2017",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowance_follows_the_acquisition_and_service_dates() -> Result<(), CliError> {
        use SpecialAllowance::{Allowed, Elect40, ElectOut, NotQualified};
        for (choice, acquired, placed, percent) in [
            (Allowed, day(2025, 1, 20), 2025, 100),
            (Allowed, day(2026, 5, 1), 2026, 100),
            (Allowed, day(2025, 1, 19), 2025, 40),
            (Allowed, day(2024, 12, 1), 2026, 20),
            (Allowed, day(2024, 3, 1), 2024, 60),
            (Allowed, day(2022, 3, 1), 2022, 100),
            (Elect40, day(2025, 2, 1), 2025, 40),
            (ElectOut, day(2025, 2, 1), 2025, 0),
            (NotQualified, day(2025, 2, 1), 2025, 0),
        ] {
            assert_eq!(allowance_percent(choice, acquired, placed)?, percent);
        }
        assert!(allowance_percent(Elect40, day(2026, 2, 1), 2026).is_err());
        assert!(allowance_percent(Elect40, day(2025, 1, 19), 2025).is_err());
        assert!(allowance_percent(Allowed, day(2017, 9, 27), 2018).is_err());
        Ok(())
    }
}
