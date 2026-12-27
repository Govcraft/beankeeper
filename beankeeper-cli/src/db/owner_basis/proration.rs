//! Exact proration of cents. Shares always add up to the prorated total.

use crate::error::CliError;

use super::terms::{MAX_MINOR, invalid};

/// Cents in a width that holds every intermediate product.
pub(super) type Cents = i128;

/// Combined weights above this could overflow a product with a bounded amount.
const MAX_WEIGHT: i128 = 1_000_000_000_000_000_000;

pub(super) fn overflow() -> CliError {
    invalid("owner basis amounts exceed the supported range")
}

/// Accept a ledger or input amount that proration can handle exactly.
pub(super) fn cents(amount: i64) -> Result<Cents, CliError> {
    if amount.unsigned_abs() > MAX_MINOR.unsigned_abs() {
        return Err(overflow());
    }
    Ok(Cents::from(amount))
}

pub(super) fn minor(amount: Cents) -> Result<i64, CliError> {
    i64::try_from(amount).map_err(|_| overflow())
}

/// `amount * numerator / denominator`, rounded half away from zero. A zero
/// denominator yields zero.
pub(super) fn ratio(amount: Cents, numerator: Cents, denominator: Cents) -> Cents {
    if denominator == 0 {
        return 0;
    }
    let product = amount * numerator;
    let (quotient, remainder) = (product / denominator, product % denominator);
    if remainder.abs() * 2 >= denominator.abs() {
        quotient + product.signum() * denominator.signum()
    } else {
        quotient
    }
}

/// Split `total` in proportion to nonnegative weights. Leftover cents go to the
/// largest remainders, earliest first, so the parts always sum to `total`.
/// Without any weight every part is zero.
pub(super) fn split(total: Cents, weights: &[i128]) -> Vec<Cents> {
    let sum: i128 = weights.iter().sum();
    if sum == 0 {
        return vec![0; weights.len()];
    }
    let magnitude = total.abs();
    let mut parts: Vec<Cents> = weights
        .iter()
        .map(|weight| magnitude * weight / sum)
        .collect();
    let mut order: Vec<usize> = (0..weights.len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(magnitude * weights[index] % sum));
    let leftover = magnitude - parts.iter().sum::<Cents>();
    for (index, _) in order.into_iter().zip(0..leftover) {
        parts[index] += 1;
    }
    for part in &mut parts {
        *part *= total.signum();
    }
    parts
}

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

    #[test]
    fn parts_add_up_and_favor_the_largest_remainder() {
        assert_eq!(split(100, &[1, 1, 1]), [34, 33, 33]);
        assert_eq!(split(-5, &[1, 1]), [-3, -2]);
        assert_eq!(split(1, &[1, 2]), [0, 1]);
        assert_eq!(split(77, &[0, 0]), [0, 0]);
        // Regulations section 1.1367-2(e) example 2: 1,300 over 1,000 and 4,800.
        assert_eq!(split(130_000, &[1_000, 4_800]), [22_414, 107_586]);
    }

    #[test]
    fn ratios_round_half_away_from_zero() {
        assert_eq!(ratio(5, 1, 2), 3);
        assert_eq!(ratio(-5, 1, 2), -3);
        assert_eq!(ratio(4, 1, 3), 1);
        assert_eq!(ratio(4, 1, 0), 0);
    }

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
