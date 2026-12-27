//! Form 7203: one shareholder's stock and debt basis for one tax year.
//!
//! Line numbers follow Form 7203 (Rev. December 2022), the revision in use for
//! tax years 2025 and 2026.

use std::collections::BTreeMap;

use super::terms::{BasisItem, LoanKind};
use crate::db::tax_facts::{
    FactKey,
    cents::{Cents, ratio, split},
};

/// Undocumented advances above this year-end balance are treated as a written
/// note from the next year, under Regulations section 1.1367-2(a)(2)(ii).
pub(super) const OPEN_ACCOUNT_LIMIT: Cents = 2_500_000;

pub(super) type Losses = BTreeMap<BasisItem, Cents>;

/// Debt terms and amounts carried from the prior year.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LoanState {
    pub(super) id: FactKey,
    pub(super) kind: LoanKind,
    /// Open account debt that ended an earlier year above the limit.
    pub(super) converted: bool,
    pub(super) balance: Cents,
    pub(super) basis: Cents,
}

/// One loan with this year's principal movements.
#[derive(Debug, Clone)]
pub(super) struct LoanYear {
    pub(super) state: LoanState,
    pub(super) advances: Cents,
    pub(super) repayments: Cents,
}

/// The shareholder's share of the year, with losses as positive amounts.
#[derive(Debug, Clone, Default)]
pub(super) struct ShareholderYear {
    pub(super) opening_stock: Cents,
    pub(super) contributions: Cents,
    pub(super) income: BTreeMap<BasisItem, Cents>,
    pub(super) other_increase: Cents,
    /// Distributions other than dividends.
    pub(super) distributions: Cents,
    pub(super) nondeductible: Cents,
    pub(super) carried_nondeductible: Cents,
    pub(super) losses: Losses,
    pub(super) carried_losses: Losses,
    pub(super) other_decrease: Cents,
    /// Regulations section 1.1367-1(g) election in effect.
    pub(super) losses_first: bool,
    pub(super) loans: Vec<LoanYear>,
}

/// Form 7203 Part II for one loan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LoanResult {
    pub(super) id: FactKey,
    pub(super) kind: LoanKind,
    pub(super) treated_as_note: bool,
    pub(super) opening_balance: Cents,
    pub(super) advances: Cents,
    pub(super) repayments: Cents,
    pub(super) opening_basis: Cents,
    pub(super) restored: Cents,
    pub(super) nontaxable_repayment: Cents,
    pub(super) nondeductible: Cents,
    pub(super) losses: Cents,
}

impl LoanResult {
    pub(super) const fn closing_balance(&self) -> Cents {
        self.opening_balance + self.advances - self.repayments
    }

    pub(super) const fn basis_before_repayment(&self) -> Cents {
        self.opening_basis + self.advances + self.restored
    }

    pub(super) const fn basis_after_repayment(&self) -> Cents {
        self.basis_before_repayment() - self.nontaxable_repayment
    }

    pub(super) const fn closing_basis(&self) -> Cents {
        self.basis_after_repayment() - self.nondeductible - self.losses
    }

    pub(super) const fn gain(&self) -> Cents {
        self.repayments - self.nontaxable_repayment
    }

    /// Unwritten advances that must be followed as a note from now on.
    pub(super) fn is_converted(&self) -> bool {
        self.kind == LoanKind::OpenAccount && self.treated_as_note
    }

    pub(super) fn next(&self) -> LoanState {
        LoanState {
            id: self.id.clone(),
            kind: self.kind,
            converted: self.is_converted(),
            balance: self.closing_balance().max(0),
            basis: self.closing_basis(),
        }
    }
}

/// One row of Part III.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LossResult {
    pub(super) item: BasisItem,
    pub(super) current: Cents,
    pub(super) carried_in: Cents,
    pub(super) from_stock: Cents,
    pub(super) from_debt: Cents,
}

impl LossResult {
    pub(super) const fn carried_out(&self) -> Cents {
        self.current + self.carried_in - self.from_stock - self.from_debt
    }
}

/// Every computed line that later years or the worksheet need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ShareholderResult {
    pub(super) opening_stock: Cents,
    pub(super) contributions: Cents,
    pub(super) income: BTreeMap<BasisItem, Cents>,
    pub(super) other_increase: Cents,
    pub(super) before_distributions: Cents,
    pub(super) distributions: Cents,
    pub(super) distribution_gain: Cents,
    pub(super) after_distributions: Cents,
    /// Line 9. Zero under the ordering election, which moves it to line 13.
    pub(super) nondeductible: Cents,
    pub(super) before_losses: Cents,
    pub(super) losses_from_stock: Cents,
    pub(super) debt_restored: Cents,
    pub(super) other_decreases: Cents,
    pub(super) closing_stock: Cents,
    pub(super) losses: Vec<LossResult>,
    pub(super) loans: Vec<LoanResult>,
    pub(super) carried_nondeductible: Cents,
}

impl ShareholderResult {
    pub(super) fn closing_debt(&self) -> Cents {
        self.loans.iter().map(LoanResult::closing_basis).sum()
    }

    pub(super) fn carried_losses(&self) -> Losses {
        carried(&self.losses)
    }
}

pub(super) fn carried(losses: &[LossResult]) -> Losses {
    losses
        .iter()
        .filter(|row| row.carried_out() != 0)
        .map(|row| (row.item, row.carried_out()))
        .collect()
}

pub(super) fn compute(year: &ShareholderYear) -> ShareholderResult {
    let increases = year.income.values().sum::<Cents>() + year.other_increase;
    let before_distributions = year.opening_stock + year.contributions + increases;
    let after_distributions = (before_distributions - year.distributions).max(0);
    let nondeductible = year.nondeductible + year.carried_nondeductible;
    let line_nine = if year.losses_first { 0 } else { nondeductible };
    let before_losses = (after_distributions - line_nine).max(0);

    let mut losses = loss_rows(&year.losses, &year.carried_losses);
    let total: Cents = losses.iter().map(LossResult::carried_out).sum();
    let losses_from_stock = total.min(before_losses);
    let shares = split(losses_from_stock, &remaining(&losses));
    for (row, share) in losses.iter_mut().zip(shares) {
        row.from_stock = share;
    }

    // Regulations section 1.1367-2(c)(1): only a net increase restores debt.
    let net_increase =
        (increases - year.distributions - nondeductible - year.other_decrease - total).max(0);
    let mut loans = open_loans(&year.loans);
    let debt_restored = restore(&mut loans, net_increase);
    repay(&mut loans);

    let after_losses = before_losses - losses_from_stock - debt_restored;
    let mut elected = 0;
    let carried_nondeductible = if year.losses_first {
        reduce(&mut loans, total - losses_from_stock, |loan| {
            &mut loan.losses
        });
        elected = nondeductible.min((after_losses - year.other_decrease).max(0));
        let from_debt = reduce(&mut loans, nondeductible - elected, |loan| {
            &mut loan.nondeductible
        });
        nondeductible - elected - from_debt
    } else {
        reduce(
            &mut loans,
            (nondeductible - after_distributions).max(0),
            |loan| &mut loan.nondeductible,
        );
        reduce(&mut loans, total - losses_from_stock, |loan| {
            &mut loan.losses
        });
        // Without the election an unused nondeductible expense expires.
        0
    };
    let losses_from_debt = loans.iter().map(|loan| loan.losses).sum();
    let shares = split(losses_from_debt, &remaining(&losses));
    for (row, share) in losses.iter_mut().zip(shares) {
        row.from_debt = share;
    }

    let other_decreases = year.other_decrease + elected;
    ShareholderResult {
        opening_stock: year.opening_stock,
        contributions: year.contributions,
        income: year.income.clone(),
        other_increase: year.other_increase,
        before_distributions,
        distributions: year.distributions,
        distribution_gain: (year.distributions - before_distributions).max(0),
        after_distributions,
        nondeductible: line_nine,
        before_losses,
        losses_from_stock,
        debt_restored,
        other_decreases,
        closing_stock: (after_losses - other_decreases).max(0),
        losses,
        loans,
        carried_nondeductible,
    }
}

pub(super) fn loss_rows(current: &Losses, carried_in: &Losses) -> Vec<LossResult> {
    let mut rows = BTreeMap::<BasisItem, (Cents, Cents)>::new();
    for (item, amount) in current {
        rows.entry(*item).or_default().0 += amount;
    }
    for (item, amount) in carried_in {
        rows.entry(*item).or_default().1 += amount;
    }
    rows.into_iter()
        .filter(|(_, (current, carried_in))| current + carried_in != 0)
        .map(|(item, (current, carried_in))| LossResult {
            item,
            current,
            carried_in,
            from_stock: 0,
            from_debt: 0,
        })
        .collect()
}

fn remaining(losses: &[LossResult]) -> Vec<Cents> {
    losses.iter().map(LossResult::carried_out).collect()
}

fn open_loans(loans: &[LoanYear]) -> Vec<LoanResult> {
    loans
        .iter()
        .map(|loan| {
            let LoanState {
                id,
                kind,
                converted,
                balance,
                basis,
            } = &loan.state;
            let treated_as_note =
                *kind == LoanKind::FormalNote || *converted || *balance > OPEN_ACCOUNT_LIMIT;
            // Open account advances and repayments are netted at year end.
            let (advances, repayments) = if treated_as_note {
                (loan.advances, loan.repayments)
            } else {
                let net = loan.advances - loan.repayments;
                (net.max(0), (-net).max(0))
            };
            LoanResult {
                id: id.clone(),
                kind: *kind,
                treated_as_note,
                opening_balance: *balance,
                advances,
                repayments,
                opening_basis: *basis,
                restored: 0,
                nontaxable_repayment: 0,
                nondeductible: 0,
                losses: 0,
            }
        })
        .collect()
}

/// Restore reduced debt basis: repaid loans first, then the others in
/// proportion to what each lost. Regulations section 1.1367-2(c)(2).
fn restore(loans: &mut [LoanResult], net_increase: Cents) -> Cents {
    let mut left = net_increase;
    for repaid in [true, false] {
        let reductions = loans
            .iter()
            .map(|loan| {
                if (loan.repayments > 0) == repaid {
                    loan.opening_balance - loan.opening_basis
                } else {
                    0
                }
            })
            .collect::<Vec<_>>();
        let applied = left.min(reductions.iter().sum());
        for (loan, share) in loans.iter_mut().zip(split(applied, &reductions)) {
            loan.restored += share;
        }
        left -= applied;
    }
    net_increase - left
}

fn repay(loans: &mut [LoanResult]) {
    for loan in loans {
        let balance = loan.opening_balance + loan.advances;
        let basis = loan.basis_before_repayment();
        loan.nontaxable_repayment = ratio(basis, loan.repayments, balance).min(basis);
    }
}

/// Reduce debt basis by up to `amount`, prorated by each loan's basis.
fn reduce(
    loans: &mut [LoanResult],
    amount: Cents,
    field: impl Fn(&mut LoanResult) -> &mut Cents,
) -> Cents {
    let bases = loans
        .iter()
        .map(LoanResult::closing_basis)
        .collect::<Vec<_>>();
    let applied = amount.min(bases.iter().sum());
    for (loan, share) in loans.iter_mut().zip(split(applied, &bases)) {
        *field(loan) += share;
    }
    applied
}
