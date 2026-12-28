//! MCP schemas and conversions for loan schedules and payments.

use std::num::NonZeroU32;

use beankeeper::types::{AccountCode, Currency};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    commands::reference::TransactionReference,
    db::companies::CompanySlug,
    error::CliError,
    mcp::{
        input_values::{CalendarDate, DecimalAmount, Text},
        inputs::{OnConflictArg, deserialize_optional_currency, deserialize_structured},
    },
    request::CurrencySetting,
};

use super::{LoanRequest, LoanSource, PaymentOrder, ScheduleData, SchedulePage, Terms};

/// One loan, given either by its original terms or by the lender's own schedule.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoanInput {
    /// Original principal in major units, such as "41400". Required unless
    /// `lender_schedule_csv` is given.
    #[schemars(with = "Option<Text<DecimalAmount>>")]
    principal: Option<String>,
    /// Nominal annual percentage from 0 to 100 as a decimal string with at most four decimal
    /// places, such as "6.5". Required unless `lender_schedule_csv` is given.
    #[schemars(regex(pattern = r"^[0-9]+(\.[0-9]{1,4})?$"))]
    rate: Option<String>,
    /// Number of monthly payments, 1 to 1200. Omit it with `payment` to pay until the loan is
    /// repaid.
    #[schemars(range(min = 1, max = 1200))]
    months: Option<u32>,
    /// Lender's fixed monthly payment in major units, used instead of the calculated payment.
    /// The calculated split can still differ from the lender's by a cent or two.
    #[schemars(with = "Option<Text<DecimalAmount>>")]
    payment: Option<String>,
    /// Lender's schedule as CSV text, used exactly as printed instead of `principal`, `rate`,
    /// `months` and `payment`. Needs a header row with `date`, `payment`, `principal`,
    /// `interest` and `balance`; dates are YYYY-MM-DD and amounts are major units, such as
    /// 865.00. At most 128 KiB and 1200 payments.
    #[schemars(length(max = 131_072))]
    lender_schedule_csv: Option<String>,
    /// ISO 4217 currency of every amount. Defaults to `BEANKEEPER_CURRENCY` or USD.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    currency: Option<Currency>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoanSchedule {
    /// The loan: an object with `principal`, `rate` and `months` or `payment`, or with
    /// `lender_schedule_csv`.
    #[serde(deserialize_with = "deserialize_structured")]
    loan: LoanInput,
    /// Maximum payments to return, at least 1. Defaults to 60. The totals always cover the
    /// whole loan.
    limit: Option<NonZeroU32>,
    /// Payments to skip: the `next_offset` of the previous page, sent with the same loan.
    /// Defaults to 0.
    #[serde(default)]
    offset: u32,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LoanPay {
    company: Text<CompanySlug>,
    /// The same loan object that was passed to `loan_schedule`, unchanged for every payment.
    #[serde(deserialize_with = "deserialize_structured")]
    loan: LoanInput,
    /// Number of the payment to record, counted from 1, as listed by `loan_schedule`.
    #[schemars(range(min = 1, max = 1200))]
    payment_number: u32,
    /// Liability account debited for principal.
    liability: Text<AccountCode>,
    /// Expense account debited for interest.
    interest_account: Text<AccountCode>,
    /// Asset account credited for the whole payment.
    paying_account: Text<AccountCode>,
    /// Transaction date as YYYY-MM-DD. Required unless `lender_schedule_csv` is given, where it
    /// defaults to the payment's due date.
    date: Option<Text<CalendarDate>>,
    /// Unique reference for this loan and payment, such as truck-2025-06. Reuse it on retries.
    reference: Text<TransactionReference>,
    /// What to do when `reference` already exists: error (default) refuses the call; skip posts
    /// nothing and returns the existing transaction ID.
    on_conflict: Option<OnConflictArg>,
}

impl LoanInput {
    fn calculate(&self) -> Result<ScheduleData, CliError> {
        const MAX_CSV_BYTES: usize = 128 * 1024;
        let source = match (&self.lender_schedule_csv, &self.principal, &self.rate) {
            (Some(csv), None, None) if self.months.is_none() && self.payment.is_none() => {
                if csv.len() > MAX_CSV_BYTES {
                    return Err(CliError::Validation(
                        "lender schedule is larger than 128 KiB".into(),
                    ));
                }
                LoanSource::Lender(csv)
            }
            (None, Some(principal), Some(rate)) => LoanSource::Terms(Terms {
                principal,
                rate,
                months: self.months,
                payment: self.payment.as_deref(),
            }),
            (Some(_), ..) => {
                return Err(CliError::Usage(
                    "lender_schedule_csv cannot be used with principal, rate, months or payment"
                        .into(),
                ));
            }
            (None, ..) => {
                return Err(CliError::Usage(
                    "loan needs principal and rate, or lender_schedule_csv".into(),
                ));
            }
        };
        source.calculate(CurrencySetting::from(self.currency).try_into()?)
    }
}

impl TryFrom<LoanSchedule> for LoanRequest {
    type Error = CliError;

    fn try_from(input: LoanSchedule) -> Result<Self, Self::Error> {
        const DEFAULT_LIMIT: u32 = 60;
        Ok(Self::Schedule(
            Box::new(input.loan.calculate()?),
            SchedulePage {
                limit: input.limit.map_or(DEFAULT_LIMIT, NonZeroU32::get),
                offset: input.offset,
            },
        ))
    }
}

impl TryFrom<LoanPay> for LoanRequest {
    type Error = CliError;

    fn try_from(input: LoanPay) -> Result<Self, Self::Error> {
        let schedule = input.loan.calculate()?;
        PaymentOrder {
            number: input.payment_number,
            liability: input.liability.to_string(),
            interest_account: input.interest_account.to_string(),
            paying_account: input.paying_account.to_string(),
            date: input.date.map(|date| date.into_inner().date()),
            reference: input.reference.to_string(),
            on_conflict: input.on_conflict.map(Into::into).unwrap_or_default(),
        }
        .for_loan(schedule)
        .map(|payment| Self::Pay(input.company.into_inner(), Box::new(payment)))
    }
}
