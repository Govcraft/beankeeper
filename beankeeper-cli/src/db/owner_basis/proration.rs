//! Ownership weights by day.

use crate::{db::tax_facts::invalid, error::CliError};

/// Combined weights above this could overflow a product with a bounded amount.
const MAX_WEIGHT: i128 = 1_000_000_000_000_000_000;

/// A run of days with constant ownership.
pub(super) struct Stretch {
    pub(super) days: u32,
    /// Units held by each owner, in setup order.
    pub(super) units: Vec<u64>,
}

/// Weights that assign an equal part of the year to each day and divide it
/// among the units outstanding that day.
pub(super) fn daily_weights(stretches: &[Stretch], owners: usize) -> Result<Vec<i128>, CliError> {
    let totals = stretches
        .iter()
        .map(|stretch| stretch.units.iter().map(|units| i128::from(*units)).sum())
        .collect::<Vec<i128>>();
    if totals.contains(&0) {
        return Err(invalid(
            "every day of the tax year needs at least one owner with units",
        ));
    }
    let too_fine =
        || invalid("ownership units change in ratios too fine to prorate; reduce the units");
    let mut common = 1_i128;
    for total in &totals {
        common = (common / gcd(common, *total))
            .checked_mul(*total)
            .ok_or_else(too_fine)?;
    }
    let mut weights = vec![0_i128; owners];
    for (stretch, total) in stretches.iter().zip(&totals) {
        for (weight, units) in weights.iter_mut().zip(&stretch.units) {
            let part = i128::from(*units)
                .checked_mul(i128::from(stretch.days))
                .and_then(|days| days.checked_mul(common / total))
                .ok_or_else(too_fine)?;
            *weight = weight.checked_add(part).ok_or_else(too_fine)?;
        }
    }
    let shared = weights
        .iter()
        .fold(0, |shared, weight| gcd(shared, *weight));
    let weights: Vec<i128> = weights
        .iter()
        .map(|weight| weight / shared.max(1))
        .collect();
    if weights.iter().sum::<i128>() > MAX_WEIGHT {
        return Err(too_fine());
    }
    Ok(weights)
}

fn gcd(mut left: i128, mut right: i128) -> i128 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tax_facts::cents::split;

    #[test]
    fn units_are_weighted_by_the_days_they_were_held() -> Result<(), CliError> {
        // Section 1377(a)(1): the first owner has one of ten units for 183 days
        // and three for the other 182, so 729 of 3,650 unit days.
        let stretches = [
            Stretch {
                days: 183,
                units: vec![1, 9],
            },
            Stretch {
                days: 182,
                units: vec![3, 7],
            },
        ];
        let weights = daily_weights(&stretches, 2)?;
        assert_eq!(split(36_500, &weights), [7_290, 29_210]);
        Ok(())
    }

    #[test]
    fn issued_shares_dilute_only_later_days() -> Result<(), CliError> {
        let stretches = [
            Stretch {
                days: 73,
                units: vec![100, 0],
            },
            Stretch {
                days: 292,
                units: vec![100, 300],
            },
        ];
        // 20% of the year alone, then 80% of the year at one quarter.
        assert_eq!(split(1_000, &daily_weights(&stretches, 2)?), [400, 600]);
        Ok(())
    }

    #[test]
    fn a_day_without_owners_is_refused() {
        let stretch = Stretch {
            days: 365,
            units: vec![0],
        };
        assert!(daily_weights(&[stretch], 1).is_err());
    }
}
