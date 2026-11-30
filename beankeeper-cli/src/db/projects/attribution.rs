//! Agent-facing selection of a posted line and its decimal project shares.
//!
//! Requests name a line by transaction and account, as recategorization does,
//! and state amounts in decimal major units. Both resolve to the stored
//! entry ID and minor-unit [`SplitInput`] before the audited write.

use std::{borrow::Cow, cmp::Ordering, fmt, str::FromStr};

use beankeeper::types::{AccountCode, Currency};
use rusqlite::params;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use super::{BillableState, ProjectId, SplitInput, get_entry};
use crate::{
    commands::{reference::TransactionReference, txn::MajorAmount},
    db::{
        amounts::PositiveMinorUnits,
        companies::Company,
        ids::{EntryId, TransactionId},
        transactions,
    },
    error::CliError,
};

/// A posted line could not be identified from the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineSelectionError {
    /// The request named neither an entry nor a transaction and account.
    Selector,
    /// The selected transaction does not exist in this book.
    TransactionMissing,
    /// No line on the transaction matches the account and entry.
    EntryMissing,
    /// The account occurs on several lines. The caller must choose one entry.
    Ambiguous {
        /// Transaction holding the candidate lines.
        transaction: TransactionId,
        /// Account that occurs more than once.
        account: AccountCode,
        /// Candidate entry IDs, in posting order.
        entries: Vec<EntryId>,
    },
}

impl fmt::Display for LineSelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Selector => f.write_str(
                "select the line by entry, or by exactly one of transaction_id or reference plus account",
            ),
            Self::TransactionMissing => f.write_str("transaction not found in this company"),
            Self::EntryMissing => {
                f.write_str("no posted line matches the selected transaction, account and entry")
            }
            Self::Ambiguous {
                transaction,
                account,
                entries,
            } => {
                let ids = entries
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "account {account} occurs on {} lines of transaction {transaction}. Supply entry as one of: {ids}",
                    entries.len()
                )
            }
        }
    }
}

impl std::error::Error for LineSelectionError {}

impl LineSelectionError {
    /// Structured context for an ambiguous selection.
    #[must_use]
    pub fn details(&self) -> Option<serde_json::Value> {
        match self {
            Self::Ambiguous {
                transaction,
                account,
                entries,
            } => Some(serde_json::json!({
                "transaction_id": transaction,
                "account": account.as_str(),
                "entry_ids": entries,
            })),
            _ => None,
        }
    }
}

/// How the request identifies its transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransactionSelector {
    /// Numeric transaction ID.
    Id(TransactionId),
    /// Stable posting reference.
    Reference(TransactionReference),
}

/// The posted line to attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineSelector {
    /// A stored journal entry ID.
    Entry(EntryId),
    /// The line posted to an account, with an entry ID to choose among repeats.
    Account {
        /// Transaction holding the line.
        transaction: TransactionSelector,
        /// Account of the line.
        account: AccountCode,
        /// Entry to use when the account occurs more than once.
        entry: Option<EntryId>,
    },
}

/// Transport fields before the cross-field rule is checked.
#[derive(Debug, Clone, Default)]
pub struct LineFields {
    /// Stored entry ID.
    pub entry: Option<EntryId>,
    /// Transaction ID.
    pub transaction_id: Option<TransactionId>,
    /// Transaction reference.
    pub reference: Option<TransactionReference>,
    /// Account code.
    pub account: Option<AccountCode>,
}

impl TryFrom<LineFields> for LineSelector {
    type Error = LineSelectionError;

    fn try_from(fields: LineFields) -> Result<Self, Self::Error> {
        let transaction = match (fields.transaction_id, fields.reference) {
            (Some(id), None) => Some(TransactionSelector::Id(id)),
            (None, Some(reference)) => Some(TransactionSelector::Reference(reference)),
            (None, None) => None,
            (Some(_), Some(_)) => return Err(LineSelectionError::Selector),
        };
        match (transaction, fields.account, fields.entry) {
            (Some(transaction), Some(account), entry) => Ok(Self::Account {
                transaction,
                account,
                entry,
            }),
            (None, None, Some(entry)) => Ok(Self::Entry(entry)),
            _ => Err(LineSelectionError::Selector),
        }
    }
}

/// Choose one line from the account's entries on a transaction.
///
/// # Errors
/// Returns a missing-entry error when nothing matches and an ambiguity error
/// listing the candidates when the account repeats and no entry was named.
pub fn pick_line(
    transaction: TransactionId,
    account: &AccountCode,
    candidates: &[EntryId],
    entry: Option<EntryId>,
) -> Result<EntryId, LineSelectionError> {
    match (entry, candidates) {
        (Some(entry), _) => candidates
            .contains(&entry)
            .then_some(entry)
            .ok_or(LineSelectionError::EntryMissing),
        (None, []) => Err(LineSelectionError::EntryMissing),
        (None, [only]) => Ok(*only),
        (None, many) => Err(LineSelectionError::Ambiguous {
            transaction,
            account: account.clone(),
            entries: many.to_vec(),
        }),
    }
}

/// A positive decimal share in the journal currency's major units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SplitAmount(MajorAmount);

impl SplitAmount {
    /// Scale the share to the journal currency, rejecting extra decimal places.
    ///
    /// # Errors
    /// Returns a validation error when the value needs rounding or overflows.
    pub fn minor_units(&self, currency: Currency) -> Result<PositiveMinorUnits, CliError> {
        self.0.minor_units(currency)?.try_into()
    }
}

impl FromStr for SplitAmount {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let amount = raw.trim().parse::<MajorAmount>()?;
        if amount.sign() == Ordering::Greater {
            Ok(Self(amount))
        } else {
            Err(CliError::Validation(format!(
                "split amount '{raw}' must be positive"
            )))
        }
    }
}

impl TryFrom<String> for SplitAmount {
    type Error = CliError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}

impl From<SplitAmount> for String {
    fn from(amount: SplitAmount) -> Self {
        amount.0.to_string()
    }
}

impl fmt::Display for SplitAmount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl JsonSchema for SplitAmount {
    fn schema_name() -> Cow<'static, str> {
        "split amount".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[+]?[0-9]+(\\.[0-9]*)?$",
            "description": "Positive decimal in the journal currency's major units, such as \"12.50\"."
        })
    }
}

/// One requested project share of a posted line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SplitRequest {
    /// Project ID (project_...) that receives this share, from `project_create`
    /// or `project_list`. Each project may appear once per line.
    pub project: ProjectId,
    /// Share of the line as a positive decimal string in major units of the
    /// journal currency, such as "12.50". Supply exactly one of amount or
    /// `amount_minor`. Shares cannot total more than the line amount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<SplitAmount>,
    /// Deprecated: the share as a positive integer in minor units, such as
    /// 1250 for 12.50 USD. Use amount instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<u64>")]
    pub amount_minor: Option<PositiveMinorUnits>,
    /// Whether the share is `billable` to the project customer or `internal`.
    /// Only a share of an expense debit can be billable. Defaults to internal.
    #[serde(default)]
    pub billable: BillableState,
}

impl SplitRequest {
    /// Resolve the share against the journal currency.
    ///
    /// # Errors
    /// Requires exactly one of `amount` or `amount_minor` and rejects decimal
    /// amounts that need rounding in the currency.
    pub fn resolve(self, currency: Currency) -> Result<SplitInput, CliError> {
        let amount_minor = match (self.amount, self.amount_minor) {
            (Some(amount), None) => amount.minor_units(currency)?,
            (None, Some(minor)) => minor,
            (Some(_), Some(_)) => {
                return Err(CliError::Validation(
                    "supply amount or the deprecated amount_minor for a split, not both".into(),
                ));
            }
            (None, None) => {
                return Err(CliError::Validation(
                    "each split requires a decimal amount".into(),
                ));
            }
        };
        Ok(SplitInput {
            project: self.project,
            amount_minor,
            billable: self.billable,
        })
    }
}

/// How the line amount is shared between projects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allocation {
    /// The full line amount goes to one project.
    Whole {
        /// Project receiving the full amount.
        project: ProjectId,
        /// Billable state of the single share.
        billable: BillableState,
    },
    /// Explicit shares.
    Shares(Vec<SplitRequest>),
}

impl
    TryFrom<(
        Option<ProjectId>,
        Option<BillableState>,
        Option<Vec<SplitRequest>>,
    )> for Allocation
{
    type Error = CliError;

    fn try_from(
        (project, billable, splits): (
            Option<ProjectId>,
            Option<BillableState>,
            Option<Vec<SplitRequest>>,
        ),
    ) -> Result<Self, Self::Error> {
        match (project, billable, splits) {
            (Some(project), billable, None) => Ok(Self::Whole {
                project,
                billable: billable.unwrap_or_default(),
            }),
            (None, None, Some(splits)) => Ok(Self::Shares(splits)),
            (None, Some(_), Some(_)) => Err(CliError::Validation(
                "billable applies to project. Set billable on each split instead".into(),
            )),
            _ => Err(CliError::Validation(
                "supply either project for the full line amount or splits".into(),
            )),
        }
    }
}

impl Allocation {
    /// Convert the allocation to stored minor-unit shares of the line.
    ///
    /// # Errors
    /// Returns validation errors from any share.
    pub fn resolve(
        self,
        line_amount: PositiveMinorUnits,
        currency: Currency,
    ) -> Result<Vec<SplitInput>, CliError> {
        match self {
            Self::Whole { project, billable } => Ok(vec![SplitInput {
                project,
                amount_minor: line_amount,
                billable,
            }]),
            Self::Shares(splits) => splits
                .into_iter()
                .map(|split| split.resolve(currency))
                .collect(),
        }
    }
}

/// A complete attribution request before the ledger lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attribution {
    /// The posted line.
    pub line: LineSelector,
    /// Its project shares.
    pub allocation: Allocation,
}

/// Find the selected entry and its exact minor-unit shares.
///
/// # Errors
/// Returns selection, lookup or amount validation errors.
pub(crate) fn resolve_attribution(
    company: &Company<'_>,
    attribution: Attribution,
) -> Result<(EntryId, Vec<SplitInput>), CliError> {
    let entry_id = match attribution.line {
        LineSelector::Entry(entry) => entry,
        LineSelector::Account {
            transaction,
            account,
            entry,
        } => {
            let transaction = find_transaction(company, &transaction)?;
            let candidates = account_lines(company, transaction, &account)?;
            pick_line(transaction, &account, &candidates, entry)?
        }
    };
    let entry = get_entry(company, entry_id)?;
    let splits = attribution
        .allocation
        .resolve(entry.amount, entry.currency)?;
    Ok((entry_id, splits))
}

fn find_transaction(
    company: &Company<'_>,
    selector: &TransactionSelector,
) -> Result<TransactionId, CliError> {
    let id = match selector {
        TransactionSelector::Id(id) => *id,
        TransactionSelector::Reference(reference) => {
            transactions::find_reference(company.read(), company.slug(), reference.as_str())?
                .ok_or(LineSelectionError::TransactionMissing)?
        }
    };
    let exists: bool = company.read().query_row(
        "SELECT EXISTS(SELECT 1 FROM posted_transactions WHERE company_slug=?1 AND id=?2)",
        params![company.slug(), id],
        |row| row.get(0),
    )?;
    if exists {
        Ok(id)
    } else {
        Err(LineSelectionError::TransactionMissing.into())
    }
}

fn account_lines(
    company: &Company<'_>,
    transaction: TransactionId,
    account: &AccountCode,
) -> Result<Vec<EntryId>, CliError> {
    let mut statement = company.read().prepare(
        "SELECT id FROM entries WHERE company_slug=?1 AND transaction_id=?2 AND account_code=?3 ORDER BY id",
    )?;
    let rows = statement
        .query_map(
            params![company.slug(), transaction, account.as_str()],
            |row| row.get(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn project() -> ProjectId {
        ProjectId::generate()
    }

    fn entry(id: i64) -> Result<EntryId, Box<dyn std::error::Error>> {
        Ok(serde_json::from_value(serde_json::json!(id))?)
    }

    fn transaction(id: i64) -> Result<TransactionId, Box<dyn std::error::Error>> {
        Ok(serde_json::from_value(serde_json::json!(id))?)
    }

    fn share(raw: serde_json::Value) -> Result<SplitRequest, Box<dyn std::error::Error>> {
        Ok(serde_json::from_value(raw)?)
    }

    #[test]
    fn line_selector_requires_entry_or_transaction_and_account() -> TestResult {
        let account: AccountCode = "5000".parse()?;
        let reference: TransactionReference = "INV-1".parse()?;
        let by_entry = LineFields {
            entry: Some(entry(7)?),
            ..LineFields::default()
        };
        assert_eq!(
            LineSelector::try_from(by_entry)?,
            LineSelector::Entry(entry(7)?)
        );
        let by_reference = LineFields {
            reference: Some(reference.clone()),
            account: Some(account.clone()),
            ..LineFields::default()
        };
        assert_eq!(
            LineSelector::try_from(by_reference)?,
            LineSelector::Account {
                transaction: TransactionSelector::Reference(reference.clone()),
                account: account.clone(),
                entry: None,
            }
        );
        for invalid in [
            LineFields::default(),
            LineFields {
                transaction_id: Some(transaction(1)?),
                ..LineFields::default()
            },
            LineFields {
                account: Some(account.clone()),
                entry: Some(entry(7)?),
                ..LineFields::default()
            },
            LineFields {
                transaction_id: Some(transaction(1)?),
                reference: Some(reference),
                account: Some(account),
                entry: None,
            },
        ] {
            assert_eq!(
                LineSelector::try_from(invalid),
                Err(LineSelectionError::Selector)
            );
        }
        Ok(())
    }

    #[test]
    fn pick_line_requires_entry_only_for_repeated_accounts() -> TestResult {
        let account: AccountCode = "4000".parse()?;
        let posting = transaction(3)?;
        let (first, second) = (entry(10)?, entry(11)?);
        assert_eq!(pick_line(posting, &account, &[first], None)?, first);
        assert_eq!(
            pick_line(posting, &account, &[first, second], Some(second))?,
            second
        );
        assert_eq!(
            pick_line(posting, &account, &[], None),
            Err(LineSelectionError::EntryMissing)
        );
        assert_eq!(
            pick_line(posting, &account, &[first], Some(second)),
            Err(LineSelectionError::EntryMissing)
        );
        let ambiguous = pick_line(posting, &account, &[first, second], None);
        let Err(error) = ambiguous else {
            return Err("expected an ambiguous selection".into());
        };
        assert_eq!(
            error.details(),
            Some(serde_json::json!({"transaction_id":3,"account":"4000","entry_ids":[10,11]}))
        );
        assert!(error.to_string().contains("10, 11"), "{error}");
        Ok(())
    }

    #[test]
    fn decimal_and_legacy_minor_shares_resolve_to_the_same_split() -> TestResult {
        let id = project();
        let decimal = share(serde_json::json!({"project":id,"amount":"12.50"}))?;
        let legacy = share(serde_json::json!({"project":id,"amount_minor":1250}))?;
        assert_eq!(
            decimal.resolve(Currency::USD)?,
            legacy.resolve(Currency::USD)?
        );
        let yen = share(serde_json::json!({"project":id,"amount":"1250"}))?;
        assert_eq!(yen.resolve(Currency::JPY)?.amount_minor.minor_units(), 1250);
        Ok(())
    }

    #[test]
    fn shares_reject_rounding_both_forms_and_missing_amounts() -> TestResult {
        let id = project();
        for (raw, currency, message) in [
            (
                serde_json::json!({"project":id,"amount":"12.345"}),
                Currency::USD,
                "too many decimal places",
            ),
            (
                serde_json::json!({"project":id,"amount":"1.5"}),
                Currency::JPY,
                "too many decimal places",
            ),
            (
                serde_json::json!({"project":id,"amount":"1.00","amount_minor":100}),
                Currency::USD,
                "not both",
            ),
            (
                serde_json::json!({"project":id}),
                Currency::USD,
                "requires a decimal amount",
            ),
        ] {
            let error = share(raw)?
                .resolve(currency)
                .err()
                .ok_or("expected rejection")?;
            assert!(error.to_string().contains(message), "{error}");
        }
        for invalid in ["0", "0.00", "-1.00", "abc"] {
            assert!(
                share(serde_json::json!({"project":id,"amount":invalid})).is_err(),
                "{invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn allocation_defaults_to_the_full_line_for_a_single_project() -> TestResult {
        let id = project();
        let line: PositiveMinorUnits = 4200.try_into()?;
        let whole = Allocation::try_from((Some(id.clone()), None, None))?;
        assert_eq!(
            whole.resolve(line, Currency::USD)?,
            vec![SplitInput {
                project: id.clone(),
                amount_minor: line,
                billable: BillableState::Internal,
            }]
        );
        let splits = vec![share(serde_json::json!({"project":id,"amount":"1.00"}))?];
        for invalid in [
            (None, None, None),
            (Some(id.clone()), None, Some(splits.clone())),
            (None, Some(BillableState::Billable), Some(splits)),
            (None, Some(BillableState::Billable), None),
        ] {
            assert!(Allocation::try_from(invalid).is_err());
        }
        Ok(())
    }
}
