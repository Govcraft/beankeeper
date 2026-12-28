//! Stateless monthly loan calculator and audited payment helper.

mod lender;
pub(crate) mod wire;

use beankeeper::loan::{
    AmortizationSchedule, AnnualRate, LoanError, LoanPayment, LoanTerm, LoanTerms,
};
use beankeeper::types::{AccountType, Amount, Currency, Money};
use chrono::NaiveDate;
use serde::{Serialize, Serializer};

use super::posting_output::ProposalCreationJson;
use super::txn::{PostingDraft, PostingLine, PostingOutcome, PostingRequest};
use crate::cli::{
    Cli, LoanCalculationArgs, LoanCommand, LoanPayArgs, OutputFormat, require_company,
    resolve_format,
};
use crate::db::{
    Actor, Db, PostResult,
    companies::{Company, CompanySlug},
    proposals::ProposalCreation,
    transactions::ConflictStrategy,
};
use crate::error::CliError;
use crate::operation::Operation;
use crate::output::amounts::MoneyField;
use crate::output::json::{self, Pagination};
use crate::request::LedgerRequest;

#[derive(Serialize)]
struct PaymentData {
    number: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    due_on: Option<NaiveDate>,
    #[serde(flatten)]
    payment: MoneyField,
    #[serde(flatten)]
    principal: MoneyField,
    #[serde(flatten)]
    interest: MoneyField,
    #[serde(flatten)]
    balance: MoneyField,
}

impl PaymentData {
    fn from_payment(row: &LoanPayment, currency: Currency) -> Result<Self, CliError> {
        Ok(Self {
            number: row.number,
            due_on: row.due_on,
            payment: MoneyField::new("payment", checked_money(row.payment, currency)?),
            principal: MoneyField::new("principal", checked_money(row.principal, currency)?),
            interest: MoneyField::new("interest", checked_money(row.interest, currency)?),
            balance: MoneyField::new("balance", checked_money(row.balance, currency)?),
        })
    }
}

/// A loan's totals and its payments.
#[derive(Serialize)]
pub struct ScheduleData {
    currency: Currency,
    #[serde(flatten)]
    principal: MoneyField,
    /// Absent for a lender's schedule, which does not state its rate.
    #[serde(skip_serializing_if = "Option::is_none")]
    annual_rate: Option<String>,
    months: usize,
    #[serde(flatten)]
    regular_payment: MoneyField,
    #[serde(flatten)]
    total_interest: MoneyField,
    #[serde(flatten)]
    total_paid: MoneyField,
    payments: Vec<PaymentData>,
}

impl ScheduleData {
    fn new(
        schedule: &AmortizationSchedule,
        annual_rate: Option<AnnualRate>,
        months: usize,
        currency: Currency,
    ) -> Result<Self, CliError> {
        // The opening balance is the only principal a lender's schedule implies.
        let principal = schedule
            .payments
            .first()
            .and_then(|row| row.balance.checked_add(row.principal))
            .ok_or_else(|| validation(LoanError::EmptySchedule))?;
        let money =
            |key, amount| Ok::<_, CliError>(MoneyField::new(key, checked_money(amount, currency)?));
        Ok(Self {
            currency,
            principal: money("principal", principal)?,
            annual_rate: annual_rate.map(|rate| rate.to_string()),
            months,
            regular_payment: money("regular_payment", schedule.regular_payment)?,
            total_interest: money("total_interest", schedule.total_interest)?,
            total_paid: money("total_paid", schedule.total_paid)?,
            payments: schedule
                .payments
                .iter()
                .map(|row| PaymentData::from_payment(row, currency))
                .collect::<Result<_, _>>()?,
        })
    }

    /// Keep one page of payments. The totals still describe the whole loan.
    fn page(mut self, page: &SchedulePage) -> (Self, Pagination) {
        let total = self.payments.len();
        let (limit, offset) = (i64::from(page.limit), i64::from(page.offset));
        self.payments
            .retain(|row| (offset + 1..=offset + limit).contains(&i64::from(row.number)));
        let total = i64::try_from(total).unwrap_or(i64::MAX);
        let pagination =
            Pagination::new(limit, offset, self.payments.len(), total).with_next_offset();
        (self, pagination)
    }

    fn render(&self, cli: &Cli) -> Result<(), CliError> {
        match resolve_format(None, cli) {
            OutputFormat::Json => println!(
                "{}",
                json::envelope_ok(cli.meta(Operation::LoanSchedule, None), self)?
            ),
            _ if cli.verbosity.quiet => {}
            OutputFormat::Csv => print_csv(&self.payments)?,
            OutputFormat::Table => {
                // Only a lender's schedule has no stated rate.
                let label = if self.annual_rate.is_some() {
                    "Monthly payment"
                } else {
                    "First payment"
                };
                println!(
                    "{label}: {} {}; total interest: {}; total paid: {}",
                    self.regular_payment.decimal(),
                    self.currency,
                    self.total_interest.decimal(),
                    self.total_paid.decimal()
                );
                print_table(&self.payments);
            }
        }
        Ok(())
    }
}

fn validation(error: impl std::fmt::Display) -> CliError {
    CliError::Validation(error.to_string())
}

fn checked_money(amount: Amount, currency: Currency) -> Result<Money, CliError> {
    i64::try_from(amount.minor_units()).map_err(|_| {
        CliError::Validation("loan payment or total exceeds the CLI's i64 minor-unit range".into())
    })?;
    Ok(Money::new(amount, currency))
}

/// Loan figures as a transport supplies them, before parsing.
struct Terms<'a> {
    principal: &'a str,
    rate: &'a str,
    months: Option<u32>,
    payment: Option<&'a str>,
}

/// Where a loan's payments come from.
enum LoanSource<'a> {
    /// CSV text of the lender's own schedule.
    Lender(&'a str),
    Terms(Terms<'a>),
}

impl LoanSource<'_> {
    fn calculate(&self, currency: Currency) -> Result<ScheduleData, CliError> {
        match self {
            Self::Lender(content) => {
                let schedule = lender::read(content, currency)?;
                ScheduleData::new(&schedule, None, schedule.payments.len(), currency)
            }
            Self::Terms(terms) => terms.amortize(currency),
        }
    }
}

impl Terms<'_> {
    fn amortize(&self, currency: Currency) -> Result<ScheduleData, CliError> {
        let amount = |raw: &str| {
            super::txn::parse_amount_to_minor(raw, currency)
                .map(|minor_units| Amount::new(i128::from(minor_units)))
        };
        let principal = amount(self.principal)?;
        let rate: AnnualRate = self.rate.parse().map_err(validation)?;
        let payment = self.payment.map(amount).transpose()?;
        let term = match (self.months, payment) {
            (Some(months), _) => LoanTerm::new(months),
            (None, Some(payment)) => LoanTerm::to_repay(principal, rate, payment),
            (None, None) => {
                return Err(CliError::Usage("loan terms need months or payment".into()));
            }
        }
        .map_err(validation)?;
        let terms = LoanTerms::new(principal, rate, term).map_err(validation)?;
        let schedule = match payment {
            Some(payment) => terms.schedule_with_payment(payment),
            None => terms.schedule(),
        }
        .map_err(validation)?;
        let months = usize::try_from(term.months()).map_err(validation)?;
        ScheduleData::new(&schedule, Some(rate), months, currency)
    }
}

fn calculate(args: &LoanCalculationArgs) -> Result<ScheduleData, CliError> {
    let currency = crate::request::CurrencySetting::from(args.currency).try_into()?;
    match (&args.lender_schedule, &args.principal, &args.rate) {
        (Some(source), ..) => LoanSource::Lender(&source.read_text()?).calculate(currency),
        (None, Some(principal), Some(rate)) => LoanSource::Terms(Terms {
            principal,
            rate,
            months: args.months,
            payment: args.payment.as_deref(),
        })
        .calculate(currency),
        (None, ..) => Err(CliError::Usage(
            "loan terms need --principal and --rate, or use --lender-schedule".into(),
        )),
    }
}

/// The payment to record and the accounts it moves between.
struct PaymentOrder {
    number: u32,
    liability: String,
    interest_account: String,
    paying_account: String,
    date: Option<NaiveDate>,
    reference: String,
    on_conflict: ConflictStrategy,
}

impl From<&LoanPayArgs> for PaymentOrder {
    fn from(args: &LoanPayArgs) -> Self {
        Self {
            number: args.payment_number,
            liability: args.liability.clone(),
            interest_account: args.interest_account.clone(),
            paying_account: args.paying_account.clone(),
            date: args.date.map(Into::into),
            reference: args.reference.clone(),
            on_conflict: args.on_conflict.into(),
        }
    }
}

impl PaymentOrder {
    /// Take the split and any missing date from the loan's schedule.
    fn for_loan(self, schedule: ScheduleData) -> Result<ScheduledPayment, CliError> {
        let count = schedule.payments.len();
        let row = schedule
            .payments
            .into_iter()
            .find(|row| row.number == self.number)
            .ok_or_else(|| {
                CliError::Validation(format!(
                    "payment number must be from 1 to {count} for this loan"
                ))
            })?;
        let date = self
            .date
            .or(row.due_on)
            .ok_or_else(|| CliError::Usage("supply the payment date".into()))?;
        Ok(ScheduledPayment {
            currency: schedule.currency,
            row,
            date,
            order: self,
        })
    }
}

/// One payment of a calculated or lender's schedule, ready to post.
pub struct ScheduledPayment {
    currency: Currency,
    row: PaymentData,
    date: NaiveDate,
    order: PaymentOrder,
}

impl ScheduledPayment {
    fn check_accounts(&self, company: &Company<'_>) -> Result<(), CliError> {
        for (code, expected) in [
            (&self.order.liability, AccountType::Liability),
            (&self.order.interest_account, AccountType::Expense),
            (&self.order.paying_account, AccountType::Asset),
        ] {
            let account = crate::db::accounts::get_account(company, code)?;
            if account.account_type != expected {
                return Err(CliError::Validation(format!(
                    "loan account '{code}' must have type {}, found {}",
                    expected.code(),
                    account.account_type.code()
                )));
            }
        }
        Ok(())
    }

    fn posting(&self) -> Result<PostingRequest, CliError> {
        let Self { row, order, .. } = self;
        let line = |code: &str, amount: MoneyField| {
            Ok::<_, CliError>(PostingLine {
                account_code: super::txn::account_code(code)?,
                amount: Amount::new(amount.minor_units()).try_into()?,
                memo: None,
            })
        };
        let debit = [
            (&order.liability, row.principal),
            (&order.interest_account, row.interest),
        ]
        .into_iter()
        .filter(|(_, amount)| amount.minor_units() > 0)
        .map(|(code, amount)| line(code, amount))
        .collect::<Result<Vec<_>, _>>()?;
        let credit = vec![line(&order.paying_account, row.payment)?];
        let reference = order
            .reference
            .parse()
            .map_err(|error| CliError::Validation(format!("invalid reference: {error}")))?;
        PostingRequest::try_from(PostingDraft {
            status: crate::db::holds::EntryStatus::default(),
            description: format!("Loan payment {} ({})", row.number, order.reference.trim()),
            debit,
            credit,
            metadata: None,
            annotations: Vec::new(),
            currency: self.currency,
            date: self.date.into(),
            correlate: None,
            reference: Some(reference),
            on_conflict: order.on_conflict,
            tax: std::collections::HashMap::new(),
        })
    }
}

/// The payments to return from a schedule.
pub struct SchedulePage {
    limit: u32,
    offset: u32,
}

/// A loan calculation, or one payment for a single company.
pub enum LoanRequest {
    /// Return one page of a calculated or lender's schedule.
    Schedule(Box<ScheduleData>, SchedulePage),
    /// Post one payment, or propose it with proposal-only access.
    Pay(CompanySlug, Box<ScheduledPayment>),
}

/// A loan schedule page or the outcome of a payment.
pub enum LoanResponse {
    /// Totals for the whole loan and the requested payments.
    Schedule(Box<ScheduleData>, Pagination),
    /// The posted, proposed or skipped payment.
    Payment(CompanySlug, PaymentOutcome),
}

/// The ledger's answer to one payment.
pub struct PaymentOutcome(PostingOutcome);

impl LoanRequest {
    pub(crate) const fn operation(&self) -> Operation {
        match self {
            Self::Schedule(..) => Operation::LoanSchedule,
            Self::Pay(..) => Operation::LoanPay,
        }
    }

    pub(crate) fn execute(self, db: &Db, actor: &Actor) -> Result<LoanResponse, CliError> {
        match self {
            Self::Schedule(schedule, page) => {
                let (schedule, pagination) = schedule.page(&page);
                Ok(LoanResponse::Schedule(Box::new(schedule), pagination))
            }
            Self::Pay(company, payment) => {
                payment.check_accounts(&Company::bind(db.read(), company.clone())?)?;
                let outcome =
                    super::txn::execute_posting(db, &company, &payment.posting()?, actor)?;
                Ok(LoanResponse::Payment(company, PaymentOutcome(outcome)))
            }
        }
    }
}

impl LoanResponse {
    pub(crate) const fn pagination(&self) -> Option<&Pagination> {
        match self {
            Self::Schedule(_, pagination) => Some(pagination),
            Self::Payment(..) => None,
        }
    }

    pub(crate) fn render(&self, cli: &Cli) -> Result<(), CliError> {
        match self {
            Self::Schedule(schedule, _) => schedule.render(cli),
            Self::Payment(company, outcome) => outcome.render(cli, company),
        }
    }
}

impl Serialize for LoanResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Schedule(schedule, _) => schedule.serialize(serializer),
            Self::Payment(_, outcome) => outcome.serialize(serializer),
        }
    }
}

impl Serialize for PaymentOutcome {
    // On a skipped reference the existing transaction may have different terms;
    // return only its identity/status, never claim that it contains this split.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match &self.0 {
            PostingOutcome::Posted(result) => {
                json::post_result_payload(*result).serialize(serializer)
            }
            PostingOutcome::Proposed(result) => ProposalCreationJson(result).serialize(serializer),
        }
    }
}

impl PaymentOutcome {
    fn render(&self, cli: &Cli, company: &CompanySlug) -> Result<(), CliError> {
        let format = resolve_format(None, cli);
        if format == OutputFormat::Json {
            let meta = cli.meta(Operation::LoanPay, Some(company.as_str()));
            println!("{}", json::envelope_ok(meta, self)?);
            return Ok(());
        }
        if cli.verbosity.quiet {
            return Ok(());
        }
        let (kind, id, status) = match &self.0 {
            PostingOutcome::Posted(PostResult::Created(id)) => {
                ("transaction #", id.to_string(), "created")
            }
            PostingOutcome::Proposed(ProposalCreation::Created(proposal)) => {
                ("proposal ", proposal.id.to_string(), "proposed")
            }
            PostingOutcome::Posted(PostResult::Skipped(id))
            | PostingOutcome::Proposed(ProposalCreation::Skipped(id)) => {
                ("transaction #", id.to_string(), "skipped")
            }
        };
        if format == OutputFormat::Table {
            println!("{status} {kind}{id}");
            return Ok(());
        }
        let mut writer = csv::Writer::from_writer(std::io::stdout());
        writer
            .write_record(["id", "status"])
            .and_then(|()| writer.write_record([id.as_str(), status]))
            .map_err(|error| CliError::General(error.to_string()))?;
        writer.flush()?;
        Ok(())
    }
}

/// Run the database-free calculator or a company-scoped audited payment.
///
/// # Errors
/// Rejects invalid terms, missing/mistyped accounts, payment numbers outside the
/// generated schedule, invalid dates/references, or failed audited postings.
pub fn run(cli: &Cli, command: &LoanCommand) -> Result<(), CliError> {
    match command {
        LoanCommand::Schedule(args) => calculate(args)?.render(cli),
        LoanCommand::Pay(args) => {
            let payment = PaymentOrder::from(args).for_loan(calculate(&args.terms)?)?;
            let company = require_company(cli)?.clone();
            let db = cli.command_db()?;
            LedgerRequest::Loan(LoanRequest::Pay(company, Box::new(payment)))
                .execute(&db, &cli.principal())?
                .render(cli, None)
        }
    }
}

fn print_csv(rows: &[PaymentData]) -> Result<(), CliError> {
    let mut writer = csv::WriterBuilder::new()
        .has_headers(false)
        .from_writer(std::io::stdout());
    writer
        .write_record(["number", "payment", "principal", "interest", "balance"])
        .map_err(|error| CliError::General(error.to_string()))?;
    for row in rows {
        writer
            .write_record([
                row.number.to_string(),
                row.payment.minor_units().to_string(),
                row.principal.minor_units().to_string(),
                row.interest.minor_units().to_string(),
                row.balance.minor_units().to_string(),
            ])
            .map_err(|error| CliError::General(error.to_string()))?;
    }
    writer.flush()?;
    Ok(())
}

fn print_table(rows: &[PaymentData]) {
    let dated = rows.iter().any(|row| row.due_on.is_some());
    let mut header = vec!["Payment #", "Payment", "Principal", "Interest", "Balance"];
    if dated {
        header.insert(1, "Due");
    }
    let mut table = comfy_table::Table::new();
    table.set_header(header);
    for row in rows {
        let mut cells = vec![
            row.number.to_string(),
            row.payment.decimal(),
            row.principal.decimal(),
            row.interest.decimal(),
            row.balance.decimal(),
        ];
        if dated {
            cells.insert(
                1,
                row.due_on.map_or_else(String::new, |due| due.to_string()),
            );
        }
        table.add_row(cells);
    }
    println!("{table}");
}
