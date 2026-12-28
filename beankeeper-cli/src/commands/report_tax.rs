//! Tax-oriented book summaries built from existing entry tags and metadata.

mod left_out;
mod partnership;
mod schedule;
mod vendors;

use beankeeper::types::{Currency, DebitOrCredit};
use clap::Args;
use rusqlite::params;
use serde::Serialize;

use super::report::ReportOutput;
use super::report::ReportPresentation;
use super::txn::MajorAmount;
use crate::cli::OutputFormat;
use crate::db::{
    calendar_date,
    companies::Company,
    connection::{Db, ReadConn},
    ids::TransactionId,
};
use crate::error::CliError;
use crate::output::json::serialize_display;

pub use super::report_dates::DateRange as Period;
pub(crate) use left_out::LeftOutDetail;
pub use left_out::{LeftOutReason, LeftOutRow, LeftOutTotal};
pub(super) use partnership::render as render_partnership;
pub use schedule::{ScheduleRow, ScheduleSummary, render_csv as render_schedule_c_csv};
pub use vendors::{VendorRow, VendorSummary, VendorThreshold, render_csv as render_vendors_csv};

/// Shared period, currency, and export options for tax-oriented reports.
#[derive(Debug, Clone, Args)]
pub struct TaxArgs {
    /// First date (inclusive). Defaults to January 1 of the end date's year.
    #[arg(long)]
    pub from: Option<crate::cli::CalendarDateArg>,
    /// Last date (inclusive). Defaults to today.
    #[arg(long)]
    pub to: Option<crate::cli::CalendarDateArg>,
    /// Currency; required for companies with transactions in multiple currencies.
    #[arg(long)]
    pub currency: Option<Currency>,
    /// Report format (also accepts the global --format or --json options).
    #[arg(long, value_enum)]
    pub output_format: Option<OutputFormat>,
}

/// Vendor payment summary options. No IRS form is generated or filed.
#[derive(Debug, Clone, Args)]
pub struct VendorArgs {
    #[command(flatten)]
    pub period: TaxArgs,
    /// Minimum total in major currency units. Defaults to the IRS threshold for the report year: 600 through 2025, 2000 from 2026. Use 0 to list every payee.
    #[arg(long, allow_hyphen_values = true)]
    pub threshold: Option<VendorMinimum>,
}

/// Nonnegative vendor-report minimum before a reporting currency is chosen.
#[derive(Debug, Clone)]
pub struct VendorMinimum(MajorAmount);

impl TryFrom<MajorAmount> for VendorMinimum {
    type Error = CliError;

    fn try_from(amount: MajorAmount) -> Result<Self, Self::Error> {
        if amount.sign().is_lt() {
            return Err(CliError::Validation(
                "--threshold must be nonnegative".into(),
            ));
        }
        Ok(Self(amount))
    }
}

impl std::str::FromStr for VendorMinimum {
    type Err = CliError;

    fn from_str(amount: &str) -> Result<Self, Self::Err> {
        amount.parse::<MajorAmount>()?.try_into()
    }
}

/// Calendar year that selects the IRS Form 1099 reporting threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilingYear(i32);

impl FilingYear {
    /// Use the inclusive end date of the report period as the filing year.
    #[must_use]
    pub fn from_period_end(date: chrono::NaiveDate) -> Self {
        use chrono::Datelike;
        Self(date.year())
    }

    /// Statutory threshold in major units: $600 through 2025, $2,000 from 2026.
    #[must_use]
    pub const fn statutory_threshold_major(self) -> u32 {
        if self.0 >= 2026 { 2_000 } else { 600 }
    }
}

impl From<FilingYear> for VendorMinimum {
    fn from(year: FilingYear) -> Self {
        Self(MajorAmount::from(year.statutory_threshold_major()))
    }
}

impl std::fmt::Display for VendorMinimum {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

pub(super) struct TaxEntry {
    pub(super) transaction_id: TransactionId,
    pub(super) date: chrono::NaiveDate,
    pub(super) metadata: Option<String>,
    pub(super) account_code: String,
    pub(super) account_name: String,
    pub(super) account_type: beankeeper::types::AccountType,
    pub(super) tax_category: Option<String>,
    pub(super) direction: DebitOrCredit,
    pub(super) amount: i64,
    /// Whether the account is classified as cash or a cash equivalent.
    pub(super) is_cash: bool,
    /// The linked party, when its role lets the company buy from it.
    pub(super) vendor_party_id: Option<String>,
    pub(super) vendor_party_name: Option<String>,
}

/// A read-only tax book summary with explicit dates and a single currency.
#[derive(Serialize)]
pub struct TaxReport<T> {
    #[serde(flatten)]
    period: Period,
    #[serde(serialize_with = "serialize_display")]
    currency: Currency,
    #[serde(flatten)]
    summary: T,
}

impl<T> TaxReport<T> {
    /// Inclusive dates covered by the summary.
    #[must_use]
    pub const fn period(&self) -> Period {
        self.period
    }

    /// Currency of every monetary amount in the summary.
    #[must_use]
    pub const fn currency(&self) -> Currency {
        self.currency
    }

    /// Report-specific rows and totals.
    #[must_use]
    pub const fn summary(&self) -> &T {
        &self.summary
    }
}

/// Compute the Schedule C book summary for an already-open ledger.
///
/// # Errors
/// Returns [`CliError`] for an unknown company, database failures, or report
/// amounts exceeding the supported minor-unit range.
pub fn build_schedule_c(
    db: &Db,
    company: &str,
    period: Period,
    currency: Currency,
) -> Result<TaxReport<ScheduleSummary>, CliError> {
    db.read_snapshot(|reader| {
        let company = Company::bind(reader, company.parse()?)?;
        build_schedule_c_on(reader, &company, period, currency)
    })
}

pub(super) fn build_schedule_c_on(
    reader: ReadConn<'_>,
    company: &Company<'_>,
    period: Period,
    currency: Currency,
) -> Result<TaxReport<ScheduleSummary>, CliError> {
    let entries = load_entries(reader, company.slug().as_str(), period, currency)?;
    Ok(TaxReport {
        period,
        currency,
        summary: schedule::build(&entries, currency)?,
    })
}

/// Compute the 1099 vendor book summary for an already-open ledger.
///
/// The threshold fixes the report currency. Only vendors that meet the
/// threshold appear in the result.
///
/// # Errors
/// Returns [`CliError`] for an unknown company, conflicting vendor metadata,
/// database failures, or report amounts exceeding the supported range.
pub fn build_vendors(
    db: &Db,
    company: &str,
    period: Period,
    threshold: VendorThreshold,
) -> Result<TaxReport<VendorSummary>, CliError> {
    db.read_snapshot(|reader| {
        let company = Company::bind(reader, company.parse()?)?;
        build_vendors_on(reader, &company, period, threshold, LeftOutDetail::Every)
    })
}

pub(super) fn build_vendors_on(
    reader: ReadConn<'_>,
    company: &Company<'_>,
    period: Period,
    threshold: VendorThreshold,
    detail: LeftOutDetail,
) -> Result<TaxReport<VendorSummary>, CliError> {
    let currency = threshold.money().currency();
    let entries = load_entries(
        reader,
        company.slug().as_str(),
        left_out::transfer_period(period)?,
        currency,
    )?;
    let postings = left_out::Posting::group(&entries);
    let evidence = left_out::Evidence::load(reader, company, &postings)?;
    Ok(TaxReport {
        period,
        currency,
        summary: vendors::build(&postings, &evidence, period, threshold)?.with_detail(detail),
    })
}

pub(super) fn render_schedule(
    context: &ReportPresentation<'_>,
    report: &TaxReport<ScheduleSummary>,
    output: &mut ReportOutput<'_>,
) -> Result<(), CliError> {
    render_tax(
        context,
        report,
        output,
        schedule::render_table,
        schedule::render_csv,
    )
}

pub(super) fn render_vendors(
    context: &ReportPresentation<'_>,
    report: &TaxReport<VendorSummary>,
    output: &mut ReportOutput<'_>,
) -> Result<(), CliError> {
    render_tax(
        context,
        report,
        output,
        vendors::render_table,
        vendors::render_csv,
    )?;
    if matches!(output.format, OutputFormat::Csv)
        && !context.quiet
        && let Some(note) = report.summary.left_out_note()
    {
        eprintln!("[warn] {note}");
    }
    Ok(())
}

fn render_tax<T: Serialize>(
    context: &ReportPresentation<'_>,
    report: &TaxReport<T>,
    output: &mut ReportOutput<'_>,
    table: impl FnOnce(&TaxReport<T>) -> String,
    csv: impl FnOnce(&TaxReport<T>) -> Result<String, CliError>,
) -> Result<(), CliError> {
    match output.format {
        OutputFormat::Json => output.write_json(
            context.meta().with_currency(report.currency()),
            report,
            None,
        )?,
        OutputFormat::Csv => writeln!(output.writer, "{}", csv(report)?)?,
        OutputFormat::Table => writeln!(output.writer, "{}", table(report))?,
    }
    if !context.quiet {
        eprintln!("[ok] tax book summary generated");
    }
    Ok(())
}

fn load_entries(
    reader: ReadConn<'_>,
    company: &str,
    period: Period,
    currency: Currency,
) -> Result<Vec<TaxEntry>, CliError> {
    let mut stmt = reader.prepare(
        "SELECT t.id, t.metadata, a.code, a.name, a.type, e.tax_category, e.direction, e.amount,
                a.cash_class IN ('cash', 'cash_equivalent'), c.id, c.name, t.date
         FROM posted_transactions t JOIN entries e ON e.transaction_id = t.id AND e.company_slug = t.company_slug
         JOIN accounts a ON a.company_slug = e.company_slug AND a.code = e.account_code
         LEFT JOIN transaction_counterparties p ON p.company_slug = t.company_slug AND p.transaction_id = t.id
         LEFT JOIN counterparties c ON c.company_slug = t.company_slug AND c.id = p.counterparty_id
              AND c.role IN ('vendor', 'both')
         WHERE t.company_slug = ?1 AND t.currency = ?2 AND t.date >= ?3 AND t.date <= ?4
         ORDER BY t.id, e.id",
    )?;
    let rows = stmt.query_map(
        params![
            company,
            currency.code(),
            period.from().to_string(),
            period.to().to_string()
        ],
        |row| {
            Ok(TaxEntry {
                transaction_id: row.get(0)?,
                metadata: row.get(1)?,
                account_code: row.get(2)?,
                account_name: row.get(3)?,
                account_type: row.get(4)?,
                tax_category: row.get(5)?,
                direction: row.get(6)?,
                amount: row.get(7)?,
                is_cash: row.get(8)?,
                vendor_party_id: row.get(9)?,
                vendor_party_name: row.get(10)?,
                date: calendar_date::read(row, 11)?,
            })
        },
    )?;
    rows.collect::<Result<Vec<_>, _>>().map_err(CliError::from)
}

fn overflow() -> CliError {
    CliError::Validation("tax summary exceeds the supported minor-unit range".into())
}

fn add(total: &mut i64, amount: i64) -> Result<(), CliError> {
    *total = total.checked_add(amount).ok_or_else(overflow)?;
    Ok(())
}

fn finish_csv(writer: csv::Writer<Vec<u8>>) -> Result<String, CliError> {
    let bytes = writer
        .into_inner()
        .map_err(|error| CliError::General(format!("CSV flush failed: {error}")))?;
    String::from_utf8(bytes)
        .map_err(|error| CliError::General(format!("invalid CSV UTF-8: {error}")))
}

fn csv_error(error: &csv::Error) -> CliError {
    CliError::General(format!("CSV serialization failed: {error}"))
}
