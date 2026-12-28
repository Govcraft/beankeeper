//! Typed MCP inputs. Amount strings use major units, as in CLI flags.
use agent_uri::AgentUri;
use beankeeper::{
    core::investments::PositiveQuantity,
    types::{
        AccountCode, AccountName, AccountType, Currency, DebitOrCredit, ExchangeRate, Sha256Hex,
    },
};
use schemars::{JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

use super::input_values::{
    CalendarDate, CompanySlug, DecimalAmount, Month, NonEmpty, PageLimit, PageOffset,
    SecuritySymbol, Text,
};
use super::statement_file::{StatementFileError, StatementFileName};
use crate::cli::ActorFilterArg;
use crate::commands::{
    reference::TransactionReference,
    report_periods::CompareArg,
    txn_clear::StatementAmount,
    txn_import::{CsvMapping, InputTransaction, MAX_JOURNAL_BATCH},
};
use crate::db::audit::recategorize::{MAX_SPLIT_LINES, SplitAmount};
use crate::db::audit::receipts::{AuditCursor, ReceiptContinuation, ReceiptId, ReceiptPageLimit};
use crate::db::audit::setup::{
    Generation,
    books::{
        BookPurpose, BookSettings, ChartTemplate, FiscalYearStart, ProfileRevision, SetupReference,
    },
    openings::OpeningDescription,
    statements::{
        StatementContent, StatementFormat, StatementImport, StatementInput, StatementRequest,
        StatementSource,
    },
};
use crate::db::audit::{AuditPageLimit, AuditPageOffset, txn_links::TxnLinkKind};
use crate::db::rules::{DescriptionPattern, RuleId, RulePriority};
use crate::db::skipped_rows::ImportKey;
use crate::db::standing::{BookkeepingPolicy, InformPreference};
use crate::db::{
    ActorLabel,
    companies::CompanyName,
    holds::{EntryStatus, HoldMatchOptions, SettlementAmount, StaleHoldAge},
    ids::{EntryId, PartnerTransactionId, StatementBatchId, TransactionId},
    investments::LotId,
    metadata::{AnnotationKey, AnnotationKeys, AnnotationValues},
    proposals::ProposalId,
};

pub(crate) use crate::db::audit::{AuditAction as AuditActionArg, AuditEntity as AuditEntityArg};

use crate::error::CliError;

pub(crate) use crate::commands::collection::wire::{
    CollectionCheckout, CollectionDelivery, CollectionEvidence, CollectionPayout,
    CollectionReceiptResolution, CollectionRefund, CollectionShow,
};
pub(crate) use crate::commands::loan::wire::{LoanPay, LoanSchedule};
pub(crate) use crate::commands::payroll::wire::{
    PayrollFund, PayrollImport, PayrollPreview, PayrollShow,
};

type Company = Text<CompanySlug>;
type Account = Text<AccountCode>;
type Date = Text<CalendarDate>;
pub(crate) use crate::commands::expense_claim::wire::{
    ExpenseAmendInput, ExpenseCreateInput, ExpenseIntakeInput, ExpensePaymentInput,
    ExpenseReceiptInput, ExpenseRejectInput, ExpenseRevisionInput, ExpenseShowInput,
    ExpenseVoidInput,
};
pub(crate) use crate::commands::fixed_asset::tax::{
    FixedAssetTaxPost, FixedAssetTaxSet, FixedAssetTaxShow, FixedAssetTaxWorksheet,
};
pub(crate) use crate::commands::fixed_asset::wire::{
    FixedAssetAt, FixedAssetDispose, FixedAssetList, FixedAssetRegister,
};
pub(crate) use crate::commands::inventory::wire::{
    StockHistoryInput, StockItemSelector, StockLinkInput, StockMoveInput, StockMovementSelector,
    StockRegisterInput, StockValuationInput,
};
type Amount = Text<DecimalAmount>;
type Reference = Text<TransactionReference>;
type Comparison = Text<CompareArg>;

// MCP arguments use the same human-facing parser as CLI flags.
fn deserialize_currency<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Currency, D::Error> {
    Text::<Currency>::deserialize(deserializer).map(Text::into_inner)
}

pub(crate) fn deserialize_optional_currency<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Currency>, D::Error> {
    Option::<Text<Currency>>::deserialize(deserializer).map(|value| value.map(Text::into_inner))
}

/// Decode JSON text only at fields whose wire shape is an object or array.
pub(crate) fn deserialize_structured<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    let input = match value {
        Value::String(encoded) => {
            if !encoded.trim_ascii_start().starts_with(['{', '[']) {
                return Err(de::Error::custom("expected a JSON object or array"));
            }
            serde_json::from_str(&encoded)
        }
        native => T::deserialize(native),
    };
    input.map_err(de::Error::custom)
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum OnConflictArg {
    Error,
    Skip,
}

fn optional_direction_schema(_: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({
        "type": ["string", "null"],
        "enum": [DebitOrCredit::Debit.code(), DebitOrCredit::Credit.code(), Value::Null]
    })
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ClearanceArg {
    Uncleared,
    Cleared,
    Reconciled,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum AgingMethodArg {
    Fifo,
    Specific,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ReconciliationModeArg {
    Bank,
    Settlement,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum PeriodArg {
    Month,
    Quarter,
    Year,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompanyShow {
    /// Slug of the company to show or delete, as listed by `company_list`.
    pub slug: Company,
}

impl JsonSchema for CompanyName {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "CompanyName".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "description": "Display name. Surrounding whitespace is removed. Supply at least one non-whitespace character."
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompanyCreate {
    /// Slug for the new company: 1 to 64 lowercase letters, digits or hyphens, starting with a letter or digit, such as acme-llc. Other tools take it as `company`.
    pub slug: Company,
    /// Display name of the new company, such as Acme LLC. Surrounding whitespace is removed and it must not be blank.
    pub name: CompanyName,
    /// Free-text note about the company. Omit for none.
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountCreate {
    pub company: Company,
    /// Code for the new account: digits, dots and hyphens only, such as 1000 or 6100.10. It must be new to the company.
    pub code: Account,
    /// Display name of the new account, such as Operating Cash. It must not be blank.
    pub name: Text<AccountName>,
    /// Type of the new account: asset, liability, equity, revenue or expense.
    #[schemars(with = "Text<AccountType>")]
    pub account_type: AccountType,
    /// Tax category given to entries posted to this account when the posting names none. Omit for no default.
    pub default_tax_category: Option<String>,
    /// ISO 4217 code of the currency the account is held in, for a foreign-currency asset or liability. Defaults to the book's functional currency.
    #[schemars(with = "Option<Text<Currency>>")]
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    pub native_currency: Option<Currency>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FxPostInput {
    pub company: Company,
    /// Code of the foreign-currency account that receives the movement: one whose native currency differs from the book's functional currency.
    pub account: Account,
    /// Code of the active account for the balancing line, which is posted in the book's functional currency.
    pub offset_account: Account,
    /// Side of the line posted to `account`: debit or credit.
    pub direction: Text<DebitOrCredit>,
    /// Positive amount of the movement as an integer in minor units of the account's native currency, such as 12550 for 125.50 EUR.
    #[schemars(with = "i64", range(min = 1))]
    pub native_minor: crate::db::amounts::PositiveMinorUnits,
    /// Exchange rate as a positive decimal: functional-currency major units per one native major unit, such as 1.0850.
    #[schemars(with = "Text<ExchangeRate>")]
    pub rate: ExchangeRate,
    /// Posting date as YYYY-MM-DD.
    pub date: crate::request::CalendarDateArg,
    /// Description of the posting, shown in transaction lists.
    pub description: String,
    /// Unique reference for this posting within the company, such as FX-1001.
    pub reference: Reference,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FxRevalueInput {
    pub company: Company,
    /// Code of the foreign-currency account to revalue. Omit to revalue every active foreign-currency monetary account.
    pub account: Option<Account>,
    /// Code of the account that receives the unrealized exchange gain or loss.
    pub fx_gain_loss_account: Account,
    /// Revaluation date as YYYY-MM-DD.
    pub as_of: crate::request::CalendarDateArg,
    /// Rate to revalue at, as a positive decimal of functional major units per one native major unit. Omit to use the last recorded rate for each currency pair.
    #[schemars(with = "Option<Text<ExchangeRate>>")]
    pub rate: Option<ExchangeRate>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountClassify {
    pub company: Company,
    /// Code of the existing account to classify, as listed by `account_list`.
    pub code: Account,
    /// How cash-flow reports treat the account: `non_cash`, cash or `cash_equivalent`.
    pub cash_class: Text<beankeeper::types::CashClass>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountRename {
    pub company: Company,
    /// Code of the existing account to rename, as listed by `account_list`, such as 1000.
    pub code: Account,
    /// New display name for the account. It must not be blank.
    pub name: Text<AccountName>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountList {
    pub company: Company,
    /// Only list accounts of this type: asset, liability, equity, revenue or expense. Omit for all types.
    #[schemars(with = "Option<Text<AccountType>>")]
    pub account_type: Option<AccountType>,
    /// Only list accounts whose name contains this text, ignoring case. Omit for all names.
    pub name: Option<String>,
    /// Set true to include debit, credit, and balance totals. Defaults to false.
    #[serde(default)]
    pub with_balances: bool,
    /// First date of activity counted in balance totals, inclusive, as YYYY-MM-DD, on or before `to`. Ignored unless `with_balances` is true; omit for no start date.
    pub from: Option<Date>,
    /// Last date of activity counted in balance totals, inclusive, as YYYY-MM-DD. Ignored unless `with_balances` is true; omit for no end date.
    pub to: Option<Date>,
    /// ISO 4217 currency of the balance totals. Required when the company uses several currencies.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountShow {
    pub company: Company,
    /// Code of the account to show, as listed by `account_list`.
    pub code: Account,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnList {
    pub company: Company,
    /// Only list transactions with an entry on this account code. Omit for all accounts.
    pub account: Option<Account>,
    /// First transaction date to list, inclusive, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last transaction date to list, inclusive, as YYYY-MM-DD. Omit for no end date.
    pub to: Option<Date>,
    pub limit: Option<PageLimit>,
    /// Transactions to skip before the page starts, for paging with `limit`. Defaults to 0.
    pub offset: Option<PageOffset>,
    /// Only list transactions whose description contains this text, ignoring case. Omit for no description filter.
    pub description: Option<String>,
    /// Only match entries with an amount greater than this decimal in major units, such as 100.00. Omit for no lower bound.
    pub amount_gt: Option<Amount>,
    /// Only match entries with an amount less than this decimal in major units, such as 500.00. Omit for no upper bound.
    pub amount_lt: Option<Amount>,
    /// Only match entries with exactly this amount, as a decimal in major units, such as 125.50. Omit for no exact-amount filter.
    pub amount_eq: Option<Amount>,
    /// Only list postings in this ISO 4217 currency. With amount filters, defaults to the book's functional currency or its sole posting currency. Specify the currency for foreign postings.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Only list the transaction posted with exactly this reference, its idempotency key. Omit for no reference filter.
    pub reference: Option<Reference>,
    /// Only list transactions whose stored metadata contains this text, ignoring case. For an exact key match use `meta`.
    pub metadata: Option<String>,
    /// Exact metadata filters as an array of `KEY=VALUE` strings on top-level keys, combined with AND, such as `["invoice=INV-1001"]`. Numbers and booleans match by their JSON text. Defaults to none.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub meta: Vec<String>,
    /// Only list transactions with an entry carrying exactly this tax category. Omit for no tax filter.
    pub tax_category: Option<String>,
    /// Only match entries on this side: debit or credit. Omit to match either side.
    #[serde(default)]
    #[schemars(schema_with = "optional_direction_schema")]
    pub direction: Option<DebitOrCredit>,
    /// Set true to include reversed transactions and their reversals in results and counts. Defaults to false.
    #[serde(default)]
    pub include_reversed: bool,
    /// Set true to also match entry filters against lines a recategorization moved away and its offsetting lines. Defaults to false.
    #[serde(default)]
    pub include_recategorized: bool,
    /// Set true to return only the number of matching transactions, not the rows. Defaults to false.
    #[serde(default)]
    pub count: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnReverse {
    pub company: Company,
    /// ID of the posted transaction to reverse, as returned by `txn_post` or listed by `txn_list`.
    pub id: TransactionId,
    /// Date of the reversing transaction as YYYY-MM-DD, on or after the original transaction date. Defaults to today.
    pub date: Option<Date>,
    /// Description of the reversing transaction. Defaults to "Reversal of #ID: ORIGINAL DESCRIPTION".
    pub description: Option<String>,
    /// Unique reference for the reversing transaction. Defaults to reversal-of-ID; pass the same explicit value again for a safe retry.
    pub reference: Option<Reference>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnLink {
    pub company: Company,
    /// ID of the source transaction, such as the refund or payment, as listed by `txn_list`.
    pub source_id: TransactionId,
    /// ID of the related transaction, such as the original charge or invoice, as listed by `txn_list`.
    pub target_id: TransactionId,
    /// Purpose of the link: transfer, refund, payment, adjustment, recategorization or related. For payment, `source_id` is the payment and `target_id` the charge it paid.
    pub kind: TxnLinkKind,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnRecategorize {
    pub company: Company,
    /// ID of the transaction to correct, as listed by `txn_list`. Supply exactly one of `id` or `reference`.
    pub id: Option<TransactionId>,
    /// Reference the transaction to correct was posted with. Supply exactly one of `id` or `reference`.
    pub reference: Option<Reference>,
    /// Code of the active account that receives the selected line. Supply exactly one of `to_account` or `split`.
    pub to_account: Option<Account>,
    /// Destination lines that replace the selected line, as an alternative to `to_account`. Amounts are on the source line's side; a negative amount posts on the opposite side. The amounts must total the source line.
    #[serde(default, deserialize_with = "deserialize_structured")]
    #[schemars(length(min = 2, max = MAX_SPLIT_LINES))]
    pub split: Vec<RecategorizeSplitLine>,
    /// Code of the account the selected line is on now. If the transaction has more than one line on it, also give `entry_id`.
    pub from_account: Option<Account>,
    /// ID of the source entry to move, as shown by `txn_show`. For an earlier recategorization, select a live destination entry. Needed when `from_account` alone does not pick one line.
    pub entry_id: Option<EntryId>,
    /// Posting date of the correction as YYYY-MM-DD, on or after the source transaction date. Defaults to the source date.
    pub date: Option<Date>,
    /// Tax category for the `to_account` line. Defaults to the source line's category.
    pub tax_category: Option<String>,
    /// Description for the recategorization posting. Omit to let the ledger write one.
    pub description: Option<String>,
    /// Idempotency reference for the new posting, unique within the company. Send it with `on_conflict` skip to retry the same request safely. Omit for none.
    pub posting_reference: Option<Reference>,
    /// What to do when `posting_reference` is already in use: error (default) refuses the call; skip returns the earlier result if it was this same request.
    pub on_conflict: Option<OnConflictArg>,
}

/// One destination line of a split recategorization.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecategorizeSplitLine {
    /// Code of the active account that receives this part of the source line.
    pub account: Account,
    /// Nonzero decimal in major units on the source line's side, for example "100.00". A negative amount such as "-2.90" posts on the opposite side.
    pub amount: Text<SplitAmount>,
    /// Tax category for this line. Defaults to the account's default category.
    pub tax_category: Option<String>,
    /// Line memo. Defaults to the source line's memo.
    pub memo: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnBulkRecategorize {
    pub company: Company,
    /// Code of the source account. It selects the line to move in each matched transaction.
    pub account: Account,
    /// Code of the active account that receives each matched line.
    pub to_account: Account,
    /// First transaction date to match, inclusive, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last transaction date to match, inclusive, as YYYY-MM-DD. Omit for no end date.
    pub to: Option<Date>,
    /// Only match transactions whose description contains this text, ignoring case. Omit for no description filter.
    pub description: Option<String>,
    /// Only match entries with an amount greater than this decimal in major units, such as 100.00. Omit for no lower bound.
    pub amount_gt: Option<Amount>,
    /// Only match entries with an amount less than this decimal in major units, such as 500.00. Omit for no upper bound.
    pub amount_lt: Option<Amount>,
    /// Only match entries with exactly this amount, as a decimal in major units, such as 125.50. Omit for no exact-amount filter.
    pub amount_eq: Option<Amount>,
    /// ISO 4217 currency of the amount filters. Required with an amount filter when the company uses several currencies.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Only match the transaction posted with exactly this reference. Omit for no reference filter.
    pub reference: Option<Reference>,
    /// Only match transactions whose stored metadata contains this text, ignoring case. For an exact key match use `meta`.
    pub metadata: Option<String>,
    /// Exact metadata filters as an array of `KEY=VALUE` strings on top-level keys, combined with AND, such as `["invoice=INV-1001"]`. Defaults to none.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub meta: Vec<String>,
    /// Only match entries carrying exactly this tax category. Omit for no tax filter.
    pub tax_category: Option<String>,
    /// Only match entries on this side: debit or credit. Omit to match either side.
    #[serde(default)]
    #[schemars(schema_with = "optional_direction_schema")]
    pub direction: Option<DebitOrCredit>,
    /// Set true to validate the batch and return the matched count, totals, a sample and a `selection_token` without writing. Defaults to false.
    #[serde(default)]
    pub dry_run: bool,
    /// The `selection_token` returned by a dry run of this tool with the same filters. If the filters now match other lines, nothing is written and `SELECTION_CHANGED` is returned.
    pub selection_token: Option<Text<crate::db::audit::bulk::SelectionToken>>,
    /// Posting date of the corrections as YYYY-MM-DD. Defaults to each source transaction's date.
    pub date: Option<Date>,
    /// Tax category for each destination line. Defaults to each source line's category.
    pub to_tax_category: Option<String>,
    /// Description for each correcting posting. Omit to let the ledger write one.
    pub posting_description: Option<String>,
    /// Idempotency reference for the batch, unique within the company. Send it with `on_conflict` skip to retry the same batch safely. Omit for none.
    pub posting_reference: Option<Reference>,
    /// What to do when `posting_reference` is already in use: error (default) refuses the call; skip returns the recorded result if it was this same batch.
    pub on_conflict: Option<OnConflictArg>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnBulkAssociate {
    pub company: Company,
    /// ID of the active customer or vendor to link to each matched transaction, as returned by `counterparty_create` or listed by `counterparty_list`.
    pub counterparty: crate::db::counterparties::CounterpartyId,
    /// Set true to replace links to other customers or vendors. Defaults to false, which skips and counts those transactions.
    #[serde(default)]
    pub replace_existing: bool,
    /// Only match transactions with an entry on this account code. Omit for all accounts.
    pub account: Option<Account>,
    /// First transaction date to match, inclusive, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last transaction date to match, inclusive, as YYYY-MM-DD. Omit for no end date.
    pub to: Option<Date>,
    /// Only match transactions whose description contains this text, ignoring case. Omit for no description filter.
    pub description: Option<String>,
    /// Only match entries with an amount greater than this decimal in major units, such as 100.00. Omit for no lower bound.
    pub amount_gt: Option<Amount>,
    /// Only match entries with an amount less than this decimal in major units, such as 500.00. Omit for no upper bound.
    pub amount_lt: Option<Amount>,
    /// Only match entries with exactly this amount, as a decimal in major units, such as 125.50. Omit for no exact-amount filter.
    pub amount_eq: Option<Amount>,
    /// ISO 4217 currency of the amount filters. Required with an amount filter when the company uses several currencies.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Only match the transaction posted with exactly this reference. Omit for no reference filter.
    pub reference: Option<Reference>,
    /// Only match transactions whose stored metadata contains this text, ignoring case. For an exact key match use `meta`.
    pub metadata: Option<String>,
    /// Exact metadata filters as an array of `KEY=VALUE` strings on top-level keys, combined with AND, such as `["invoice=INV-1001"]`. Defaults to none.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub meta: Vec<String>,
    /// Only match entries carrying exactly this tax category. Omit for no tax filter.
    pub tax_category: Option<String>,
    /// Only match entries on this side: debit or credit. Omit to match either side.
    #[serde(default)]
    #[schemars(schema_with = "optional_direction_schema")]
    pub direction: Option<DebitOrCredit>,
    /// Set true to validate the batch and return the matched count, totals, a sample and a `selection_token` without writing. Defaults to false.
    #[serde(default)]
    pub dry_run: bool,
    /// The `selection_token` returned by a dry run of this tool with the same filters. If the filters now match other lines, nothing is written and `SELECTION_CHANGED` is returned.
    pub selection_token: Option<Text<crate::db::audit::bulk::SelectionToken>>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnBulkAttribute {
    pub company: Company,
    /// Code of the revenue or expense account. It selects the entry to attribute in each matched transaction.
    pub account: Account,
    /// ID of the project that receives the full amount of each matched entry, as returned by `project_create` or listed by `project_list`.
    pub project: crate::db::projects::ProjectId,
    /// Set true to replace attributions to other projects. Defaults to false, which skips and counts those entries.
    #[serde(default)]
    pub replace_existing: bool,
    /// First transaction date to match, inclusive, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last transaction date to match, inclusive, as YYYY-MM-DD. Omit for no end date.
    pub to: Option<Date>,
    /// Only match transactions whose description contains this text, ignoring case. Omit for no description filter.
    pub description: Option<String>,
    /// Only match entries with an amount greater than this decimal in major units, such as 100.00. Omit for no lower bound.
    pub amount_gt: Option<Amount>,
    /// Only match entries with an amount less than this decimal in major units, such as 500.00. Omit for no upper bound.
    pub amount_lt: Option<Amount>,
    /// Only match entries with exactly this amount, as a decimal in major units, such as 125.50. Omit for no exact-amount filter.
    pub amount_eq: Option<Amount>,
    /// ISO 4217 currency of the amount filters. Required with an amount filter when the company uses several currencies.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Only match the transaction posted with exactly this reference. Omit for no reference filter.
    pub reference: Option<Reference>,
    /// Only match transactions whose stored metadata contains this text, ignoring case. For an exact key match use `meta`.
    pub metadata: Option<String>,
    /// Exact metadata filters as an array of `KEY=VALUE` strings on top-level keys, combined with AND, such as `["invoice=INV-1001"]`. Defaults to none.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub meta: Vec<String>,
    /// Only match entries carrying exactly this tax category. Omit for no tax filter.
    pub tax_category: Option<String>,
    /// Only match entries on this side: debit or credit. Omit to match either side.
    #[serde(default)]
    #[schemars(schema_with = "optional_direction_schema")]
    pub direction: Option<DebitOrCredit>,
    /// Set true to validate the batch and return the matched count, totals, a sample and a `selection_token` without writing. Defaults to false.
    #[serde(default)]
    pub dry_run: bool,
    /// The `selection_token` returned by a dry run of this tool with the same filters. If the filters now match other lines, nothing is written and `SELECTION_CHANGED` is returned.
    pub selection_token: Option<Text<crate::db::audit::bulk::SelectionToken>>,
    /// Effective date of the attributions as YYYY-MM-DD. Defaults to each entry's transaction date.
    pub date: Option<Date>,
    /// Whether each attributed amount may be invoiced to the project's customer: internal (default) or billable.
    #[serde(default)]
    pub billable: crate::db::projects::BillableState,
}

/// Exactly one way to identify the original authorization.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum HoldTarget {
    /// Identify the hold by its transaction ID.
    Id {
        /// ID of the pending hold transaction, as returned by `txn_post` when it was posted with status pending or listed by `txn_list`.
        id: TransactionId,
    },
    /// Identify the hold by the reference it was posted with.
    Reference {
        /// Reference the pending hold was posted with.
        reference: Reference,
    },
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnSettleHold {
    pub company: Company,
    /// The pending card hold to settle: an object with exactly one of `id` or `reference`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub hold: HoldTarget,
    /// Actual amount charged, as a positive decimal in major units of the hold's currency, such as 42.17.
    pub amount: Text<SettlementAmount>,
    /// Date the charge posted, as YYYY-MM-DD.
    pub date: Date,
    /// Stable reference for the posted charge, unique within the company. Reuse it to retry the same settlement exactly.
    pub reference: Reference,
}

pub(super) const ANNOTATION_VALUES_HINT: &str = r#"Send values as an object of string values, e.g. {"status":"pending"}, or as a legacy array, e.g. ["status=pending"]."#;
pub(super) const ANNOTATION_KEYS_HINT: &str =
    r#"Send keys as a nonempty array of annotation keys, e.g. ["status"]."#;

fn annotation_values_schema(_: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({
        "type": "object",
        "minProperties": 1,
        "additionalProperties": {"type": "string"},
        "examples": [{"status": "pending"}],
        "description": format!(
            "{ANNOTATION_VALUES_HINT} Reserved keys: {}.",
            AnnotationKey::reserved().collect::<Vec<_>>().join(", ")
        )
    })
}

fn annotation_keys_schema(_: &mut SchemaGenerator) -> Schema {
    schemars::json_schema!({
        "type": "array",
        "minItems": 1,
        "uniqueItems": true,
        "items": {"type": "string"},
        "examples": [["status"]],
        "description": format!(
            "{ANNOTATION_KEYS_HINT} Reserved keys: {}.",
            AnnotationKey::reserved().collect::<Vec<_>>().join(", ")
        )
    })
}

fn deserialize_annotation_values<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<AnnotationValues, D::Error> {
    match deserialize_structured(deserializer)? {
        value @ Value::Object(_) => {
            let pairs =
                BTreeMap::<String, String>::deserialize(value).map_err(de::Error::custom)?;
            pairs
                .into_iter()
                .collect::<Vec<_>>()
                .try_into()
                .map_err(de::Error::custom)
        }
        value @ Value::Array(_) => {
            let arguments = Vec::<String>::deserialize(value).map_err(de::Error::custom)?;
            arguments.as_slice().try_into().map_err(de::Error::custom)
        }
        _ => Err(de::Error::custom("invalid annotation values")),
    }
}

fn deserialize_annotation_keys<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<AnnotationKeys, D::Error> {
    let keys: Vec<String> = deserialize_structured(deserializer)?;
    keys.as_slice().try_into().map_err(de::Error::custom)
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("oneOf" = [
    {"type": "object", "required": ["id"], "properties": {"id": {"type": "integer", "description": "ID of the transaction, as returned by txn_post or listed by txn_list."}}},
    {"type": "object", "required": ["reference"], "properties": {"reference": {"type": "string", "description": "Reference the transaction was posted with."}}}
]))]
pub(crate) struct TxnMetaSet {
    pub company: Company,
    /// ID of the transaction to annotate, as returned by `txn_post` or listed by `txn_list`. Supply exactly one of `id` or `reference`.
    pub id: Option<TransactionId>,
    /// Reference the transaction to annotate was posted with. Supply exactly one of `id` or `reference`.
    pub reference: Option<Reference>,
    #[serde(deserialize_with = "deserialize_annotation_values")]
    #[schemars(schema_with = "annotation_values_schema")]
    pub values: AnnotationValues,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("oneOf" = [
    {"type": "object", "required": ["id"], "properties": {"id": {"type": "integer", "description": "ID of the transaction, as returned by txn_post or listed by txn_list."}}},
    {"type": "object", "required": ["reference"], "properties": {"reference": {"type": "string", "description": "Reference the transaction was posted with."}}}
]))]
pub(crate) struct TxnMetaUnset {
    pub company: Company,
    /// ID of the transaction whose annotations are removed, as returned by `txn_post` or listed by `txn_list`. Supply exactly one of `id` or `reference`.
    pub id: Option<TransactionId>,
    /// Reference the transaction was posted with. Supply exactly one of `id` or `reference`.
    pub reference: Option<Reference>,
    #[serde(deserialize_with = "deserialize_annotation_keys")]
    #[schemars(schema_with = "annotation_keys_schema")]
    pub keys: AnnotationKeys,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(extend("oneOf" = [
    {"type":"object","required":["id"],"properties":{"id":{"type":"integer","description":"ID of the transaction to show, as returned by txn_post or listed by txn_list."}}},
    {"type":"object","required":["reference"],"properties":{"reference":{"type":"string","description":"Exact reference of the transaction within the selected company."}}}
]))]
pub(crate) struct TxnShow {
    pub company: Company,
    /// ID of the transaction to show, as returned by `txn_post` or listed by `txn_list`. Provide exactly one of id or reference.
    pub id: Option<TransactionId>,
    /// Exact reference within the selected company. Provide exactly one of id or reference.
    pub reference: Option<Reference>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetList {
    pub company: Company,
    /// Budget year as a four-digit number, such as 2026.
    pub year: i32,
    /// Only list budgets for this account code. Omit for every budgeted account.
    pub account: Option<Account>,
    /// Only list this month, 1 (January) to 12 (December). Omit for every month of the year.
    pub month: Option<Month>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetSet {
    pub company: Company,
    /// Code of the account the budget applies to, as listed by `account_list`.
    pub account: Account,
    /// Budget year as a four-digit number, such as 2026.
    pub year: i32,
    /// Month to budget, 1 (January) to 12 (December). Required with `amount`; leave it out with `annual`.
    pub month: Option<Month>,
    /// Budget for the one month as a decimal in major units, such as 1250.50. Requires `month`; supply either this or `annual`.
    pub amount: Option<Amount>,
    /// Budget for the whole year as a decimal in major units, spread evenly over the twelve months. Supply either this or `month` with `amount`.
    pub annual: Option<Amount>,
    /// ISO 4217 currency of the budget. Defaults to `BEANKEEPER_CURRENCY` or USD.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Note stored with the budget line. Omit for none.
    pub notes: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetDelete {
    pub company: Company,
    /// Code of the account whose budget is deleted.
    pub account: Account,
    /// Budget year as a four-digit number, such as 2026.
    pub year: i32,
    /// Month to delete, 1 (January) to 12 (December). Omit to delete every month of the year for the account.
    pub month: Option<Month>,
    /// ISO 4217 currency of the budget to delete. Defaults to `BEANKEEPER_CURRENCY` or USD.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuditLog {
    /// Only list changes recorded under exactly this actor label. Omit for every actor.
    #[schemars(with = "Option<Text<ActorLabel>>")]
    pub actor: Option<ActorFilterArg>,
    /// Only list changes made by this verified agent URI, which starts with `agent://`. Omit for every agent.
    pub agent: Option<Text<AgentUri>>,
    /// Only list changes made in this company. Omit for every company in the ledger.
    pub company: Option<Company>,
    /// Only list changes to this kind of record. Omit for every kind.
    pub entity: Option<AuditEntityArg>,
    /// Only list changes with this action. Omit for every action.
    pub action: Option<AuditActionArg>,
    /// Maximum rows per page, 0 to 100. Defaults to 50; zero returns only the matching count.
    pub limit: Option<AuditPageLimit>,
    /// Rows to skip: the `next_offset` of the previous page, sent with the same filters. Defaults to 0.
    pub offset: Option<AuditPageOffset>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuditReceipts {
    pub company: Company,
    /// Exclusive cursor: the `through` value saved when the previous read reached a null continuation. Defaults to 0, the beginning.
    pub cursor: Option<AuditCursor>,
    /// Continuation token returned by the previous page. Send it instead of `cursor` until the response returns a null continuation.
    pub continuation: Option<ReceiptContinuation>,
    /// Maximum changes per page, 1 to 100. Defaults to 50.
    pub limit: Option<ReceiptPageLimit>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AuditUndo {
    pub company: Company,
    /// Receipt ID of the change to undo, as returned by the tool that made the change or listed by `audit_receipts`.
    pub receipt: ReceiptId,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Empty {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupStatementPreview {
    /// Active setup generation: the positive number returned by `ledger_setup_begin`.
    generation: Generation,
    #[serde(flatten)]
    statement: LedgerStatementSource,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupStatementImport {
    #[serde(flatten)]
    statement: LedgerStatementSource,
    #[serde(flatten)]
    matching: HoldMatchOptions,
}

#[derive(Deserialize, JsonSchema)]
struct LedgerStatementSource {
    /// Caller-chosen stable reference for this statement request. Reuse it to retry the same request exactly.
    reference: Text<SetupReference>,
    /// Slug of the book that receives the statement, as listed by `company_list`.
    company: Company,
    /// Code of the ledger account this statement belongs to, such as the bank or card account.
    bank: Account,
    /// Code of the contra account used for rows that no categorization rule matches.
    suspense: Account,
    /// ISO 4217 currency of the statement. For OFX it must match the currency embedded in the file.
    #[serde(deserialize_with = "deserialize_currency")]
    #[schemars(with = "Text<Currency>")]
    currency: Currency,
    /// Format of the statement: csv or ofx. Send QFX files as ofx.
    format: StatementFormat,
    /// The statement contents. Supply this or `file`, not both.
    content: Option<StatementContent>,
    /// Name of a statement file the owner saved in the `imports` folder beside a local ledger, used instead of `content`. Remote connections accept only `content`.
    file: Option<StatementFileName>,
    /// CSV column headers, date format and amount direction: an object. Omit for the defaults (`date`, `description` and `amount` columns, dates as YYYY-MM-DD, positive amounts are inflows).
    #[serde(default, deserialize_with = "deserialize_structured")]
    csv: Option<CsvMapping>,
    /// Skipped rows to import after all, because the owner confirmed they are separate transactions: the `import_key` of each, from `skipped_rows` in an earlier result. Send the same statement with a new `reference`. Repeating a key does not post the row twice.
    #[serde(default)]
    import_skipped: Vec<Text<ImportKey>>,
}

/// A statement tool input that can name a file instead of carrying its contents.
pub(crate) trait StatementFileInput {
    /// The file to read before conversion, when it is the only source supplied.
    fn requested_file(&self) -> Option<&StatementFileName>;

    /// Replace the file reference with the contents read from the import folder.
    #[must_use]
    fn with_file_content(self, content: StatementContent) -> Self;
}

impl StatementFileInput for LedgerStatementSource {
    fn requested_file(&self) -> Option<&StatementFileName> {
        self.file.as_ref().filter(|_| self.content.is_none())
    }

    fn with_file_content(self, content: StatementContent) -> Self {
        Self {
            content: Some(content),
            file: None,
            ..self
        }
    }
}

impl StatementFileInput for LedgerSetupStatementPreview {
    fn requested_file(&self) -> Option<&StatementFileName> {
        self.statement.requested_file()
    }

    fn with_file_content(self, content: StatementContent) -> Self {
        Self {
            statement: self.statement.with_file_content(content),
            ..self
        }
    }
}

impl StatementFileInput for LedgerSetupStatementImport {
    fn requested_file(&self) -> Option<&StatementFileName> {
        self.statement.requested_file()
    }

    fn with_file_content(self, content: StatementContent) -> Self {
        Self {
            statement: self.statement.with_file_content(content),
            ..self
        }
    }
}

impl TryFrom<LedgerStatementSource> for (SetupReference, StatementInput) {
    type Error = CliError;

    fn try_from(input: LedgerStatementSource) -> Result<Self, Self::Error> {
        let content = match (input.content, input.file) {
            (Some(content), None) => content,
            // Only a local service resolves file names, before this conversion.
            (None, Some(_)) => return Err(StatementFileError::Unavailable.into()),
            (Some(_), Some(_)) => {
                return Err(CliError::Validation(
                    "supply statement content or file, not both".into(),
                ));
            }
            (None, None) => {
                return Err(CliError::Validation(
                    "supply statement content or file".into(),
                ));
            }
        };
        let request = StatementInput {
            company: input.company.into_inner(),
            accounts: (input.bank.into_inner(), input.suspense.into_inner()).try_into()?,
            currency: input.currency,
            source: StatementSource::try_from((input.format, content, input.csv))?,
            import_skipped: input
                .import_skipped
                .into_iter()
                .map(Text::into_inner)
                .collect(),
        };
        Ok((input.reference.into_inner(), request))
    }
}

impl TryFrom<LedgerSetupStatementPreview> for crate::commands::setup::SetupRequest {
    type Error = CliError;

    fn try_from(input: LedgerSetupStatementPreview) -> Result<Self, Self::Error> {
        let (reference, statement) = input.statement.try_into()?;
        Ok(Self::StatementPreview(
            reference,
            StatementRequest {
                generation: input.generation,
                input: statement,
            },
        ))
    }
}

impl TryFrom<LedgerSetupStatementImport> for crate::commands::setup::SetupRequest {
    type Error = CliError;

    fn try_from(input: LedgerSetupStatementImport) -> Result<Self, Self::Error> {
        let (reference, statement) = input.statement.try_into()?;
        Ok(Self::StatementImport(
            reference,
            StatementImport {
                input: statement,
                matching: input.matching,
            },
        ))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupStatementCommit {
    pub company: Company,
    /// ID of the previewed statement batch to commit, returned by `ledger_setup_statement_preview`.
    pub batch_id: StatementBatchId,
    /// SHA-256 digest of the reviewed preview, as 64 lowercase hex characters, returned by `ledger_setup_statement_preview`. It must match the batch being committed.
    pub preview_sha256: Text<Sha256Hex>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupStatementReceipt {
    pub company: Company,
    /// ID of a committed statement batch, returned by `ledger_setup_statement_preview`.
    pub batch_id: StatementBatchId,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupBegin {
    /// Name of the setup agent that will use the credential: 1 to 63 lowercase letters and underscores,
    /// starting and ending with a letter, such as `llm_setup`. A new agent identity is created under it.
    pub name: String,
    /// Base64-encoded Ed25519 public key of the setup agent. The credential is issued for this key.
    pub public_key: String,
    /// Credential lifetime as a number with unit s, m, h or d, such as 15m. At most one hour; defaults to 15m.
    pub ttl: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupEnd {
    /// Setup generation to finish or revoke: the positive number returned by `ledger_setup_begin`.
    pub generation: crate::db::audit::setup::Generation,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetupTarget<G = Option<Generation>> {
    /// Slug of the book being set up. For `ledger_setup_book_create` it is the new slug: lowercase letters, digits and hyphens, such as acme-llc.
    pub company: Company,
    /// Active setup generation returned by `ledger_setup_begin`, for a setup-session credential. Where it is optional, omit it for direct onboarding.
    pub generation: G,
    /// Caller-chosen stable reference for this request. Reuse it to retry the same request exactly.
    pub reference: Text<SetupReference>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetupSettings {
    /// What the book is for: personal (the owner's own finances) or business (a separate business entity).
    pub purpose: BookPurpose,
    /// Base currency of the book as an ISO 4217 code, such as USD.
    #[serde(deserialize_with = "deserialize_currency")]
    #[schemars(with = "Text<Currency>")]
    pub base_currency: Currency,
    /// First day of the fiscal year as MM-DD, such as 01-01 for a calendar year.
    pub fiscal_year_start: Text<FiscalYearStart>,
}

impl From<SetupSettings> for BookSettings {
    fn from(settings: SetupSettings) -> Self {
        Self {
            purpose: settings.purpose,
            base_currency: settings.base_currency,
            fiscal_year_start: settings.fiscal_year_start.into_inner(),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupBookCreate {
    /// The book and request this call applies to: an object with `company`, an optional `generation` and a retry `reference`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub target: SetupTarget,
    /// Display name of the new book, such as Acme LLC. It must not be blank.
    pub name: CompanyName,
    /// Profile of the new book: an object with `purpose`, `base_currency` and `fiscal_year_start`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub settings: SetupSettings,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupBookInitialize {
    /// The book and request this call applies to: an object with `company`, an optional `generation` and a retry `reference`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub target: SetupTarget,
    /// First profile of the existing book: an object with `purpose`, `base_currency` and `fiscal_year_start`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub settings: SetupSettings,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupBookUpdate {
    /// The book and request this call applies to: an object with `company`, the active `generation` and a retry `reference`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub target: SetupTarget<Generation>,
    /// Positive `revision` number of the book's current profile, as returned in `profile.revision` by `ledger_setup_book_show`. This update replaces that revision.
    pub supersedes: ProfileRevision,
    /// Replacement profile: an object with `purpose`, `base_currency` and `fiscal_year_start`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub settings: SetupSettings,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupChartApply {
    /// The book and request this call applies to: an object with `company`, an optional `generation` and a retry `reference`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub target: SetupTarget,
    /// Chart of accounts template to apply: personal-v1 or business-v1.
    pub template: ChartTemplate,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupAccountAdd {
    /// The book and request this call applies to: an object with `company`, an optional `generation` and a retry `reference`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub target: SetupTarget,
    /// Code for the new account: digits, dots and hyphens only, such as 1000. It must be new to the book.
    pub code: Account,
    /// Display name of the new account, as the owner calls it. It must not be blank.
    pub name: Text<AccountName>,
    /// Type of the new account: asset, liability, equity, revenue or expense.
    pub account_type: Text<AccountType>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Line {
    /// Code of the account this line posts to, as listed by `account_list`.
    pub account: Account,
    /// Amount of the line as a decimal in major units of the transaction currency, such as "12.34".
    pub amount: Amount,
    /// Memo stored on this line. Omit for none.
    pub memo: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupOpeningPreview {
    /// Active setup generation: the positive number returned by `ledger_setup_begin`.
    pub generation: Generation,
    #[serde(flatten)]
    pub opening: OpeningInput,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupOpeningPost {
    /// Caller-chosen stable reference for this opening journal. Reuse it to retry the same request exactly.
    pub reference: Text<SetupReference>,
    #[serde(flatten)]
    pub opening: OpeningInput,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpeningInput {
    /// Slug of the book that receives the opening journal, as listed by `company_list`.
    pub company: Company,
    /// Date of the opening journal as YYYY-MM-DD.
    pub date: Date,
    /// ISO 4217 currency of every amount in the opening journal.
    #[serde(deserialize_with = "deserialize_currency")]
    #[schemars(with = "Text<Currency>")]
    pub currency: Currency,
    /// Description of the opening journal. Defaults to "Opening balances".
    pub description: Option<Text<OpeningDescription>>,
    /// Debit lines of the opening journal, at least one, each with `account`, `amount` and optional `memo`. Debits and credits must total the same.
    #[serde(deserialize_with = "deserialize_structured")]
    pub debits: NonEmpty<Line>,
    /// Credit lines of the opening journal, at least one, each with `account`, `amount` and optional `memo`. Debits and credits must total the same.
    #[serde(deserialize_with = "deserialize_structured")]
    pub credits: NonEmpty<Line>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerSetupOpeningReserve {
    /// The opening journal exactly as sent to `ledger_setup_opening_preview`, including its `generation`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub opening: LedgerSetupOpeningPreview,
    /// Caller-chosen stable reference for the reservation. Reuse it to retry the same request exactly.
    pub reference: Text<SetupReference>,
    /// SHA-256 fingerprint of the previewed journal, as 64 lowercase hex characters, returned by `ledger_setup_opening_preview`.
    pub fingerprint: Text<Sha256Hex>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnPost {
    pub company: Company,
    /// Description of the transaction, shown in lists and reports.
    pub description: String,
    /// Entry status: posted (default) for an actual movement, or pending for a card authorization hold to settle later with `txn_settle_hold`.
    #[serde(default)]
    pub status: EntryStatus,
    /// Free-text memo, or a JSON object written as a string. Text is stored as `{"memo": ...}`; a JSON object is stored unchanged. Omit for none.
    pub metadata: Option<String>,
    /// ISO 4217 currency of every amount in the transaction. Defaults to `BEANKEEPER_CURRENCY` or USD.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Transaction date as YYYY-MM-DD. Defaults to today.
    pub date: Option<Date>,
    /// ID of the matching transaction in another company, for intercompany linking, as returned by `txn_post` or `txn_list` there. Omit for an ordinary posting.
    pub correlate: Option<PartnerTransactionId>,
    /// Idempotency key, unique within the company, such as INV-1001. A repeat is refused or skipped according to `on_conflict`. It must not start with `txn:` in any letter case.
    pub reference: Option<Reference>,
    /// What to do when `reference` already exists: error (default) refuses the call; skip posts nothing and returns the existing transaction ID.
    pub on_conflict: Option<OnConflictArg>,
    /// Tax categories for specific lines, as an array of `account_code=category` strings. Lines not named take the account's default tax category. Defaults to none.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub tax: Vec<String>,
    /// Debit lines, at least one, each with `account`, `amount` in major units and optional `memo`. Total debits must equal total credits.
    #[serde(deserialize_with = "deserialize_structured")]
    pub debits: NonEmpty<Line>,
    /// Credit lines, at least one, each with `account`, `amount` in major units and optional `memo`. Total credits must equal total debits.
    #[serde(deserialize_with = "deserialize_structured")]
    pub credits: NonEmpty<Line>,
    /// Top-level metadata keys as an object of string values, such as `{"invoice": "INV-1001"}`, merged with `metadata`. Set `applies_to` to a charge's reference or `txn:<id>` to link a payment; `correlate` is reserved.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub meta: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnIntercompany {
    pub company: Company,
    /// Slug of the second book, different from company.
    pub other_company: Company,
    /// Debit account code in company.
    pub debit: Account,
    /// Credit account code in company.
    pub credit: Account,
    /// Debit account code in `other_company`.
    pub other_debit: Account,
    /// Credit account code in `other_company`.
    pub other_credit: Account,
    /// Positive decimal amount in major units, used for both journals.
    pub amount: Amount,
    /// ISO 4217 currency of both journals.
    pub currency: Text<Currency>,
    /// Posting date of both journals, as YYYY-MM-DD.
    pub date: Date,
    /// Description recorded in both books.
    pub description: String,
    /// Stable reference for both journals. Retry with identical terms to return the original IDs.
    pub reference: Reference,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnImport {
    pub company: Company,
    /// Balanced journals to post, 1 to 500, each an object with `date`, `description`, `entries` and optional `reference`, `currency` and `metadata`.
    #[serde(deserialize_with = "deserialize_structured")]
    #[schemars(length(min = 1, max = MAX_JOURNAL_BATCH))]
    pub transactions: Vec<InputTransaction>,
    /// ISO 4217 currency for journals that name none. Defaults to `BEANKEEPER_CURRENCY` or USD.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// What to do with a journal whose reference already exists: skip (default) leaves it out; error rejects the whole batch.
    pub on_conflict: Option<OnConflictArg>,
    /// Skipped journals to import after all, because the owner confirmed they are separate transactions: the `import_key` of each, from `skipped_rows` in an earlier result. Repeating the call does not post them twice.
    #[serde(default)]
    pub import_skipped: Vec<Text<ImportKey>>,
    /// Set true to run the posting checks and then roll back every change. Defaults to false.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnProposals {
    pub company: Company,
    /// Set true to also list approved, rejected and withdrawn proposals. Defaults to false, which lists pending proposals only.
    #[serde(default)]
    pub include_rejected: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnApprove {
    pub company: Company,
    /// ID of the pending proposal to approve, as returned when it was proposed or listed by `txn_proposals`.
    pub id: Text<ProposalId>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TxnReject {
    pub company: Company,
    /// ID of the pending proposal to reject or withdraw, as returned when it was proposed or listed by `txn_proposals`.
    pub id: Text<ProposalId>,
    /// Explanation recorded with the rejection. Omit for none.
    pub reason: Option<String>,
}

/// Select exactly one clearing target.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "target", rename_all = "kebab-case", deny_unknown_fields)]
#[schemars(extend("type" = "object"))]
pub(crate) enum TxnClear {
    /// Select a single entry by transaction and entry IDs.
    Entry {
        company: Company,
        /// ID of the transaction that contains the entry, as listed by `txn_list`.
        transaction_id: TransactionId,
        /// ID of the entry (one debit or credit line) to clear, as shown by `txn_show`.
        entry: EntryId,
        /// Amount to clear as a decimal in major units: a minus sign for a withdrawal (credit), a plus sign for a deposit (debit). Omit to clear the remaining amount.
        amount: Option<Text<StatementAmount>>,
        /// Cleared date, or reconciled date with status reconciled, as YYYY-MM-DD. Defaults to today; it cannot be before the transaction date.
        date: Option<Date>,
        /// Statement identifier stored on the clearing, such as 2026-01. With the entry it forms the idempotency key for retries. Omit for none.
        statement: Option<String>,
        /// Clearing state to set: cleared (default), reconciled or uncleared. An amount cannot be sent with uncleared. `uncleared` deletes the entry's clearings, or only those carrying `statement` when it is given; clearings of a completed statement are refused until `audit_undo` reverses its receipt.
        status: Option<ClearanceArg>,
    },
    /// Select the entry on an account by transaction reference.
    Reference {
        company: Company,
        /// Reference of the transaction that contains the entry.
        reference: Reference,
        /// Account code that picks the entry within the referenced transaction.
        account: Account,
        /// Amount to clear as a decimal in major units: a minus sign for a withdrawal (credit), a plus sign for a deposit (debit). Omit to clear the remaining amount.
        amount: Option<Text<StatementAmount>>,
        /// Cleared date, or reconciled date with status reconciled, as YYYY-MM-DD. Defaults to today; it cannot be before the transaction date.
        date: Option<Date>,
        /// Statement identifier stored on the clearing, such as 2026-01. With the entry it forms the idempotency key for retries. Omit for none.
        statement: Option<String>,
        /// Clearing state to set: cleared (default), reconciled or uncleared. `uncleared` deletes the entry's clearings, or only those carrying `statement` when it is given; clearings of a completed statement are refused until `audit_undo` reverses its receipt.
        status: Option<ClearanceArg>,
    },
    /// Apply in-memory statement lines to the selected account.
    Batch {
        company: Company,
        /// Account code whose entries the batch lines clear.
        account: Account,
        /// Statement lines to apply atomically, at least one, each with a transaction `reference` and an optional `amount`.
        #[serde(deserialize_with = "deserialize_structured")]
        batch: NonEmpty<BatchLine>,
        /// Cleared date, or reconciled date with status reconciled, as YYYY-MM-DD. Defaults to today; it cannot be before any transaction date.
        date: Option<Date>,
        /// Statement identifier stored on each clearing, such as 2026-01. With the entry it forms the idempotency key for retries. Omit for none.
        statement: Option<String>,
        /// Clearing state to set: cleared (default), reconciled or uncleared. Line amounts cannot be sent with uncleared. `uncleared` deletes the entry's clearings, or only those carrying `statement` when it is given; clearings of a completed statement are refused until `audit_undo` reverses its receipt.
        status: Option<ClearanceArg>,
    },
}

/// Accept the explicit schema or infer its discriminator for older clients.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub(crate) struct ClearInput(pub TxnClear);

impl JsonSchema for ClearInput {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        TxnClear::schema_name()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        // MCP requires the outer schema itself to declare an object.
        TxnClear::json_schema(generator)
    }
}

impl<'de> Deserialize<'de> for ClearInput {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut input = Map::<String, Value>::deserialize(deserializer)?;
        if !input.contains_key("target") {
            for field in ["transaction_id", "entry", "reference", "account", "batch"] {
                if input.get(field).is_some_and(Value::is_null) {
                    input.remove(field);
                }
            }
            let target = match (
                input.contains_key("transaction_id") || input.contains_key("entry"),
                input.contains_key("reference"),
                input.contains_key("batch"),
            ) {
                (true, false, false) => "entry",
                (false, true, false) => "reference",
                (false, false, true) => "batch",
                _ => return Err(de::Error::custom("specify exactly one clearing target")),
            };
            input.insert("target".into(), Value::String(target.into()));
        }
        TxnClear::deserialize(Value::Object(input))
            .map(Self)
            .map_err(de::Error::custom)
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BatchLine {
    /// Reference of the transaction whose entry on the account is cleared.
    pub reference: Reference,
    /// Amount to clear as a decimal in major units: a minus sign for a withdrawal (credit), a plus sign for a deposit (debit). Omit to clear the remaining amount.
    pub amount: Option<Text<StatementAmount>>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[schemars(extend("unevaluatedProperties" = false))]
pub(crate) struct Report {
    pub company: Company,
    /// Set true to also return versioned chart data with exact decimal strings in major units. Defaults to false.
    #[serde(default)]
    pub chart: bool,
    /// Set true to return every chart category and series. Requires `chart`. Defaults to false.
    #[serde(default)]
    pub chart_all: bool,
    #[serde(flatten)]
    pub options: ReportOptions,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum ReportOptions {
    /// Track spending by category or cumulative net worth across months, quarters or years.
    Trend(TrendInput),
    /// List the debit and credit totals of every account.
    TrialBalance(TrialBalanceInput),
    /// Show the balance of a single account.
    Balance(BalanceInput),
    /// Report revenue, expenses and net income on an accrual or cash basis.
    IncomeStatement(IncomeStatementInput),
    /// Report assets, liabilities and equity as of a date.
    BalanceSheet(BalanceSheetInput),
    /// Summarise Schedule C tags, including unmapped and untagged activity.
    ScheduleC(TaxPeriodInput),
    /// Prepare Form 1065 page 1, Schedules K, M-1 and M-2, and each partner's Schedule K-1; it is not a filed form.
    #[serde(rename = "form-1065", alias = "1065")]
    Form1065(Form1065Input),
    /// Summarise vendor payments from payee metadata against a threshold; it is not a filed form.
    #[serde(rename = "1099", alias = "1099-nec")]
    Vendor1099(Vendor1099Input),
    /// Summarise entries grouped by tax category.
    TaxSummary(TaxPeriodInput),
    /// List account entries with running balances, as a general ledger or account statement.
    Ledger(LedgerInput),
    /// Compare budgeted amounts with actual spending and revenue.
    BudgetVariance(BudgetVarianceInput),
    /// Age open receivables or payables on asset or liability accounts into day buckets.
    Aging(AgingInput),
    /// Reconcile an account's bank balance or its receivable and payable statement settlements.
    Reconciliation(ReconciliationInput),
    /// Generate a cash flow statement by the direct method.
    CashFlow(CashFlowInput),
    /// Forecast cash from posted activity and dated obligations.
    CashForecast(CashForecastInput),
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CashForecastInput {
    /// Date of the opening cash balance, as YYYY-MM-DD.
    pub as_of: Date,
    /// Last date included in the forecast, as YYYY-MM-DD.
    pub through: Date,
    /// Width of each forecast period: weekly (default) or monthly.
    pub cadence: Option<crate::commands::report_forecast::ForecastCadenceArg>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Cash account codes to forecast. Defaults to the accounts classified as cash or cash equivalent.
    #[serde(default)]
    pub cash_account: Vec<Account>,
    /// Scenario adjustments as strings such as `posted:123=move:2026-12-15`. Defaults to none.
    #[serde(default)]
    pub adjust: Vec<String>,
    /// Confirmed source links as strings of the form `scheduled:TEMPLATE:DATE=open-item:DOCUMENT`: the `scheduled_source_id` and `document_source_id` of a `possible_overlaps` row from an earlier cash forecast, joined by `=`. Each linked occurrence is counted once. Defaults to none.
    #[serde(default)]
    pub link_sources: Vec<crate::commands::report_forecast::ForecastLink>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TrendInput {
    /// Quantity to track: spending or net-worth.
    pub metric: TrendMetricArg,
    /// Limit a spending trend to one expense account code. Omit for all expense accounts.
    pub account: Option<Account>,
    /// First date included, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last date included, as YYYY-MM-DD. Defaults to today.
    pub to: Option<Date>,
    /// Width of each trend column: month (default), quarter or year.
    pub period: Option<PeriodArg>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Comparison period: previous, year-ago, or an inclusive range written YYYY-MM-DD..YYYY-MM-DD. Omit for no comparison.
    pub compare: Option<Comparison>,
    /// Code of one account whose change against the comparison is explained with its transactions and payees. Requires `compare`.
    pub explain_change: Option<Account>,
}

// Schemars does not include Serde aliases in the generated properties.
fn report_end_date_alias(schema: &mut Schema) {
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut)
        && let Some(to) = properties.get("to").cloned()
    {
        properties.insert("as_of".into(), to);
        schema.insert(
            "not".into(),
            serde_json::json!({"required": ["to", "as_of"]}),
        );
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = report_end_date_alias)]
pub(crate) struct TrialBalanceInput {
    /// First date included, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Inclusive end date as YYYY-MM-DD. Supply either `to` or `as_of`; defaults to today.
    #[serde(alias = "as_of")]
    pub to: Option<Date>,
    /// Only include accounts of this type: asset, liability, equity, revenue or expense. Omit for all types.
    #[schemars(with = "Option<Text<AccountType>>")]
    pub account_type: Option<AccountType>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Show one column per month, quarter or year, plus a Total column. Cannot be combined with `compare`. Omit for a single column.
    pub period: Option<PeriodArg>,
    /// Comparison period: previous, year-ago, or an inclusive range written YYYY-MM-DD..YYYY-MM-DD. Cannot be combined with `period`. Omit for no comparison.
    pub compare: Option<Comparison>,
    /// Code of one account whose change against the comparison is explained with its transactions and payees. Requires `compare`.
    pub explain_change: Option<Account>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = report_end_date_alias)]
pub(crate) struct BalanceInput {
    /// Code of the account whose balance is reported, as listed by `account_list`.
    pub account: Account,
    /// First date included, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Inclusive end date as YYYY-MM-DD. Supply either `to` or `as_of`; defaults to today.
    #[serde(alias = "as_of")]
    pub to: Option<Date>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Comparison period: previous, year-ago, or an inclusive range written YYYY-MM-DD..YYYY-MM-DD. Omit for no comparison.
    pub compare: Option<Comparison>,
    /// Code of one account whose change against the comparison is explained with its transactions and payees. Requires `compare`.
    pub explain_change: Option<Account>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct IncomeStatementInput {
    /// First date included, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last date included, as YYYY-MM-DD. Defaults to today.
    pub to: Option<Date>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Show one column per month, quarter or year, plus a Total column. Cannot be combined with `compare`. Omit for a single column.
    pub period: Option<PeriodArg>,
    /// Comparison period: previous, year-ago, or an inclusive range written YYYY-MM-DD..YYYY-MM-DD. Cannot be combined with `period`. Omit for no comparison.
    pub compare: Option<Comparison>,
    /// Code of one account whose change against the comparison is explained with its transactions and payees. Requires `compare`.
    pub explain_change: Option<Account>,
    /// Recognition basis: accrual (default) uses each journal's posting date; cash recognizes supported receipts and disbursements.
    pub basis: Option<crate::commands::report_cash_basis::AccountingBasis>,
    /// Cash basis only: set true to show coverage gaps instead of failing. Defaults to false.
    #[serde(default)]
    pub allow_incomplete: bool,
    /// Cash basis only: codes of credit-card liability accounts whose charges are recognized when charged. Defaults to none.
    #[serde(default)]
    pub card_accounts: Vec<Account>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = report_end_date_alias)]
pub(crate) struct BalanceSheetInput {
    /// Inclusive end date as YYYY-MM-DD. Supply either `to` or `as_of`; defaults to today.
    #[serde(alias = "as_of")]
    pub to: Option<Date>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Comparison period: previous, year-ago, or an inclusive range written YYYY-MM-DD..YYYY-MM-DD. Omit for no comparison.
    pub compare: Option<Comparison>,
    /// Code of one account whose change against the comparison is explained with its transactions and payees. Requires `compare`.
    pub explain_change: Option<Account>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaxPeriodInput {
    /// First date included, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last date included, as YYYY-MM-DD. Defaults to today.
    pub to: Option<Date>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Form1065Input {
    pub year: crate::db::tax_facts::FactYear,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Vendor1099Input {
    /// First payment date included, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last payment date included, as YYYY-MM-DD. Defaults to today.
    pub to: Option<Date>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Reporting threshold as a nonnegative decimal in major units. Defaults to 600 through 2025 and 2000 from 2026.
    pub threshold: Option<Amount>,
    /// Set true to also list the `left_out` payments where no money left an account: card purchases, unpaid bills, money received and journals. Defaults to false; `left_out_totals` always counts them.
    #[serde(default)]
    pub detail: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerInput {
    /// Codes of the accounts to include. Defaults to every account with activity.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub account: Vec<Account>,
    /// First date included, as YYYY-MM-DD; the opening balance is as of the day before. Omit for no start date.
    pub from: Option<Date>,
    /// Last date included, as YYYY-MM-DD. Defaults to today.
    pub to: Option<Date>,
    /// ISO 4217 currency of the report. Defaults to the company's only transaction currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Only include transactions that match every `KEY=VALUE` metadata filter in this array. Defaults to none.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub filter_metadata: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BudgetVarianceInput {
    /// Budget year as a four-digit number, such as 2026.
    pub year: i32,
    /// Single month to report, 1 (January) to 12 (December). Cannot be combined with `from` or `to`. Omit to use the `from` and `to` range.
    pub month: Option<Month>,
    /// First month of the range, 1 to 12, inclusive. Defaults to 1.
    pub from: Option<Month>,
    /// Last month of the range, 1 to 12, inclusive. Defaults to 12.
    pub to: Option<Month>,
    /// Only include accounts of this type: asset, liability, equity, revenue or expense. Omit for all types.
    #[schemars(with = "Option<Text<AccountType>>")]
    pub account_type: Option<AccountType>,
    /// ISO 4217 currency of the budgets and actuals. Defaults to `BEANKEEPER_CURRENCY` or USD.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Set true to also list accounts with actuals but no budget. Defaults to false.
    #[serde(default)]
    pub include_unbudgeted: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgingInput {
    /// Codes of the accounts to age, at least one: asset accounts for receivables or liability accounts for payables.
    #[serde(deserialize_with = "deserialize_structured")]
    pub account: NonEmpty<Account>,
    /// Set true to also age sub-accounts, whose codes start with the account's code minus its trailing zeros. Defaults to false.
    #[serde(default)]
    pub include_children: bool,
    /// Date the aging is measured at, inclusive, as YYYY-MM-DD. Defaults to today.
    pub as_of: Option<Date>,
    /// Ascending, comma-separated upper bounds of the aging buckets in days, such as 30,60,90. Omit for the default buckets.
    pub buckets: Option<String>,
    /// Metadata key to group open items by. Items without the key are grouped as (unassigned). Omit for no metadata grouping.
    pub group_by_metadata: Option<String>,
    /// Set true to group by linked counterparty records, falling back to the legacy metadata key. Defaults to false.
    #[serde(default)]
    pub group_by_counterparty: crate::db::counterparties::CounterpartyGrouping,
    /// ISO 4217 currency of the report. Defaults to the company's single transaction currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// How payments meet charges. `specific` (default) applies document allocations exactly, then a linked payment (a `payment` transaction link, else `link_key` metadata) to its charge, and the rest oldest-first; `fifo` ignores allocations and links.
    pub method: Option<AgingMethodArg>,
    /// Payment metadata key pointing at the charge it paid; defaults to `applies_to`. Values: the charge's reference (`"#122"` is a reference), `"txn:<id>"` or a JSON integer for a transaction ID, or an array of these. A digits-only string is an ID only if no reference matches.
    pub link_key: Option<String>,
    /// Set true to include item-level detail in the result. Defaults to false.
    #[serde(default)]
    pub detail: bool,
    /// Set true to form groups across all the listed accounts instead of within each account. Defaults to false.
    #[serde(default)]
    pub group_across_accounts: bool,
    /// Only age transactions that match every `KEY=VALUE` metadata filter in this array. Defaults to none.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub filter_metadata: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = report_end_date_alias)]
pub(crate) struct ReconciliationInput {
    /// Reconciliation mode: bank (default) compares balances; settlement checks statement-scoped receivable and payable settlements.
    pub mode: Option<ReconciliationModeArg>,
    /// Settlement mode: payment metadata key pointing at the charge it paid; defaults to `applies_to`. Values: the charge's reference or `"txn:<id>"`, or an array of these.
    pub link_key: Option<String>,
    /// Code of the account to reconcile, as listed by `account_list`.
    pub account: Account,
    /// Inclusive end date as YYYY-MM-DD. Supply either `to` or `as_of`; defaults to today.
    #[serde(alias = "as_of")]
    pub to: Option<Date>,
    /// Balance to reconcile against, as a decimal in major units: the bank's ending balance or, in settlement mode, the net payments against expected charges. Omit to report without one.
    pub statement_balance: Option<Amount>,
    /// Only count clearings made for this statement identifier, as stored by `txn_clear`. Omit to count every clearing.
    pub statement: Option<String>,
    /// Only include transactions that match every `KEY=VALUE` metadata filter in this array. Defaults to none.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub filter_metadata: Vec<String>,
    /// Metadata key to group results by. Omit for no grouping.
    pub group_by_metadata: Option<String>,
    /// ISO 4217 currency of the report. Defaults to the company's single transaction currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CashFlowInput {
    /// First date included, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last date included, as YYYY-MM-DD. Defaults to today.
    pub to: Option<Date>,
    /// Codes of the cash accounts to include. Defaults to the accounts classified as cash or cash equivalent.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub cash_account: Vec<Account>,
    /// ISO 4217 currency of the report. Inferred when the company uses one currency; required when it uses several.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Comparison period: previous, year-ago, or an inclusive range written YYYY-MM-DD..YYYY-MM-DD. Omit for no comparison.
    pub compare: Option<Comparison>,
    /// Code of one account whose change against the comparison is explained with its transactions and payees. Requires `compare`.
    pub explain_change: Option<Account>,
}

/// Quantity tracked by a historical trend report.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TrendMetricArg {
    Spending,
    NetWorth,
}

/// Inputs for a company-scoped read.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CompanyScope {
    pub company: Company,
}

/// Conditions and actions shared by rule creation and amendment.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub(crate) struct RuleTermsInput {
    /// Condition: text the description must contain, matched literally and ignoring case. Omit for no description condition.
    pub contains: Option<Text<DescriptionPattern>>,
    /// Condition: case-insensitive Rust regex searched within the description, up to 512 bytes. Omit for no regex condition.
    pub description_regex: Option<Text<crate::db::rules::DescriptionRegex>>,
    /// Condition: code of the bank or card account the line came from. Omit to match any source account.
    pub bank_account: Option<Account>,
    /// Condition: inflow when money arrived in the bank account, outflow when it left. Omit to match both.
    pub direction: Option<crate::db::rules::Flow>,
    /// Condition: exact line amount as a decimal in major units. Omit for no exact-amount condition.
    pub amount_eq: Option<Amount>,
    /// Condition: line amount greater than this decimal in major units. Omit for no lower bound.
    pub amount_gt: Option<Amount>,
    /// Condition: line amount less than this decimal in major units. Omit for no upper bound.
    pub amount_lt: Option<Amount>,
    /// ISO 4217 currency of the amount conditions. Defaults to the book's currency.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Condition: ID of the counterparty the line is from or to, as listed by `counterparty_list`. A linked counterparty decides; otherwise the party's name must appear in the description.
    pub counterparty: Option<crate::db::counterparties::CounterpartyId>,
    /// Code of the account that receives each categorized line.
    pub account: Account,
    /// Action: ID of the counterparty to link each categorized transaction to, as listed by `counterparty_list`. Omit for no link.
    pub set_counterparty: Option<crate::db::counterparties::CounterpartyId>,
    /// Action: ID of the project to attribute each categorized line to, as listed by `project_list`. Omit for no attribution.
    pub set_project: Option<crate::db::projects::ProjectId>,
    /// Precedence among matching rules as an integer; the highest value wins. Omit for the default priority.
    pub priority: Option<RulePriority>,
}

impl From<RuleTermsInput> for crate::commands::rule::RuleSpec {
    fn from(input: RuleTermsInput) -> Self {
        Self {
            contains: input.contains.map(Text::into_inner),
            description_regex: input.description_regex.map(Text::into_inner),
            bank_account: input.bank_account.map(Text::into_inner),
            direction: input.direction,
            amounts: [input.amount_gt, input.amount_lt, input.amount_eq]
                .map(|amount| amount.map(Text::into_inner)),
            currency: input.currency,
            counterparty: input.counterparty,
            account: input.account.into_inner(),
            set_counterparty: input.set_counterparty,
            set_project: input.set_project,
            priority: input.priority,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleCreate {
    pub company: Company,
    #[serde(flatten)]
    pub terms: RuleTermsInput,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleAmend {
    pub company: Company,
    /// ID of the active rule to supersede, as returned by `rule_create` or listed by `rule_list`.
    pub id: Text<RuleId>,
    #[serde(flatten)]
    pub terms: RuleTermsInput,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleMatch {
    pub company: Company,
    /// Description text of the candidate bank line to test against the rules.
    pub description: String,
    /// Code of the candidate line's bank or card account. Omit if unknown.
    pub bank_account: Option<Account>,
    /// Direction of the candidate line: inflow when money arrived in the bank account, outflow when it left. Omit if unknown.
    pub direction: Option<crate::db::rules::Flow>,
    /// Amount of the candidate line as a positive decimal in major units. Omit if unknown.
    pub amount: Option<Amount>,
    /// ISO 4217 currency of `amount`. Defaults to the book's currency.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// ID of the counterparty already linked to the candidate line, as listed by `counterparty_list`. Omit when none is linked.
    pub counterparty: Option<crate::db::counterparties::CounterpartyId>,
}

impl From<RuleMatch> for crate::commands::rule::RuleRequest {
    fn from(input: RuleMatch) -> Self {
        Self::Match(
            input.company.into_inner(),
            crate::commands::rule::RuleProbe {
                description: input.description,
                bank_account: input.bank_account.map(Text::into_inner),
                direction: input.direction,
                amount: input.amount.map(Text::into_inner),
                currency: input.currency,
                counterparty: input.counterparty,
            },
        )
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleApply {
    pub company: Company,
    /// Code of the account holding the lines to categorize, usually the suspense account.
    pub account: Account,
    /// First transaction date to match, inclusive, as YYYY-MM-DD. Omit for no start date.
    pub from: Option<Date>,
    /// Last transaction date to match, inclusive, as YYYY-MM-DD. Omit for no end date.
    pub to: Option<Date>,
    /// ID of the only rule to apply, as listed by `rule_list`. Defaults to every active rule in priority order.
    pub rule: Option<Text<RuleId>>,
    /// Set true to validate the batch and return the matched count, totals, a sample and a `selection_token` without writing. Defaults to false.
    #[serde(default)]
    pub dry_run: bool,
    /// Idempotency reference for the batch, unique within the company. Send it with `on_conflict` skip to retry the same batch safely. Omit for none.
    pub posting_reference: Option<Reference>,
    /// What to do when `posting_reference` is already in use: error (default) refuses the call; skip returns the recorded result if it was this same batch.
    pub on_conflict: Option<OnConflictArg>,
    /// The `selection_token` returned by a dry run of this tool. If a line, its rule version, destination or actions changed since, nothing is written and `SELECTION_CHANGED` is returned.
    pub selection_token: Option<Text<crate::db::audit::bulk::SelectionToken>>,
}

impl From<RuleApply> for crate::commands::rule::RuleRequest {
    fn from(input: RuleApply) -> Self {
        Self::Apply(
            input.company.into_inner(),
            crate::commands::rule::RuleApplication {
                account: input.account.into_inner(),
                from: input.from.map(|date| date.into_inner().date()),
                to: input.to.map(|date| date.into_inner().date()),
                rule: input.rule.map(Text::into_inner),
                reference: input.posting_reference.map(Text::into_inner),
                conflict: input.on_conflict.map(Into::into),
                dry_run: input.dry_run,
                selection_token: input.selection_token.map(Text::into_inner),
            },
        )
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuleIdInput {
    pub company: Company,
    /// ID of the rule to undo or delete, as returned by `rule_create` or listed by `rule_list`.
    pub id: Text<RuleId>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BookkeepingPolicySet {
    pub company: Company,
    #[serde(deserialize_with = "deserialize_structured")]
    #[schemars(extend("type" = "object"))]
    pub policy: BookkeepingPolicy,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InformPreferenceSet {
    pub company: Company,
    /// How often the owner wants to hear about changes already made: per-change, daily-digest or weekly-digest.
    pub preference: InformPreference,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SecurityCreate {
    pub company: Company,
    /// Symbol for the new security, unique within the company: 1 to 32 letters, digits, dots, underscores, colons or hyphens, such as ACME.
    pub symbol: Text<SecuritySymbol>,
    /// Display name of the security, such as Acme Corp Common Stock.
    pub name: String,
    /// ISO 4217 currency the security is quoted in; it is fixed once created. Defaults to USD.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SecurityPrice {
    pub company: Company,
    /// Symbol of the security being priced, as created with `security_create` and listed by `security_list`.
    pub symbol: Text<SecuritySymbol>,
    /// Date the price applies to, as YYYY-MM-DD.
    pub date: Date,
    /// Price of one whole share as a decimal in major units of the security's quotation currency.
    pub price: Amount,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InvestmentBuy {
    pub company: Company,
    /// Symbol of the security bought, as created with `security_create` and listed by `security_list`.
    pub symbol: Text<SecuritySymbol>,
    /// Number of shares acquired: positive, with up to eight decimal places.
    pub quantity: Text<PositiveQuantity>,
    /// Total acquisition cost as a decimal in major units, not the price per share.
    pub cost: Amount,
    /// Acquisition date as YYYY-MM-DD.
    pub date: Date,
    /// Code of the asset account that carries the investment at cost.
    pub asset: Account,
    /// Code of the cash asset account that pays for the purchase. Required for cash and imported settlement.
    pub cash: Option<Account>,
    /// Settlement mode: cash (default), imported, or noncash.
    pub settlement: Option<String>,
    /// Imported cash transaction to link when settlement is imported.
    pub from_transaction: Option<TransactionId>,
    /// Offset account when settlement is noncash, such as wage or staking income.
    pub offset: Option<Account>,
    /// Unique reference for the posting. A reference already in use fails the call without changing any lot. Omit for none.
    pub reference: Option<Reference>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum LotMethodArg {
    Fifo,
    Lifo,
    Specific,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InvestmentSell {
    pub company: Company,
    /// Symbol of the security sold, as created with `security_create` and listed by `security_list`.
    pub symbol: Text<SecuritySymbol>,
    /// Number of shares sold: positive, with up to eight decimal places.
    pub quantity: Text<PositiveQuantity>,
    /// Total sale proceeds as a decimal in major units, not the price per share.
    pub proceeds: Amount,
    /// Disposal date as YYYY-MM-DD.
    pub date: Date,
    /// Code of the asset account that carries the investment at cost.
    pub asset: Account,
    /// Code of the cash asset account that receives the proceeds. Required for cash and imported settlement.
    pub cash: Option<Account>,
    /// Settlement mode: cash (default), imported, or noncash.
    pub settlement: Option<String>,
    /// Imported cash transaction to link when settlement is imported.
    pub from_transaction: Option<TransactionId>,
    /// Offset account when settlement is noncash.
    pub offset: Option<Account>,
    /// Code of the revenue account for realized gains; a realized loss is debited to the same account.
    pub gain: Account,
    /// Which lots are sold: fifo (default, oldest first), lifo (newest first) or specific, which requires `lot`.
    pub method: Option<LotMethodArg>,
    /// ID of the one lot to sell from, as listed by `investment_lots`. Required with method specific; omit otherwise.
    pub lot: Option<Text<LotId>>,
    /// Unique reference for the posting. A reference already in use fails the call without changing any lot. Omit for none.
    pub reference: Option<Reference>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InvestmentLots {
    pub company: Company,
    /// Symbol of the security whose lots are listed, as created with `security_create` and listed by `security_list`.
    pub symbol: Text<SecuritySymbol>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct InvestmentHoldings {
    pub company: Company,
    /// Valuation date as YYYY-MM-DD; each holding uses the latest price on or before it. Defaults to today.
    pub as_of: Option<Date>,
}

/// Inclusive company posting cutoff.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeriodClose {
    pub company: Company,
    /// Last closed date as YYYY-MM-DD, inclusive. New postings dated on or before it are rejected.
    pub through: Text<crate::db::periods::PeriodDate>,
    /// Set true to accept a `through` date after today, only when the owner asks to close ahead. Postings dated today stay blocked until that date has passed. Defaults to false.
    #[serde(default)]
    pub allow_future: bool,
}

/// Explicitly unlock previously closed company dates.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeriodReopen {
    pub company: Company,
    /// Nonempty explanation recorded in the audit trail.
    pub reason: String,
}

/// Advisor-ready summary with the same options and envelope as `bk summary`.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FinancialSummary {
    pub company: Company,
    /// Set true to also return versioned chart data with exact decimal strings in major units. Defaults to false.
    #[serde(default)]
    pub chart: bool,
    /// Set true to return every chart category and series. Requires `chart`. Defaults to false.
    #[serde(default)]
    pub chart_all: bool,
    #[serde(flatten)]
    pub options: SummaryOptions,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryOptions {
    /// First date included, as YYYY-MM-DD. Defaults to the first day of the end date's month.
    pub from: Option<Date>,
    /// Last date included, as YYYY-MM-DD. Defaults to today.
    pub to: Option<Date>,
    /// First date of the comparison period, as YYYY-MM-DD. Requires `compare_to`. Omit both for no comparison.
    pub compare_from: Option<Date>,
    /// Last date of the comparison period, as YYYY-MM-DD. Requires `compare_from`. Omit both for no comparison.
    pub compare_to: Option<Date>,
    /// ISO 4217 currency of the summary. Required when the company uses several currencies.
    #[serde(default, deserialize_with = "deserialize_optional_currency")]
    #[schemars(with = "Option<Text<Currency>>")]
    pub currency: Option<Currency>,
    /// Codes of the cash asset accounts. Defaults to the accounts classified as cash or cash equivalent.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub cash_account: Vec<Account>,
    /// Codes of the receivable asset accounts. Defaults to the accounts named receivable.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub receivable_account: Vec<Account>,
    /// Report an open card hold as stale once it is strictly older than this many days. Defaults to 7.
    #[serde(default)]
    pub stale_hold_age_days: StaleHoldAge,
    /// Set true to match receivables and payables within each counterparty instead of combining all records. Defaults to false.
    #[serde(default)]
    pub group_by_counterparty: bool,
    /// Codes of the payable liability accounts. Defaults to the accounts named payable.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub payable_account: Vec<Account>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn post_input() -> Value {
        json!({
            "company":"acme",
            "date":"2026-02-28",
            "description":"posted",
            "currency":"JPY",
            "debits":[{"account":"1000","amount":"100"}],
            "credits":[{"account":"4000","amount":"100"}]
        })
    }

    #[test]
    fn posting_wire_values_reject_invalid_fields_and_empty_sides() -> Result<(), serde_json::Error>
    {
        serde_json::from_value::<TxnPost>(post_input())?;
        let invalid = [
            ("/company", json!("")),
            ("/date", json!("2026-02-30")),
            ("/currency", json!("XXX")),
            ("/debits", json!([])),
            ("/credits", json!([])),
            ("/debits/0/account", json!("12:a")),
            ("/debits/0/amount", json!("1e2")),
        ];
        for (pointer, malformed) in invalid {
            let mut body = post_input();
            assert!(body.pointer_mut(pointer).is_some_and(|field| {
                *field = malformed;
                true
            }));
            assert!(
                serde_json::from_value::<TxnPost>(body).is_err(),
                "{pointer}"
            );
        }
        Ok(())
    }

    #[test]
    fn clearing_wire_shapes_require_one_complete_target() -> Result<(), serde_json::Error> {
        for body in [
            json!({"company":"acme","transaction_id":1,"entry":2}),
            json!({"company":"acme","reference":"ref","account":"1000"}),
            json!({"company":"acme","account":"1000","batch":[{"reference":"ref"}]}),
        ] {
            serde_json::from_value::<ClearInput>(body)?;
        }
        for body in [
            json!({"company":"acme","transaction_id":1}),
            json!({"company":"acme","transaction_id":0,"entry":1}),
            json!({"company":"acme","account":"1000","batch":[]}),
            json!({"company":"acme","account":"1000","reference":"ref","batch":[{"reference":"ref"}]}),
            json!({"company":"acme","account":"1000","reference":"ref","entry":2}),
        ] {
            assert!(
                serde_json::from_value::<ClearInput>(body.clone()).is_err(),
                "{body}"
            );
        }
        Ok(())
    }

    #[test]
    fn schema_describes_selector_requirements() -> Result<(), serde_json::Error> {
        let clear = serde_json::to_value(schemars::schema_for!(ClearInput))?;
        assert_eq!(clear["type"], "object");
        assert_eq!(clear["oneOf"].as_array().map(Vec::len), Some(3));
        assert_eq!(
            serde_json::to_value(schemars::schema_for!(TxnMetaSet))?["type"],
            "object"
        );
        assert_eq!(
            serde_json::to_value(schemars::schema_for!(TxnMetaUnset))?["type"],
            "object"
        );
        Ok(())
    }

    #[test]
    fn both_company_creation_tools_describe_names_as_required_strings()
    -> Result<(), serde_json::Error> {
        for schema in [
            schemars::schema_for!(CompanyCreate),
            schemars::schema_for!(LedgerSetupBookCreate),
        ] {
            let schema = serde_json::to_value(schema)?;
            let name = &schema["properties"]["name"];
            assert_eq!(name["type"], "string");
            assert_eq!(name["minLength"], 1);
            assert!(
                schema["required"]
                    .as_array()
                    .is_some_and(|keys| keys.contains(&json!("name")))
            );
        }
        Ok(())
    }

    #[test]
    fn report_payloads_preserve_flat_discriminator() -> Result<(), serde_json::Error> {
        let body = json!({
            "company":"acme", "kind":"trend", "metric":"net-worth",
            "from":"2026-01-01", "period":"month"
        });
        let trend: Report = serde_json::from_value(body.clone())?;
        assert!(matches!(trend.options, ReportOptions::Trend(_)));
        let wire = serde_json::to_value(trend)?;
        for key in ["company", "kind", "metric", "from", "period"] {
            assert_eq!(wire[key], body[key]);
        }
        let mut invalid = body;
        invalid["threshold"] = json!("600.00");
        assert!(serde_json::from_value::<Report>(invalid).is_err());

        let vendor: Report = serde_json::from_value(json!({
            "company":"acme", "kind":"1099-nec", "threshold":"600.00"
        }))?;
        assert!(matches!(vendor.options, ReportOptions::Vendor1099(_)));
        let wire = serde_json::to_value(vendor)?;
        assert_eq!(wire["kind"], "1099");
        assert_eq!(wire["threshold"], "600.00");
        Ok(())
    }
}

#[cfg(test)]
mod company_scope_tests {
    use super::*;

    #[test]
    fn company_inputs_reject_invalid_slugs_before_dispatch() {
        for slug in ["", "Acme", "-acme", "acme corp"] {
            assert!(
                serde_json::from_value::<CompanyShow>(serde_json::json!({"slug": slug})).is_err()
            );
            assert!(
                serde_json::from_value::<CompanyScope>(serde_json::json!({"company": slug}))
                    .is_err()
            );
        }
        assert!(
            serde_json::from_value::<CompanyShow>(serde_json::json!({"slug": "acme-2"})).is_ok()
        );
    }
}

/// Match existing clearings to one account statement.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReconcileStatement {
    company: Company,
    /// Code of the account the statement belongs to, as listed by `account_list`.
    account: Account,
    /// Closing date printed on the statement, as YYYY-MM-DD, such as 2026-01-31 or 2026-02-18.
    period_end: Text<crate::db::periods::PeriodDate>,
    /// First day the statement covers, as YYYY-MM-DD. Defaults to the first of the month when this statement and the previous one both close at a month-end, otherwise to the day after the previous statement. An account's first statement defaults to one monthly cycle.
    period_start: Option<Text<crate::db::periods::PeriodDate>>,
    /// Ending balance printed on the statement, as a decimal in major units.
    statement_ending_balance: Amount,
    /// ISO 4217 currency of the statement. Defaults to `BEANKEEPER_CURRENCY` or USD.
    #[schemars(with = "Option<Text<Currency>>")]
    currency: Option<Currency>,
    /// Identifier printed on the bank or card statement. When given, only clearings stored with this statement identifier are matched. Omit for no filter.
    statement_ref: Option<Text<crate::db::statement::StatementRef>>,
    /// IDs of the entries whose clearings this statement covers, as shown by `txn_show`. Cannot be combined with `references`.
    #[serde(default, deserialize_with = "deserialize_structured")]
    entry_ids: Option<Vec<EntryId>>,
    /// References of the transactions whose clearings this statement covers. Cannot be combined with `entry_ids`.
    #[serde(default, deserialize_with = "deserialize_structured")]
    references: Option<Vec<Reference>>,
    /// Set true to also advance the company posting cutoff, which needs ledger/admin. Defaults to false.
    close_period: Option<bool>,
}

impl TryFrom<ReconcileStatement> for crate::commands::reconcile::ReconcileRequest {
    type Error = CliError;

    fn try_from(input: ReconcileStatement) -> Result<Self, Self::Error> {
        use crate::commands::reconcile::StatementInput;

        Ok(Self::Statement(
            input.company.into_inner(),
            StatementInput {
                account: input.account.into_inner(),
                end: input.period_end.into_inner(),
                start: input.period_start.map(Text::into_inner),
                ending: input.statement_ending_balance.into_inner(),
                currency: crate::request::CurrencySetting::from(input.currency).try_into()?,
                statement_ref: input.statement_ref.map(Text::into_inner),
                selection: (
                    input.entry_ids,
                    input
                        .references
                        .map(|refs| refs.into_iter().map(Text::into_inner).collect()),
                )
                    .try_into()?,
                close: input.close_period.into(),
            },
        ))
    }
}

/// List statement receipts, finished periods that still need statements, and accounts that cannot get one.
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReconcileList {
    company: Company,
    /// Only list statements for this account code. Omit for every account.
    account: Option<Account>,
    /// Only list statements in this ISO 4217 currency. Omit for every currency.
    #[schemars(with = "Option<Text<Currency>>")]
    currency: Option<Currency>,
}

impl From<ReconcileList> for crate::commands::reconcile::ReconcileRequest {
    fn from(input: ReconcileList) -> Self {
        Self::List(
            input.company.into_inner(),
            input.account.map(Text::into_inner),
            input.currency,
        )
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Restore {
    /// Path of a standalone backup file on the machine that serves the ledger.
    input: crate::db::audit::restore::BackupPath,
}

impl From<Restore> for crate::db::audit::restore::RestoreRequest {
    fn from(input: Restore) -> Self {
        Self::Backup(input.input)
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RestoreUndo {
    /// Undo ID returned by `restore` for the restore to roll back.
    undo_id: ReceiptId,
}

impl From<RestoreUndo> for crate::db::audit::restore::RestoreRequest {
    fn from(input: RestoreUndo) -> Self {
        Self::Undo(input.undo_id)
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CounterpartyCreate {
    pub company: Company,
    /// Display name of the new customer or vendor, such as Acme Supplies.
    pub name: crate::db::counterparties::CounterpartyName,
    pub role: crate::db::counterparties::CounterpartyRole,
    /// Contact email address of the party. Omit for none.
    pub email: Option<crate::db::counterparties::ContactEmail>,
    /// Mailing address of the party as free text; line breaks are allowed. Omit for none.
    pub address: Option<crate::db::counterparties::PostalAddress>,
    /// Default number of calendar days from a document's issue date to its due date; 0 means due on receipt. Omit for no default terms.
    pub payment_terms: Option<crate::db::counterparties::PaymentTerms>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CounterpartyAmend {
    pub company: Company,
    /// ID of the active party to amend, as returned by `counterparty_create` or listed by `counterparty_list`.
    pub id: crate::db::counterparties::CounterpartyId,
    /// Fields to change: an object with any of `name`, `role`, `email`, `address` and `payment_terms`. Omitted fields are kept; for `email`, `address` and `payment_terms` send "clear" or an object with `set`.
    pub patch: crate::db::counterparties::ContactPatch,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CounterpartySelector {
    pub company: Company,
    /// ID of the party, as returned by `counterparty_create` or listed by `counterparty_list`.
    pub id: crate::db::counterparties::CounterpartyId,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CounterpartyAssociate {
    pub company: Company,
    /// ID of the active party to link, as returned by `counterparty_create` or listed by `counterparty_list`.
    pub id: crate::db::counterparties::CounterpartyId,
    /// ID of the posted transaction to associate, as returned by `txn_post` or listed by `txn_list`.
    pub transaction_id: TransactionId,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CounterpartyList {
    pub company: Company,
    /// Name text to search for. Omit to list every party.
    pub search: Option<crate::db::counterparties::CounterpartyName>,
    /// Set true to also list archived parties. Defaults to false.
    #[serde(default)]
    pub include_archived: bool,
    /// Maximum parties per page, 1 to 100. Defaults to 50.
    #[serde(default)]
    pub limit: crate::db::counterparties::PartyPageLimit,
    /// Parties to skip before the page starts: the `next_offset` of the previous page. Defaults to 0.
    #[serde(default)]
    pub offset: u32,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CounterpartySuggest {
    pub company: Company,
    pub label: crate::db::counterparties::LegacyPartyLabel,
    /// Maximum suggestions per page, 1 to 100. Defaults to 50.
    #[serde(default)]
    pub limit: crate::db::counterparties::PartyPageLimit,
    /// Suggestions to skip before the page starts: the `next_offset` of the previous page. Defaults to 0.
    #[serde(default)]
    pub offset: u32,
}

use crate::db::bank_feed::{
    ConnectionPageArgs, FeedConnectionId, FeedItemId, LinkArgs as FeedLinkArgs,
    PageArgs as FeedPageArgs, PostArgs as FeedPostArgs,
};

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BankFeedConnect {
    pub company: Company,
    /// Code of the existing asset or liability account that the feed's transactions belong to.
    pub account: Account,
    /// Plaid account ID of the bank account that the host has authorized.
    pub provider_account: crate::db::bank_feed::ProviderAccountKey,
    /// ISO 4217 currency of the bank account.
    pub currency: Text<Currency>,
    /// Plaid environment: sandbox (default) or production.
    #[serde(default)]
    pub environment: crate::db::bank_feed::PlaidEnvironment,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BankFeedShow {
    pub company: Company,
    /// ID of the bank feed connection, as returned by `bank_feed_connect` or listed by `bank_feed_connections`.
    pub feed: FeedConnectionId,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub(crate) struct BankFeedConnections {
    pub company: Company,
    #[serde(flatten)]
    pub page: ConnectionPageArgs,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub(crate) struct BankFeedList {
    pub company: Company,
    /// ID of the bank feed connection, as returned by `bank_feed_connect` or listed by `bank_feed_connections`.
    pub feed: FeedConnectionId,
    #[serde(flatten)]
    pub page: FeedPageArgs,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BankFeedReview {
    pub company: Company,
    /// ID of the bank feed connection, as returned by `bank_feed_connect` or listed by `bank_feed_connections`.
    pub feed: FeedConnectionId,
    /// ID of the staged feed item to review, as listed by `bank_feed_list`.
    pub item: FeedItemId,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub(crate) struct BankFeedPost {
    pub company: Company,
    #[serde(flatten)]
    pub args: FeedPostArgs,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub(crate) struct BankFeedLink {
    pub company: Company,
    #[serde(flatten)]
    pub args: FeedLinkArgs,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContractorTaxProfileInput {
    pub company: Company,
    /// ID of the vendor party, as listed by `counterparty_list`.
    pub party: crate::db::counterparties::CounterpartyId,
    /// Federal tax classification: individual, partnership, corporation, other or unknown.
    pub classification: crate::db::contractor_tax::TaxClassification,
    /// missing when no W-9 is on file, or masked when one is on file but its full taxpayer ID is not available.
    pub w9_status: crate::db::contractor_tax::W9Status,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContractorTaxW9Input {
    pub company: Company,
    /// ID of the recipient party the W-9 belongs to, as listed by `counterparty_list`.
    pub party: crate::db::counterparties::CounterpartyId,
    /// Federal tax classification read from the recipient's W-9: individual, partnership, corporation, other or unknown.
    pub classification: crate::db::contractor_tax::TaxClassification,
    /// Name of the W-9 JSON file in the host's private contractor artifact directory, such as w9-acme.json. Send the file name only, not a path.
    pub input: crate::commands::contractor_tax::ArtifactName,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContractorTaxExportInput {
    pub company: Company,
    pub year: crate::db::contractor_tax::TaxYear,
    /// Name of the JSON file to write in the host's private contractor artifact directory, such as contractors-2025.json. Send the file name only, not a path.
    pub output: crate::commands::contractor_tax::ArtifactName,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContractorTaxYearInput {
    pub company: Company,
    pub year: crate::db::contractor_tax::TaxYear,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContractorTaxReviewInput {
    pub company: Company,
    /// Reviewed facts for one posted payment: an object with `posting_id`, `party`, `amount_minor`, `method`, `service_use`, `source`, `backup_withholding` and `reason`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub payment: Box<crate::db::contractor_tax::PaymentReview>,
    /// Receipt ID of the latest review of this payment, when revising it. Omit for a first review.
    pub expected_receipt: Option<crate::db::ids::ReceiptId>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnerBasisSetupInput {
    pub company: Company,
    /// Owners, opening tax balances and account treatments: an object with `entity`, `first_year`, `owners` and optional `accounts` and `excluded_transactions`. It replaces the recorded setup as a whole.
    #[serde(deserialize_with = "deserialize_structured")]
    pub setup: Box<crate::db::owner_basis::BasisSetup>,
    /// Receipt ID of the recorded setup, when replacing it. Omit for a first setup.
    pub expected_receipt: Option<crate::db::ids::ReceiptId>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnerBasisYearInput {
    pub company: Company,
    /// Tax facts for one year: an object with `year` and optional `adjustments`, `liabilities`, `allocations`, `owners` and `earnings_and_profits_first`. It replaces the facts recorded for that year as a whole.
    #[serde(deserialize_with = "deserialize_structured")]
    pub facts: Box<crate::db::owner_basis::BasisYearFacts>,
    /// Receipt ID of the facts recorded for this year, when replacing them. Omit for a year's first facts.
    pub expected_receipt: Option<crate::db::ids::ReceiptId>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnerBasisWorksheetInput {
    pub company: Company,
    pub year: crate::db::tax_facts::FactYear,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnerBasisShowInput {
    pub company: Company,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PassiveLossSetupInput {
    pub company: Company,
    /// Activities with their accounts and suspended losses: an object with `first_year`, `activities` and optional `outside_accounts` and `excluded_transactions`. It replaces the recorded setup as a whole.
    #[serde(deserialize_with = "deserialize_structured")]
    pub setup: Box<crate::db::passive_loss::PassiveSetup>,
    /// Receipt ID of the recorded setup, when replacing it. Omit for a first setup.
    pub expected_receipt: Option<crate::db::ids::ReceiptId>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PassiveLossYearInput {
    pub company: Company,
    /// Facts for one year: an object with `year`, `filing_status`, `activities` and optional `other_modified_agi_minor` and `real_estate_professional`. It replaces the facts recorded for that year as a whole.
    #[serde(deserialize_with = "deserialize_structured")]
    pub facts: Box<crate::db::passive_loss::PassiveYearFacts>,
    /// Receipt ID of the facts recorded for this year, when replacing them. Omit for a year's first facts.
    pub expected_receipt: Option<crate::db::ids::ReceiptId>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PassiveLossWorksheetInput {
    pub company: Company,
    pub year: crate::db::tax_facts::FactYear,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PassiveLossShowInput {
    pub company: Company,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentDraftInput {
    pub company: Company,
    /// Complete terms of the draft: an object with `kind`, `number`, `counterparty_id`, `control_account`, optional `due_date` and priced `lines`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub terms: crate::db::documents::DocumentDraft,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentAmendInput {
    pub company: Company,
    /// ID of the draft invoice or bill to amend, as returned by `document_draft`.
    pub id: crate::db::documents::DocumentId,
    /// Revision of the draft as you last read it, from `document_draft`, `document_amend` or `document_show`. The amendment applies only at that revision.
    pub revision: crate::db::documents::DocumentRevision,
    /// Complete replacement terms: the same object as `terms` in `document_draft`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub terms: crate::db::documents::DocumentDraft,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentIssueInput {
    pub company: Company,
    /// ID of the draft invoice or bill to issue, as returned by `document_draft`.
    pub id: crate::db::documents::DocumentId,
    /// Issue date as YYYY-MM-DD.
    pub date: Date,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentSelector {
    pub company: Company,
    /// ID of the invoice or bill, as returned when it was drafted or listed by `document_list`.
    pub id: crate::db::documents::DocumentId,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentAsOfInput {
    pub company: Company,
    /// Date to report as of, as YYYY-MM-DD. Defaults to today.
    pub as_of: Option<Date>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentAgingInput {
    pub company: Company,
    /// Date the aging is measured at, as YYYY-MM-DD. Defaults to today.
    pub as_of: Option<Date>,
    /// Only age one kind of document: invoice (receivables) or bill (payables). Omit for both.
    pub kind: Option<crate::db::documents::DocumentKind>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentAllocateInput {
    pub company: Company,
    /// ID of the posted payment transaction to apply, as returned by `txn_post` or listed by `txn_list`.
    pub source: TransactionId,
    /// Date the allocation takes effect, as YYYY-MM-DD.
    pub date: Date,
    /// Documents the payment pays: an array of objects, each with a `document_id` and an `amount_minor` in
    /// minor units. The amounts together cannot exceed the payment's unapplied amount.
    #[serde(deserialize_with = "deserialize_structured")]
    pub allocations: Vec<crate::db::audit::documents::AllocateItem>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentCreditInput {
    pub company: Company,
    /// The credit to post against one line of an issued document: an object with `document_id`, `line`, `amount_minor`, `date` and `number`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub credit: crate::db::audit::documents::CreditInput,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentRevokeInput {
    pub company: Company,
    /// ID of the payment allocation to remove, as returned by `document_allocate` or listed by `document_allocations`.
    pub id: crate::db::documents::AllocationId,
    /// Date the revocation takes effect, as YYYY-MM-DD.
    pub date: Date,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentApprovalInput {
    pub company: Company,
    /// ID of the frozen document proposal to approve, as listed by `document_proposals`.
    pub id: crate::db::documents::DocumentReviewId,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentRejectionInput {
    pub company: Company,
    /// ID of the frozen document proposal to reject, as listed by `document_proposals`.
    pub id: crate::db::documents::DocumentReviewId,
    /// Explanation recorded with the rejection.
    pub reason: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaxConfigureInput {
    pub company: Company,
    pub code: crate::db::tax_codes::TaxCodeName,
    /// Dated terms of the tax code: an object with `treatment`, `rate`, `effective_from` and the optional `input_account` and `output_account`.
    pub terms: crate::db::tax_codes::RateTerms,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TaxReportInput {
    pub company: Company,
    /// First date of the window, inclusive, as YYYY-MM-DD.
    pub from: Text<CalendarDate>,
    /// Last date of the window, inclusive, as YYYY-MM-DD.
    pub to: Text<CalendarDate>,
    /// ISO 4217 currency of the report. Defaults to GBP.
    #[schemars(with = "Option<String>")]
    pub currency: Option<beankeeper::types::Currency>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectCreateInput {
    pub company: Company,
    /// Terms of the new project: an object with `code`, `name`, `customer` and `currency`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub terms: crate::db::projects::ProjectTerms,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectSelector {
    pub company: Company,
    /// ID of the project, as returned by `project_create` or listed by `project_list`.
    pub id: crate::db::projects::ProjectId,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectListInput {
    pub company: Company,
    /// Set true to also list archived projects. Defaults to false.
    #[serde(default)]
    pub include_archived: bool,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectWorkInput {
    pub company: Company,
    /// The work to record: an object with `project`, `date`, `minutes`, `description` and an optional `rate_minor`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub work: crate::db::projects::WorkInput,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectApprovalInput {
    pub company: Company,
    /// ID of the recorded work entry to approve, as returned by `project_record` or listed by `project_time`.
    pub id: crate::db::projects::TimeEntryId,
    /// Approval date as YYYY-MM-DD.
    pub date: Date,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectSplitInput {
    pub company: Company,
    /// ID of the journal entry to attribute, as shown by `txn_show`. With `account`, it chooses among repeated lines on that account.
    pub entry: Option<EntryId>,
    /// ID of the transaction that contains the line, as listed by `txn_list`. Supply at most one of `transaction_id` or `reference`, together with `account`.
    pub transaction_id: Option<TransactionId>,
    /// Reference of the transaction that contains the line. Supply at most one of `transaction_id` or `reference`, together with `account`.
    pub reference: Option<Reference>,
    /// Account code of the line to attribute. If the transaction has more than one line on it, also give `entry`.
    pub account: Option<Account>,
    /// Effective date of the attribution, as YYYY-MM-DD.
    pub date: Date,
    /// ID of the project that receives the full line amount, as listed by `project_list`. Use it instead of `splits`.
    pub project: Option<crate::db::projects::ProjectId>,
    /// Whether the `project` share may be invoiced to the project's customer: internal (default) or billable.
    pub billable: Option<crate::db::projects::BillableState>,
    /// Exact shares to attribute, used instead of `project`: an array of objects with `project`, a decimal `amount` in major units and optional `billable`.
    #[serde(default, deserialize_with = "deserialize_structured")]
    pub splits: Option<Vec<crate::db::projects::SplitRequest>>,
}

impl From<ProjectSplitInput> for crate::commands::project::ProjectRequest {
    fn from(input: ProjectSplitInput) -> Self {
        use crate::commands::project::{ProjectCommand, SplitAllocation, SplitLine, Splits};
        Self::new(
            input.company.into_inner(),
            ProjectCommand::Split {
                line: SplitLine {
                    entry: input.entry,
                    transaction_id: input.transaction_id,
                    reference: input.reference.map(Text::into_inner),
                    account: input.account.map(Text::into_inner),
                },
                date: input.date.into_inner().date().into(),
                allocation: SplitAllocation {
                    project: input.project,
                    billable: input.billable,
                    splits: input.splits.map(Splits),
                },
            },
        )
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectBudgetArgs {
    pub company: Company,
    /// The monthly expense budget to set: an object with `project`, `month` and `amount_minor`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub budget: crate::db::projects::ProjectBudgetInput,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectUnbilledInput {
    pub company: Company,
    /// ID of the project, as returned by `project_create` or listed by `project_list`.
    pub id: crate::db::projects::ProjectId,
    /// First date of the window, inclusive, as YYYY-MM-DD.
    pub from: Date,
    /// Last date of the window, inclusive, as YYYY-MM-DD.
    pub through: Date,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectInvoiceArgs {
    pub company: Company,
    /// The invoice draft to build from approved work and costs: an object with `project`, `number`, `from`, `through`, `sources`, the accounts and optional `due_date` and `tax`.
    #[serde(deserialize_with = "deserialize_structured")]
    pub invoice: crate::db::audit::projects::ProjectInvoiceInput,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectReportInput {
    pub company: Company,
    /// Month to report as YYYY-MM, such as 2026-03.
    pub month: crate::db::projects::ProjectMonth,
    /// ISO 4217 currency to report in, such as USD.
    #[serde(deserialize_with = "deserialize_currency")]
    #[schemars(with = "String")]
    pub currency: Currency,
    /// Set true to include detail rows as well as totals. Defaults to false.
    #[serde(default)]
    pub detail: bool,
}
pub(crate) use crate::commands::disbursement::{
    DisbursementApproveInput, DisbursementDraftInput, DisbursementReconcileInput,
    DisbursementRejectInput, DisbursementSelector,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupIncomeStatement {
    /// Slugs of the companies to consolidate: at least two distinct active companies from this ledger, as listed by `company_list`.
    #[schemars(length(min = 2))]
    pub members: Vec<Text<CompanySlug>>,
    /// ISO 4217 book currency shared by every member, such as USD.
    pub currency: Text<Currency>,
    /// First date included, as YYYY-MM-DD.
    pub from: Text<CalendarDate>,
    /// Last date included, as YYYY-MM-DD.
    pub to: Text<CalendarDate>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupBalanceSheet {
    /// Slugs of the companies to consolidate: at least two distinct active companies from this ledger, as listed by `company_list`.
    #[schemars(length(min = 2))]
    pub members: Vec<Text<CompanySlug>>,
    /// ISO 4217 book currency shared by every member, such as USD.
    pub currency: Text<Currency>,
    /// Last date included in the balance sheet, as YYYY-MM-DD.
    pub as_of: Text<CalendarDate>,
}
