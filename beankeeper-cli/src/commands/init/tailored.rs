//! Synthetic journals for a validated interview.

use beankeeper::{
    error::BeanError,
    types::{AccountType, CashClass, Currency, Money, NonNegativeMoney, PositiveMoney},
};
use chrono::NaiveDate;

use super::{
    cr_amount, dr_amount,
    sink::{Account, DemoSink, Document, Feature, Journal},
};
use crate::{
    db::{
        amounts::PositiveMinorUnits,
        audit::setup::books::BookPurpose,
        companies::CompanySlug,
        counterparties::CounterpartyRole,
        documents::DocumentKind,
        investments::{BuyParams, PriceParams, SecurityParams},
    },
    demo::{
        CompanyKind, DemoAccountKind, DemoAnchor, DemoBookProfile, DemoIndustry, DemoProfile,
        WorkShape,
    },
    error::CliError,
};

/// Receivable and payable control accounts in business books.
const RECEIVABLES: &str = "1100";
const PAYABLES: &str = "2100";
/// Net payment terms given to every fictional customer and vendor.
const TERMS_DAYS: u16 = 30;

/// Request the books for a profile. What is requested depends only on the
/// profile and the anchor.
pub(super) fn generate<S: DemoSink>(
    sink: &S,
    profile: &DemoProfile,
    anchor: DemoAnchor,
) -> Result<(), CliError> {
    let generator = Generator { sink, anchor };
    let mut books = Vec::new();
    for (index, choices) in profile.books().iter().enumerate() {
        let number = index + 1;
        let slug: CompanySlug = format!("demo-book-{number}").parse()?;
        sink.company(&slug, &choices.kind.name(number), None)?;
        // A real setup records the purpose and functional currency. Without
        // them, a book with several currencies cannot issue documents.
        sink.book_profile(&slug, choices.kind.purpose(), profile.primary_currency())?;
        let scenario = Scenario::for_book(profile.work_shape(), choices.kind, choices.industry);
        let parties = generator.parties(&slug, &scenario)?;
        for currency in profile.currencies() {
            let book = Book {
                generator: &generator,
                slug: &slug,
                currency,
            };
            let cash = book.seed_currency(profile, choices, &scenario, &parties)?;
            if currency == profile.primary_currency() {
                books.push(PrimaryBook {
                    slug: slug.clone(),
                    kind: choices.kind,
                    cash,
                });
            }
        }
    }
    if profile.features().include_owner_draws {
        generator.draws(&books, profile.primary_currency())?;
    }
    Ok(())
}

impl CompanyKind {
    fn name(self, number: usize) -> String {
        match self {
            Self::Personal => format!("Fictional Household {number}"),
            Self::SoleProprietorship => format!("Fictional Juniper Workshop {number}"),
            Self::Llc => format!("Fictional Moonfern Studio {number} LLC"),
            Self::Corporation => format!("Fictional Copper Finch {number} Inc"),
        }
    }

    const fn purpose(self) -> BookPurpose {
        match self {
            Self::Personal => BookPurpose::Personal,
            Self::SoleProprietorship | Self::Llc | Self::Corporation => BookPurpose::Business,
        }
    }

    const fn equity_activity(self) -> &'static str {
        match self {
            Self::Personal => "Owner Contributions",
            Self::SoleProprietorship | Self::Llc => "Owner Draws",
            Self::Corporation => "Shareholder Distributions",
        }
    }
}

impl DemoAccountKind {
    const fn name(self) -> &'static str {
        match self {
            Self::Checking => "Sample Checking",
            Self::Savings => "Sample Savings",
            Self::CreditCard => "Sample Credit Card",
            Self::PaymentApp => "Sample Payment App",
            Self::Loan => "Sample Loan",
            Self::Investment => "Sample Brokerage",
            Self::Cash => "Sample Cash",
        }
    }

    const fn account_type(self) -> AccountType {
        match self {
            Self::CreditCard | Self::Loan => AccountType::Liability,
            _ => AccountType::Asset,
        }
    }

    const fn cash_class(self) -> CashClass {
        match self {
            Self::Checking | Self::Savings | Self::PaymentApp | Self::Cash => CashClass::Cash,
            Self::CreditCard | Self::Loan | Self::Investment => CashClass::NonCash,
        }
    }

    const fn is_cash_source(self) -> bool {
        matches!(self, Self::Checking | Self::Cash)
    }
}

struct Generator<'a, S> {
    sink: &'a S,
    anchor: DemoAnchor,
}

struct PrimaryBook {
    slug: CompanySlug,
    kind: CompanyKind,
    cash: String,
}

/// The fictional customer (or payer) and vendor linked to a book's activity.
struct Parties<P> {
    customer: P,
    vendor: P,
}

impl<S: DemoSink> Generator<'_, S> {
    fn parties(
        &self,
        slug: &CompanySlug,
        scenario: &Scenario,
    ) -> Result<Parties<S::Party>, CliError> {
        Ok(Parties {
            customer: self.sink.party(
                slug,
                scenario.customer,
                CounterpartyRole::Customer,
                TERMS_DAYS,
            )?,
            vendor: self
                .sink
                .party(slug, scenario.vendor, CounterpartyRole::Vendor, TERMS_DAYS)?,
        })
    }

    fn draws(&self, books: &[PrimaryBook], currency: Currency) -> Result<(), CliError> {
        let Some(household) = books.iter().find(|book| book.kind == CompanyKind::Personal) else {
            return Ok(());
        };
        let receiving = Book {
            generator: self,
            slug: &household.slug,
            currency,
        };
        for company in books
            .iter()
            .filter(|book| book.kind != CompanyKind::Personal)
        {
            let sending = Book {
                generator: self,
                slug: &company.slug,
                currency,
            };
            let amount = sending.amount(475)?;
            let date = self.anchor.month_day(0, 25);
            let (outgoing, incoming) = if company.kind == CompanyKind::Corporation {
                (
                    "Fictional shareholder distribution",
                    "Fictional shareholder distribution received",
                )
            } else {
                ("Fictional owner draw", "Fictional owner draw received")
            };
            let id = sending.post(date, outgoing, ("3100", &company.cash), amount, None)?;
            receiving.post(date, incoming, (&household.cash, "3100"), amount, Some(id))?;
        }
        Ok(())
    }
}

struct Book<'a, S> {
    generator: &'a Generator<'a, S>,
    slug: &'a CompanySlug,
    currency: Currency,
}

struct FinancialAccount {
    kind: DemoAccountKind,
    code: String,
}

impl<S: DemoSink> Book<'_, S> {
    fn sink(&self) -> &S {
        self.generator.sink
    }

    fn seed_currency(
        &self,
        profile: &DemoProfile,
        book: &DemoBookProfile,
        scenario: &Scenario,
        parties: &Parties<S::Party>,
    ) -> Result<String, CliError> {
        let primary = profile.primary_currency();
        let mut accounts = Vec::new();
        for (index, account) in book.accounts.iter().enumerate() {
            if account.currency_with_primary(primary) == self.currency {
                accounts.push(self.financial_account(account.kind(), Some(index + 1))?);
            }
        }
        let source = match accounts
            .iter()
            .find(|account| account.kind.is_cash_source())
        {
            Some(account) => account.code.clone(),
            None => {
                self.financial_account(DemoAccountKind::Checking, None)?
                    .code
            }
        };
        if profile.features().include_investments
            && self.currency == primary
            && !book
                .accounts
                .iter()
                .any(|account| account.kind() == DemoAccountKind::Investment)
        {
            accounts.push(self.financial_account(DemoAccountKind::Investment, None)?);
        }

        self.seed_journal(
            book.kind,
            &source,
            scenario,
            parties,
            self.currency == primary,
        )?;
        for account in accounts.iter().filter(|account| account.code != source) {
            self.seed_financial_activity(
                &source,
                account,
                profile.features().include_investments,
                (scenario.expense, &parties.vendor),
            )?;
        }
        Ok(source)
    }

    fn financial_account(
        &self,
        kind: DemoAccountKind,
        number: Option<usize>,
    ) -> Result<FinancialAccount, CliError> {
        let slot = number.unwrap_or(if kind == DemoAccountKind::Investment {
            99
        } else {
            0
        });
        let code = format!("1.{:05}.{slot:02}", currency_slot(self.currency));
        let name = match number {
            Some(number) => format!("{} {number} ({})", kind.name(), self.currency),
            None => format!("{} ({})", kind.name(), self.currency),
        };
        self.account(&code, &name, kind.account_type())?;
        self.sink()
            .cash_class(self.slug, &code, kind.cash_class())?;
        Ok(FinancialAccount { kind, code })
    }

    fn seed_journal(
        &self,
        kind: CompanyKind,
        cash: &str,
        scenario: &Scenario,
        parties: &Parties<S::Party>,
        primary: bool,
    ) -> Result<(), CliError> {
        // Typed documents use the book's functional currency, which is the primary one.
        let open_items = primary && kind != CompanyKind::Personal;
        if primary {
            for (code, name, account_type) in [
                ("3000", "Opening Equity", AccountType::Equity),
                ("3100", kind.equity_activity(), AccountType::Equity),
                ("4000", scenario.income_account, AccountType::Revenue),
                ("5000", scenario.expense_account, AccountType::Expense),
                ("5100", "Card Purchases", AccountType::Expense),
            ] {
                self.account(code, name, account_type)?;
            }
        }
        if open_items {
            self.account(RECEIVABLES, "Accounts Receivable", AccountType::Asset)?;
            self.account(PAYABLES, "Accounts Payable", AccountType::Liability)?;
        }
        let anchor = self.generator.anchor;
        self.post(
            anchor.month_day(2, 1),
            "Sample opening balance",
            (cash, "3000"),
            self.amount(3_400)?,
            None,
        )?;
        if open_items {
            return self.seed_open_items(cash, scenario, parties);
        }
        for (months_back, income, expense) in [(2, 3_680, 420), (1, 4_120, 510), (0, 3_940, 465)] {
            let id = self.post(
                anchor.month_day(months_back, 4),
                scenario.income,
                (cash, "4000"),
                self.amount(income)?,
                None,
            )?;
            self.sink().associate(self.slug, &parties.customer, id)?;
            let id = self.post(
                anchor.month_day(months_back, 9),
                scenario.expense,
                ("5000", cash),
                self.amount(expense)?,
                None,
            )?;
            self.sink().associate(self.slug, &parties.vendor, id)?;
        }
        Ok(())
    }

    /// Invoices in each aging state and monthly bills, settled by allocation.
    fn seed_open_items(
        &self,
        cash: &str,
        scenario: &Scenario,
        parties: &Parties<S::Party>,
    ) -> Result<(), CliError> {
        let anchor = self.generator.anchor;
        let sink = self.sink();
        // Fully paid, overdue, partly paid and not yet due under net-30 terms.
        let invoices = [
            ("INV-1001", 3_680, 58, Some((44, 3_680))),
            ("INV-1002", 4_120, 48, None),
            ("INV-1003", 3_940, 20, Some((5, 1_500))),
            ("INV-1004", 2_860, 0, None),
        ];
        for (number, amount, issued_days_ago, payment) in invoices {
            let document = sink.issue(
                self.slug,
                &Document {
                    kind: DocumentKind::Invoice,
                    number,
                    party: &parties.customer,
                    control: RECEIVABLES,
                    account: "4000",
                    description: scenario.income,
                    amount: self.amount(amount)?,
                    issued: anchor.days_before(issued_days_ago),
                },
            )?;
            if let Some((paid_days_ago, paid)) = payment {
                let (on, paid) = (anchor.days_before(paid_days_ago), self.amount(paid)?);
                let description = format!("Payment from {}", scenario.customer);
                let id = self.post(on, &description, (cash, RECEIVABLES), paid, None)?;
                sink.allocate(self.slug, id, on, &document, paid)?;
            }
        }
        // Monthly bills. The current month's bill is still open.
        for (number, months_back, amount) in [
            ("BILL-2001", 2, 420),
            ("BILL-2002", 1, 510),
            ("BILL-2003", 0, 465),
        ] {
            let amount = self.amount(amount)?;
            let document = sink.issue(
                self.slug,
                &Document {
                    kind: DocumentKind::Bill,
                    number,
                    party: &parties.vendor,
                    control: PAYABLES,
                    account: "5000",
                    description: scenario.expense,
                    amount,
                    issued: anchor.month_day(months_back, 9),
                },
            )?;
            if months_back > 0 {
                let on = anchor.month_day(months_back, 20);
                let description = format!("Payment to {}", scenario.vendor);
                let id = self.post(on, &description, (PAYABLES, cash), amount, None)?;
                sink.allocate(self.slug, id, on, &document, amount)?;
            }
        }
        Ok(())
    }

    fn seed_financial_activity(
        &self,
        cash: &str,
        account: &FinancialAccount,
        investments: bool,
        (expense, vendor): (&str, &S::Party),
    ) -> Result<(), CliError> {
        let code = account.code.as_str();
        let (description, debit, credit, amount) = match account.kind {
            DemoAccountKind::Checking | DemoAccountKind::Cash => {
                ("Transfer to sample cash account", code, cash, 110)
            }
            DemoAccountKind::Savings => ("Transfer to sample savings", code, cash, 210),
            DemoAccountKind::PaymentApp => ("Transfer to sample payment wallet", code, cash, 95),
            DemoAccountKind::CreditCard => (expense, "5100", code, 128),
            DemoAccountKind::Loan => ("Synthetic loan proceeds", cash, code, 2_750),
            DemoAccountKind::Investment if investments => return self.investment(cash, code),
            DemoAccountKind::Investment => return Ok(()),
        };
        let anchor = self.generator.anchor;
        let id = self.post(
            anchor.month_day(1, 12),
            description,
            (debit, credit),
            self.amount(amount)?,
            None,
        )?;
        match account.kind {
            DemoAccountKind::CreditCard => {
                self.sink().associate(self.slug, vendor, id)?;
                self.post(
                    anchor.month_day(0, 12),
                    "Sample card payment",
                    (code, cash),
                    self.amount(100)?,
                    None,
                )?;
            }
            DemoAccountKind::Loan => {
                self.post(
                    anchor.month_day(0, 12),
                    "Sample loan principal payment",
                    (code, cash),
                    self.amount(235)?,
                    None,
                )?;
            }
            _ => {}
        }
        Ok(())
    }

    fn investment(&self, cash: &str, asset: &str) -> Result<(), CliError> {
        let symbol = format!("DEMO-{asset}");
        self.sink().feature(
            self.slug,
            Feature::Security(SecurityParams {
                symbol: symbol.parse()?,
                name: "Fictional Paper Comet Fund".parse()?,
                currency: self.currency,
            }),
        )?;
        self.sink().feature(
            self.slug,
            Feature::Buy(BuyParams {
                symbol: symbol.clone(),
                quantity: "4".parse().map_err(BeanError::from)?,
                cost: PositiveMoney::new(self.money(296)).map_err(BeanError::from)?,
                date: self.generator.anchor.month_day(1, 16),
                asset: asset.into(),
                cash: cash.into(),
                settlement: crate::db::investments::TradeSettlement::Cash,
                reference: None,
            }),
        )?;
        self.sink().feature(
            self.slug,
            Feature::Price(PriceParams {
                symbol,
                date: self.generator.anchor.date(),
                price: NonNegativeMoney::new(self.money(81)).map_err(BeanError::from)?,
            }),
        )
    }

    fn account(&self, code: &str, name: &str, kind: AccountType) -> Result<(), CliError> {
        self.sink().account(
            self.slug,
            &Account {
                code,
                name,
                kind,
                tax: None,
            },
        )
    }

    fn amount(&self, major: u16) -> Result<PositiveMinorUnits, CliError> {
        self.minor_units(major).try_into()
    }

    fn money(&self, major: u16) -> Money {
        Money::from_minor(i128::from(self.minor_units(major)), self.currency)
    }

    fn minor_units(&self, major: u16) -> i64 {
        let scale = match self.currency {
            Currency::JPY => 100,
            Currency::MXN => 15,
            _ => 1,
        };
        i64::from(major) * scale * 10_i64.pow(u32::from(self.currency.minor_units()))
    }

    fn post(
        &self,
        date: NaiveDate,
        description: &str,
        (debit, credit): (&str, &str),
        amount: PositiveMinorUnits,
        correlate: Option<S::Txn>,
    ) -> Result<S::Txn, CliError> {
        self.sink().post(&Journal {
            company: self.slug,
            description,
            date,
            currency: self.currency,
            entries: &[dr_amount(debit, amount), cr_amount(credit, amount)],
            reference: None,
            correlate,
            metadata: None,
        })
    }
}

fn currency_slot(currency: Currency) -> u32 {
    // Pack the ISO letters into a decimal account code. Each currency has its own range.
    let [a, b, c] = currency.code_bytes().map(u32::from);
    (a - 65) * 26 * 26 + (b - 65) * 26 + c - 65
}

/// Fictional names and descriptions for one book's income and spending.
struct Scenario {
    income_account: &'static str,
    income: &'static str,
    /// The customer invoiced by a business, or the payer of household income.
    customer: &'static str,
    expense_account: &'static str,
    expense: &'static str,
    vendor: &'static str,
}

impl Scenario {
    fn for_book(work: WorkShape, kind: CompanyKind, industry: DemoIndustry) -> Self {
        let ((income_account, income, customer), (expense_account, expense, vendor)) =
            match (kind, industry) {
                (CompanyKind::Personal, _) => {
                    let income = match work {
                        WorkShape::Employee => (
                            "Wages",
                            "Pay from Fictional Starling Works",
                            "Fictional Starling Works",
                        ),
                        WorkShape::SelfEmployed | WorkShape::BusinessOwner => (
                            "Other Household Income",
                            "Income from Fictional Willow Studio",
                            "Fictional Willow Studio",
                        ),
                        WorkShape::Retired => (
                            "Retirement Income",
                            "Fictional pension payment",
                            "Fictional Harbor Pension Fund",
                        ),
                        WorkShape::Other => (
                            "Household Income",
                            "Fictional household income",
                            "Fictional Meadow Trust",
                        ),
                    };
                    (
                        income,
                        (
                            "Everyday Spending",
                            "Groceries from Fictional Orchard Market",
                            "Fictional Orchard Market",
                        ),
                    )
                }
                (_, DemoIndustry::Retail) => (
                    (
                        "Merchandise Sales",
                        "Wholesale order for Fictional Ember Market",
                        "Fictional Ember Market",
                    ),
                    (
                        "Store Supplies",
                        "Order from Fictional Lantern Supply",
                        "Fictional Lantern Supply",
                    ),
                ),
                (_, DemoIndustry::Trades) => (
                    (
                        "Project Revenue",
                        "Workshop installation for Fictional Birch Homes",
                        "Fictional Birch Homes",
                    ),
                    (
                        "Materials",
                        "Materials from Fictional Pine Supply",
                        "Fictional Pine Supply",
                    ),
                ),
                (_, DemoIndustry::ProfessionalServices) => (
                    (
                        "Service Revenue",
                        "Consulting for Fictional Heron Partners",
                        "Fictional Heron Partners",
                    ),
                    (
                        "Operating Expenses",
                        "Subscription from Fictional Quill Software",
                        "Fictional Quill Software",
                    ),
                ),
                (_, DemoIndustry::General) => (
                    (
                        "Business Revenue",
                        "Services for Fictional Kite Works",
                        "Fictional Kite Works",
                    ),
                    (
                        "Operating Expenses",
                        "Order from Fictional Fern Supply",
                        "Fictional Fern Supply",
                    ),
                ),
            };
        Self {
            income_account,
            income,
            customer,
            expense_account,
            expense,
            vendor,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use beankeeper::types::Currency;
    use chrono::NaiveDate;
    use serde_json::json;

    use super::*;
    use crate::{
        commands::init::{
            sink::LedgerSink,
            tests::{Fingerprint, TestResult, activity, current_periods, fingerprint},
        },
        db::{
            Db,
            companies::Company,
            documents::{DocumentSettlementStatus, open_items_as_of},
            test_support::fixture_actor,
        },
        demo::CountryCode,
    };

    pub(in crate::commands::init) const INDUSTRIES: [&str; 4] =
        ["general", "professional_services", "retail", "trades"];

    /// Month end, leap day, a year boundary, mid-January and a late-November anchor.
    fn anchors() -> TestResult<Vec<DemoAnchor>> {
        [
            (2026, 3, 31),
            (2028, 2, 29),
            (2027, 1, 1),
            (2027, 1, 15),
            (2026, 11, 28),
        ]
        .into_iter()
        .map(|(year, month, day)| {
            NaiveDate::from_ymd_opt(year, month, day)
                .map(DemoAnchor::new)
                .ok_or_else(|| "invalid anchor".into())
        })
        .collect()
    }

    /// A household and an LLC with financial accounts and investments.
    pub(in crate::commands::init) fn profile(
        primary: Currency,
        industry: &str,
        secondary: &[Currency],
    ) -> TestResult<DemoProfile> {
        let secondary: Vec<_> = secondary.iter().map(ToString::to_string).collect();
        Ok(json!({
            "work_shape": "business_owner",
            "currencies": {"primary": primary.to_string(), "secondary": secondary},
            "books": [
                {"kind": "personal", "accounts": [{"kind": "checking"}, {"kind": "savings"}]},
                {"kind": "llc", "industry": industry, "accounts": [
                    {"kind": "checking"}, {"kind": "credit_card"}, {"kind": "loan"}
                ]}
            ],
            "features": {"include_investments": true}
        })
        .to_string()
        .parse()?)
    }

    /// The distinct primary currencies that the supported countries resolve to.
    pub(in crate::commands::init) fn country_currencies() -> TestResult<Vec<Currency>> {
        let mut primaries = Vec::new();
        for country in CountryCode::assigned() {
            let currency = json!({ "country": country.to_string() })
                .to_string()
                .parse::<DemoProfile>()?
                .primary_currency();
            if !primaries.contains(&currency) {
                primaries.push(currency);
            }
        }
        assert!(primaries.len() >= 10, "{primaries:?}");
        Ok(primaries)
    }

    /// Generate the books in memory, as `initializer`.
    pub(in crate::commands::init) fn ledger(
        profile: &DemoProfile,
        anchor: DemoAnchor,
    ) -> TestResult<Db> {
        let db = Db::open_in_memory()?;
        let initializer = fixture_actor("initializer");
        let sink = LedgerSink {
            db: &db,
            initializer: &initializer,
            demo: crate::db::Actor::demo(),
        };
        generate(&sink, profile, anchor)?;
        Ok(db)
    }

    fn generated(profile: &DemoProfile, anchor: DemoAnchor) -> TestResult<(Db, Fingerprint)> {
        let db = ledger(profile, anchor)?;
        let currencies: Vec<_> = profile.currencies().collect();
        let fingerprint = fingerprint(&db, &currencies)?;
        Ok((db, fingerprint))
    }

    /// Every book has current activity, and the business invoices cover each aging state.
    fn assert_current(
        db: &Db,
        generated: &Fingerprint,
        currency: Currency,
        anchor: DemoAnchor,
    ) -> TestResult<()> {
        let date = anchor.date();
        assert!(
            generated.iter().all(|row| row.1 <= date),
            "{currency} {date}: no posting may follow the anchor"
        );
        for slug in ["demo-book-1", "demo-book-2"] {
            for (period, window) in current_periods(anchor)? {
                assert!(
                    !activity(db, slug, window, currency)?.is_empty(),
                    "{currency} {date}: {slug} has no income or expenses for {period}"
                );
            }
        }
        let business = Company::bind(db.read(), "demo-book-2".parse()?)?;
        let items = open_items_as_of(&business, date)?;
        let invoices: Vec<_> = items
            .iter()
            .filter(|item| item.document.kind == DocumentKind::Invoice)
            .collect();
        let states = invoices
            .iter()
            .map(|item| {
                let due = NaiveDate::from(item.document.due_date);
                match item.status {
                    DocumentSettlementStatus::Paid => "paid",
                    DocumentSettlementStatus::Partial => "partly paid",
                    DocumentSettlementStatus::Open if due < date => "overdue",
                    DocumentSettlementStatus::Open => "not yet due",
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            states,
            ["paid", "overdue", "partly paid", "not yet due"],
            "{currency} {date}"
        );
        assert!(
            invoices
                .iter()
                .all(|item| item.document.currency == currency)
        );
        assert!(items.iter().any(|item| {
            item.document.kind == DocumentKind::Bill
                && item.status == DocumentSettlementStatus::Open
        }));
        Ok(())
    }

    #[test]
    fn every_country_currency_generates_current_verified_books() -> TestResult<()> {
        let anchors = anchors()?;
        for (index, currency) in country_currencies()?.into_iter().enumerate() {
            let anchor = anchors[index % anchors.len()];
            let industry = INDUSTRIES[index % INDUSTRIES.len()];
            let (db, generated) = generated(&profile(currency, industry, &[])?, anchor)?;
            assert_current(&db, &generated, currency, anchor)?;
        }
        Ok(())
    }

    /// An agent extending multi-currency demo books can issue a new invoice and bill.
    #[test]
    fn multi_currency_books_accept_new_typed_documents() -> TestResult<()> {
        for anchor in anchors()? {
            let profile = profile(Currency::MXN, "general", &[Currency::USD])?;
            let db = ledger(&profile, anchor)?;
            let agent = fixture_actor("extending-agent");
            let extension = LedgerSink {
                db: &db,
                initializer: &agent,
                demo: agent.clone(),
            };
            for slug in ["demo-book-1", "demo-book-2"] {
                let company: CompanySlug = slug.parse()?;
                let household = slug == "demo-book-1";
                if household {
                    extension.account(
                        &company,
                        &Account {
                            code: PAYABLES,
                            name: "Bills to Pay",
                            kind: AccountType::Liability,
                            tax: None,
                        },
                    )?;
                } else {
                    let customer = extension.party(
                        &company,
                        "Fictional Extension Customer",
                        CounterpartyRole::Customer,
                        TERMS_DAYS,
                    )?;
                    extension.issue(
                        &company,
                        &Document {
                            kind: DocumentKind::Invoice,
                            number: "INV-EXT-1",
                            party: &customer,
                            control: RECEIVABLES,
                            account: "4000",
                            description: "Extension work",
                            amount: 100_000_i64.try_into()?,
                            issued: anchor.date(),
                        },
                    )?;
                }
                let vendor = extension.party(
                    &company,
                    "Fictional Extension Vendor",
                    CounterpartyRole::Vendor,
                    TERMS_DAYS,
                )?;
                extension.issue(
                    &company,
                    &Document {
                        kind: DocumentKind::Bill,
                        number: "BILL-EXT-1",
                        party: &vendor,
                        control: PAYABLES,
                        account: "5000",
                        description: "Extension supplies",
                        amount: 20_000_i64.try_into()?,
                        issued: anchor.date(),
                    },
                )?;
                let book = Company::bind(db.read(), company.clone())?;
                let issued = open_items_as_of(&book, anchor.date())?
                    .into_iter()
                    .filter(|item| item.document.number.as_str().contains("-EXT-"))
                    .collect::<Vec<_>>();
                assert_eq!(issued.len(), if household { 1 } else { 2 });
                assert!(
                    issued
                        .iter()
                        .all(|item| item.document.currency == Currency::MXN),
                    "{slug} documents use the primary currency"
                );
            }
            crate::db::verification::VerifiedLedger::read(&db)?;
        }
        Ok(())
    }

    #[test]
    fn multi_currency_books_are_deterministic_for_each_anchor() -> TestResult<()> {
        let secondary = [Currency::USD, Currency::JPY, Currency::BHD];
        for anchor in anchors()? {
            let profile = profile(Currency::MXN, "professional_services", &secondary)?;
            let (db, first) = generated(&profile, anchor)?;
            let (_, second) = generated(&profile, anchor)?;
            assert_eq!(
                first,
                second,
                "{}: generation must be deterministic",
                anchor.date()
            );
            assert_current(&db, &first, Currency::MXN, anchor)?;
            let [(_, this_month), ..] = current_periods(anchor)?;
            for currency in secondary {
                for slug in ["demo-book-1", "demo-book-2"] {
                    assert!(!activity(&db, slug, this_month, currency)?.is_empty());
                }
            }
        }
        Ok(())
    }
}
