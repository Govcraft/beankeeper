//! Exact proration of cents. Shares always add up to the prorated total.

use super::invalid;
use crate::error::CliError;

/// Largest single amount accepted, so that exact proration cannot overflow.
pub(in crate::db) const MAX_MINOR: i64 = 10_000_000_000_000_000;

/// Cents in a width that holds every intermediate product.
pub(in crate::db) type Cents = i128;

pub(in crate::db) fn overflow() -> CliError {
    invalid("tax amounts exceed the supported range")
}

/// Accept a ledger or input amount that proration can handle exactly.
pub(in crate::db) fn cents(amount: i64) -> Result<Cents, CliError> {
    if amount.unsigned_abs() > MAX_MINOR.unsigned_abs() {
        return Err(overflow());
    }
    Ok(Cents::from(amount))
}

pub(in crate::db) fn minor(amount: Cents) -> Result<i64, CliError> {
    i64::try_from(amount).map_err(|_| overflow())
}

/// `amount * numerator / denominator`, rounded half away from zero. A zero
/// denominator yields zero.
pub(in crate::db) fn ratio(amount: Cents, numerator: Cents, denominator: Cents) -> Cents {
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
pub(in crate::db) fn split(total: Cents, weights: &[i128]) -> Vec<Cents> {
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
}
