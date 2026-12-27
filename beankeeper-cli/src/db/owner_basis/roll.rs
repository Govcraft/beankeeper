//! Roll every owner's basis forward, one tax year at a time.

use std::collections::BTreeMap;

use beankeeper::types::{AccountCode, AccountType};
use chrono::{Days, NaiveDate};

use super::{
    corporate::{self, CorporateState, CorporateYear, Distribution},
    ledger::{LedgerYear, Movement},
    partner::{self, PartnerYear},
    proration::{Stretch, daily_weights},
    shareholder::{
        self, LoanResult, LoanState, LoanYear, Losses, ShareholderResult, ShareholderYear,
    },
    sheet::{
        self, AccountUse, BasisWorksheet, EntityKind, Finding, FindingKind, FormParts, ItemAmount,
        LiabilityUse, OwnerMovement, OwnerSheet,
    },
    terms::{
        BasisEntity, BasisItem, BasisOwner, BasisSetup, BasisYearFacts, LiabilitySharing, LoanKind,
        SpecialAllocation,
    },
};
use crate::{
    db::tax_facts::{
        cents::{Cents, cents, minor, overflow, ratio, split},
        invalid,
    },
    error::CliError,
};

/// Distributions may differ from exact share ownership by this many cents
/// before the worksheet mentions it.
const DISPROPORTION_TOLERANCE: Cents = 100;

const S_CORPORATION_SOURCES: &[&str] = &[
    "https://www.irs.gov/instructions/i7203",
    "https://www.irs.gov/instructions/i1120s",
    "https://www.ecfr.gov/current/title-26/section-1.1367-1",
    "https://www.ecfr.gov/current/title-26/section-1.1367-2",
    "https://www.ecfr.gov/current/title-26/section-1.1368-1",
];
const PARTNERSHIP_SOURCES: &[&str] = &[
    "https://www.irs.gov/instructions/i1065sk1",
    "https://www.irs.gov/publications/p541",
    "https://www.ecfr.gov/current/title-26/section-1.704-1",
    "https://www.ecfr.gov/current/title-26/section-1.752-2",
    "https://www.ecfr.gov/current/title-26/section-1.752-3",
];

/// One owner's balances at the start of a year.
#[derive(Debug, Clone)]
struct OwnerState {
    /// Stock basis, or outside basis.
    basis: Cents,
    liabilities: Cents,
    losses: Losses,
    nondeductible: Cents,
    loans: Vec<LoanState>,
}

/// Everything one year hands to the next.
#[derive(Debug, Clone)]
pub(super) struct BasisState {
    owners: Vec<OwnerState>,
    corporation: CorporateState,
}

impl BasisState {
    pub(super) fn opening(setup: &BasisSetup) -> Self {
        let corporation = match setup.entity {
            BasisEntity::SCorporation {
                accumulated_adjustments_minor,
                other_adjustments_minor,
                earnings_and_profits_minor,
            } => CorporateState {
                adjustments: accumulated_adjustments_minor.into(),
                other_adjustments: other_adjustments_minor.into(),
                earnings_and_profits: earnings_and_profits_minor.into(),
            },
            BasisEntity::Partnership {} => CorporateState::default(),
        };
        Self {
            owners: setup.owners.iter().map(OwnerState::opening).collect(),
            corporation,
        }
    }
}

impl OwnerState {
    fn opening(owner: &BasisOwner) -> Self {
        let (expenses, losses): (Vec<_>, Vec<_>) = owner
            .suspended
            .iter()
            .map(|loss| (loss.item, Cents::from(loss.amount_minor)))
            .partition(|(item, _)| item.is_nondeductible());
        Self {
            basis: owner.opening_basis_minor.into(),
            liabilities: owner.opening_liabilities_minor.into(),
            losses: losses.into_iter().collect(),
            nondeductible: expenses.into_iter().map(|(_, amount)| amount).sum(),
            loans: owner
                .loans
                .iter()
                .map(|loan| LoanState {
                    id: loan.id.clone(),
                    kind: loan.kind,
                    converted: false,
                    balance: loan.opening_balance_minor.into(),
                    basis: loan.opening_basis_minor.into(),
                })
                .collect(),
        }
    }
}

/// One owner's money movements and signed share of each item.
struct OwnerShare {
    items: BTreeMap<BasisItem, Cents>,
    contributions: Cents,
    distributions: Vec<(NaiveDate, Cents)>,
}

impl OwnerShare {
    fn distributed(&self) -> Cents {
        self.distributions.iter().map(|(_, amount)| amount).sum()
    }

    fn amount(&self, item: BasisItem) -> Cents {
        self.items.get(&item).copied().unwrap_or_default()
    }

    /// Income items as positive amounts.
    fn income(&self) -> BTreeMap<BasisItem, Cents> {
        self.items
            .iter()
            .filter(|(item, amount)| **amount > 0 && **item != BasisItem::BusinessInterest)
            .map(|(item, amount)| (*item, *amount))
            .collect()
    }

    /// Deductible losses as positive amounts.
    fn losses(&self) -> Losses {
        self.items
            .iter()
            .filter(|(item, amount)| **amount < 0 && !item.is_nondeductible())
            .map(|(item, amount)| (*item, -*amount))
            .collect()
    }

    fn nondeductible(&self) -> Cents {
        self.items
            .iter()
            .filter(|(item, _)| item.is_nondeductible())
            .map(|(_, amount)| -*amount)
            .sum()
    }
}

/// One year's inputs, with the findings gathered while computing it.
pub(super) struct YearRoll<'a> {
    setup: &'a BasisSetup,
    facts: &'a BasisYearFacts,
    ledger: &'a LedgerYear,
    /// First day of the tax year.
    start: NaiveDate,
    end: NaiveDate,
    unresolved: Vec<Finding>,
    notices: Vec<Finding>,
}

impl<'a> YearRoll<'a> {
    pub(super) fn new(
        setup: &'a BasisSetup,
        facts: &'a BasisYearFacts,
        ledger: &'a LedgerYear,
    ) -> Result<Self, CliError> {
        let (january, end) = facts.year.range()?;
        // A business formed during the year has a short first tax year.
        let formed = setup.owners.iter().flat_map(|owner| &owner.interests);
        let start = formed
            .map(|interest| interest.from)
            .min()
            .filter(|date| *date <= end)
            .map_or(january, |date| date.max(january));
        Ok(Self {
            setup,
            facts,
            ledger,
            start,
            end,
            unresolved: Vec::new(),
            notices: Vec::new(),
        })
    }

    /// Compute the year's worksheet and the next year's opening balances.
    pub(super) fn compute(
        mut self,
        state: &BasisState,
    ) -> Result<(BasisWorksheet, BasisState), CliError> {
        let year = self.facts.year;
        for account in &self.ledger.foreign {
            self.unresolved.push(
                Finding::new(
                    FindingKind::ForeignCurrency,
                    year,
                    "This account moved in a currency other than US dollars. Post its US dollar \
                     amounts, because the worksheet reads US dollars only.",
                )
                .account(account),
            );
        }
        let (accounts, mut totals) = self.totals()?;
        let interest = self.settle_signs(&mut totals)?;
        let weights = self.weights()?;
        let shares = self.owner_shares(&totals, interest, &weights)?;
        self.check_interests(&shares)?;

        let mut next = state.clone();
        let (parts, corporation, liabilities) = if self.setup.entity.is_partnership() {
            let (parts, liabilities) = self.partners(&shares, &mut next)?;
            (parts, None, liabilities)
        } else {
            let (parts, corporation) = self.shareholders(&totals, &shares, &weights, &mut next)?;
            (parts, Some(corporation), Vec::new())
        };
        let mut owners = Vec::new();
        for (((owner, share), parts), weight) in self
            .setup
            .owners
            .iter()
            .zip(&shares)
            .zip(parts)
            .zip(&weights)
        {
            owners.push(OwnerSheet {
                owner: owner.id.clone(),
                name: owner.name.clone(),
                ownership_percent: percent(*weight, weights.iter().sum()),
                result: parts.result,
                items: items(&share.items)?,
                lines: parts.lines,
                losses: parts.losses,
                loans: parts.loans,
                movements: self.owner_movements(owner)?,
            });
        }
        let partnership = self.setup.entity.is_partnership();
        let worksheet = BasisWorksheet {
            year,
            entity: if partnership {
                EntityKind::Partnership
            } else {
                EntityKind::SCorporation
            },
            currency: "USD",
            complete: self.unresolved.is_empty(),
            unresolved: self.unresolved,
            notices: self.notices,
            schedule_k: items(&totals)?,
            business_interest_minor: partnership.then(|| minor(interest)).transpose()?,
            owners,
            corporation,
            liabilities,
            accounts,
            sources: if partnership {
                PARTNERSHIP_SOURCES
            } else {
                S_CORPORATION_SOURCES
            },
        };
        Ok((worksheet, next))
    }

    /// Sum account activity and adjustments by Schedule K item.
    fn totals(&mut self) -> Result<(Vec<AccountUse>, BTreeMap<BasisItem, Cents>), CliError> {
        let mut accounts = Vec::new();
        let mut totals = BTreeMap::<BasisItem, Cents>::new();
        for row in &self.ledger.activity {
            let treatment = self.setup.treatment(&row.code);
            match row.kind {
                AccountType::Revenue | AccountType::Expense => (),
                AccountType::Equity => {
                    if treatment.is_none()
                        && row.net != 0
                        && !self
                            .setup
                            .owner_accounts()
                            .any(|account| account == &row.code)
                    {
                        self.unresolved.push(
                            Finding::new(
                                FindingKind::UnmappedEquity,
                                self.facts.year,
                                "This equity account moved but belongs to no owner. Assign it to \
                                 an owner, treat it as book_only, or exclude opening and closing \
                                 entries.",
                            )
                            .account(&row.code)
                            .amount(row.net)?,
                        );
                    }
                    continue;
                }
                AccountType::Asset | AccountType::Liability => continue,
            }
            let item = treatment.map_or(BasisItem::OrdinaryIncome, |rule| rule.item);
            let disallowed = treatment
                .and_then(|rule| rule.nondeductible_percent)
                .map_or(0, |percent| {
                    row.net - ratio(row.net, 100 - Cents::from(percent), 100)
                });
            if item != BasisItem::BookOnly {
                *totals.entry(item).or_default() += row.net - disallowed;
                *totals.entry(BasisItem::NondeductibleExpenses).or_default() += disallowed;
            }
            accounts.push(AccountUse {
                account: row.code.clone(),
                name: row.name.clone(),
                kind: row.kind,
                item,
                assumed: treatment.is_none(),
                net_minor: minor(row.net)?,
                nondeductible_minor: minor(disallowed)?,
            });
        }
        for row in &self.facts.adjustments {
            *totals.entry(row.item).or_default() += cents(row.amount_minor)?;
        }
        Ok((accounts, totals))
    }

    /// Fold business interest into ordinary income and reject totals that have
    /// the wrong sign. Returns the interest as a negative amount.
    fn settle_signs(&mut self, totals: &mut BTreeMap<BasisItem, Cents>) -> Result<Cents, CliError> {
        let interest = totals
            .remove(&BasisItem::BusinessInterest)
            .unwrap_or_default();
        *totals.entry(BasisItem::OrdinaryIncome).or_default() += interest;
        for (item, amount) in totals.iter_mut() {
            let wrong = if *item == BasisItem::TaxExemptIncome {
                *amount < 0
            } else {
                item.is_nondeductible() && *amount > 0
            };
            if wrong {
                self.unresolved.push(
                    Finding::new(
                        FindingKind::WrongSign,
                        self.facts.year,
                        format!(
                            "The year's total for {} has the wrong sign. It is left out until \
                             the postings, adjustments or account treatment are fixed.",
                            item_name(*item)?
                        ),
                    )
                    .amount(*amount)?,
                );
                *amount = 0;
            }
        }
        totals.retain(|_, amount| *amount != 0);
        Ok(interest.min(0))
    }

    /// Days in the year that start a different split of units.
    fn change_dates(&self) -> Vec<NaiveDate> {
        let mut dates: Vec<NaiveDate> = self
            .setup
            .owners
            .iter()
            .flat_map(|owner| &owner.interests)
            .map(|interest| interest.from)
            .filter(|date| *date > self.start && *date <= self.end)
            .collect();
        dates.sort_unstable();
        dates.dedup();
        dates
    }

    fn weights(&self) -> Result<Vec<i128>, CliError> {
        let mut starts = vec![self.start];
        starts.extend(self.change_dates());
        let mut stretches = Vec::new();
        for (index, start) in starts.iter().enumerate() {
            let until = match starts.get(index + 1) {
                Some(next) => *next,
                None => self
                    .end
                    .checked_add_days(Days::new(1))
                    .ok_or_else(overflow)?,
            };
            stretches.push(Stretch {
                days: u32::try_from((until - *start).num_days()).map_err(|_| overflow())?,
                units: self.setup.units(*start),
            });
        }
        daily_weights(&stretches, self.setup.owners.len())
    }

    /// Give each owner a share of every item, plus their own money movements.
    fn owner_shares(
        &mut self,
        totals: &BTreeMap<BasisItem, Cents>,
        interest: Cents,
        weights: &[i128],
    ) -> Result<Vec<OwnerShare>, CliError> {
        let mut shares = Vec::new();
        for owner in &self.setup.owners {
            shares.push(OwnerShare {
                items: BTreeMap::new(),
                contributions: self.contributions(owner)?,
                distributions: self.distributions(owner)?,
            });
        }
        let mut all = totals.clone();
        if self.setup.entity.is_partnership() && interest != 0 {
            all.insert(BasisItem::BusinessInterest, interest);
        }
        for row in &self.facts.allocations {
            all.entry(row.item).or_default();
        }
        let varying = self.setup.entity.is_partnership() && !self.change_dates().is_empty();
        for (item, total) in all {
            let special = self.facts.allocations.iter().find(|row| row.item == item);
            let parts = if let Some(row) = special {
                self.special(row, total)?
            } else {
                if varying {
                    self.report_varying(item, total)?;
                }
                split(total, weights)
            };
            for (share, part) in shares.iter_mut().zip(parts) {
                if part != 0 {
                    share.items.insert(item, part);
                }
            }
        }
        Ok(shares)
    }

    fn report_varying(&mut self, item: BasisItem, total: Cents) -> Result<(), CliError> {
        let finding = Finding::new(
            FindingKind::VaryingInterests,
            self.facts.year,
            format!(
                "Partner units changed during the year. Give each partner's share of {} from the \
                 closing of the books or the agreed proration; the daily proration shown is \
                 provisional.",
                item_name(item)?
            ),
        );
        self.unresolved.push(finding.amount(total)?);
        Ok(())
    }

    fn special(&mut self, row: &SpecialAllocation, total: Cents) -> Result<Vec<Cents>, CliError> {
        let parts = self
            .setup
            .owners
            .iter()
            .map(|owner| {
                row.shares
                    .iter()
                    .find(|share| share.owner == owner.id)
                    .map_or(0, |share| Cents::from(share.amount_minor))
            })
            .collect::<Vec<_>>();
        let difference = total - parts.iter().sum::<Cents>();
        if difference != 0 {
            self.unresolved.push(
                Finding::new(
                    FindingKind::AllocationMismatch,
                    self.facts.year,
                    format!(
                        "The partners' amounts of {} do not add up to the partnership's total. \
                         The amount here is what is left to allocate.",
                        item_name(row.item)?
                    ),
                )
                .amount(difference)?,
            );
        }
        Ok(parts)
    }

    fn movements(&self, account: &AccountCode) -> &'a [Movement] {
        self.ledger
            .movements
            .get(account)
            .map_or(&[], Vec::as_slice)
    }

    fn owner_movements(&self, owner: &BasisOwner) -> Result<Vec<OwnerMovement>, CliError> {
        let mut rows = Vec::new();
        for account in owner.accounts() {
            for movement in self.movements(account) {
                rows.push(OwnerMovement {
                    transaction_id: movement.transaction,
                    date: movement.date,
                    account: account.clone(),
                    amount_minor: minor(movement.amount)?,
                });
            }
        }
        rows.sort_by_key(|row| (row.date, row.transaction_id));
        Ok(rows)
    }

    fn contributions(&mut self, owner: &BasisOwner) -> Result<Cents, CliError> {
        let total: Cents = owner
            .contribution_accounts
            .iter()
            .flat_map(|account| self.movements(account))
            .map(|movement| movement.amount)
            .sum();
        if total < 0 {
            self.unresolved.push(
                Finding::new(
                    FindingKind::ContributionDebit,
                    self.facts.year,
                    "Contribution accounts were debited on balance. Record money paid out to the \
                     owner in a distribution account.",
                )
                .owner(&owner.id)
                .amount(total)?,
            );
        }
        Ok(total.max(0))
    }

    /// Dated distributions. A returned amount cancels the latest earlier ones.
    fn distributions(&mut self, owner: &BasisOwner) -> Result<Vec<(NaiveDate, Cents)>, CliError> {
        let mut movements: Vec<Movement> = owner
            .distribution_accounts
            .iter()
            .flat_map(|account| self.movements(account))
            .copied()
            .collect();
        movements.sort_by_key(|movement| (movement.date, movement.transaction));
        let mut paid = Vec::<(NaiveDate, Cents)>::new();
        let mut returned = 0;
        for movement in movements {
            if movement.amount < 0 {
                paid.push((movement.date, -movement.amount));
            } else {
                returned += movement.amount;
            }
            while returned > 0
                && let Some((date, amount)) = paid.pop()
            {
                let kept = (amount - returned).max(0);
                returned -= amount - kept;
                if kept > 0 {
                    paid.push((date, kept));
                }
            }
        }
        if returned > 0 {
            self.unresolved.push(
                Finding::new(
                    FindingKind::DistributionCredit,
                    self.facts.year,
                    "Distribution accounts were credited by more than was paid out this year. \
                     Record money the owner put in through a contribution account.",
                )
                .owner(&owner.id)
                .amount(returned)?,
            );
        }
        Ok(paid)
    }

    /// Ask for the basis side of every change in units.
    fn check_interests(&mut self, shares: &[OwnerShare]) -> Result<(), CliError> {
        let next_year = self
            .end
            .checked_add_days(Days::new(1))
            .ok_or_else(overflow)?;
        for (owner, share) in self.setup.owners.iter().zip(shares) {
            let mut held = None;
            let (mut gained, mut lost) = (false, false);
            for interest in &owner.interests {
                // Units that count from January 1 changed hands a day earlier.
                if interest.from > self.start && interest.from <= next_year {
                    gained |= interest.units > held.unwrap_or_default();
                    lost |= interest.units < held.unwrap_or_default();
                }
                held = Some(interest.units);
            }
            let explained = self.facts.owner(&owner.id).is_some();
            if (lost || gained && share.contributions == 0) && !explained {
                self.unresolved.push(
                    Finding::new(
                        FindingKind::InterestChange,
                        self.facts.year,
                        "This owner's units changed. Record the year's owner adjustment with the \
                         basis acquired, or the basis of the units sold.",
                    )
                    .owner(&owner.id),
                );
            }
        }
        Ok(())
    }

    fn shareholders(
        &mut self,
        totals: &BTreeMap<BasisItem, Cents>,
        shares: &[OwnerShare],
        weights: &[i128],
        next: &mut BasisState,
    ) -> Result<(Vec<FormParts>, sheet::CorporateSheet), CliError> {
        let mut distributions = Vec::new();
        for (index, share) in shares.iter().enumerate() {
            distributions.extend(
                share
                    .distributions
                    .iter()
                    .map(|(date, amount)| Distribution {
                        owner: index,
                        date: *date,
                        amount: *amount,
                    }),
            );
        }
        self.check_proportions(shares, weights)?;
        let amount = |item| totals.get(&item).copied().unwrap_or_default();
        let ordinary: Cents = amount(BasisItem::OrdinaryIncome);
        let others = totals
            .iter()
            .filter(|(item, _)| **item != BasisItem::OrdinaryIncome && !item.is_tax_exempt())
            .map(|(_, amount)| *amount);
        let year = CorporateYear {
            opening: next.corporation,
            ordinary_income: ordinary.max(0),
            ordinary_loss: (-ordinary).max(0),
            other_additions: others.clone().filter(|amount| *amount > 0).sum(),
            other_reductions: -others.filter(|amount| *amount < 0).sum::<Cents>(),
            tax_exempt_income: amount(BasisItem::TaxExemptIncome),
            tax_exempt_expenses: -amount(BasisItem::TaxExemptExpenses),
            distributions,
            earnings_first: self.facts.earnings_and_profits_first,
        };
        let result = corporate::compute(&year);
        next.corporation = result.closing;

        let mut parts = Vec::new();
        let mut repayments = 0;
        for (index, share) in shares.iter().enumerate() {
            let owner = &self.setup.owners[index];
            let dividend = year
                .distributions
                .iter()
                .zip(&result.dividend_parts)
                .filter(|(distribution, _)| distribution.owner == index)
                .map(|(_, dividend)| *dividend)
                .sum();
            let state = &mut next.owners[index];
            let computed = self.shareholder(owner, share, state, dividend)?;
            repayments += computed
                .loans
                .iter()
                .map(|loan| loan.repayments)
                .sum::<Cents>();
            *state = OwnerState {
                basis: computed.closing_stock,
                liabilities: 0,
                losses: computed.carried_losses(),
                nondeductible: computed.carried_nondeductible,
                loans: computed.loans.iter().map(LoanResult::next).collect(),
            };
            parts.push(sheet::shareholder(&computed, dividend)?);
        }
        let nondeductible = -amount(BasisItem::NondeductibleExpenses) + year.tax_exempt_expenses;
        let corporation = sheet::corporate(&year, &result, nondeductible, repayments)?;
        Ok((parts, corporation))
    }

    fn check_proportions(
        &mut self,
        shares: &[OwnerShare],
        weights: &[i128],
    ) -> Result<(), CliError> {
        if !self.change_dates().is_empty() {
            return Ok(());
        }
        let paid: Vec<Cents> = shares.iter().map(OwnerShare::distributed).collect();
        let even = split(paid.iter().sum(), weights);
        for ((owner, paid), even) in self.setup.owners.iter().zip(&paid).zip(even) {
            if (paid - even).abs() > DISPROPORTION_TOLERANCE {
                self.notices.push(
                    Finding::new(
                        FindingKind::DisproportionateDistributions,
                        self.facts.year,
                        "Distributions do not match share ownership. S corporation shares must \
                         carry equal rights, so check for a missing or misposted distribution. \
                         The amount is what this owner received above an even split.",
                    )
                    .owner(&owner.id)
                    .amount(paid - even)?,
                );
            }
        }
        Ok(())
    }

    fn shareholder(
        &mut self,
        owner: &BasisOwner,
        share: &OwnerShare,
        state: &OwnerState,
        dividend: Cents,
    ) -> Result<ShareholderResult, CliError> {
        let losses_first = owner
            .losses_first_from
            .is_some_and(|from| from <= self.facts.year);
        let facts = self.facts.owner(&owner.id);
        let year = ShareholderYear {
            opening_stock: state.basis,
            contributions: share.contributions
                + facts.map_or(0, |row| Cents::from(row.acquired_minor)),
            income: share.income(),
            other_increase: facts.map_or(0, |row| row.other_increase_minor.into()),
            distributions: share.distributed() - dividend,
            nondeductible: share.nondeductible(),
            carried_nondeductible: state.nondeductible,
            losses: share.losses(),
            carried_losses: state.losses.clone(),
            other_decrease: facts.map_or(0, |row| row.other_decrease_minor.into()),
            losses_first,
            loans: owner
                .loans
                .iter()
                .zip(&state.loans)
                .map(|(loan, state)| {
                    let amounts = self.movements(&loan.account).iter().map(|row| row.amount);
                    LoanYear {
                        state: state.clone(),
                        advances: amounts.clone().filter(|amount| *amount > 0).sum(),
                        repayments: -amounts.filter(|amount| *amount < 0).sum::<Cents>(),
                    }
                })
                .collect(),
        };
        let result = shareholder::compute(&year);
        if losses_first && year.nondeductible + year.carried_nondeductible > 0 {
            self.notices.push(
                Finding::new(
                    FindingKind::OrderingElection,
                    self.facts.year,
                    "Losses reduced basis before nondeductible expenses under Regulations section \
                     1.1367-1(g). Line 13 holds the nondeductible expenses, because Form 7203 \
                     lines 8 to 10 and 28 to 30 follow the default order.",
                )
                .owner(&owner.id),
            );
        }
        self.check_loans(owner, &result)?;
        Ok(result)
    }

    fn check_loans(
        &mut self,
        owner: &BasisOwner,
        result: &ShareholderResult,
    ) -> Result<(), CliError> {
        let year = self.facts.year;
        let mut open = 0;
        for (terms, loan) in owner.loans.iter().zip(&result.loans) {
            let finding = |kind, detail: &str| {
                Finding::new(kind, year, detail)
                    .owner(&owner.id)
                    .loan(&loan.id)
                    .account(&terms.account)
            };
            let closing = loan.closing_balance();
            if closing < 0 {
                self.unresolved.push(
                    finding(
                        FindingKind::LoanOverpaid,
                        "More principal was repaid than was owed. Post interest separately and \
                         record anything beyond the loan as a distribution or a loan to the owner.",
                    )
                    .amount(-closing)?,
                );
            }
            let posted = self
                .ledger
                .liabilities
                .iter()
                .find(|row| row.code == terms.account)
                .map_or(0, |row| row.net);
            if posted != closing {
                self.unresolved.push(
                    finding(
                        FindingKind::LoanBalance,
                        "The loan's opening balance plus this year's movements differs from its \
                         December 31 ledger balance. The amount is the ledger balance less the \
                         expected one.",
                    )
                    .amount(posted - closing)?,
                );
            }
            if loan.is_converted() && loan.advances > 0 {
                self.unresolved.push(
                    finding(
                        FindingKind::OpenAccountAdvance,
                        "This open account debt already passed 25,000 dollars at a year end, so \
                         new advances are a separate debt. Record them in their own liability \
                         account and add an open_account loan for it.",
                    )
                    .amount(loan.advances)?,
                );
            }
            if loan.kind == LoanKind::OpenAccount && !loan.treated_as_note {
                open += i32::from(
                    loan.opening_balance != 0 || loan.advances != 0 || loan.repayments != 0,
                );
                if closing > shareholder::OPEN_ACCOUNT_LIMIT {
                    self.notices.push(
                        finding(
                            FindingKind::FollowedAsNote,
                            "Open account debt ended the year above 25,000 dollars. From next \
                             year it is followed like a written note.",
                        )
                        .amount(closing)?,
                    );
                }
            }
        }
        if open > 1 {
            self.unresolved.push(
                Finding::new(
                    FindingKind::OpenAccountSplit,
                    year,
                    "Unwritten advances from one shareholder are a single debt. Combine these \
                     open accounts into one loan and one liability account.",
                )
                .owner(&owner.id),
            );
        }
        Ok(())
    }

    fn partners(
        &mut self,
        shares: &[OwnerShare],
        next: &mut BasisState,
    ) -> Result<(Vec<FormParts>, Vec<LiabilityUse>), CliError> {
        let (liabilities, closing) = self.liabilities()?;
        let mut parts = Vec::new();
        for (index, share) in shares.iter().enumerate() {
            let owner = &self.setup.owners[index];
            let facts = self.facts.owner(&owner.id);
            let state = &mut next.owners[index];
            // Box 1 is net of interest, which is limited as its own class.
            let interest = -share.amount(BasisItem::BusinessInterest);
            let before_interest = share.amount(BasisItem::OrdinaryIncome) + interest;
            let mut losses = share.losses();
            losses.insert(BasisItem::OrdinaryIncome, (-before_interest).max(0));
            let result = partner::compute(&PartnerYear {
                opening_basis: state.basis,
                contributions: share.contributions
                    + facts.map_or(0, |row| Cents::from(row.acquired_minor)),
                opening_liabilities: state.liabilities,
                closing_liabilities: closing[index],
                income: share.income(),
                other_increase: facts.map_or(0, |row| row.other_increase_minor.into()),
                distributions: share.distributed(),
                nondeductible: share.nondeductible(),
                carried_nondeductible: state.nondeductible,
                losses,
                carried_losses: state.losses.clone(),
                other_decrease: facts.map_or(0, |row| row.other_decrease_minor.into()),
                interest_added_back: interest.min(before_interest.max(0)),
            });
            *state = OwnerState {
                basis: result.closing_basis,
                liabilities: result.closing_liabilities,
                losses: shareholder::carried(&result.losses),
                nondeductible: result.carried_nondeductible,
                loans: Vec::new(),
            };
            parts.push(sheet::partner(&result)?);
        }
        Ok((parts, liabilities))
    }

    /// Share each December 31 liability among the partners.
    fn liabilities(&mut self) -> Result<(Vec<LiabilityUse>, Vec<Cents>), CliError> {
        let owners = &self.setup.owners;
        let year_end: Vec<i128> = self
            .setup
            .units(self.end)
            .into_iter()
            .map(i128::from)
            .collect();
        let mut uses = Vec::new();
        let mut closing = vec![0; owners.len()];
        for row in self.ledger.liabilities.iter().filter(|row| row.net > 0) {
            let rule = self
                .facts
                .liabilities
                .iter()
                .find(|rule| rule.account == row.code);
            let (sharing, weights) = match rule.map(|rule| &rule.sharing) {
                Some(LiabilitySharing::Recourse { bearers }) => {
                    let weights = owners.iter().map(|owner| {
                        bearers
                            .iter()
                            .find(|bearer| bearer.owner == owner.id)
                            .map_or(0, |bearer| i128::from(bearer.units))
                    });
                    ("recourse", weights.collect())
                }
                Some(LiabilitySharing::Nonrecourse {}) => ("nonrecourse", year_end.clone()),
                Some(LiabilitySharing::Excluded { .. }) => ("excluded", vec![0; owners.len()]),
                None => {
                    self.unresolved.push(
                        Finding::new(
                            FindingKind::LiabilityUnclassified,
                            self.facts.year,
                            "Say how the partners share this December 31 liability: recourse with \
                             the partners who would have to pay, nonrecourse, or excluded. It is \
                             left out of basis until then.",
                        )
                        .account(&row.code)
                        .amount(row.net)?,
                    );
                    ("unclassified", vec![0; owners.len()])
                }
            };
            let shares = split(row.net, &weights);
            for (total, share) in closing.iter_mut().zip(&shares) {
                *total += share;
            }
            uses.push(LiabilityUse {
                account: row.code.clone(),
                name: row.name.clone(),
                balance_minor: minor(row.net)?,
                sharing,
                shares_minor: shares.into_iter().map(minor).collect::<Result<_, _>>()?,
            });
        }
        Ok((uses, closing))
    }
}

fn items(amounts: &BTreeMap<BasisItem, Cents>) -> Result<Vec<ItemAmount>, CliError> {
    amounts
        .iter()
        .map(|(item, amount)| {
            Ok(ItemAmount {
                item: *item,
                amount_minor: minor(*amount)?,
            })
        })
        .collect()
}

fn item_name(item: BasisItem) -> Result<String, CliError> {
    match serde_json::to_value(item) {
        Ok(serde_json::Value::String(name)) => Ok(name),
        _ => Err(invalid("unknown Schedule K-1 item")),
    }
}

/// A share as a percentage with six decimals.
fn percent(weight: i128, total: i128) -> String {
    let millionths = ratio(weight, 100_000_000, total);
    format!("{}.{:06}", millionths / 1_000_000, millionths % 1_000_000)
}
