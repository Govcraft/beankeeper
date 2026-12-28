//! One partner's outside basis, following the Worksheet for Adjusting the Basis
//! of a Partner's Interest in the instructions for Schedule K-1 (Form 1065).

use std::collections::BTreeMap;

use super::{
    shareholder::{LossResult, Losses, loss_rows},
    terms::BasisItem,
};
use crate::db::tax_facts::cents::{Cents, split};

/// A partner's share of the year, with losses as positive amounts.
#[derive(Debug, Clone, Default)]
pub(super) struct PartnerYear {
    /// Includes the opening share of partnership liabilities.
    pub(super) opening_basis: Cents,
    pub(super) contributions: Cents,
    pub(super) opening_liabilities: Cents,
    pub(super) closing_liabilities: Cents,
    pub(super) income: BTreeMap<BasisItem, Cents>,
    pub(super) other_increase: Cents,
    pub(super) distributions: Cents,
    pub(super) nondeductible: Cents,
    pub(super) carried_nondeductible: Cents,
    /// Includes business interest that already reduced ordinary income.
    pub(super) losses: Losses,
    pub(super) carried_losses: Losses,
    pub(super) other_decrease: Cents,
    /// Business interest that ordinary income absorbed, added back because it
    /// is limited together with the other losses.
    pub(super) interest_added_back: Cents,
}

/// Every computed worksheet line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PartnerResult {
    pub(super) opening_basis: Cents,
    pub(super) contributions: Cents,
    pub(super) liability_increase: Cents,
    pub(super) income: BTreeMap<BasisItem, Cents>,
    pub(super) other_increase: Cents,
    pub(super) interest_added_back: Cents,
    pub(super) before_distributions: Cents,
    pub(super) liability_decrease: Cents,
    pub(super) distributions: Cents,
    pub(super) distribution_gain: Cents,
    pub(super) after_distributions: Cents,
    pub(super) nondeductible: Cents,
    pub(super) before_losses: Cents,
    /// Decreases other than deductible items, taken out with the losses.
    pub(super) other_decrease: Cents,
    pub(super) losses: Vec<LossResult>,
    pub(super) closing_basis: Cents,
    pub(super) closing_liabilities: Cents,
    pub(super) carried_nondeductible: Cents,
}

pub(super) fn compute(year: &PartnerYear) -> PartnerResult {
    let liability_change = year.closing_liabilities - year.opening_liabilities;
    let liability_increase = liability_change.max(0);
    let liability_decrease = (-liability_change).max(0);
    let before_distributions = year.opening_basis
        + year.contributions
        + liability_increase
        + year.income.values().sum::<Cents>()
        + year.other_increase
        + year.interest_added_back;
    // Section 752(b) treats a smaller share of liabilities as money received.
    let received = year.distributions + liability_decrease;
    let after_distributions = (before_distributions - received).max(0);
    let expenses = year.nondeductible + year.carried_nondeductible;
    let nondeductible = expenses.min(after_distributions);
    let before_losses = after_distributions - nondeductible;

    let mut losses = loss_rows(&year.losses, &year.carried_losses);
    let mut weights: Vec<Cents> = losses.iter().map(LossResult::carried_out).collect();
    weights.push(year.other_decrease);
    let allowed = before_losses.min(weights.iter().sum());
    let mut shares = split(allowed, &weights);
    let other_decrease = shares.pop().unwrap_or_default();
    for (row, share) in losses.iter_mut().zip(shares) {
        row.from_stock = share;
    }
    PartnerResult {
        opening_basis: year.opening_basis,
        contributions: year.contributions,
        liability_increase,
        income: year.income.clone(),
        other_increase: year.other_increase,
        interest_added_back: year.interest_added_back,
        before_distributions,
        liability_decrease,
        distributions: year.distributions,
        distribution_gain: (received - before_distributions).max(0),
        after_distributions,
        nondeductible,
        before_losses,
        other_decrease,
        losses,
        closing_basis: before_losses - allowed,
        closing_liabilities: year.closing_liabilities,
        carried_nondeductible: expenses - nondeductible,
    }
}
