//! Atomic CSV bank imports and JSON bulk journal posting.
//!
//! Parsing and normalization are independent of storage. Every posting is
//! validated and persisted by the shared transaction writer.
//! Dry runs exercise that same path inside a transaction that is rolled back.

mod replay;

use crate::operation::Operation;
use std::{collections::HashMap, fmt::Write as _, io};

use beankeeper::types::{AccountType, Currency, DebitOrCredit, Money, PositiveMoney};
use chrono::NaiveDate;
use clap::{Args, ValueEnum};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::pdf_statement::{PdfStatement, ReadOptions, StatementCheck, StatementRow};
use super::reference::TransactionReference;
use super::statement_source::SourceRow;
use crate::cli::{Cli, ImportFormat, OnConflictArg, OutputFormat, TxnImportArgs};
use crate::db::amounts::StatementCashAmount;
use crate::db::audit::corrections::bookkeeping::{Project as ProjectWrite, Submission};
use crate::db::audit::projects::ProjectChange;
use crate::db::holds::matching::{BankLine, HoldMatchOptions, match_bank_import};
use crate::db::projects::{BillableState, ProjectId, SplitInput};
use crate::db::{self, accounts, transactions};
use crate::db::{
    companies::{Company, CompanySlug},
    connection::Db,
    ids::{EntryId, TransactionId},
};
use crate::error::CliError;
use crate::identity::{Granted, Post};
use crate::mcp::input_values::Text;
use crate::output::amounts::{MoneyField, format_money_grouped};
use crate::output::{ImportSettlement, json};
use crate::request::CurrencySetting;

/// Options for CSV mapping and the default CSV/JSON/PDF transaction currency.
#[derive(Args, Debug)]
pub struct ImportOptions {
    #[command(flatten)]
    mapping: CsvMapping,
    /// Default currency for CSV/JSON/PDF (JSON objects may override it).
    #[arg(long)]
    currency: Option<Currency>,
}

impl ImportOptions {
    /// Refuse options that only a PDF statement supports.
    pub(crate) fn require_single_account(&self) -> Result<(), CliError> {
        self.mapping.require_single_account()
    }
}

#[derive(Args, Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct CsvMapping {
    /// CSV header containing the transaction date.
    #[arg(long, default_value = "date")]
    #[schemars(
        description = "Header of the CSV column that holds the transaction date. Defaults to `date`."
    )]
    date_col: String,
    /// CSV header containing the description.
    #[arg(long, default_value = "description")]
    #[schemars(
        description = "Header of the CSV column that holds the transaction description. Defaults to `description`."
    )]
    description_col: String,
    /// CSV header containing the signed amount in major currency units.
    #[arg(long, default_value = "amount")]
    #[schemars(
        description = "Header of the CSV column that holds the signed amount in major units, such as -125.50. Defaults to `amount`."
    )]
    amount_col: String,
    /// CSV header or PDF heading containing a reference (optional unless explicitly selected).
    #[arg(long)]
    #[schemars(
        description = "Header of the CSV column, or the PDF heading, that holds each row's stable reference. When omitted, a CSV column named `reference` is used if present; rows without one get a reference derived from their content."
    )]
    reference_col: Option<String>,
    /// Date format using strftime syntax. PDF dates are recognized when omitted.
    #[arg(long, default_value = "%Y-%m-%d")]
    #[schemars(
        description = "Format of the dates in strftime syntax, such as %m/%d/%Y. Defaults to %Y-%m-%d for CSV; PDF dates are recognized when omitted."
    )]
    date_format: String,
    /// Meaning of positive CSV or PDF amounts. Negative amounts mean the opposite. Defaults to inflow.
    #[arg(long, value_enum)]
    #[serde(serialize_with = "serialize_positive_amount")]
    #[schemars(
        with = "PositiveAmount",
        description = "What a positive CSV or PDF amount means for the statement account: `inflow` (money in, negative amounts are money out) or `outflow` (money out, negative amounts are money in). Defaults to `inflow`."
    )]
    positive_amount: Option<PositiveAmount>,
    /// Account to import when a PDF statement covers several: its number, its last digits, or a kind such as savings.
    #[arg(long)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(
        description = "Which account of a PDF statement to import when it covers several: the account number, its last digits, or a kind such as `savings`. Only for PDF. Omit it to be told which accounts the PDF holds."
    )]
    statement_account: Option<String>,
}

/// An omitted meaning is the default one, so both forms describe the same request.
#[allow(clippy::ref_option, clippy::trivially_copy_pass_by_ref)]
fn serialize_positive_amount<S: serde::Serializer>(
    positive: &Option<PositiveAmount>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    positive.unwrap_or_default().serialize(serializer)
}

impl CsvMapping {
    /// Only a PDF can hold several accounts to choose from.
    fn require_single_account(&self) -> Result<(), CliError> {
        if self.statement_account.is_some() {
            return Err(CliError::Usage(
                "--statement-account applies only to PDF import".into(),
            ));
        }
        Ok(())
    }
}

impl Default for CsvMapping {
    fn default() -> Self {
        Self {
            date_col: "date".into(),
            description_col: "description".into(),
            amount_col: "amount".into(),
            reference_col: None,
            date_format: "%Y-%m-%d".into(),
            positive_amount: None,
            statement_account: None,
        }
    }
}

/// The direction of positive bank statement amounts.
#[derive(
    ValueEnum, Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
#[schemars(
    description = "What a positive statement amount means for the statement account: `inflow` (money in) or `outflow` (money out). Negative amounts mean the opposite."
)]
enum PositiveAmount {
    #[default]
    Inflow,
    Outflow,
}

/// Amount in major units of the journal currency. Send fractions as a decimal
/// string such as "125.50"; a JSON integer such as 125 means whole major units.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
enum InputAmount {
    Text(String),
    Integer(i64),
}

impl InputAmount {
    fn minor_units(&self, currency: Currency) -> Result<i64, CliError> {
        match self {
            Self::Text(text) => super::txn::parse_amount_to_minor(text.trim(), currency),
            Self::Integer(value) => super::txn::parse_amount_to_minor(&value.to_string(), currency),
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InputEntry {
    /// Account code this line posts to, from the company's chart of accounts as
    /// listed by `account_list`.
    account_code: String,
    /// Side of the account this line posts on: `debit` or `credit`. Each
    /// journal's debits must equal its credits.
    #[schemars(with = "Text<DebitOrCredit>")]
    direction: DebitOrCredit,
    /// Positive amount in major units of the journal currency. Send fractions
    /// as a decimal string such as "125.50"; a JSON integer means whole units.
    amount: InputAmount,
    /// Optional note stored on this line, such as "March hosting". Omit for no memo.
    #[serde(skip_serializing_if = "Option::is_none")]
    memo: Option<String>,
    /// Optional tax category label for this line, such as sched-c:1, used by the
    /// tax reports. When omitted, the line takes the account's default tax category.
    #[serde(skip_serializing_if = "Option::is_none")]
    tax_category: Option<String>,
    /// Project ID (project_...) from `project_create` or `project_list` that
    /// receives the full amount of this revenue or expense line, recorded in the
    /// same atomic import. Omit to leave the line unattributed.
    #[serde(skip_serializing_if = "Option::is_none")]
    project: Option<ProjectId>,
    /// Whether the project line is `billable` to the project customer or
    /// `internal`. Requires `project` on the same entry. Defaults to internal.
    #[serde(skip_serializing_if = "Option::is_none")]
    billable: Option<BillableState>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InputTransaction {
    /// Posting date of the journal as YYYY-MM-DD.
    date: String,
    /// What the journal records, shown in listings and reports, such as
    /// "Invoice INV-1001 payment".
    description: String,
    /// Lines of the journal. Total debits must equal total credits; a batch
    /// holds at most 5000 lines across all journals.
    entries: Vec<InputEntry>,
    /// Three-letter ISO 4217 currency of this journal's amounts, such as USD.
    /// Defaults to the batch's `currency`.
    #[schemars(with = "Option<Text<Currency>>")]
    #[serde(skip_serializing_if = "Option::is_none")]
    currency: Option<Currency>,
    /// Stable identifier from the source system, such as INV-1001, unique within
    /// the company and used to detect repeat imports. Must not start with `txn:`.
    /// When omitted, a reference is derived from the journal's content.
    #[serde(skip_serializing_if = "Option::is_none")]
    reference: Option<String>,
    /// Optional JSON object of annotations stored with the journal, such as
    /// {"invoice": "INV-1001"}. For a payment, set `applies_to` to the charge's
    /// reference or txn:<id>. The keys correlate, reverses, `reversed_by`,
    /// `proposal_id` and `beankeeper_source` are reserved.
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<serde_json::Map<String, serde_json::Value>>,
}

pub(crate) const MAX_JOURNAL_BATCH: usize = 500;
const MAX_BATCH_BYTES: usize = 1024 * 1024;
const MAX_BATCH_ENTRIES: usize = 5_000;

/// A bounded batch of prepared JSON journals for a single company.
pub struct JournalImportRequest {
    company: CompanySlug,
    transactions: Vec<PreparedTransaction>,
    strategy: transactions::ConflictStrategy,
    dry_run: bool,
}

impl JournalImportRequest {
    pub(crate) fn new(
        company: CompanySlug,
        transactions: Vec<InputTransaction>,
        currency: Currency,
        strategy: transactions::ConflictStrategy,
        dry_run: bool,
    ) -> Result<Self, CliError> {
        validate_batch_limits(&transactions)?;
        Ok(Self {
            company,
            transactions: prepare_json_batch(transactions, currency)?,
            strategy,
            dry_run,
        })
    }

    pub(crate) fn company(&self) -> &CompanySlug {
        &self.company
    }

    pub(crate) fn execute(self, db: &Db, actor: &db::Actor) -> Result<BatchResult, CliError> {
        let scope = Company::bind(db.read(), self.company)?;
        let ctx = ImportContext {
            db,
            scope: &scope,
            actor,
            format: ImportFormat::Json,
            rules: &db::rules::RuleBook::default(),
            bank: None,
            suspense: None,
            strategy: self.strategy,
            dry_run: self.dry_run,
            matching: HoldMatchOptions::default(),
        };

        // The ledger executor already reserves the writer and authorizes the operation.
        let import = || ctx.post_batch(self.transactions);
        if self.dry_run {
            db.preview_write_batch(import)
        } else {
            import()
        }
    }
}

fn validate_batch_limits(transactions: &[InputTransaction]) -> Result<(), CliError> {
    if !(1..=MAX_JOURNAL_BATCH).contains(&transactions.len()) {
        return Err(invalid(format!(
            "journal import requires 1 to {MAX_JOURNAL_BATCH} transactions"
        )));
    }
    let entries = transactions
        .iter()
        .map(|transaction| transaction.entries.len())
        .sum::<usize>();
    if entries > MAX_BATCH_ENTRIES {
        return Err(invalid(format!(
            "journal import exceeds {MAX_BATCH_ENTRIES} total entries"
        )));
    }
    serde_json::to_writer(JsonByteBudget(MAX_BATCH_BYTES), transactions)
        .map_err(|error| invalid(format!("JSON import: {error}")))
}

// Count serialized bytes without allocating another copy of the journals.
struct JsonByteBudget(usize);

impl io::Write for JsonByteBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.checked_sub(bytes.len()).ok_or_else(|| {
            io::Error::other(format!(
                "journal import exceeds {MAX_BATCH_BYTES} JSON bytes"
            ))
        })?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Serialize)]
struct PreparedEntry {
    account_code: String,
    direction: DebitOrCredit,
    amount: db::amounts::PositiveMinorUnits,
    memo: Option<String>,
    tax_category: Option<String>,
    // Attribution never changes the derived source reference of a journal.
    #[serde(skip)]
    project: Option<LineProject>,
}

/// The project that receives a whole imported line.
struct LineProject {
    project: ProjectId,
    billable: BillableState,
}

impl TryFrom<(Option<ProjectId>, Option<BillableState>)> for LineProject {
    type Error = CliError;

    fn try_from(
        (project, billable): (Option<ProjectId>, Option<BillableState>),
    ) -> Result<Self, Self::Error> {
        project
            .map(|project| Self {
                project,
                billable: billable.unwrap_or_default(),
            })
            .ok_or_else(|| invalid("billable requires a project on the same entry"))
    }
}

#[derive(Serialize)]
struct PreparedTransaction {
    date: NaiveDate,
    description: String,
    #[serde(serialize_with = "crate::output::json::serialize_display")]
    currency: Currency,
    entries: Vec<PreparedEntry>,
    metadata: Option<db::metadata::UserAnnotations>,
    #[serde(skip)]
    reference: Option<TransactionReference>,
    #[serde(skip)]
    zero_cash: bool,
}

fn invalid(message: impl Into<String>) -> CliError {
    CliError::Validation(message.into())
}

fn parse_date(date: &str, format: &str) -> Result<NaiveDate, CliError> {
    NaiveDate::parse_from_str(date.trim(), format)
        .map_err(|error| invalid(format!("invalid date '{date}': {error}")))
}

fn prepare_json(
    input: InputTransaction,
    default_currency: Currency,
) -> Result<PreparedTransaction, CliError> {
    let currency = input.currency.unwrap_or(default_currency);
    let entries = input
        .entries
        .into_iter()
        .map(|entry| {
            let project = match (entry.project, entry.billable) {
                (None, None) => None,
                attribution => Some(LineProject::try_from(attribution)?),
            };
            Ok(PreparedEntry {
                amount: entry.amount.minor_units(currency)?.try_into()?,
                account_code: entry.account_code,
                direction: entry.direction,
                memo: entry.memo,
                tax_category: entry.tax_category,
                project,
            })
        })
        .collect::<Result<_, CliError>>()?;
    Ok(PreparedTransaction {
        date: parse_date(&input.date, "%Y-%m-%d")?,
        description: input.description,
        currency,
        entries,
        metadata: input
            .metadata
            .map(db::metadata::UserAnnotations::from_fields)
            .transpose()?,
        reference: input.reference.as_deref().map(new_reference).transpose()?,
        zero_cash: false,
    })
}

fn statement_payee(description: &str) -> Result<db::metadata::UserAnnotations, CliError> {
    let mut fields = serde_json::Map::new();
    fields.insert(
        "payee".into(),
        serde_json::Value::String(description.to_owned()),
    );
    db::metadata::UserAnnotations::from_fields(fields)
}

/// A reference for a new transaction: nonempty and without the reserved prefix.
fn new_reference(raw: &str) -> Result<TransactionReference, CliError> {
    super::reference::check_new(raw)?;
    Ok(raw.parse()?)
}

fn prepare_json_batch(
    inputs: Vec<InputTransaction>,
    currency: Currency,
) -> Result<Vec<PreparedTransaction>, CliError> {
    inputs
        .into_iter()
        .enumerate()
        .map(|(index, input)| {
            prepare_json(input, currency)
                .map_err(|error| invalid(format!("JSON transaction {}: {error}", index + 1)))
        })
        .collect()
}

struct CsvColumns {
    date: usize,
    description: usize,
    amount: usize,
    reference: Option<usize>,
}

impl CsvColumns {
    fn new(headers: &csv::StringRecord, options: &CsvMapping) -> Result<Self, CliError> {
        let required = |name: &str| {
            headers
                .iter()
                .position(|header| header == name)
                .ok_or_else(|| invalid(format!("CSV header '{name}' not found")))
        };
        let mut seen = std::collections::HashSet::new();
        for header in headers {
            if !seen.insert(header) {
                return Err(invalid(format!("duplicate CSV header '{header}'")));
            }
        }
        Ok(Self {
            date: required(&options.date_col)?,
            description: required(&options.description_col)?,
            amount: required(&options.amount_col)?,
            reference: match options.reference_col.as_deref() {
                Some(name) => Some(required(name)?),
                None => headers.iter().position(|header| header == "reference"),
            },
        })
    }
}

fn prepare_csv(
    record: &csv::StringRecord,
    columns: &CsvColumns,
    mapping: &CsvMapping,
    currency: Currency,
    bank: &str,
    suspense: &str,
) -> Result<PreparedTransaction, CliError> {
    let signed = StatementCashAmount::try_from(super::txn::parse_amount_to_minor(
        record[columns.amount].trim(),
        currency,
    )?)?;
    // Blank CSV cells mean the source row has no explicit reference.
    let reference = columns
        .reference
        .map(|index| &record[index])
        .filter(|cell| !cell.trim().is_empty())
        .map(new_reference)
        .transpose()?;
    let line = StatementLine {
        date: parse_date(&record[columns.date], &mapping.date_format)?,
        description: record[columns.description].to_string(),
        signed,
        positive: mapping.positive_amount.unwrap_or_default(),
        reference,
    };
    prepare_statement_line(line, currency, bank, suspense)
}

/// A bank line with its amount as signed by the source.
struct StatementLine {
    date: NaiveDate,
    description: String,
    signed: StatementCashAmount,
    positive: PositiveAmount,
    reference: Option<TransactionReference>,
}

/// Balance a bank line against the suspense account.
fn prepare_statement_line(
    line: StatementLine,
    currency: Currency,
    bank: &str,
    suspense: &str,
) -> Result<PreparedTransaction, CliError> {
    let StatementLine {
        date,
        description,
        signed,
        positive,
        reference,
    } = line;
    let metadata = Some(statement_payee(&description)?);
    if signed.is_zero() {
        return Ok(PreparedTransaction {
            date,
            description,
            currency,
            entries: Vec::new(),
            metadata,
            reference,
            zero_cash: true,
        });
    }
    let inflow = (signed.minor_units() > 0) == (positive == PositiveAmount::Inflow);
    let (debit, credit) = if inflow {
        (bank, suspense)
    } else {
        (suspense, bank)
    };
    let amount = signed.journal_amount()?;
    let entries = [
        (debit, DebitOrCredit::Debit),
        (credit, DebitOrCredit::Credit),
    ]
    .into_iter()
    .map(|(account, direction)| PreparedEntry {
        account_code: account.to_string(),
        direction,
        amount,
        memo: None,
        tax_category: None,
        project: None,
    })
    .collect();
    Ok(PreparedTransaction {
        date,
        description,
        currency,
        entries,
        metadata,
        reference,
        zero_cash: false,
    })
}

/// The required and distinct accounts of a statement import.
fn statement_accounts<'a>(
    format: &str,
    bank: Option<&'a str>,
    suspense: Option<&'a str>,
) -> Result<(&'a str, &'a str), CliError> {
    let bank =
        bank.ok_or_else(|| CliError::Usage(format!("--account is required for {format} import")))?;
    let suspense = suspense
        .ok_or_else(|| CliError::Usage(format!("--suspense is required for {format} import")))?;
    if bank == suspense {
        return Err(invalid(format!(
            "{format} --account and --suspense must be different"
        )));
    }
    Ok((bank, suspense))
}

fn read_transactions(
    content: &str,
    format: ImportFormat,
    options: &ImportOptions,
    bank: Option<&str>,
    suspense: Option<&str>,
) -> Result<Vec<PreparedTransaction>, CliError> {
    let currency = CurrencySetting::from(options.currency).try_into()?;
    match format {
        ImportFormat::Json => {
            options.require_single_account()?;
            let inputs: Vec<InputTransaction> = serde_json::from_str(content)
                .map_err(|error| invalid(format!("JSON import: {error}")))?;
            prepare_json_batch(inputs, currency)
        }
        ImportFormat::Csv => {
            let (bank, suspense) = statement_accounts("CSV", bank, suspense)?;
            read_csv(
                content,
                &options.mapping,
                currency,
                bank,
                suspense,
                usize::MAX,
            )
        }
        ImportFormat::Ofx | ImportFormat::Pdf => {
            Err(CliError::Usage("expected CSV or JSON import".into()))
        }
    }
}

fn read_csv(
    content: &str,
    mapping: &CsvMapping,
    currency: Currency,
    bank: &str,
    suspense: &str,
    max_rows: usize,
) -> Result<Vec<PreparedTransaction>, CliError> {
    mapping.require_single_account()?;
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::Headers)
        .from_reader(content.as_bytes());
    let headers = reader
        .headers()
        .map_err(|error| invalid(format!("CSV headers: {error}")))?;
    let columns = CsvColumns::new(headers, mapping)?;
    reader
        .records()
        .enumerate()
        .map(|(index, record)| {
            if index >= max_rows {
                return Err(invalid(format!("statement exceeds {max_rows} rows")));
            }
            let row = index + 2;
            let record = record.map_err(|error| invalid(format!("CSV row {row}: {error}")))?;
            prepare_csv(&record, &columns, mapping, currency, bank, suspense)
                .map_err(|error| invalid(format!("CSV row {row}: {error}")))
        })
        .collect()
}

/// Normalize source identity before the configured categorization rules are applied.
pub(crate) fn read_csv_statement(
    content: &str,
    mapping: &CsvMapping,
    currency: Currency,
    bank: &str,
    suspense: &str,
    max_rows: usize,
) -> Result<Vec<SourceRow>, CliError> {
    let rows = read_csv(content, mapping, currency, bank, suspense, max_rows)?;
    source_rows(rows, ImportFormat::Csv, currency, bank)
}

fn source_rows(
    rows: Vec<PreparedTransaction>,
    format: ImportFormat,
    currency: Currency,
    bank: &str,
) -> Result<Vec<SourceRow>, CliError> {
    let mut occurrences = HashMap::new();
    rows.into_iter()
        .filter(|row| !row.zero_cash)
        .map(|mut row| {
            let reference = row_reference(&mut row, format, &mut occurrences)?;
            let bank_entry = row
                .entries
                .iter()
                .find(|entry| entry.account_code == bank)
                .ok_or_else(|| invalid("statement row has no bank entry"))?;
            let amount =
                PositiveMoney::new(Money::from_minor(i128::from(bank_entry.amount), currency))
                    .map_err(|error| invalid(error.to_string()))?;
            Ok(SourceRow {
                reference,
                date: row.date,
                payee: row.description.parse().ok(),
                description: row.description,
                amount,
                bank_direction: bank_entry.direction,
                metadata: row.metadata.map(db::metadata::UserAnnotations::into_string),
            })
        })
        .collect()
}

/// Read a PDF statement for an account, honoring the mapping options that
/// describe any statement. Its columns are recognized, not mapped.
fn read_pdf(
    bytes: &[u8],
    mapping: &CsvMapping,
    currency: Currency,
    account: (&str, AccountType),
) -> Result<PdfStatement, CliError> {
    let defaults = CsvMapping::default();
    if mapping.date_col != defaults.date_col
        || mapping.description_col != defaults.description_col
        || mapping.amount_col != defaults.amount_col
    {
        return Err(CliError::Usage(
            "the date, description, and amount columns of a PDF are recognized; only CSV columns can be mapped".into(),
        ));
    }
    Ok(PdfStatement::read(
        bytes,
        &ReadOptions {
            account,
            currency,
            date_format: &mapping.date_format,
            reference: mapping.reference_col.as_deref(),
            positive_is_inflow: mapping.positive_amount.unwrap_or_default()
                == PositiveAmount::Inflow,
            positive_is_certain: mapping.positive_amount.is_some(),
            statement_account: mapping.statement_account.as_deref(),
        },
    )?)
}

fn prepare_pdf_rows(
    rows: Vec<StatementRow>,
    currency: Currency,
    bank: &str,
    suspense: &str,
) -> Result<Vec<PreparedTransaction>, CliError> {
    rows.into_iter()
        .map(|row| {
            let line = StatementLine {
                date: row.date,
                description: row.description,
                signed: row.amount.try_into()?,
                positive: PositiveAmount::Inflow,
                reference: row.reference,
            };
            prepare_statement_line(line, currency, bank, suspense)
        })
        .collect()
}

/// Normalize a PDF statement whose printed balances prove it was read completely.
pub(crate) fn read_pdf_statement(
    bytes: &[u8],
    mapping: &CsvMapping,
    currency: Currency,
    bank: (&str, AccountType),
    suspense: &str,
    max_rows: usize,
) -> Result<Vec<SourceRow>, CliError> {
    let (rows, _) = read_pdf(bytes, mapping, currency, bank)?.verified()?;
    if rows.len() > max_rows {
        return Err(invalid(format!("statement exceeds {max_rows} rows")));
    }
    let rows = prepare_pdf_rows(rows, currency, bank.0, suspense)?;
    source_rows(rows, ImportFormat::Pdf, currency, bank.0)
}

fn row_reference(
    prepared: &mut PreparedTransaction,
    format: ImportFormat,
    occurrences: &mut HashMap<String, usize>,
) -> Result<TransactionReference, CliError> {
    if let Some(reference) = prepared.reference.take() {
        return Ok(reference);
    }
    let bytes = serde_json::to_vec(prepared).map_err(|error| invalid(error.to_string()))?;
    let prefix = match format {
        ImportFormat::Csv => "csv",
        ImportFormat::Pdf => "pdf",
        ImportFormat::Json | ImportFormat::Ofx => "json",
    };
    let hash = format!("{prefix}:sha256:{:x}", Sha256::digest(bytes));
    // Count only unreferenced rows with the same normalized content, so unrelated
    // rows and explicit references cannot shift ordinals on overlapping imports.
    let ordinal = occurrences.entry(hash.clone()).or_default();
    *ordinal += 1;
    Ok(format!("{hash}:{ordinal}").parse()?)
}

/// Outcome of an atomic journal import or its dry run.
#[derive(Serialize)]
pub struct BatchResult {
    dry_run: bool,
    imported: usize,
    skipped: usize,
    errors: usize,
    transactions: Vec<ImportOutcome>,
    /// How completely a PDF statement was read.
    #[serde(skip_serializing_if = "Option::is_none")]
    statement: Option<StatementCheck>,
    /// Rules that matched rows but did not fire because a target is archived.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inactive_rules: Vec<db::rules::InactiveRuleNotice>,
}

#[derive(Serialize)]
struct ImportOutcome {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<crate::db::ids::TransactionId>,
    /// The row's transaction in this batch, kept even in a dry run (where
    /// `id` is withheld because the row is rolled back).
    #[serde(skip)]
    batch_transaction: Option<crate::db::ids::TransactionId>,
    date: String,
    description: String,
    reference: String,
    /// The change a PDF row makes to the statement account; negative is money out.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    amount: Option<MoneyField>,
    status: ImportStatus,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    settlement: Option<ImportSettlement>,
    /// The chosen contra account for a new statement posting, including in previews.
    #[serde(skip_serializing_if = "Option::is_none")]
    contra_account: Option<String>,
    /// The categorization rule that chose this line's contra account.
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<db::rules::RuleId>,
    /// What the rule linked and attributed, and the actions it skipped.
    #[serde(flatten)]
    rule_effects: db::audit::rule_actions::RuleEffects,
    /// What an imported `applies_to` link resolves to after the whole batch.
    #[serde(skip_serializing_if = "Option::is_none")]
    settlement_link: Option<super::report_aging::LinkNote>,
    /// Existing transaction that a skipped replay matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    existing_id: Option<TransactionId>,
    /// Stored lines of a committed posting, or of the existing transaction of
    /// a skipped replay, in posting order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    entries: Vec<ImportedEntry>,
    /// For a skipped replay, each submitted line that named a project and
    /// whether the existing line already carries that attribution.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    project_attribution: Vec<replay::ReplayAttribution>,
}

/// A stored line and its project split, when the import named one.
#[derive(Serialize)]
struct ImportedEntry {
    id: EntryId,
    account_code: String,
    direction: DebitOrCredit,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_split: Option<Submission<ProjectChange>>,
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum ImportStatus {
    Imported,
    Skipped,
    ZeroCash,
}

struct ImportContext<'a> {
    db: &'a Db,
    scope: &'a Company<'a>,
    actor: &'a db::Actor,
    format: ImportFormat,
    rules: &'a db::rules::RuleBook,
    bank: Option<&'a str>,
    suspense: Option<&'a str>,
    strategy: transactions::ConflictStrategy,
    dry_run: bool,
    matching: HoldMatchOptions,
}

impl ImportContext<'_> {
    /// The change a PDF row makes to the statement account.
    fn statement_amount(&self, prepared: &PreparedTransaction) -> Option<MoneyField> {
        let bank = self.bank.filter(|_| self.format == ImportFormat::Pdf)?;
        let minor = if prepared.zero_cash {
            0
        } else {
            let entry = prepared
                .entries
                .iter()
                .find(|entry| entry.account_code == bank)?;
            let amount = i128::from(entry.amount);
            match entry.direction {
                DebitOrCredit::Debit => amount,
                DebitOrCredit::Credit => -amount,
            }
        };
        Some(MoneyField::from_minor("amount", minor, prepared.currency))
    }

    fn post_batch(&self, prepared: Vec<PreparedTransaction>) -> Result<BatchResult, CliError> {
        let mut result = BatchResult {
            dry_run: self.dry_run,
            imported: 0,
            skipped: 0,
            errors: 0,
            transactions: Vec::with_capacity(prepared.len()),
            statement: None,
            inactive_rules: Vec::new(),
        };
        let mut notices = db::rules::InactiveRuleNotices::default();
        let mut tags = db::rules::StatementAccountTags::default();
        // Every transaction this batch creates gets a larger id than any
        // before it; a matched hold may name an earlier, committed one.
        let last_before: i64 = self.db.read().query_row(
            "SELECT COALESCE(MAX(id), 0) FROM transactions",
            [],
            |row| row.get(0),
        )?;
        let mut occurrences = HashMap::new();
        let mut metadata = Vec::with_capacity(prepared.len());
        for (index, prepared) in prepared.into_iter().enumerate() {
            metadata.push(prepared.metadata.as_ref().map(|m| m.as_str().to_owned()));
            let outcome = post_import(self, prepared, &mut occurrences, &mut notices, &mut tags)
                .map_err(|error| import_error(index + 1, error))?;
            match outcome.status {
                ImportStatus::Imported => result.imported += 1,
                ImportStatus::Skipped | ImportStatus::ZeroCash => result.skipped += 1,
            }
            result.transactions.push(outcome);
        }
        // Resolve links after the whole batch, so a payment may precede its
        // charge in the file. Reads see this batch's uncommitted postings; a
        // dry run reports those rows by position and reference, never by the
        // transaction id it is about to roll back.
        let batch_rows = if self.dry_run {
            dry_run_rows(&result.transactions, last_before)
        } else {
            HashMap::new()
        };
        let readable =
            crate::identity::may_perform(self.db.read(), self.actor, Operation::TxnShow)?;
        for (outcome, metadata) in result.transactions.iter_mut().zip(metadata) {
            if matches!(outcome.status, ImportStatus::Imported) {
                outcome.settlement_link = super::report_aging::LinkNote::for_metadata(
                    self.db.read(),
                    self.scope.slug().as_str(),
                    metadata.as_deref(),
                )?
                .map(|note| {
                    let note = note.within_batch(&batch_rows);
                    if readable {
                        note
                    } else {
                        note.withhold_details()
                    }
                });
            }
        }
        result.inactive_rules = notices.finish();
        Ok(result)
    }
}

/// The transactions a dry run created (ids above `last_before`), by id: each
/// row's 1-based position in the batch and its reference.
fn dry_run_rows(
    outcomes: &[ImportOutcome],
    last_before: i64,
) -> HashMap<crate::db::ids::TransactionId, (usize, String)> {
    outcomes
        .iter()
        .enumerate()
        .filter_map(|(index, outcome)| {
            outcome
                .batch_transaction
                .filter(|id| id.get() > last_before)
                .map(|id| (id, (index + 1, outcome.reference.clone())))
        })
        .collect()
}

fn import_error(row: usize, error: CliError) -> CliError {
    match error {
        CliError::Forbidden(message) => {
            CliError::Forbidden(format!("import transaction {row}: {message}"))
        }
        CliError::Unauthorized(message) => {
            CliError::Unauthorized(format!("import transaction {row}: {message}"))
        }
        CliError::ReferenceConflict(message) => {
            CliError::ReferenceConflict(format!("import transaction {row}: {message}"))
        }
        other => invalid(format!("import transaction {row}: {other}")),
    }
}

fn post_import(
    ctx: &ImportContext<'_>,
    mut prepared: PreparedTransaction,
    occurrences: &mut HashMap<String, usize>,
    notices: &mut db::rules::InactiveRuleNotices,
    tags: &mut db::rules::StatementAccountTags,
) -> Result<ImportOutcome, CliError> {
    let reference = row_reference(&mut prepared, ctx.format, occurrences)?;
    // A changed rule or chart cannot change the identity of a CSV replay.
    let skip_source = ctx.format.has_statement_rows()
        && ctx.strategy == transactions::ConflictStrategy::Skip
        && transactions::reference_exists(ctx.db.read(), ctx.scope.slug(), reference.as_str())?;
    if prepared.zero_cash {
        return record_zero_cash(ctx, prepared, reference);
    }
    if let Some(matched) = match_csv_hold(ctx, &prepared, &reference, tags, skip_source)? {
        return Ok(matched);
    }
    let (rule, contra_account) = if !skip_source && ctx.format.has_statement_rows() {
        let (rule, contra) = categorize_csv(&mut prepared, ctx, notices, tags)?;
        (rule, Some(contra))
    } else {
        (None, None)
    };
    let entries = prepared
        .entries
        .iter()
        .map(|entry| transactions::PostEntryParams {
            account_code: entry.account_code.clone(),
            direction: entry.direction,
            amount: entry.amount,
            memo: entry.memo.clone(),
            tax_category: entry.tax_category.clone(),
        })
        .collect::<Vec<_>>();
    let params = transactions::PostTransactionParams {
        company_slug: ctx.scope.slug(),
        description: &prepared.description,
        metadata: prepared
            .metadata
            .as_ref()
            .map(db::metadata::UserAnnotations::as_str),
        currency: prepared.currency,
        date: prepared.date,
        entries: &entries,
        correlate: None,
        reference: Some(reference.as_str()),
        on_conflict: ctx.strategy,
        actor: ctx.actor,
    };
    let amount = ctx.statement_amount(&prepared);
    let committed = commit(ctx, skip_source, &params, &prepared, rule)?;
    Ok(ImportOutcome {
        id: committed.id,
        batch_transaction: committed.batch_transaction,
        date: prepared.date.to_string(),
        description: prepared.description,
        reference: reference.into(),
        amount,
        status: committed.status,
        settlement: None,
        contra_account,
        rule: rule.map(|rule| rule.id().clone()),
        rule_effects: committed.rule_effects,
        settlement_link: None,
        existing_id: committed.existing_id,
        entries: committed.entries,
        project_attribution: committed.project_attribution,
    })
}

/// Settle a matching pending hold for a CSV row before ordinary posting.
fn match_csv_hold(
    ctx: &ImportContext<'_>,
    prepared: &PreparedTransaction,
    reference: &TransactionReference,
    tags: &mut db::rules::StatementAccountTags,
    skip_source: bool,
) -> Result<Option<ImportOutcome>, CliError> {
    let Some(bank) = ctx.bank.filter(|_| ctx.format.has_statement_rows()) else {
        return Ok(None);
    };
    let Some(entry) = prepared
        .entries
        .iter()
        .find(|entry| entry.account_code == bank)
    else {
        return Ok(None);
    };
    let payee = prepared.description.parse().ok();
    let tagged_account =
        if !skip_source && db::rules::statement_tag(&prepared.description).is_some() {
            tags.validate(ctx.scope, &prepared.description, bank)?
        } else {
            db::rules::statement_tag(&prepared.description)
        };
    let line = BankLine {
        reference,
        description: &prepared.description,
        payee: payee.as_ref(),
        date: prepared.date,
        currency: prepared.currency,
        bank,
        tagged_account,
        direction: entry.direction,
        amount: entry.amount,
        metadata: None,
    };
    let Some(matched) =
        match_bank_import(ctx.db, ctx.actor, ctx.scope.slug(), &line, ctx.matching)?
    else {
        return Ok(None);
    };
    let id = (!ctx.dry_run).then_some(matched.transaction_id);
    Ok(Some(ImportOutcome {
        id,
        batch_transaction: Some(matched.transaction_id),
        date: prepared.date.to_string(),
        description: prepared.description.clone(),
        reference: reference.to_string(),
        amount: ctx.statement_amount(prepared),
        status: ImportStatus::Imported,
        existing_id: None,
        entries: Vec::new(),
        project_attribution: Vec::new(),
        settlement: Some(ImportSettlement::new(
            matched.settlement,
            ctx.scope.slug().as_str(),
            ctx.bank,
            matched.currency,
            matched.date,
        )),
        contra_account: None,
        rule: None,
        rule_effects: db::audit::rule_actions::RuleEffects::default(),
        settlement_link: None,
    }))
}

/// The stored result of one journal in the batch.
struct Committed {
    id: Option<TransactionId>,
    /// The transaction this batch created, kept even in a dry run.
    batch_transaction: Option<TransactionId>,
    existing_id: Option<TransactionId>,
    status: ImportStatus,
    entries: Vec<ImportedEntry>,
    project_attribution: Vec<replay::ReplayAttribution>,
    rule_effects: db::audit::rule_actions::RuleEffects,
}

impl Committed {
    /// A posting this batch created. A dry run withholds the rolled-back ID
    /// and lines but still names the batch transaction for link notes.
    fn imported(
        created: TransactionId,
        entries: Vec<ImportedEntry>,
        rule_effects: db::audit::rule_actions::RuleEffects,
        dry_run: bool,
    ) -> Self {
        Self {
            id: (!dry_run).then_some(created),
            batch_transaction: Some(created),
            existing_id: None,
            status: ImportStatus::Imported,
            entries: if dry_run { Vec::new() } else { entries },
            project_attribution: Vec::new(),
            rule_effects: if dry_run {
                rule_effects.into_preview()
            } else {
                rule_effects
            },
        }
    }

    /// A skipped replay writes nothing. It reports the existing transaction so
    /// the caller can tell an attributed line from one that still needs a split.
    fn skipped(
        ctx: &ImportContext<'_>,
        existing: TransactionId,
        prepared: &PreparedTransaction,
    ) -> Result<Self, CliError> {
        let found = replay::describe(ctx.scope, existing, &prepared.entries)?;
        Ok(Self {
            id: None,
            batch_transaction: None,
            existing_id: Some(existing),
            status: ImportStatus::Skipped,
            entries: found.entries,
            project_attribution: found.attribution,
            rule_effects: db::audit::rule_actions::RuleEffects::default(),
        })
    }
}

fn record_zero_cash(
    ctx: &ImportContext<'_>,
    prepared: PreparedTransaction,
    reference: TransactionReference,
) -> Result<ImportOutcome, CliError> {
    let bank = ctx
        .bank
        .ok_or_else(|| invalid("CSV --account is required for zero-cash rows"))?;
    accounts::require_active(ctx.scope, bank)?;
    let already =
        transactions::reference_exists(ctx.db.read(), ctx.scope.slug(), reference.as_str())?;
    let recorded = if ctx.dry_run || already {
        false
    } else {
        db::zero_cash::record_posted(
            ctx.db,
            ctx.actor,
            ctx.scope.slug(),
            &db::zero_cash::ZeroCashRow {
                reference: reference.as_str().to_owned(),
                date: prepared.date,
                description: prepared.description.clone(),
                account: bank.to_owned(),
            },
        )?
    };
    let existing_id =
        transactions::find_reference(ctx.db.read(), ctx.scope.slug(), reference.as_str())?;
    let amount = ctx.statement_amount(&prepared);
    Ok(ImportOutcome {
        id: None,
        batch_transaction: None,
        date: prepared.date.to_string(),
        description: prepared.description,
        reference: reference.into(),
        amount,
        status: if already || (!recorded && !ctx.dry_run) {
            ImportStatus::Skipped
        } else {
            ImportStatus::ZeroCash
        },
        settlement: None,
        contra_account: None,
        rule: None,
        rule_effects: db::audit::rule_actions::RuleEffects::default(),
        settlement_link: None,
        existing_id,
        entries: Vec::new(),
        project_attribution: Vec::new(),
    })
}

/// Post one journal, or validate a skipped replay, then record its project splits.
fn commit(
    ctx: &ImportContext<'_>,
    skip_source: bool,
    params: &transactions::PostTransactionParams<'_>,
    prepared: &PreparedTransaction,
    rule: Option<&db::rules::Rule>,
) -> Result<Committed, CliError> {
    let source = transactions::PostingSource::Import;
    if skip_source {
        transactions::build_journal(ctx.db.read(), params, source)?;
        let reference = params.reference.unwrap_or_default();
        let existing = transactions::find_reference(ctx.db.read(), ctx.scope.slug(), reference)?
            .ok_or_else(|| {
                CliError::Database(format!(
                    "skipped reference '{reference}' has no transaction"
                ))
            })?;
        return Committed::skipped(ctx, existing, prepared);
    }
    let posted = Granted::<Post>::with_db(ctx.db, ctx.actor, |grant| {
        db::audit::rule_actions::post_categorized(grant, params, source, rule)
    })?;
    match posted.result {
        transactions::PostResult::Created(id) => {
            // A dry run still validates the splits before its rollback.
            let entries = record_lines(ctx, id, prepared)?;
            Ok(Committed::imported(
                id,
                entries,
                posted.effects,
                ctx.dry_run,
            ))
        }
        transactions::PostResult::Skipped(existing) => Committed::skipped(ctx, existing, prepared),
    }
}

/// Read the stored lines of a new posting and record any requested project splits.
fn record_lines(
    ctx: &ImportContext<'_>,
    id: TransactionId,
    prepared: &PreparedTransaction,
) -> Result<Vec<ImportedEntry>, CliError> {
    let stored = transactions::get_entries_for_transaction(ctx.scope, id)?;
    let lines_match = stored.len() == prepared.entries.len()
        && stored
            .iter()
            .zip(&prepared.entries)
            .all(|(row, line)| row.account_code == line.account_code);
    if !lines_match {
        return Err(CliError::Database(format!(
            "stored lines of transaction {id} do not match the imported journal"
        )));
    }
    stored
        .into_iter()
        .zip(&prepared.entries)
        .map(|(row, line)| {
            let project_split = line
                .project
                .as_ref()
                .map(|target| {
                    ProjectWrite::Split {
                        entry: row.id,
                        date: prepared.date,
                        splits: vec![SplitInput {
                            project: target.project.clone(),
                            amount_minor: row.amount,
                            billable: target.billable,
                        }],
                    }
                    .submit(ctx.db, ctx.actor, ctx.scope.slug())
                })
                .transpose()?;
            Ok(ImportedEntry {
                id: row.id,
                account_code: row.account_code,
                direction: row.direction,
                project_split,
            })
        })
        .collect()
}

fn load_csv_rules(
    scope: &Company<'_>,
    format: ImportFormat,
    bank: Option<&str>,
    suspense: Option<&str>,
) -> Result<db::rules::RuleBook, CliError> {
    if !format.has_statement_rows() {
        return Ok(db::rules::RuleBook::default());
    }
    for code in [bank, suspense].into_iter().flatten() {
        accounts::require_active(scope, code)
            .map_err(|error| invalid(format!("statement account validation: {error}")))?;
    }
    db::rules::RuleBook::load(scope)
}

/// Read the PDF named on the command line and prepare its rows.
fn read_pdf_file(
    scope: &Company<'_>,
    args: &TxnImportArgs,
) -> Result<(Vec<PreparedTransaction>, Option<StatementCheck>), CliError> {
    let (bank, suspense) =
        statement_accounts("PDF", args.account.as_deref(), args.suspense.as_deref())?;
    let currency = CurrencySetting::from(args.options.currency).try_into()?;
    let account_type =
        accounts::row_to_account(&accounts::get_active_account(scope, bank)?)?.account_type();
    let statement = read_pdf(
        &args.file.read_bytes()?,
        &args.options.mapping,
        currency,
        (bank, account_type),
    )?;
    let (rows, check) = if args.allow_unverified {
        statement.unverified()
    } else {
        statement.verified().map_err(|error| {
            invalid(format!(
                "{error}\nPreview the rows that were read with --allow-unverified --dry-run, or import a CSV or OFX export instead."
            ))
        })?
    };
    Ok((
        prepare_pdf_rows(rows, currency, bank, suspense)?,
        Some(check),
    ))
}

/// Route the suspense line to an explicit tag or the first matching rule.
/// Return the firing rule and track inactive rules that matched first.
fn categorize_csv<'a>(
    prepared: &mut PreparedTransaction,
    ctx: &ImportContext<'a>,
    notices: &mut db::rules::InactiveRuleNotices,
    tags: &mut db::rules::StatementAccountTags,
) -> Result<(Option<&'a db::rules::Rule>, String), CliError> {
    let bank = ctx.bank.ok_or_else(|| invalid("missing bank account"))?;
    let fallback = ctx
        .suspense
        .ok_or_else(|| invalid("missing suspense account"))?;
    let bank_entry = prepared
        .entries
        .iter()
        .find(|entry| entry.account_code == bank)
        .ok_or_else(|| invalid("statement row has no bank entry"))?;
    let amount = Money::from_minor(i128::from(bank_entry.amount), prepared.currency);
    let line = db::rules::LineFacts::bank_line(&prepared.description, bank_entry.direction, amount);
    let (contra, firing) = ctx
        .rules
        .statement_contra_account(ctx.scope, &line, bank, fallback, tags)?;
    notices.note(&firing);
    let contra_entry = prepared
        .entries
        .iter_mut()
        .find(|entry| entry.account_code == fallback)
        .ok_or_else(|| invalid("statement row has no suspense entry"))?;
    contra_entry.account_code.clone_from(&contra);
    Ok((firing.rule, contra))
}

/// Run the CSV/JSON/PDF importer, committing the entire batch or rolling it back.
///
/// # Errors
///
/// Returns [`CliError`] for invalid input, posting/conflict errors, or I/O errors.
pub fn run(
    cli: &Cli,
    db: &Db,
    company: &str,
    args: &TxnImportArgs,
    format: ImportFormat,
) -> Result<(), CliError> {
    let TxnImportArgs {
        file,
        dry_run,
        options,
        account,
        suspense,
        on_conflict,
        hold_matching,
        allow_unverified,
        ..
    } = args;
    let strategy = match on_conflict {
        OnConflictArg::Error => transactions::ConflictStrategy::Error,
        OnConflictArg::Skip => transactions::ConflictStrategy::Skip,
    };
    if *allow_unverified && format != ImportFormat::Pdf {
        return Err(CliError::Usage(
            "--allow-unverified applies only to PDF import".into(),
        ));
    }
    let actor = cli.principal();
    let company_slug: CompanySlug = company.parse()?;
    let (prepared, check) = if format == ImportFormat::Pdf {
        let scope = Company::bind(db.read(), company_slug.clone())?;
        read_pdf_file(&scope, args)?
    } else {
        let prepared = read_transactions(
            &file.read_text()?,
            format,
            options,
            account.as_deref(),
            suspense.as_deref(),
        )?;
        (prepared, None)
    };
    let import = || {
        let scope = Company::bind(db.read(), company_slug)?;
        let rules = load_csv_rules(&scope, format, account.as_deref(), suspense.as_deref())?;
        let ctx = ImportContext {
            db,
            scope: &scope,
            actor: &actor,
            format,
            rules: &rules,
            bank: account.as_deref(),
            suspense: suspense.as_deref(),
            strategy,
            dry_run: *dry_run,
            matching: *hold_matching,
        };
        let result = BatchResult {
            statement: check,
            ..ctx.post_batch(prepared)?
        };
        // Render before committing, so a serialization failure cannot hide a commit.
        // A rendering error must leave the ledger untouched.
        Ok((
            render_result(cli, company, &result)?,
            link_note_lines(cli, &result),
        ))
    };
    let (rendered, notes) = if *dry_run {
        db.preview_write_batch(import)?
    } else {
        db.in_write_batch(import)?
    };
    print_rendered(rendered.as_deref(), &notes);
    Ok(())
}

pub(crate) fn render_result(
    cli: &Cli,
    company: &str,
    result: &BatchResult,
) -> Result<Option<String>, CliError> {
    if crate::cli::resolve_format(None, cli) == OutputFormat::Json {
        let envelope = json::Envelope {
            ok: true,
            meta: cli.meta(Operation::TxnImport, Some(company)),
            data: Some(result),
            error: None,
        };
        return serde_json::to_string_pretty(&envelope)
            .map(Some)
            .map_err(|error| invalid(format!("import output: {error}")));
    }
    if cli.verbosity.quiet {
        return Ok(None);
    }
    let action = if result.dry_run {
        "Would import"
    } else {
        "Imported"
    };
    let matched = result
        .transactions
        .iter()
        .filter(|row| row.settlement.is_some())
        .count();
    let mut summary = format!(
        "{action} {} transactions, skipped {} duplicates.",
        result.imported, result.skipped
    );
    if matched > 0 {
        let _ = write!(summary, " Matched {matched} card holds to posted charges.");
    }
    if let Some(check) = &result.statement {
        let _ = write!(summary, "\n{check}");
        if result.dry_run {
            write_preview(&mut summary, &result.transactions);
        }
    }
    for row in &result.transactions {
        if let Some(rule) = &row.rule {
            let effects = row.rule_effects.describe();
            if !effects.is_empty() {
                let _ = write!(summary, "\n{}: rule {rule}: {effects}", row.reference);
            }
        }
    }
    for notice in &result.inactive_rules {
        let _ = write!(summary, "\n{}", notice.message);
    }
    // A skipped duplicate records no project split. Say where each requested
    // project stands on the existing transaction.
    for row in &result.transactions {
        if row.project_attribution.is_empty() {
            continue;
        }
        let _ = write!(
            summary,
            "\nSkipped {}: no project split was recorded.",
            row.reference
        );
        for line in &row.project_attribution {
            let _ = write!(summary, "\n  {}", line.notice());
        }
    }
    Ok(Some(summary))
}

/// List the rows of a previewed PDF, so they can be compared with the statement.
fn write_preview(summary: &mut String, rows: &[ImportOutcome]) {
    let amounts = rows
        .iter()
        .map(|row| {
            row.amount
                .map(|amount| format_money_grouped(amount.money()))
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    let width = amounts.iter().map(String::len).max().unwrap_or_default();
    summary.push_str("\nRows (negative amounts are money out):");
    for (row, amount) in rows.iter().zip(amounts) {
        let _ = write!(
            summary,
            "\n  {}  {amount:>width$}  {}",
            row.date, row.description
        );
    }
}

/// Table-mode `[note]`/`[warn]` lines for each row's settlement link, written
/// to stderr like `txn post` so stdout stays parseable. None in JSON or quiet
/// mode, where the notes are in the JSON result or suppressed.
pub(crate) fn link_note_lines(cli: &Cli, result: &BatchResult) -> Vec<String> {
    if crate::cli::resolve_format(None, cli) == OutputFormat::Json || cli.verbosity.quiet {
        return Vec::new();
    }
    result
        .transactions
        .iter()
        .flat_map(|row| {
            row.settlement_link
                .as_ref()
                .map(super::report_aging::LinkNote::lines)
                .unwrap_or_default()
                .into_iter()
                .map(move |line| format!("{}: {line}", row.reference))
        })
        .collect()
}

/// Print a rendered import result on stdout and its link notes on stderr.
pub(crate) fn print_rendered(rendered: Option<&str>, notes: &[String]) {
    if let Some(rendered) = rendered {
        println!("{rendered}");
    }
    for line in notes {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A retried statement import is matched by a hash of these bytes, so they
    /// must not change between releases.
    #[test]
    fn default_mapping_keeps_the_form_that_identifies_a_retry() -> Result<(), serde_json::Error> {
        let bytes = r#"{"date_col":"date","description_col":"description","amount_col":"amount","reference_col":null,"date_format":"%Y-%m-%d","positive_amount":"inflow"}"#;
        assert_eq!(serde_json::to_string(&CsvMapping::default())?, bytes);
        let explicit = serde_json::from_str::<CsvMapping>(r#"{"positive_amount":"inflow"}"#)?;
        assert_eq!(serde_json::to_string(&explicit)?, bytes);
        Ok(())
    }

    #[test]
    fn dry_run_rows_are_only_transactions_the_batch_created() -> Result<(), CliError> {
        let outcome = |id: Option<i64>, reference: &str| -> Result<ImportOutcome, CliError> {
            Ok(ImportOutcome {
                id: None,
                batch_transaction: id.map(crate::db::ids::fixture_id).transpose()?,
                date: "2026-01-01".into(),
                description: "x".into(),
                reference: reference.into(),
                amount: None,
                status: ImportStatus::Imported,
                settlement: None,
                contra_account: None,
                rule: None,
                rule_effects: db::audit::rule_actions::RuleEffects::default(),
                settlement_link: None,
                existing_id: None,
                entries: Vec::new(),
                project_attribution: Vec::new(),
            })
        };
        // Row 1 settled a hold committed earlier (id 4); rows 2 and 4 are new.
        let rows = dry_run_rows(
            &[
                outcome(Some(4), "HOLD")?,
                outcome(Some(11), "INV-9")?,
                outcome(None, "DUP")?,
                outcome(Some(12), "PAY-9")?,
            ],
            10,
        );
        let id = crate::db::ids::fixture_id;
        assert_eq!(
            rows,
            HashMap::from([
                (id(11)?, (2, "INV-9".to_string())),
                (id(12)?, (4, "PAY-9".to_string())),
            ])
        );
        Ok(())
    }

    #[test]
    fn statement_csv_rows_refuse_reserved_references_and_keep_blank_cells() {
        let statement = |reference: &str| {
            read_csv_statement(
                &format!(
                    "date,description,amount,reference\n2026-01-01,Coffee,-4.50,{reference}\n"
                ),
                &CsvMapping::default(),
                Currency::USD,
                "1000",
                "5000",
                10,
            )
        };
        let error = statement("TXN:12").err().map(|error| error.to_string());
        assert!(
            error.as_deref().is_some_and(|message| message
                .contains("CSV row 2: reference 'TXN:12' starts with the reserved prefix 'txn:'")),
            "{error:?}"
        );
        let rows = statement("INV-12").unwrap_or_default();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].reference.as_str(), "INV-12");
        // A blank cell still means "no reference": the row gets a content hash.
        let rows = statement(" ").unwrap_or_default();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].reference.as_str().starts_with("csv:sha256:"));
    }
}
