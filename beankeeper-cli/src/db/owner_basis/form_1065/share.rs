//! Schedule K and Schedule K-1 amounts, for the partnership or one partner.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::{
    db::{
        owner_basis::{
            sheet::{BasisWorksheet, ItemAmount},
            terms::{BasisItem, BasisOwner, GuaranteedPaymentKind},
        },
        tax_facts::{
            cents::{Cents, minor},
            lines::{Line, Lines},
        },
    },
    error::CliError,
};

/// One amount in Part III of Schedule K-1. Deductions, expenses and
/// distributions are positive, as printed on the form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct K1Box {
    #[serde(rename = "box")]
    pub number: &'static str,
    /// Left out where the code depends on facts that are not recorded, such as
    /// the kind of charitable gift.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
    pub title: &'static str,
    pub amount_minor: i64,
}

/// Guaranteed payments as positive amounts.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Guaranteed {
    pub(super) services: Cents,
    pub(super) capital: Cents,
    /// Health insurance premiums, which count as payments for services.
    pub(super) health: Cents,
}

impl Guaranteed {
    pub(super) fn read(owner: &BasisOwner, worksheet: &BasisWorksheet) -> Self {
        let mut paid = Self::default();
        for payments in &owner.guaranteed_payments {
            let amount = worksheet
                .accounts
                .iter()
                .find(|row| row.account == payments.account)
                .map_or(0, |row| -Cents::from(row.net_minor));
            *match payments.kind {
                GuaranteedPaymentKind::Services => &mut paid.services,
                GuaranteedPaymentKind::Capital => &mut paid.capital,
                GuaranteedPaymentKind::HealthInsurance => &mut paid.health,
            } += amount;
        }
        paid
    }

    pub(super) const fn for_services(self) -> Cents {
        self.services + self.health
    }

    pub(super) const fn total(self) -> Cents {
        self.for_services() + self.capital
    }
}

/// Everything Schedule K reports, for the partnership or one partner.
#[derive(Debug, Clone, Default)]
pub(super) struct Share {
    /// Signed amounts by item, with income positive.
    items: BTreeMap<BasisItem, Cents>,
    pub(super) guaranteed: Guaranteed,
    pub(super) self_employment: Cents,
    pub(super) distributions: Cents,
    /// Decrease in the partner's share of liabilities.
    pub(super) relief: Cents,
}

/// A Schedule K line and the K-1 box it feeds.
struct Row {
    line: Option<&'static str>,
    number: &'static str,
    code: Option<&'static str>,
    title: &'static str,
    amount: Cents,
}

/// An item with its Schedule K line and its Schedule K-1 box, code and title.
type Place = (
    BasisItem,
    &'static str,
    &'static str,
    Option<&'static str>,
    &'static str,
);

const ACTIVITY_INCOME: &[Place] = &[
    (
        BasisItem::OrdinaryIncome,
        "1",
        "1",
        None,
        "Ordinary business income",
    ),
    (
        BasisItem::RentalRealEstate,
        "2",
        "2",
        None,
        "Net rental real estate income",
    ),
    (
        BasisItem::OtherRental,
        "3c",
        "3",
        None,
        "Other net rental income",
    ),
];

const OTHER_INCOME: &[Place] = &[
    (BasisItem::Interest, "5", "5", None, "Interest income"),
    (BasisItem::Dividends, "6a", "6a", None, "Ordinary dividends"),
    (BasisItem::Royalties, "7", "7", None, "Royalties"),
    (
        BasisItem::ShortTermCapitalGain,
        "8",
        "8",
        None,
        "Net short-term capital gain",
    ),
    (
        BasisItem::LongTermCapitalGain,
        "9a",
        "9a",
        None,
        "Net long-term capital gain",
    ),
    (
        BasisItem::Section1231Gain,
        "10",
        "10",
        None,
        "Net section 1231 gain",
    ),
    (BasisItem::OtherIncome, "11", "11", None, "Other income"),
];

const DEDUCTIONS: &[Place] = &[
    (
        BasisItem::Section179,
        "12",
        "12",
        None,
        "Section 179 deduction",
    ),
    (
        BasisItem::CharitableContributions,
        "13a or 13b",
        "13",
        None,
        "Charitable contributions",
    ),
    (
        BasisItem::InvestmentInterest,
        "13c",
        "13",
        Some("H"),
        "Investment interest expense",
    ),
    (
        BasisItem::Section59e2,
        "13d(2)",
        "13",
        Some("J"),
        "Section 59(e)(2) expenditures",
    ),
    (
        BasisItem::OtherDeductions,
        "13e",
        "13",
        None,
        "Other deductions",
    ),
];

impl Share {
    pub(super) fn new(items: &[ItemAmount], guaranteed: Guaranteed) -> Self {
        Self {
            items: items
                .iter()
                // Box 1 is already net of business interest.
                .filter(|row| row.item != BasisItem::BusinessInterest)
                .map(|row| (row.item, row.amount_minor.into()))
                .collect(),
            guaranteed,
            ..Self::default()
        }
    }

    /// Add one partner's amounts to the partnership's.
    pub(super) fn include(&mut self, partner: &Self) {
        self.guaranteed.services += partner.guaranteed.services;
        self.guaranteed.capital += partner.guaranteed.capital;
        self.guaranteed.health += partner.guaranteed.health;
        self.self_employment += partner.self_employment;
        self.distributions += partner.distributions;
        self.relief += partner.relief;
    }

    pub(super) fn amount(&self, item: BasisItem) -> Cents {
        self.items.get(&item).copied().unwrap_or_default()
    }

    pub(super) fn nondeductible(&self) -> Cents {
        -self.amount(BasisItem::NondeductibleExpenses) - self.amount(BasisItem::TaxExemptExpenses)
    }

    /// Schedule K-1 item L, current year net income.
    pub(super) fn capital_income(&self) -> Cents {
        self.items.values().sum()
    }

    /// Analysis of Net Income (Loss) per Return, line 1.
    pub(super) fn analysis(&self) -> Cents {
        self.items
            .iter()
            .filter(|(item, _)| in_analysis(**item))
            .map(|(_, amount)| *amount)
            .sum::<Cents>()
            + self.guaranteed.total()
            // Schedule K line 13e takes health insurance out again.
            - self.guaranteed.health
    }

    pub(super) fn schedule_k(&self) -> Result<Vec<Line>, CliError> {
        let mut lines = Lines::default();
        for row in self.rows() {
            match row.line {
                Some("1") => lines.add("1", row.title, row.amount)?,
                Some(line) => lines.detail(line, row.title, row.amount)?,
                None => (),
            }
        }
        Ok(lines.0)
    }

    pub(super) fn boxes(&self) -> Result<Vec<K1Box>, CliError> {
        self.rows()
            .into_iter()
            .filter(|row| row.amount != 0 || row.number == "1")
            .map(|row| {
                Ok(K1Box {
                    number: row.number,
                    code: row.code,
                    title: row.title,
                    amount_minor: minor(row.amount)?,
                })
            })
            .collect()
    }

    /// Every line in form order.
    fn rows(&self) -> Vec<Row> {
        let row = |line, number, code, title, amount| Row {
            line: Some(line),
            number,
            code,
            title,
            amount,
        };
        let paid = self.guaranteed;
        let mut rows = self.item_rows(ACTIVITY_INCOME, 1);
        rows.extend([
            row(
                "4a",
                "4a",
                None,
                "Guaranteed payments for services",
                paid.for_services(),
            ),
            row(
                "4b",
                "4b",
                None,
                "Guaranteed payments for capital",
                paid.capital,
            ),
            row("4c", "4c", None, "Total guaranteed payments", paid.total()),
        ]);
        rows.extend(self.item_rows(OTHER_INCOME, 1));
        rows.extend(self.item_rows(DEDUCTIONS, -1));
        rows.extend([
            row(
                "13e",
                "13",
                Some("M"),
                "Amounts paid for medical insurance",
                paid.health,
            ),
            row(
                "14a",
                "14",
                Some("A"),
                "Net earnings from self-employment",
                self.self_employment,
            ),
            row(
                "18a or 18b",
                "18",
                None,
                "Tax-exempt income",
                self.amount(BasisItem::TaxExemptIncome),
            ),
            row(
                "18c",
                "18",
                Some("C"),
                "Nondeductible expenses",
                self.nondeductible(),
            ),
            row("19a", "19", None, "Distributions", self.distributions),
            // Schedule K line 19a combines both kinds of box 19 money.
            row(
                "19a",
                "19",
                Some("D"),
                "Deemed distributions from a lower share of liabilities",
                self.relief,
            ),
            row(
                "21",
                "21",
                None,
                "Foreign taxes paid or accrued",
                -self.amount(BasisItem::ForeignTaxes),
            ),
        ]);
        rows
    }

    /// Rows of a table of items. Deductions use a sign of -1.
    fn item_rows(&self, places: &[Place], sign: Cents) -> Vec<Row> {
        places
            .iter()
            .map(|(item, line, number, code, title)| Row {
                line: Some(line),
                number,
                code: *code,
                title,
                amount: sign * self.amount(*item),
            })
            .collect()
    }
}

/// On Schedule K lines 1 through 13e or 21, which make up net income per
/// return.
pub(super) const fn in_analysis(item: BasisItem) -> bool {
    !item.is_nondeductible() && !item.is_tax_exempt() && !matches!(item, BasisItem::BookOnly)
}
