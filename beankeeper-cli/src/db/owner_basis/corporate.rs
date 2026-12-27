//! Schedule M-2 accounts and the source of an S corporation's distributions.

use chrono::NaiveDate;

use crate::db::tax_facts::cents::{Cents, split};

/// One distribution to one shareholder, by position in the setup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Distribution {
    pub(super) owner: usize,
    pub(super) date: NaiveDate,
    pub(super) amount: Cents,
}

/// Corporate balances carried between years.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct CorporateState {
    /// Accumulated adjustments account, which losses can make negative.
    pub(super) adjustments: Cents,
    pub(super) other_adjustments: Cents,
    pub(super) earnings_and_profits: Cents,
}

/// Income and deductions of the year, each as a positive amount.
#[derive(Debug, Clone, Default)]
pub(super) struct CorporateYear {
    pub(super) opening: CorporateState,
    /// Ordinary income (line 2) and other additions (line 3).
    pub(super) ordinary_income: Cents,
    pub(super) other_additions: Cents,
    /// Ordinary loss (line 4) and other reductions (line 5).
    pub(super) ordinary_loss: Cents,
    pub(super) other_reductions: Cents,
    pub(super) tax_exempt_income: Cents,
    pub(super) tax_exempt_expenses: Cents,
    pub(super) distributions: Vec<Distribution>,
    /// Section 1368(e)(3) election for the year.
    pub(super) earnings_first: bool,
}

/// Where the year's distributions came from, with each column's closing figure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CorporateResult {
    /// Columns (a) and (d) before distributions, line 6.
    pub(super) adjustments_before: Cents,
    pub(super) other_adjustments_before: Cents,
    pub(super) from_adjustments: Cents,
    pub(super) from_other_adjustments: Cents,
    /// Dividends out of accumulated earnings and profits.
    pub(super) dividends: Cents,
    /// Distributions beyond every Schedule M-2 account.
    pub(super) beyond_accounts: Cents,
    /// Dividend part of each distribution, in the order given.
    pub(super) dividend_parts: Vec<Cents>,
    pub(super) closing: CorporateState,
}

pub(super) fn compute(year: &CorporateYear) -> CorporateResult {
    let CorporateState {
        adjustments,
        other_adjustments,
        earnings_and_profits,
    } = year.opening;
    let net =
        year.ordinary_income + year.other_additions - year.ordinary_loss - year.other_reductions;
    let adjustments_before = adjustments + net;
    let other_adjustments_before =
        other_adjustments + year.tax_exempt_income - year.tax_exempt_expenses;
    // Section 1368(e)(1)(C): a net negative adjustment is ignored when
    // measuring the account available for distributions.
    let available = (adjustments + net.max(0)).max(0);

    let mut left: Vec<Cents> = year.distributions.iter().map(|row| row.amount).collect();
    let mut dividend_parts = vec![0; left.len()];
    let from_adjustments = if year.earnings_first {
        pay_dividends(year, earnings_and_profits, &mut left, &mut dividend_parts);
        take(available, &mut left)
    } else {
        let taken = take(available, &mut left);
        pay_dividends(year, earnings_and_profits, &mut left, &mut dividend_parts);
        taken
    };
    let from_other_adjustments = take(other_adjustments_before.max(0), &mut left);
    let dividends = dividend_parts.iter().sum();
    CorporateResult {
        adjustments_before,
        other_adjustments_before,
        from_adjustments,
        from_other_adjustments,
        dividends,
        beyond_accounts: left.iter().sum(),
        dividend_parts,
        closing: CorporateState {
            adjustments: adjustments_before - from_adjustments,
            other_adjustments: other_adjustments_before - from_other_adjustments,
            earnings_and_profits: earnings_and_profits - dividends,
        },
    }
}

/// Draw on an account in proportion to what is left of each distribution.
fn take(account: Cents, left: &mut [Cents]) -> Cents {
    let taken = account.min(left.iter().sum());
    let shares = split(taken, left);
    for (amount, share) in left.iter_mut().zip(shares) {
        *amount -= share;
    }
    taken
}

/// Earnings and profits go to distributions in date order, and pro rata among
/// distributions on the same day.
fn pay_dividends(
    year: &CorporateYear,
    earnings_and_profits: Cents,
    left: &mut [Cents],
    dividends: &mut [Cents],
) {
    let mut account = earnings_and_profits;
    let mut dates: Vec<NaiveDate> = year.distributions.iter().map(|row| row.date).collect();
    dates.sort_unstable();
    dates.dedup();
    for date in dates {
        let same_day: Vec<Cents> = year
            .distributions
            .iter()
            .zip(left.iter())
            .map(|(row, amount)| if row.date == date { *amount } else { 0 })
            .collect();
        let paid = account.min(same_day.iter().sum());
        for (index, share) in split(paid, &same_day).into_iter().enumerate() {
            left[index] -= share;
            dividends[index] += share;
        }
        account -= paid;
    }
}
