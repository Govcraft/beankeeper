//! Stateless monthly loan calculator and audited payment helper.

mod lender;

use crate::operation::Operation;
use beankeeper::loan::{
    AmortizationSchedule, AnnualRate, LoanError, LoanPayment, LoanTerm, LoanTerms,
};
use beankeeper::types::{Amount, Currency, Money};
use chrono::NaiveDate;
use serde::Serialize;

use crate::cli::{
    Cli, LoanCalculationArgs, LoanCommand, LoanPayArgs, OutputFormat, require_company,
    resolve_format,
};
use crate::error::CliError;
use crate::output::amounts::MoneyField;
use crate::output::json;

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

#[derive(Serialize)]
struct ScheduleData {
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

fn calculate(args: &LoanCalculationArgs) -> Result<(Currency, ScheduleData), CliError> {
    let currency = crate::request::CurrencySetting::from(args.currency).try_into()?;
    let schedule = match &args.lender_schedule {
        Some(source) => {
            let schedule = lender::read(&source.read_text()?, currency)?;
            ScheduleData::new(&schedule, None, schedule.payments.len(), currency)?
        }
        None => amortize(args, currency)?,
    };
    Ok((currency, schedule))
}

fn amortize(args: &LoanCalculationArgs, currency: Currency) -> Result<ScheduleData, CliError> {
    let (Some(principal), Some(rate)) = (&args.principal, &args.rate) else {
        return Err(CliError::Usage(
            "loan terms need --principal and --rate, or use --lender-schedule".into(),
        ));
    };
    let amount = |raw: &str| {
        super::txn::parse_amount_to_minor(raw, currency)
            .map(|minor_units| Amount::new(i128::from(minor_units)))
    };
    let principal = amount(principal)?;
    let rate: AnnualRate = rate.parse().map_err(validation)?;
    let payment = args.payment.as_deref().map(amount).transpose()?;
    let term = match (args.months, payment) {
        (Some(months), _) => LoanTerm::new(months),
        (None, Some(payment)) => LoanTerm::to_repay(principal, rate, payment),
        (None, None) => {
            return Err(CliError::Usage(
                "loan terms need --months or --payment".into(),
            ));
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

/// Run the database-free calculator or a company-scoped audited payment.
///
/// # Errors
/// Rejects invalid terms, missing/mistyped accounts, payment numbers outside the
/// generated schedule, invalid dates/references, or failed audited postings.
pub fn run(cli: &Cli, command: &LoanCommand) -> Result<(), CliError> {
    match command {
        LoanCommand::Schedule(args) => {
            let (currency, schedule) = calculate(args)?;
            if cli.verbosity.quiet && resolve_format(None, cli) != OutputFormat::Json {
                return Ok(());
            }
            match resolve_format(None, cli) {
                OutputFormat::Json => println!(
                    "{}",
                    json::envelope_ok(cli.meta(Operation::LoanSchedule, None), &schedule,)?
                ),
                OutputFormat::Csv => print_csv(&schedule.payments)?,
                OutputFormat::Table => {
                    let label = if args.lender_schedule.is_some() {
                        "First payment"
                    } else {
                        "Monthly payment"
                    };
                    println!(
                        "{label}: {} {currency}; total interest: {}; total paid: {}",
                        schedule.regular_payment.decimal(),
                        schedule.total_interest.decimal(),
                        schedule.total_paid.decimal()
                    );
                    print_table(&schedule.payments);
                }
            }
            Ok(())
        }
        LoanCommand::Pay(args) => pay(cli, args),
    }
}

fn pay(cli: &Cli, args: &LoanPayArgs) -> Result<(), CliError> {
    let (currency, schedule) = calculate(&args.terms)?;
    let row = schedule
        .payments
        .iter()
        .find(|row| row.number == args.payment_number)
        .ok_or_else(|| {
            CliError::Validation(format!(
                "payment number must be from 1 to {} for this loan",
                schedule.payments.len()
            ))
        })?;
    let date = args
        .date
        .or_else(|| row.due_on.map(Into::into))
        .ok_or_else(|| CliError::Usage("supply the payment date with --date".into()))?;
    let slug = require_company(cli)?;
    let company = slug.as_str();
    let db = cli.command_db()?;
    let scope = crate::db::companies::Company::bind(db.read(), slug.clone())?;
    for (code, expected) in [
        (&args.liability, beankeeper::types::AccountType::Liability),
        (
            &args.interest_account,
            beankeeper::types::AccountType::Expense,
        ),
        (&args.paying_account, beankeeper::types::AccountType::Asset),
    ] {
        let account = crate::db::accounts::get_account(&scope, code)?;
        if account.account_type != expected {
            return Err(CliError::Validation(format!(
                "loan account '{code}' must have type {}, found {}",
                expected.code(),
                account.account_type.code()
            )));
        }
    }
    let line = |code: &str, amount: MoneyField| {
        Ok::<_, CliError>(super::txn::PostingLine {
            account_code: super::txn::account_code(code)?,
            amount: beankeeper::types::Amount::new(amount.minor_units()).try_into()?,
            memo: None,
        })
    };
    let debit = [
        (&args.liability, row.principal),
        (&args.interest_account, row.interest),
    ]
    .into_iter()
    .filter(|(_, amount)| amount.minor_units() > 0)
    .map(|(code, amount)| line(code, amount))
    .collect::<Result<Vec<_>, _>>()?;
    let credit = vec![line(&args.paying_account, row.payment)?];
    let reference = args
        .reference
        .parse()
        .map_err(|error| CliError::Validation(format!("invalid reference: {error}")))?;
    let post = super::txn::PostingRequest::try_from(super::txn::PostingDraft {
        status: crate::db::holds::EntryStatus::default(),
        description: format!("Loan payment {} ({})", row.number, args.reference.trim()),
        debit,
        credit,
        metadata: None,
        annotations: Vec::new(),
        currency,
        date: date.into(),
        correlate: None,
        reference: Some(reference),
        on_conflict: args.on_conflict.into(),
        tax: std::collections::HashMap::new(),
    })?;
    let result = super::txn::execute_direct_posting(&db, slug, &post, &cli.principal())?;
    // On a skipped reference the existing transaction may have different terms;
    // return only its identity/status, never claim that it contains this split.
    if cli.verbosity.quiet && resolve_format(None, cli) != OutputFormat::Json {
        return Ok(());
    }
    let (id, status) = match result {
        crate::db::PostResult::Created(id) => (id, "created"),
        crate::db::PostResult::Skipped(id) => (id, "skipped"),
    };
    match resolve_format(None, cli) {
        OutputFormat::Json => println!(
            "{}",
            json::render_post_result(result, cli.meta(Operation::LoanPay, Some(company)))?
        ),
        OutputFormat::Table => println!("{status} transaction #{id}"),
        OutputFormat::Csv => {
            let mut writer = csv::Writer::from_writer(std::io::stdout());
            writer
                .write_record(["id", "status"])
                .map_err(|error| CliError::General(error.to_string()))?;
            writer
                .write_record([id.to_string(), status.to_owned()])
                .map_err(|error| CliError::General(error.to_string()))?;
            writer.flush()?;
        }
    }
    Ok(())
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
