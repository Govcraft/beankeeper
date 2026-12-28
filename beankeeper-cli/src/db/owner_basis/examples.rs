//! Worked examples published by the IRS and in the Treasury regulations.
//! Amounts are whole dollars, which the calculations treat like cents.

use std::collections::BTreeMap;

use chrono::NaiveDate;

use super::{
    corporate::{self, CorporateState, CorporateYear, Distribution},
    partner::{self, PartnerYear},
    shareholder::{self, LoanResult, LoanState, LoanYear, ShareholderResult, ShareholderYear},
    terms::{BasisItem, LoanKind},
};
use crate::{
    db::tax_facts::{FactKey, cents::Cents},
    error::CliError,
};

fn items(rows: &[(BasisItem, Cents)]) -> BTreeMap<BasisItem, Cents> {
    rows.iter().copied().collect()
}

fn ordinary(amount: Cents) -> BTreeMap<BasisItem, Cents> {
    items(&[(BasisItem::OrdinaryIncome, amount)])
}

fn loan(kind: LoanKind, balance: Cents, basis: Cents) -> Result<LoanYear, CliError> {
    Ok(LoanYear {
        state: LoanState {
            id: FactKey::try_from("debt".to_owned())?,
            kind,
            converted: false,
            balance,
            basis,
        },
        advances: 0,
        repayments: 0,
    })
}

fn note(balance: Cents, basis: Cents) -> Result<LoanYear, CliError> {
    loan(LoanKind::FormalNote, balance, basis)
}

fn debt_bases(result: &ShareholderResult) -> Vec<Cents> {
    result.loans.iter().map(LoanResult::closing_basis).collect()
}

/// IRS page "S corporation stock and debt basis", example of shareholder Mark.
#[test]
fn irs_page_example_suspends_then_uses_losses() {
    let first = shareholder::compute(&ShareholderYear {
        opening_stock: 15_000,
        income: items(&[(BasisItem::Section1231Gain, 4_000)]),
        distributions: 12_000,
        nondeductible: 1_000,
        losses: items(&[
            (BasisItem::OrdinaryIncome, 20_000),
            (BasisItem::CharitableContributions, 5_000),
        ]),
        ..ShareholderYear::default()
    });
    assert_eq!(first.before_losses, 6_000);
    assert_eq!(first.closing_stock, 0);
    let allowed: Vec<_> = first.losses.iter().map(|row| row.from_stock).collect();
    assert_eq!(allowed, [4_800, 1_200]);
    assert_eq!(
        first.carried_losses(),
        items(&[
            (BasisItem::OrdinaryIncome, 15_200),
            (BasisItem::CharitableContributions, 3_800),
        ])
    );

    let second = shareholder::compute(&ShareholderYear {
        opening_stock: first.closing_stock,
        income: ordinary(35_000),
        nondeductible: 5_000,
        losses: items(&[(BasisItem::CharitableContributions, 1_000)]),
        carried_losses: first.carried_losses(),
        ..ShareholderYear::default()
    });
    assert_eq!(second.before_losses, 30_000);
    assert_eq!(second.closing_stock, 10_000);
    assert!(second.carried_losses().is_empty());
}

/// Regulations section 1.1367-2(e) examples 1 and 2.
#[test]
fn excess_losses_reduce_debt_and_income_restores_repaid_debt_first() -> Result<(), CliError> {
    let first = shareholder::compute(&ShareholderYear {
        losses: ordinary(4_000),
        loans: vec![note(1_000, 0)?, note(5_000, 1_000)?, note(4_000, 4_000)?],
        ..ShareholderYear::default()
    });
    assert_eq!(debt_bases(&first), [0, 200, 800]);

    let mut third = note(400_000, 80_000)?;
    third.repayments = 400_000;
    let second = shareholder::compute(&ShareholderYear {
        income: ordinary(450_000),
        loans: vec![note(100_000, 0)?, note(500_000, 20_000)?, third],
        ..ShareholderYear::default()
    });
    let restored: Vec<_> = second.loans.iter().map(|loan| loan.restored).collect();
    assert_eq!(restored, [22_414, 107_586, 320_000]);
    assert_eq!(debt_bases(&second), [22_414, 127_586, 0]);
    assert_eq!(second.loans[2].gain(), 0);
    assert_eq!(second.closing_stock, 0);
    Ok(())
}

/// Regulations section 1.1367-2(e) example 3.
#[test]
fn restoration_stops_at_the_reduced_basis() -> Result<(), CliError> {
    let mut debt = note(1_000, 900)?;
    debt.repayments = 950;
    let result = shareholder::compute(&ShareholderYear {
        income: ordinary(300),
        loans: vec![debt],
        ..ShareholderYear::default()
    });
    assert_eq!(result.debt_restored, 100);
    assert_eq!(result.closing_stock, 200);
    assert_eq!(result.loans[0].gain(), 0);
    Ok(())
}

/// Regulations section 1.1367-2(e) examples 4 and 5.
#[test]
fn distributions_come_before_debt_restoration() -> Result<(), CliError> {
    let year = |distributions| -> Result<_, CliError> {
        Ok(shareholder::compute(&ShareholderYear {
            income: ordinary(10_000),
            distributions,
            loans: vec![note(10_000, 8_000)?],
            ..ShareholderYear::default()
        }))
    };
    let above = year(11_000)?;
    assert_eq!(above.debt_restored, 0);
    assert_eq!(above.distribution_gain, 1_000);
    assert_eq!(above.closing_stock, 0);
    let below = year(8_000)?;
    assert_eq!(debt_bases(&below), [10_000]);
    assert_eq!(below.closing_stock, 0);
    Ok(())
}

/// Regulations section 1.1367-2(e) examples 7 and 8.
#[test]
fn open_accounts_net_until_they_pass_the_limit() -> Result<(), CliError> {
    let mut debt = loan(LoanKind::OpenAccount, 1_600_000, 800_000)?;
    debt.repayments = 400_000;
    debt.advances = 100_000;
    let result = shareholder::compute(&ShareholderYear {
        loans: vec![debt],
        ..ShareholderYear::default()
    });
    assert_eq!(result.loans[0].repayments, 300_000);
    assert_eq!(result.loans[0].gain(), 150_000);

    let mut debt = loan(LoanKind::OpenAccount, 1_300_000, 1_300_000)?;
    debt.advances = 2_000_000;
    debt.repayments = 500_000;
    let result = shareholder::compute(&ShareholderYear {
        loans: vec![debt],
        ..ShareholderYear::default()
    });
    assert!(!result.loans[0].treated_as_note);
    assert_eq!(result.loans[0].closing_balance(), 2_800_000);

    // The next year it is followed as a note, even once it is mostly repaid.
    let mut state = result.loans[0].next();
    for _ in 0..2 {
        let result = shareholder::compute(&ShareholderYear {
            loans: vec![LoanYear {
                state,
                advances: 0,
                repayments: 1_000_000,
            }],
            ..ShareholderYear::default()
        });
        assert!(result.loans[0].is_converted());
        state = result.loans[0].next();
    }
    assert_eq!(state.balance, 800_000);
    Ok(())
}

/// Regulations section 1.1368-3 examples 2, 4 and 5.
#[test]
fn stock_basis_follows_the_distribution_examples() {
    let second = shareholder::compute(&ShareholderYear {
        opening_stock: 10,
        income: ordinary(50),
        distributions: 38,
        nondeductible: 6,
        losses: items(&[(BasisItem::LongTermCapitalGain, 20)]),
        ..ShareholderYear::default()
    });
    assert_eq!(second.closing_stock, 0);
    assert_eq!(second.losses[0].carried_out(), 4);

    let year = |loss, distribution| {
        let corporate = corporate::compute(&CorporateYear {
            opening: CorporateState {
                adjustments: 2_000,
                other_adjustments: 0,
                earnings_and_profits: 1_000,
            },
            ordinary_income: 2_000,
            other_reductions: loss,
            distributions: vec![paid(0, 1, distribution)],
            ..CorporateYear::default()
        });
        let stock = shareholder::compute(&ShareholderYear {
            opening_stock: 2_000,
            income: ordinary(2_000),
            distributions: distribution - corporate.dividends,
            losses: items(&[(BasisItem::OtherIncome, loss)]),
            ..ShareholderYear::default()
        });
        (corporate.closing.adjustments, stock)
    };
    let (adjustments, stock) = year(1_500, 1_500);
    assert_eq!((adjustments, stock.closing_stock), (1_000, 1_000));
    let (adjustments, stock) = year(3_500, 2_000);
    assert_eq!((adjustments, stock.closing_stock), (-1_500, 0));
    assert_eq!(stock.losses[0].carried_out(), 1_500);
}

fn paid(owner: usize, month: u32, amount: Cents) -> Distribution {
    Distribution {
        owner,
        date: NaiveDate::from_ymd_opt(2026, month, 1).unwrap_or_default(),
        amount,
    }
}

/// Regulations section 1.1368-3 example 3, second year.
#[test]
fn a_negative_adjustments_account_leaves_a_dividend() -> Result<(), CliError> {
    let result = corporate::compute(&CorporateYear {
        opening: CorporateState {
            adjustments: -150,
            other_adjustments: 0,
            earnings_and_profits: 30,
        },
        ordinary_income: 220,
        distributions: vec![paid(0, 1, 110)],
        ..CorporateYear::default()
    });
    assert_eq!(result.from_adjustments, 70);
    assert_eq!(result.dividends, 30);
    assert_eq!(result.beyond_accounts, 10);
    assert_eq!(result.closing, CorporateState::default());
    let stock = shareholder::compute(&ShareholderYear {
        income: ordinary(220),
        distributions: 110 - result.dividends,
        loans: vec![note(30, 0)?],
        ..ShareholderYear::default()
    });
    assert_eq!(stock.closing_stock, 110);
    assert_eq!(debt_bases(&stock), [30]);
    Ok(())
}

/// Schedule M-2 example in the Instructions for Form 1120-S.
#[test]
fn a_net_negative_adjustment_waits_until_after_distributions() {
    let result = corporate::compute(&CorporateYear {
        ordinary_income: 30_000,
        other_reductions: 36_000,
        tax_exempt_income: 5_000,
        distributions: vec![paid(0, 1, 65_000)],
        ..CorporateYear::default()
    });
    assert_eq!(result.from_adjustments, 0);
    assert_eq!(result.from_other_adjustments, 5_000);
    assert_eq!(result.beyond_accounts, 60_000);
    assert_eq!(result.closing.adjustments, -6_000);
    assert_eq!(result.closing.other_adjustments, 0);
}

/// Regulations section 1.1368-2(b): the adjustments account is shared by size,
/// and earnings and profits go to the earliest distribution.
#[test]
fn earnings_and_profits_go_to_earlier_distributions() {
    let year = CorporateYear {
        opening: CorporateState {
            adjustments: 100,
            other_adjustments: 0,
            earnings_and_profits: 60,
        },
        distributions: vec![paid(0, 9, 100), paid(1, 3, 100)],
        ..CorporateYear::default()
    };
    let result = corporate::compute(&year);
    assert_eq!(result.dividend_parts, [10, 50]);
    let elected = corporate::compute(&CorporateYear {
        earnings_first: true,
        ..year
    });
    assert_eq!(elected.dividend_parts, [0, 60]);
    assert_eq!(elected.from_adjustments, 100);
    assert_eq!(elected.beyond_accounts, 40);
}

/// Regulations section 1.1367-1(g): losses first, then expenses that carry on.
#[test]
fn the_ordering_election_carries_unused_expenses() {
    let year = ShareholderYear {
        opening_stock: 100,
        nondeductible: 80,
        losses: ordinary(60),
        ..ShareholderYear::default()
    };
    let default = shareholder::compute(&year);
    assert_eq!(default.losses[0].from_stock, 20);
    assert_eq!(default.carried_nondeductible, 0);
    let elected = shareholder::compute(&ShareholderYear {
        losses_first: true,
        ..year
    });
    assert_eq!(elected.losses[0].from_stock, 60);
    assert_eq!(elected.other_decreases, 40);
    assert_eq!(elected.carried_nondeductible, 40);
    assert_eq!(elected.closing_stock, 0);
}

/// Regulations section 1.704-1(d)(4) examples 1 and 2.
#[test]
fn a_partner_carries_losses_until_basis_returns() {
    let first = partner::compute(&PartnerYear {
        opening_basis: 6_000,
        losses: ordinary(10_000),
        ..PartnerYear::default()
    });
    assert_eq!(first.closing_basis, 0);
    let carried = shareholder::carried(&first.losses);
    assert_eq!(carried, ordinary(4_000));

    let income = partner::compute(&PartnerYear {
        income: ordinary(3_000),
        carried_losses: carried.clone(),
        ..PartnerYear::default()
    });
    assert_eq!(income.closing_basis, 0);
    assert_eq!(shareholder::carried(&income.losses), ordinary(1_000));

    let borrowed = partner::compute(&PartnerYear {
        closing_liabilities: 4_000,
        carried_losses: carried,
        ..PartnerYear::default()
    });
    assert_eq!(borrowed.closing_basis, 0);
    assert!(shareholder::carried(&borrowed.losses).is_empty());
}

/// Regulations section 1.704-1(d)(4) example 3.
#[test]
fn partner_losses_are_limited_in_proportion() {
    let result = partner::compute(&PartnerYear {
        opening_basis: 100_000,
        income: ordinary(400_000),
        losses: items(&[
            (BasisItem::LongTermCapitalGain, 400_000),
            (BasisItem::ShortTermCapitalGain, 200_000),
        ]),
        ..PartnerYear::default()
    });
    let allowed = items(
        &result
            .losses
            .iter()
            .map(|row| (row.item, row.from_stock))
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        allowed,
        items(&[
            (BasisItem::ShortTermCapitalGain, 166_667),
            (BasisItem::LongTermCapitalGain, 333_333),
        ])
    );
}

/// Section 752(b): relief from liabilities is money received, and money above
/// basis is gain.
#[test]
fn relief_from_liabilities_can_cause_gain() {
    let result = partner::compute(&PartnerYear {
        opening_basis: 50_000,
        opening_liabilities: 30_000,
        closing_liabilities: 5_000,
        distributions: 28_000,
        ..PartnerYear::default()
    });
    assert_eq!(result.liability_decrease, 25_000);
    assert_eq!(result.distribution_gain, 3_000);
    assert_eq!(result.closing_basis, 0);
}

/// Business interest absorbed by ordinary income is added back and limited as
/// its own loss class, line 4n and line 15q of the partner worksheet.
#[test]
fn business_interest_is_limited_with_the_other_losses() {
    let result = partner::compute(&PartnerYear {
        opening_basis: 0,
        interest_added_back: 100,
        distributions: 40,
        losses: items(&[(BasisItem::BusinessInterest, 150)]),
        ..PartnerYear::default()
    });
    assert_eq!(result.before_losses, 60);
    assert_eq!(result.losses[0].from_stock, 60);
    assert_eq!(result.losses[0].carried_out(), 90);
}
