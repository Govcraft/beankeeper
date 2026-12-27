//! Page 1 of Form 1065: ordinary business income and deductions by line.

use std::collections::BTreeMap;

use beankeeper::types::{AccountCode, AccountType};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    db::{
        owner_basis::{
            sheet::{BasisWorksheet, Finding, FindingKind},
            terms::{BasisItem, BasisSetup, BasisYearFacts},
        },
        tax_facts::{
            cents::{Cents, minor},
            lines::{Line, Lines},
        },
    },
    error::CliError,
};

/// Input line on page 1 of Form 1065, the same in 2025 and 2026.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[schemars(
    description = "Form 1065 page 1 line: `1a` gross receipts or sales, `1b` returns and allowances, `2` cost of goods sold, `4` ordinary income from other partnerships, estates and trusts, `5` net farm profit, `6` net gain from Form 4797, `7` other income, `9` salaries and wages (other than to partners), `11` repairs and maintenance, `12` bad debts, `13` rent, `14` taxes and licenses, `15` interest, `16a` depreciation, `17` depletion, `18` retirement plans, `19` employee benefit programs, `20` energy efficient commercial buildings deduction or `21` other deductions. Line 10 comes from each partner's `guaranteed_payments`."
)]
pub enum Form1065Line {
    #[serde(rename = "1a")]
    GrossReceipts,
    #[serde(rename = "1b")]
    Returns,
    #[serde(rename = "2")]
    CostOfGoodsSold,
    #[serde(rename = "4")]
    OtherPartnerships,
    #[serde(rename = "5")]
    Farm,
    #[serde(rename = "6")]
    Form4797,
    #[serde(rename = "7")]
    OtherIncome,
    #[serde(rename = "9")]
    Wages,
    /// Set only from the partners' guaranteed payment accounts.
    #[serde(rename = "10", skip_deserializing)]
    GuaranteedPayments,
    #[serde(rename = "11")]
    Repairs,
    #[serde(rename = "12")]
    BadDebts,
    #[serde(rename = "13")]
    Rent,
    #[serde(rename = "14")]
    Taxes,
    #[serde(rename = "15")]
    Interest,
    #[serde(rename = "16a")]
    Depreciation,
    #[serde(rename = "17")]
    Depletion,
    #[serde(rename = "18")]
    RetirementPlans,
    #[serde(rename = "19")]
    EmployeeBenefits,
    #[serde(rename = "20")]
    EnergyEfficientBuildings,
    #[serde(rename = "21")]
    OtherDeductions,
}

impl Form1065Line {
    /// The number printed on the form.
    pub(crate) const fn number(self) -> &'static str {
        match self {
            Self::GrossReceipts => "1a",
            Self::Returns => "1b",
            Self::CostOfGoodsSold => "2",
            Self::OtherPartnerships => "4",
            Self::Farm => "5",
            Self::Form4797 => "6",
            Self::OtherIncome => "7",
            Self::Wages => "9",
            Self::GuaranteedPayments => "10",
            Self::Repairs => "11",
            Self::BadDebts => "12",
            Self::Rent => "13",
            Self::Taxes => "14",
            Self::Interest => "15",
            Self::Depreciation => "16a",
            Self::Depletion => "17",
            Self::RetirementPlans => "18",
            Self::EmployeeBenefits => "19",
            Self::EnergyEfficientBuildings => "20",
            Self::OtherDeductions => "21",
        }
    }
}

const OTHER_INCOME: [(Form1065Line, &str); 4] = [
    (
        Form1065Line::OtherPartnerships,
        "Ordinary income from other partnerships, estates, and trusts",
    ),
    (Form1065Line::Farm, "Net farm profit"),
    (Form1065Line::Form4797, "Net gain from Form 4797"),
    (Form1065Line::OtherIncome, "Other income"),
];

const DEDUCTIONS: [(Form1065Line, &str); 13] = [
    (Form1065Line::Wages, "Salaries and wages"),
    (
        Form1065Line::GuaranteedPayments,
        "Guaranteed payments to partners",
    ),
    (Form1065Line::Repairs, "Repairs and maintenance"),
    (Form1065Line::BadDebts, "Bad debts"),
    (Form1065Line::Rent, "Rent"),
    (Form1065Line::Taxes, "Taxes and licenses"),
    (Form1065Line::Interest, "Interest"),
    (Form1065Line::Depreciation, "Depreciation"),
    (Form1065Line::Depletion, "Depletion"),
    (Form1065Line::RetirementPlans, "Retirement plans"),
    (Form1065Line::EmployeeBenefits, "Employee benefit programs"),
    (
        Form1065Line::EnergyEfficientBuildings,
        "Energy efficient commercial buildings deduction",
    ),
    (Form1065Line::OtherDeductions, "Other deductions"),
];

/// One account or adjustment behind a page 1 line. It doubles as the statement
/// that line 21 asks for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PageSource {
    pub line: Form1065Line,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountCode>,
    /// Account name, or the note of a year adjustment.
    pub title: String,
    /// Tax amount after the nondeductible part: income positive, deductions
    /// negative.
    pub amount_minor: i64,
}

/// Page 1 with the postings behind it.
pub(super) struct Page {
    pub(super) sources: Vec<PageSource>,
    amounts: BTreeMap<Form1065Line, Cents>,
}

impl Page {
    pub(super) fn read(
        setup: &BasisSetup,
        facts: Option<&BasisYearFacts>,
        worksheet: &BasisWorksheet,
        unresolved: &mut Vec<Finding>,
    ) -> Result<Self, CliError> {
        let mut page = Self {
            sources: Vec::new(),
            amounts: BTreeMap::new(),
        };
        let year = worksheet.year;
        for row in worksheet
            .accounts
            .iter()
            .filter(|row| row.item.is_ordinary())
        {
            let amount = Cents::from(row.net_minor) - Cents::from(row.nondeductible_minor);
            let assigned = if setup.pays_guaranteed(&row.account) {
                Some(Form1065Line::GuaranteedPayments)
            } else {
                assigned(
                    row.item,
                    setup.treatment(&row.account).and_then(|rule| rule.line),
                )
            };
            if assigned.is_none() && amount != 0 {
                unresolved.push(
                    Finding::new(
                        FindingKind::LineUnassigned,
                        year,
                        "This account has no Form 1065 line. Set `line` on its account treatment \
                         in the setup. Until then revenue counts on line 7 and expenses on \
                         line 21.",
                    )
                    .account(&row.account)
                    .amount(amount)?,
                );
            }
            let line = assigned.unwrap_or(if row.kind == AccountType::Revenue {
                Form1065Line::OtherIncome
            } else {
                Form1065Line::OtherDeductions
            });
            page.add(line, Some(row.account.clone()), row.name.clone(), amount)?;
        }
        for row in facts.into_iter().flat_map(|facts| &facts.adjustments) {
            if !row.item.is_ordinary() {
                continue;
            }
            let amount = Cents::from(row.amount_minor);
            let assigned = assigned(row.item, row.line);
            if assigned.is_none() {
                unresolved.push(
                    Finding::new(
                        FindingKind::LineUnassigned,
                        year,
                        format!(
                            "The adjustment {:?} has no Form 1065 line. Set its `line` in the \
                             year's facts. Until then income counts on line 7 and deductions on \
                             line 21.",
                            row.note
                        ),
                    )
                    .amount(amount)?,
                );
            }
            let line = assigned.unwrap_or(if amount > 0 {
                Form1065Line::OtherIncome
            } else {
                Form1065Line::OtherDeductions
            });
            page.add(line, None, row.note.clone(), amount)?;
        }
        page.sources.sort_by_key(|row| row.line);
        Ok(page)
    }

    fn add(
        &mut self,
        line: Form1065Line,
        account: Option<AccountCode>,
        title: String,
        amount: Cents,
    ) -> Result<(), CliError> {
        if amount == 0 {
            return Ok(());
        }
        *self.amounts.entry(line).or_default() += amount;
        self.sources.push(PageSource {
            line,
            account,
            title,
            amount_minor: minor(amount)?,
        });
        Ok(())
    }

    /// Signed total of one line, with income positive.
    pub(super) fn amount(&self, line: Form1065Line) -> Cents {
        self.amounts.get(&line).copied().unwrap_or_default()
    }

    /// Lines 1a through 23. Lines without an amount are left out, except
    /// totals.
    pub(super) fn lines(&self) -> Result<Vec<Line>, CliError> {
        let mut lines = Lines::default();
        let receipts = self.amount(Form1065Line::GrossReceipts);
        let returns = -self.amount(Form1065Line::Returns);
        let goods = -self.amount(Form1065Line::CostOfGoodsSold);
        lines.add("1a", "Gross receipts or sales", receipts)?;
        lines.detail("1b", "Less returns and allowances", returns)?;
        lines.add("1c", "Balance", receipts - returns)?;
        lines.detail("2", "Cost of goods sold", goods)?;
        let mut income = receipts - returns - goods;
        lines.add("3", "Gross profit", income)?;
        for (line, title) in OTHER_INCOME {
            lines.detail(line.number(), title, self.amount(line))?;
            income += self.amount(line);
        }
        lines.add("8", "Total income", income)?;
        let mut deductions = 0;
        for (line, title) in DEDUCTIONS {
            lines.detail(line.number(), title, -self.amount(line))?;
            // Depreciation inside cost of goods sold is posted there, so 16b
            // is empty.
            if line == Form1065Line::Depreciation {
                lines.detail("16c", title, -self.amount(line))?;
            }
            deductions -= self.amount(line);
        }
        lines.add("22", "Total deductions", deductions)?;
        lines.add("23", "Ordinary business income", income - deductions)?;
        Ok(lines.0)
    }
}

fn assigned(item: BasisItem, line: Option<Form1065Line>) -> Option<Form1065Line> {
    line.or((item == BasisItem::BusinessInterest).then_some(Form1065Line::Interest))
}
