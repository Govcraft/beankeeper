//! A lender's payment schedule read from CSV.

use beankeeper::loan::{AmortizationSchedule, LenderPayment};
use beankeeper::types::{Amount, Currency};

use super::validation;
use crate::commands::txn::parse_amount_to_minor;
use crate::error::CliError;
use crate::request::CalendarDateArg;

/// Positions of the required columns, found by name.
struct Columns {
    date: usize,
    payment: usize,
    principal: usize,
    interest: usize,
    balance: usize,
}

impl Columns {
    fn new(headers: &csv::StringRecord) -> Result<Self, CliError> {
        let position = |name: &str| {
            headers
                .iter()
                .position(|header| header.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    CliError::Validation(format!(
                        "lender schedule has no '{name}' column; it needs date, payment, principal, interest and balance"
                    ))
                })
        };
        Ok(Self {
            date: position("date")?,
            payment: position("payment")?,
            principal: position("principal")?,
            interest: position("interest")?,
            balance: position("balance")?,
        })
    }

    fn payment(
        &self,
        record: &csv::StringRecord,
        currency: Currency,
    ) -> Result<LenderPayment, CliError> {
        let field = |column: usize| record.get(column).unwrap_or_default();
        let amount = |column: usize| {
            parse_amount_to_minor(field(column), currency)
                .map(|minor_units| Amount::new(i128::from(minor_units)))
        };
        Ok(LenderPayment {
            due_on: field(self.date).parse::<CalendarDateArg>()?.into(),
            payment: amount(self.payment)?,
            principal: amount(self.principal)?,
            interest: amount(self.interest)?,
            balance: amount(self.balance)?,
        })
    }
}

/// Read and check a lender's schedule, one payment per CSV row.
///
/// # Errors
/// Rejects missing columns, malformed dates or amounts, and rows that do not
/// agree with each other.
pub(super) fn read(content: &str, currency: Currency) -> Result<AmortizationSchedule, CliError> {
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(content.as_bytes());
    let headers = reader
        .headers()
        .map_err(|error| CliError::Validation(format!("lender schedule headers: {error}")))?;
    let columns = Columns::new(headers)?;
    let rows = (1..)
        .zip(reader.records())
        .map(|(number, record)| {
            let invalid = |error: &dyn std::fmt::Display| {
                CliError::Validation(format!("lender schedule payment {number}: {error}"))
            };
            let record = record.map_err(|error| invalid(&error))?;
            columns
                .payment(&record, currency)
                .map_err(|error| invalid(&error))
        })
        .collect::<Result<Vec<_>, _>>()?;
    AmortizationSchedule::from_lender(&rows).map_err(validation)
}
