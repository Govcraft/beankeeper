//! Properties of the demo books, checked for every day of two years.
//!
//! The generators run against a recorder instead of a ledger, so these tests
//! exercise the real generation code for hundreds of anchors in milliseconds.
//! Database-backed checks for a few risky anchors live in `anchored`.

use std::cell::RefCell;
use std::collections::BTreeMap;

use beankeeper::types::{AccountType, CashClass, Currency, DebitOrCredit};
use chrono::{Datelike, NaiveDate};

use super::sink::{Account, Clearing, DemoSink, Document, Feature, Journal};
use super::tailored::tests::{INDUSTRIES, country_currencies, profile};
use super::{DemoAnchor, demo_features::BUDGET_ACCOUNT};
use crate::db::{
    amounts::PositiveMinorUnits, audit::setup::books::BookPurpose, companies::CompanySlug,
    counterparties::CounterpartyRole, documents::DocumentKind,
};
use crate::error::CliError;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Line {
    account: String,
    direction: DebitOrCredit,
    tax: Option<String>,
}

struct Posting {
    company: String,
    date: NaiveDate,
    currency: Currency,
    lines: Vec<Line>,
}

struct Allocation {
    payment: usize,
    on: NaiveDate,
    amount: i64,
}

struct OpenItem {
    company: String,
    kind: DocumentKind,
    number: String,
    amount: i64,
    issued: NaiveDate,
    due: NaiveDate,
    allocations: Vec<Allocation>,
}

/// Everything the generator asked for, keyed by company slug.
#[derive(Default)]
struct Recorded {
    accounts: BTreeMap<(String, String), AccountType>,
    functional: BTreeMap<String, Currency>,
    postings: Vec<Posting>,
    terms: Vec<u16>,
    documents: Vec<OpenItem>,
    budgets: Vec<(String, String, i32)>,
    /// Trades, prices, clearings and schedule starts.
    other_dates: Vec<(&'static str, NaiveDate)>,
}

#[derive(Default)]
struct Recorder(RefCell<Recorded>);

impl Recorder {
    fn push_posting(&self, posting: Posting) -> usize {
        let mut recorded = self.0.borrow_mut();
        recorded.postings.push(posting);
        recorded.postings.len() - 1
    }
}

impl DemoSink for Recorder {
    type Txn = usize;
    type Party = usize;
    type Doc = usize;

    fn company(&self, _: &CompanySlug, _: &str, _: Option<&str>) -> Result<(), CliError> {
        Ok(())
    }

    fn book_profile(
        &self,
        slug: &CompanySlug,
        _: BookPurpose,
        currency: Currency,
    ) -> Result<(), CliError> {
        self.0
            .borrow_mut()
            .functional
            .insert(slug.to_string(), currency);
        Ok(())
    }

    fn account(&self, slug: &CompanySlug, account: &Account<'_>) -> Result<(), CliError> {
        self.0
            .borrow_mut()
            .accounts
            .insert((slug.to_string(), account.code.into()), account.kind);
        Ok(())
    }

    fn cash_class(&self, _: &CompanySlug, _: &str, _: CashClass) -> Result<(), CliError> {
        Ok(())
    }

    fn post(&self, journal: &Journal<'_, usize>) -> Result<usize, CliError> {
        Ok(self.push_posting(Posting {
            company: journal.company.to_string(),
            date: journal.date,
            currency: journal.currency,
            lines: journal
                .entries
                .iter()
                .map(|entry| Line {
                    account: entry.account_code.clone(),
                    direction: entry.direction,
                    tax: entry.tax_category.clone(),
                })
                .collect(),
        }))
    }

    fn party(
        &self,
        _: &CompanySlug,
        _: &str,
        _: CounterpartyRole,
        terms_days: u16,
    ) -> Result<usize, CliError> {
        let mut recorded = self.0.borrow_mut();
        recorded.terms.push(terms_days);
        Ok(recorded.terms.len() - 1)
    }

    fn associate(&self, _: &CompanySlug, _: &usize, _: usize) -> Result<(), CliError> {
        Ok(())
    }

    fn issue(&self, slug: &CompanySlug, document: &Document<'_, usize>) -> Result<usize, CliError> {
        let company = slug.to_string();
        let (currency, terms) = {
            let recorded = self.0.borrow();
            (
                recorded
                    .functional
                    .get(&company)
                    .copied()
                    .unwrap_or(Currency::USD),
                recorded.terms[*document.party],
            )
        };
        let (debit, credit) = match document.kind {
            DocumentKind::Invoice => (document.control, document.account),
            DocumentKind::Bill => (document.account, document.control),
        };
        self.push_posting(Posting {
            company: company.clone(),
            date: document.issued,
            currency,
            lines: [
                (debit, DebitOrCredit::Debit),
                (credit, DebitOrCredit::Credit),
            ]
            .map(|(account, direction)| Line {
                account: account.into(),
                direction,
                tax: None,
            })
            .into(),
        });
        let mut recorded = self.0.borrow_mut();
        recorded.documents.push(OpenItem {
            company,
            kind: document.kind,
            number: document.number.into(),
            amount: document.amount.minor_units(),
            issued: document.issued,
            due: document.issued + chrono::Days::new(u64::from(terms)),
            allocations: Vec::new(),
        });
        Ok(recorded.documents.len() - 1)
    }

    fn allocate(
        &self,
        _: &CompanySlug,
        payment: usize,
        on: NaiveDate,
        document: &usize,
        amount: PositiveMinorUnits,
    ) -> Result<(), CliError> {
        self.0.borrow_mut().documents[*document]
            .allocations
            .push(Allocation {
                payment,
                on,
                amount: amount.minor_units(),
            });
        Ok(())
    }

    fn feature(&self, slug: &CompanySlug, feature: Feature<'_>) -> Result<(), CliError> {
        let mut recorded = self.0.borrow_mut();
        match feature {
            Feature::Budget { account, year, .. } => {
                recorded
                    .budgets
                    .push((slug.to_string(), account.into(), year));
            }
            Feature::Schedule(params) => recorded.other_dates.push(("schedule", params.start_date)),
            Feature::Buy(params) => recorded.other_dates.push(("buy", params.date)),
            Feature::Sell(params) => recorded.other_dates.push(("sell", params.date)),
            Feature::Price(params) => recorded.other_dates.push(("price", params.date)),
            Feature::Rule(_) | Feature::Security(_) => {}
        }
        Ok(())
    }

    fn clear(&self, _: &CompanySlug, _: usize, clearing: &Clearing<'_>) -> Result<(), CliError> {
        self.0
            .borrow_mut()
            .other_dates
            .push(("clearing", clearing.date));
        Ok(())
    }
}

/// This month, the previous month and the year to date, ending at the anchor.
fn windows(anchor: DemoAnchor) -> [(&'static str, NaiveDate, NaiveDate); 3] {
    let date = anchor.date();
    let month_start = anchor.month_day(0, 1);
    let previous_end = month_start.pred_opt().unwrap_or(month_start);
    let year_start = date.with_ordinal(1).unwrap_or(date);
    [
        ("this month", month_start, date),
        ("previous month", anchor.month_day(1, 1), previous_end),
        ("year to date", year_start, date),
    ]
}

impl Recorded {
    fn account_type(&self, company: &str, code: &str) -> Option<AccountType> {
        self.accounts
            .get(&(company.to_owned(), code.to_owned()))
            .copied()
    }

    fn has_activity(
        &self,
        company: &str,
        currency: Currency,
        kind: AccountType,
        (from, to): (NaiveDate, NaiveDate),
    ) -> bool {
        self.postings.iter().any(|posting| {
            posting.company == company
                && posting.currency == currency
                && (from..=to).contains(&posting.date)
                && posting
                    .lines
                    .iter()
                    .any(|line| self.account_type(company, &line.account) == Some(kind))
        })
    }

    /// Lines in the window whose tax category satisfies `matches`.
    fn tagged(
        &self,
        company: &str,
        (from, to): (NaiveDate, NaiveDate),
        matches: impl Fn(&str) -> bool,
    ) -> impl Iterator<Item = (&Posting, &Line)> {
        self.postings
            .iter()
            .filter(move |posting| {
                posting.company == company && (from..=to).contains(&posting.date)
            })
            .flat_map(|posting| posting.lines.iter().map(move |line| (posting, line)))
            .filter(move |(_, line)| line.tax.as_deref().is_some_and(&matches))
    }

    /// Generic properties every set of demo books must have.
    fn assert_books(&self, anchor: DemoAnchor, books: &[(&str, Currency)], mix: &[&str]) {
        let date = anchor.date();
        let dates = self
            .postings
            .iter()
            .map(|posting| ("posting", posting.date))
            .chain(self.documents.iter().flat_map(|document| {
                std::iter::once(("issue", document.issued)).chain(
                    document
                        .allocations
                        .iter()
                        .map(|allocation| ("allocation", allocation.on)),
                )
            }))
            .chain(self.other_dates.iter().copied());
        for (what, when) in dates {
            assert!(
                when <= date,
                "{date}: {what} dated {when} follows the anchor"
            );
        }
        for document in &self.documents {
            for allocation in &document.allocations {
                let paid = self.postings[allocation.payment].date;
                assert!(
                    document.issued <= allocation.on && document.issued <= paid,
                    "{date}: {} {} is paid before it is issued",
                    document.company,
                    document.number
                );
            }
        }
        for company in mix {
            self.assert_invoice_mix(company, date);
        }
        for &(company, currency) in books {
            for (period, from, to) in windows(anchor) {
                for kind in [AccountType::Revenue, AccountType::Expense] {
                    assert!(
                        self.has_activity(company, currency, kind, (from, to)),
                        "{date}: {company} has no {kind:?} activity for {period}"
                    );
                }
            }
        }
    }

    fn assert_invoice_mix(&self, company: &str, date: NaiveDate) {
        let mut states = Vec::new();
        for invoice in self.documents.iter().filter(|document| {
            document.company == company && document.kind == DocumentKind::Invoice
        }) {
            let paid: i64 = invoice
                .allocations
                .iter()
                .map(|allocation| allocation.amount)
                .sum();
            states.push(match paid {
                0 if invoice.due < date => "overdue",
                0 if invoice.due > date => "not yet due",
                0 => "due today",
                paid if paid == invoice.amount => "paid",
                _ => "partly paid",
            });
        }
        for state in ["paid", "partly paid", "overdue", "not yet due"] {
            assert!(
                states.contains(&state),
                "{date}: {company} has no {state} invoice: {states:?}"
            );
        }
    }

    /// Walkthrough tax, contractor and budget examples fall in the anchor's year.
    fn assert_walkthrough_tax_year(&self, anchor: DemoAnchor) {
        let date = anchor.date();
        let year = (date.with_ordinal(1).unwrap_or(date), date);
        for posting in &self.postings {
            if posting.lines.iter().any(|line| {
                line.tax
                    .as_deref()
                    .is_some_and(|tax| tax.starts_with("sched-c:"))
            }) {
                assert_eq!(
                    posting.date.year(),
                    date.year(),
                    "{date}: a Schedule C example on {} is outside the tax year",
                    posting.date
                );
            }
        }
        let consulting = "acme-consulting";
        // Gross receipts, contract labor, supplies and loan interest.
        for line in ["sched-c:1", "sched-c:11", "sched-c:22", "sched-c:16c"] {
            assert!(
                self.tagged(consulting, year, |tax| tax == line)
                    .next()
                    .is_some(),
                "{date}: Schedule C {line} is empty for the year to date"
            );
        }
        // Free-form tags on revenue and supplies, as before typed documents.
        for (company, tag) in [
            (consulting, "income"),
            (consulting, "supplies"),
            ("acme-products", "income"),
        ] {
            assert!(
                self.tagged(company, year, |tax| tax == tag)
                    .any(|(_, line)| line.direction
                        == if tag == "income" {
                            DebitOrCredit::Credit
                        } else {
                            DebitOrCredit::Debit
                        }),
                "{date}: {company} has no {tag} tag in the year to date"
            );
        }
        assert_eq!(
            self.budgets,
            [(consulting.into(), BUDGET_ACCOUNT.into(), date.year())],
            "{date}: the budget covers the anchor's year"
        );
        let [(_, month_start, _), _, (_, year_start, _)] = windows(anchor);
        for (period, from) in [("this month", month_start), ("year to date", year_start)] {
            assert!(
                self.postings.iter().any(|posting| {
                    posting.company == consulting
                        && (from..=date).contains(&posting.date)
                        && posting.lines.iter().any(|line| {
                            line.account == BUDGET_ACCOUNT && line.direction == DebitOrCredit::Debit
                        })
                }),
                "{date}: the budget shows no actual for {period}"
            );
        }
    }
}

fn record(generate: impl FnOnce(&Recorder) -> Result<(), CliError>) -> Result<Recorded, CliError> {
    let recorder = Recorder::default();
    generate(&recorder)?;
    Ok(recorder.0.into_inner())
}

/// Every day of 2027 and of the leap year 2028.
fn every_day() -> impl Iterator<Item = DemoAnchor> {
    NaiveDate::from_ymd_opt(2027, 1, 1)
        .into_iter()
        .flat_map(|first| first.iter_days())
        .take_while(|date| date.year() <= 2028)
        .map(DemoAnchor::new)
}

#[test]
fn every_day_covers_two_years_including_a_leap_day() {
    let days: Vec<_> = every_day().map(DemoAnchor::date).collect();
    assert_eq!(days.len(), 365 + 366);
    assert!(days.contains(&NaiveDate::from_ymd_opt(2028, 2, 29).unwrap_or_default()));
}

#[test]
fn walkthrough_requests_are_current_for_every_anchor() -> TestResult {
    let books = [
        ("acme-consulting", Currency::USD),
        ("acme-products", Currency::USD),
        ("personal", Currency::USD),
    ];
    for anchor in every_day() {
        let recorded = record(|sink| super::walkthrough(sink, anchor))?;
        recorded.assert_books(anchor, &books, &["acme-consulting"]);
        recorded.assert_walkthrough_tax_year(anchor);
    }
    Ok(())
}

#[test]
fn tailored_requests_are_current_for_every_anchor() -> TestResult {
    let currencies = country_currencies()?;
    let multi = profile(Currency::MXN, "general", &[Currency::USD, Currency::JPY])?;
    for (index, anchor) in every_day().enumerate() {
        // A multi-currency profile every day, and each country's currency and
        // each industry in turn.
        let primary = currencies[index % currencies.len()];
        let single = profile(primary, INDUSTRIES[index % INDUSTRIES.len()], &[])?;
        for (profile, primary) in [(&multi, Currency::MXN), (&single, primary)] {
            let recorded = record(|sink| super::tailored::generate(sink, profile, anchor))?;
            let books = [("demo-book-1", primary), ("demo-book-2", primary)];
            recorded.assert_books(anchor, &books, &["demo-book-2"]);
            assert!(
                books
                    .iter()
                    .all(|(book, _)| recorded.functional.get(*book) == Some(&primary)),
                "{}: every book records its functional currency",
                anchor.date()
            );
        }
    }
    Ok(())
}
