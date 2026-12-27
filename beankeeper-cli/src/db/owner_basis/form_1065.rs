//! Form 1065 page 1 and Schedules K, K-1, M-1 and M-2 from the posted ledger.
//!
//! Every figure starts from the owner basis worksheets, so a partner's
//! Schedule K-1 and outside basis always share the same income.

mod page;
mod share;

use chrono::NaiveDate;
use serde::Serialize;

use super::{
    BasisItem, BasisOwner, BasisSetup, BasisWorksheet, BasisYearFacts, Finding, FindingKind,
    OwnerResult, OwnerSheet, PartnerRole, TaxBooks,
    roll::{ownership_weights, percent},
};
use crate::{
    db::{
        companies::Company,
        tax_facts::{
            FactKey, FactYear,
            cents::{Cents, minor, split},
            invalid,
            lines::{Line, Lines},
        },
    },
    error::CliError,
};
use page::Page;
pub use page::{Form1065Line, PageSource};
pub use share::K1Box;
use share::{Guaranteed, Share, in_analysis};

const SOURCES: &[&str] = &[
    "https://www.irs.gov/pub/irs-prior/f1065--2025.pdf",
    "https://www.irs.gov/pub/irs-pdf/f1065.pdf",
    "https://www.irs.gov/pub/irs-pdf/f1065sk1.pdf",
    "https://www.irs.gov/instructions/i1065",
];

/// Schedule K-1 item L, on the tax basis.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CapitalAccount {
    pub beginning_minor: i64,
    pub contributed_minor: i64,
    pub net_income_minor: i64,
    pub other_change_minor: i64,
    pub distributions_minor: i64,
    pub ending_minor: i64,
}

/// Schedule K-1 item K1. Qualified nonrecourse financing counts as
/// nonrecourse.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LiabilityShares {
    pub nonrecourse_minor: i64,
    pub recourse_minor: i64,
}

impl LiabilityShares {
    fn read(worksheet: &BasisWorksheet, partner: usize) -> Result<Self, CliError> {
        let total = |sharing| {
            let shares = worksheet
                .liabilities
                .iter()
                .filter(|row| row.sharing == sharing)
                .filter_map(|row| row.shares_minor.get(partner));
            minor(shares.copied().map(Cents::from).sum())
        };
        Ok(Self {
            nonrecourse_minor: total("nonrecourse")?,
            recourse_minor: total("recourse")?,
        })
    }
}

/// One partner's Schedule K-1.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PartnerK1 {
    pub owner: FactKey,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<PartnerRole>,
    /// Item J: share of units on the first day of the tax year, or on admission
    /// for a partner who joined later, in percent.
    pub beginning_percent: String,
    /// Item J: share of units on December 31, or just before leaving for a
    /// partner who left earlier, in percent.
    pub ending_percent: String,
    /// Left out when the setup's opening shares have no recourse split.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub beginning_liabilities: Option<LiabilityShares>,
    /// Left out for a partner who left during the year.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ending_liabilities: Option<LiabilityShares>,
    pub capital: CapitalAccount,
    /// Part III. Boxes without an amount are left out.
    pub boxes: Vec<K1Box>,
}

impl PartnerK1 {
    /// Nothing to report, as for a partner who joins in a later year.
    fn is_empty(&self) -> bool {
        let none = Some(LiabilityShares::default());
        self.boxes.iter().all(|row| row.amount_minor == 0)
            && self.capital == CapitalAccount::default()
            && self.beginning_liabilities == none
            && self.ending_liabilities == none
    }
}

/// Form 1065 figures of one partnership for one calendar tax year.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Form1065 {
    pub year: FactYear,
    pub currency: &'static str,
    /// False while `unresolved` has entries. The figures are then provisional.
    pub complete: bool,
    /// Facts to settle for this year or an earlier tracked year.
    pub unresolved: Vec<Finding>,
    /// Points for the preparer that need no change here.
    pub notices: Vec<Finding>,
    /// Page 1, lines 1a through 23.
    pub page_1: Vec<Line>,
    /// Accounts and adjustments behind page 1.
    pub page_1_sources: Vec<PageSource>,
    pub schedule_k: Vec<Line>,
    /// Worksheet for Figuring Net Earnings (Loss) From Self-Employment.
    pub self_employment: Vec<Line>,
    /// Analysis of Net Income (Loss) per Return, line 1.
    pub net_income_per_return_minor: i64,
    pub schedule_m1: Vec<Line>,
    pub schedule_m2: Vec<Line>,
    /// Everyone who held units during the year or still has an amount to report.
    pub partners: Vec<PartnerK1>,
    pub sources: &'static [&'static str],
}

/// Compute one year's Form 1065 figures from the posted ledger.
///
/// # Errors
/// Returns a validation error without a partnership setup for the year, or
/// database errors.
pub fn form_1065(company: &Company<'_>, year: FactYear) -> Result<Form1065, CliError> {
    let books = TaxBooks::read(company)?;
    if !books.setup.entity.is_partnership() {
        return Err(invalid(
            "Form 1065 is for partnerships; this company's owner basis setup is an S corporation",
        ));
    }
    let worksheets = books.worksheets(company, year)?;
    let mut unresolved: Vec<Finding> = worksheets
        .iter()
        .flat_map(|worksheet| worksheet.unresolved.iter().cloned())
        .collect();
    let capital = capital_accounts(&books, &worksheets, &mut unresolved)?;
    let (worksheet, earlier) = worksheets
        .split_last()
        .ok_or_else(|| invalid("no tax year to compute"))?;
    Return {
        setup: &books.setup,
        facts: books.facts.get(&year),
        worksheet,
        previous: earlier.last(),
        capital,
        unresolved,
    }
    .compute()
}

/// One partner's capital movements for a year.
#[derive(Debug, Clone, Copy, Default)]
struct Capital {
    beginning: Cents,
    contributed: Cents,
    income: Cents,
    other: Cents,
    distributed: Cents,
}

impl Capital {
    const fn ending(self) -> Cents {
        self.beginning + self.contributed + self.income + self.other - self.distributed
    }

    fn sheet(self) -> Result<CapitalAccount, CliError> {
        Ok(CapitalAccount {
            beginning_minor: minor(self.beginning)?,
            contributed_minor: minor(self.contributed)?,
            net_income_minor: minor(self.income)?,
            other_change_minor: minor(self.other)?,
            distributions_minor: minor(self.distributed)?,
            ending_minor: minor(self.ending())?,
        })
    }
}

fn opening_capital(owner: &BasisOwner) -> Cents {
    owner.opening_capital_minor.map_or_else(
        || Cents::from(owner.opening_basis_minor) - Cents::from(owner.opening_liabilities_minor),
        Cents::from,
    )
}

fn contributed(owner: &BasisOwner, sheet: &OwnerSheet) -> Cents {
    let posted: Cents = sheet
        .movements
        .iter()
        .filter(|row| owner.contribution_accounts.contains(&row.account))
        .map(|row| Cents::from(row.amount_minor))
        .sum();
    // The worksheet already reports a debit balance as unresolved.
    posted.max(0)
}

fn distributed(sheet: &OwnerSheet) -> Cents {
    match sheet.result {
        OwnerResult::Partner {
            distribution_minor, ..
        } => distribution_minor.into(),
        OwnerResult::Shareholder { .. } => 0,
    }
}

/// Roll the tax capital accounts forward and return the last year's.
fn capital_accounts(
    books: &TaxBooks,
    worksheets: &[BasisWorksheet],
    unresolved: &mut Vec<Finding>,
) -> Result<Vec<Capital>, CliError> {
    let owners = &books.setup.owners;
    let mut balances: Vec<Cents> = owners.iter().map(opening_capital).collect();
    let mut accounts = Vec::new();
    for worksheet in worksheets {
        let facts = books.facts.get(&worksheet.year);
        accounts.clear();
        for ((owner, sheet), balance) in owners.iter().zip(&worksheet.owners).zip(&mut balances) {
            let change = facts.and_then(|facts| facts.owner(&owner.id));
            if let Some(row) = change
                && row.capital_minor.is_none()
            {
                let basis = Cents::from(row.acquired_minor) + Cents::from(row.other_increase_minor)
                    - Cents::from(row.other_decrease_minor);
                unresolved.push(
                    Finding::new(
                        FindingKind::CapitalChange,
                        worksheet.year,
                        "This partner has an owner adjustment without `capital_minor`. Record how \
                         the tax capital account changes, or 0 when it does not. The amount is \
                         the change in basis.",
                    )
                    .owner(&owner.id)
                    .amount(basis)?,
                );
            }
            let account = Capital {
                beginning: *balance,
                contributed: contributed(owner, sheet),
                income: Share::new(&sheet.items, Guaranteed::default()).capital_income(),
                other: change
                    .and_then(|row| row.capital_minor)
                    .map_or(0, Cents::from),
                distributed: distributed(sheet),
            };
            *balance = account.ending();
            accounts.push(account);
        }
    }
    Ok(accounts)
}

/// Inputs of the reported year.
struct Return<'a> {
    setup: &'a BasisSetup,
    facts: Option<&'a BasisYearFacts>,
    worksheet: &'a BasisWorksheet,
    previous: Option<&'a BasisWorksheet>,
    /// In the order of the setup's owners.
    capital: Vec<Capital>,
    unresolved: Vec<Finding>,
}

impl Return<'_> {
    fn compute(mut self) -> Result<Form1065, CliError> {
        let page = Page::read(self.setup, self.facts, self.worksheet, &mut self.unresolved)?;
        let mut partners: Vec<Share> = self
            .setup
            .owners
            .iter()
            .zip(&self.worksheet.owners)
            .map(|(owner, sheet)| {
                let guaranteed = Guaranteed::read(owner, self.worksheet);
                let mut share = Share::new(&sheet.items, guaranteed);
                share.distributions = distributed(sheet);
                share.relief = relief(sheet);
                share
            })
            .collect();
        let self_employment = self.self_employment(&page, &mut partners)?;
        let mut business = Share::new(&self.worksheet.schedule_k, Guaranteed::default());
        for partner in &partners {
            business.include(partner);
        }
        self.check_roles();
        let mut notices = self.worksheet.notices.clone();
        self.note_openings(&mut notices)?;
        let schedules = self.partners(&partners, &mut notices)?;
        Ok(Form1065 {
            year: self.worksheet.year,
            currency: self.worksheet.currency,
            page_1: page.lines()?,
            schedule_k: business.schedule_k()?,
            self_employment,
            net_income_per_return_minor: minor(business.analysis())?,
            schedule_m1: self.schedule_m1(&business)?,
            schedule_m2: self.schedule_m2(&business)?,
            partners: schedules,
            page_1_sources: page.sources,
            complete: self.unresolved.is_empty(),
            unresolved: self.unresolved,
            notices,
            sources: SOURCES,
        })
    }

    fn check_roles(&mut self) {
        for owner in self.setup.owners.iter().filter(|row| row.role.is_none()) {
            self.unresolved.push(
                Finding::new(
                    FindingKind::PartnerRole,
                    self.worksheet.year,
                    "Set this partner's `role` in the setup: general, limited or not_individual. \
                     Self-employment earnings are left out until then.",
                )
                .owner(&owner.id),
            );
        }
    }

    fn note_openings(&self, notices: &mut Vec<Finding>) -> Result<(), CliError> {
        let year = self.worksheet.year;
        for owner in &self.setup.owners {
            if owner.opening_capital_minor.is_none() && owner.opening_basis_minor != 0 {
                notices.push(
                    Finding::new(
                        FindingKind::OpeningCapital,
                        year,
                        "The opening tax capital is taken as the opening basis less the share of \
                         liabilities. Set `opening_capital_minor` when the prior Schedule K-1 \
                         item L shows another amount.",
                    )
                    .owner(&owner.id)
                    .amount(opening_capital(owner))?,
                );
            }
            if self.previous.is_none() && owner.opening_liabilities_minor != 0 {
                notices.push(
                    Finding::new(
                        FindingKind::OpeningLiabilities,
                        year,
                        "Take the beginning recourse and nonrecourse shares from the prior \
                         Schedule K-1 item K1. The setup holds only their total.",
                    )
                    .owner(&owner.id)
                    .amount(owner.opening_liabilities_minor.into())?,
                );
            }
        }
        Ok(())
    }

    /// Fill in each partner's box 14 and return the partnership's worksheet.
    fn self_employment(&self, page: &Page, partners: &mut [Share]) -> Result<Vec<Line>, CliError> {
        let total = |item| -> Cents { partners.iter().map(|partner| partner.amount(item)).sum() };
        let ordinary = total(BasisItem::OrdinaryIncome);
        let rental = total(BasisItem::OtherRental);
        // Gains and losses on business property are not self-employment income.
        let property = page.amount(Form1065Line::Form4797);
        let combined = ordinary + rental - property.min(0);
        let earnings = combined - property.max(0);
        let property_shares = split(property, &self.ordinary_weights(partners)?);

        let mut excluded = 0;
        let (mut paid, mut unearned) = (0, 0);
        for ((owner, partner), property) in self
            .setup
            .owners
            .iter()
            .zip(partners.iter_mut())
            .zip(property_shares)
        {
            let share = partner.amount(BasisItem::OrdinaryIncome)
                + partner.amount(BasisItem::OtherRental)
                - property;
            let guaranteed = partner.guaranteed;
            let (earned, services) = match owner.role {
                Some(PartnerRole::General) => (share, guaranteed.total()),
                Some(PartnerRole::Limited) => (0, guaranteed.for_services()),
                Some(PartnerRole::NotIndividual) | None => (0, 0),
            };
            partner.self_employment = earned + services;
            excluded += share - earned;
            paid += guaranteed.total();
            unearned += guaranteed.total() - services;
        }

        let mut lines = Lines::default();
        lines.add("1a", "Ordinary business income", ordinary)?;
        lines.detail("1c", "Other net rental income", rental)?;
        lines.detail("1d", "Net loss from Form 4797", (-property).max(0))?;
        lines.add("1e", "Combine lines 1a through 1d", combined)?;
        lines.detail("2", "Net gain from Form 4797", property.max(0))?;
        lines.add("3a", "Earnings before partner exclusions", earnings)?;
        lines.detail(
            "3b",
            "Part allocated to limited partners and partners who are not individuals",
            excluded,
        )?;
        lines.add("3c", "Subtract line 3b from line 3a", earnings - excluded)?;
        lines.add("4a", "Guaranteed payments to partners", paid)?;
        lines.detail(
            "4b",
            "Part paid to limited partners for capital and to partners who are not individuals",
            unearned,
        )?;
        lines.add("4c", "Subtract line 4b from line 4a", paid - unearned)?;
        lines.add(
            "5",
            "Net earnings from self-employment",
            earnings - excluded + paid - unearned,
        )?;
        Ok(lines.0)
    }

    /// First and last day of the tax year.
    fn days(&self) -> Result<(NaiveDate, NaiveDate), CliError> {
        let (january, end) = self.worksheet.year.range()?;
        Ok((self.setup.first_day(january, end), end))
    }

    /// Weights that share a part of page 1 income: the recorded allocation of
    /// ordinary income when it gives a usable ratio, or the units held.
    fn ordinary_weights(&self, partners: &[Share]) -> Result<Vec<i128>, CliError> {
        let allocated = self
            .facts
            .into_iter()
            .flat_map(|facts| &facts.allocations)
            .any(|row| row.item == BasisItem::OrdinaryIncome);
        if allocated {
            let shares: Vec<Cents> = partners
                .iter()
                .map(|partner| partner.amount(BasisItem::OrdinaryIncome))
                .collect();
            let total: Cents = shares.iter().sum();
            if total != 0 && shares.iter().all(|share| share * total >= 0) {
                return Ok(shares.into_iter().map(Cents::abs).collect());
            }
        }
        let (first, end) = self.days()?;
        ownership_weights(self.setup, first, end)
    }

    fn schedule_m1(&self, business: &Share) -> Result<Vec<Line>, CliError> {
        let mut books = 0;
        let (mut unrecorded_income, mut book_expenses) = (0, 0);
        let (mut book_income, mut exempt, mut unrecorded_deductions) = (0, 0, 0);
        for row in &self.worksheet.accounts {
            let net = Cents::from(row.net_minor);
            let nondeductible = Cents::from(row.nondeductible_minor);
            books += net;
            book_expenses -= nondeductible;
            let rest = net - nondeductible;
            if row.item == BasisItem::TaxExemptIncome {
                exempt += rest;
            } else if row.item == BasisItem::BookOnly && rest > 0 {
                book_income += rest;
            } else if !in_analysis(row.item) {
                book_expenses -= rest;
            }
        }
        for row in self.facts.into_iter().flat_map(|facts| &facts.adjustments) {
            let amount = Cents::from(row.amount_minor);
            if !in_analysis(row.item) {
                continue;
            }
            if amount > 0 {
                unrecorded_income += amount;
            } else {
                unrecorded_deductions -= amount;
            }
        }
        // Health insurance was deducted in the books and on Schedule K alike.
        let guaranteed = business.guaranteed.total() - business.guaranteed.health;
        let increases = books + unrecorded_income + guaranteed + book_expenses;
        let decreases = exempt + book_income + unrecorded_deductions;

        let mut lines = Lines::default();
        lines.add("1", "Net income per books", books)?;
        lines.detail(
            "2",
            "Income on Schedule K not recorded on books",
            unrecorded_income,
        )?;
        lines.detail(
            "3",
            "Guaranteed payments (other than health insurance)",
            guaranteed,
        )?;
        lines.detail(
            "4",
            "Expenses recorded on books not on Schedule K",
            book_expenses,
        )?;
        lines.add("5", "Add lines 1 through 4", increases)?;
        lines.detail(
            "6",
            "Income recorded on books not on Schedule K",
            exempt + book_income,
        )?;
        lines.detail("6a", "Tax-exempt part of line 6", exempt)?;
        lines.detail(
            "7",
            "Deductions on Schedule K not charged against book income",
            unrecorded_deductions,
        )?;
        lines.add("8", "Add lines 6 and 7", decreases)?;
        lines.add("9", "Income per return", increases - decreases)?;
        Ok(lines.0)
    }

    fn schedule_m2(&self, business: &Share) -> Result<Vec<Line>, CliError> {
        let total =
            |field: fn(&Capital) -> Cents| -> Cents { self.capital.iter().map(field).sum() };
        let beginning = total(|row| row.beginning);
        let contributed = total(|row| row.contributed);
        let distributed = total(|row| row.distributed);
        let income = business.analysis();
        let increases = business.amount(BasisItem::TaxExemptIncome)
            + business.guaranteed.health
            + total(|row| row.other.max(0));
        let decreases = business.guaranteed.total()
            + business.nondeductible()
            + total(|row| (-row.other).max(0));
        let before = beginning + contributed + income + increases;

        let mut lines = Lines::default();
        lines.add("1", "Balance at beginning of year", beginning)?;
        lines.add("2", "Capital contributed", contributed)?;
        lines.add("3", "Net income", income)?;
        lines.detail(
            "4",
            "Other increases: tax-exempt income, partner health insurance, capital changes",
            increases,
        )?;
        lines.add("5", "Add lines 1 through 4", before)?;
        lines.add("6", "Distributions", distributed)?;
        lines.detail(
            "7",
            "Other decreases: guaranteed payments, nondeductible expenses, capital changes",
            decreases,
        )?;
        lines.add("8", "Add lines 6 and 7", distributed + decreases)?;
        lines.add(
            "9",
            "Balance at end of year",
            before - distributed - decreases,
        )?;
        Ok(lines.0)
    }

    fn partners(
        &self,
        shares: &[Share],
        notices: &mut Vec<Finding>,
    ) -> Result<Vec<PartnerK1>, CliError> {
        let (first, end) = self.days()?;
        let held = |date: NaiveDate, index: usize| {
            let units = self.setup.units(date);
            percent(
                units[index].into(),
                units.iter().copied().map(i128::from).sum(),
            )
        };
        let mut partners = Vec::new();
        for (index, ((owner, share), capital)) in self
            .setup
            .owners
            .iter()
            .zip(shares)
            .zip(&self.capital)
            .enumerate()
        {
            let beginning_liabilities = match self.previous {
                Some(previous) => Some(LiabilityShares::read(previous, index)?),
                None => (owner.opening_liabilities_minor == 0).then(LiabilityShares::default),
            };
            let days_held = owner.days_held(first, end);
            let (admitted, left) = days_held.unwrap_or((first, end));
            let ending_liabilities = if left == end {
                Some(LiabilityShares::read(self.worksheet, index)?)
            } else {
                notices.push(
                    Finding::new(
                        FindingKind::DepartureLiabilities,
                        self.worksheet.year,
                        "This partner left during the year. Enter the share of liabilities \
                         immediately before leaving in item K1, because the ledger has shares at \
                         year end only.",
                    )
                    .owner(&owner.id),
                );
                None
            };
            let partner = PartnerK1 {
                owner: owner.id.clone(),
                name: owner.name.clone(),
                role: owner.role,
                beginning_percent: held(admitted, index),
                ending_percent: held(left, index),
                beginning_liabilities,
                ending_liabilities,
                capital: capital.sheet()?,
                boxes: share.boxes()?,
            };
            if days_held.is_some() || !partner.is_empty() {
                partners.push(partner);
            }
        }
        Ok(partners)
    }
}

/// Worksheet line 9c, the decrease in the partner's share of liabilities.
fn relief(sheet: &OwnerSheet) -> Cents {
    sheet
        .lines
        .iter()
        .find(|row| row.line == "9c")
        .map_or(0, |row| row.amount_minor.into())
}
