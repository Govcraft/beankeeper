//! Statement rows an import skipped because the ledger holds their reference.
//!
//! A row without a bank reference is identified by its content, so a second
//! purchase with the same date, description and amount looks exactly like a
//! repeat of the first. The file cannot tell them apart. An import therefore
//! keeps skipping such a row, which makes overlapping files safe, and reports
//! it with the transaction it matched. The owner can then confirm the rows that
//! are separate transactions, and the import posts those as a further
//! occurrence of the same content.

use std::{
    collections::{BTreeSet, HashMap},
    fmt::{self, Write as _},
    num::NonZeroUsize,
    str::FromStr,
};

use beankeeper::types::{Currency, DebitOrCredit, Money};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

use super::{
    amounts::PositiveMinorUnits,
    companies::Company,
    connection::ReadConn,
    ids::TransactionId,
    transactions::{find_reference, get_transaction},
};
use crate::commands::reference::TransactionReference;
use crate::error::CliError;
use crate::output::amounts::{format_money, format_money_grouped};

const DIGEST_LEN: usize = 64;
/// Hash characters shown in a key: short enough to type, and far more than a
/// file of any size needs to keep different rows apart.
const KEY_LEN: usize = 16;

/// Names one skipped row, such as `238702dcb6b6c3fb:2`: the start of its
/// content hash and the occurrence it would be imported as.
///
/// The occurrence makes a retry safe. Once that occurrence is in the ledger,
/// confirming the same key again skips the row.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ImportKey {
    digest: Box<str>,
    occurrence: NonZeroUsize,
}

impl ImportKey {
    fn names(&self, row: &ContentReference<'_>) -> bool {
        row.digest.starts_with(&*self.digest)
    }
}

impl fmt::Display for ImportKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.digest, self.occurrence)
    }
}

impl From<ImportKey> for String {
    fn from(key: ImportKey) -> Self {
        key.to_string()
    }
}

impl TryFrom<String> for ImportKey {
    type Error = CliError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl FromStr for ImportKey {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .trim()
            .split_once(':')
            .filter(|(digest, _)| digest.len() == KEY_LEN && is_lower_hex(digest))
            .and_then(|(digest, occurrence)| {
                Some(Self {
                    digest: digest.into(),
                    occurrence: occurrence.parse().ok()?,
                })
            })
            .ok_or_else(|| {
                CliError::Validation(format!(
                    "'{value}' is not an import_key; copy it from the skipped_rows of an earlier import or dry run"
                ))
            })
    }
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A reference derived from row content, such as `csv:sha256:<hash>:1`.
struct ContentReference<'a> {
    /// Everything before the occurrence.
    content: &'a str,
    digest: &'a str,
    occurrence: NonZeroUsize,
}

impl<'a> ContentReference<'a> {
    /// `None` for a reference that the source supplied.
    fn parse(reference: &'a str) -> Option<Self> {
        let (content, occurrence) = reference.rsplit_once(':')?;
        let (_, digest) = content.split_once(":sha256:")?;
        (digest.len() == DIGEST_LEN && is_lower_hex(digest)).then_some(())?;
        Some(Self {
            content,
            digest,
            occurrence: occurrence.parse().ok()?,
        })
    }

    fn at(&self, occurrence: NonZeroUsize) -> String {
        format!("{}:{occurrence}", self.content)
    }

    fn key(&self, occurrence: NonZeroUsize) -> ImportKey {
        ImportKey {
            digest: self.digest[..KEY_LEN].into(),
            occurrence,
        }
    }
}

/// Whether a reference was derived from the row itself: its date, description,
/// amount, currency, metadata, and the bank and suspense accounts.
pub(crate) fn is_content_reference(reference: &str) -> bool {
    ContentReference::parse(reference).is_some()
}

/// A skipped row to check: what the file says and the transaction it matched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedRow {
    /// Date in the file.
    pub date: NaiveDate,
    /// Description in the file.
    pub description: String,
    /// Amount in minor units: the bank movement, or a journal's total debits.
    pub amount: PositiveMinorUnits,
    /// Amount in major units.
    pub amount_display: String,
    /// Currency of the amount.
    pub currency: Currency,
    /// Side of the bank or card account. Absent for a journal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<DebitOrCredit>,
    /// Transaction that already has the row's reference.
    pub transaction_id: TransactionId,
    /// Confirms that an identical row is a separate transaction. Absent when
    /// the source supplied the reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_key: Option<ImportKey>,
    /// The matched transaction, when its details differ from the row's although
    /// the source gave both the same reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conflict: Option<ReferenceConflict>,
}

/// A transaction that holds the reference of a different source row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceConflict {
    /// Reference supplied by the source for both.
    pub reference: String,
    /// Date of the posted transaction.
    pub date: NaiveDate,
    /// Description of the posted transaction.
    pub description: String,
    /// Amount of the posted transaction in minor units.
    pub amount: PositiveMinorUnits,
    /// Amount of the posted transaction in major units.
    pub amount_display: String,
}

impl SkippedRow {
    fn signed_amount(&self) -> String {
        let amount = Money::from_minor(i128::from(self.amount), self.currency);
        let sign = match self.direction {
            Some(DebitOrCredit::Debit) => "+",
            Some(DebitOrCredit::Credit) => "-",
            None => "",
        };
        format!("{sign}{}", format_money_grouped(amount))
    }
}

/// The facts of a source row that decide whether it is the matched transaction.
pub(crate) struct RowFacts<'a> {
    pub(crate) date: NaiveDate,
    pub(crate) description: &'a str,
    pub(crate) currency: Currency,
    pub(crate) amount: PositiveMinorUnits,
    /// The bank account and its side. `None` for a journal, whose lines are
    /// already compared when its reference is reused.
    pub(crate) bank: Option<(&'a str, DebitOrCredit)>,
}

/// Collects the skipped rows of one import and applies the owner's answers.
pub(crate) struct SkippedRows<'a> {
    reader: ReadConn<'a>,
    company: &'a Company<'a>,
    /// Confirmed keys that no row has used yet.
    unused: BTreeSet<ImportKey>,
    /// References posted, or found already posted, for confirmed keys.
    confirmed: Vec<String>,
    rows: Vec<(TransactionReference, SkippedRow)>,
}

impl<'a> SkippedRows<'a> {
    pub(crate) fn new(
        reader: ReadConn<'a>,
        company: &'a Company<'a>,
        confirmed: &[ImportKey],
    ) -> Self {
        Self {
            reader,
            company,
            unused: confirmed.iter().cloned().collect(),
            confirmed: Vec::new(),
            rows: Vec::new(),
        }
    }

    /// Settle a row's reference and find the transaction that already has it.
    ///
    /// A row that would be skipped takes the next occurrence its owner
    /// confirmed, so it is posted once however often the import is repeated.
    pub(crate) fn resolve(
        &mut self,
        reference: TransactionReference,
    ) -> Result<(TransactionReference, Option<TransactionId>), CliError> {
        let existing = self.find(reference.as_str())?;
        if existing.is_none() {
            return Ok((reference, None));
        }
        let Some(confirmed) = self.confirm(&reference)? else {
            return Ok((reference, existing));
        };
        let existing = self.find(confirmed.as_str())?;
        self.confirmed.push(confirmed.as_str().to_owned());
        Ok((confirmed, existing))
    }

    fn find(&self, reference: &str) -> Result<Option<TransactionId>, CliError> {
        find_reference(self.reader, self.company.slug(), reference)
    }

    fn confirm(
        &mut self,
        skipped: &TransactionReference,
    ) -> Result<Option<TransactionReference>, CliError> {
        let Some(row) = ContentReference::parse(skipped.as_str()) else {
            return Ok(None);
        };
        let Some(key) = self.unused.iter().find(|key| key.names(&row)).cloned() else {
            return Ok(None);
        };
        self.unused.remove(&key);
        Ok(Some(row.at(key.occurrence).parse()?))
    }

    /// Record a skipped row, unless the source's own reference proves that it is
    /// the transaction in the ledger.
    pub(crate) fn note(
        &mut self,
        reference: &TransactionReference,
        transaction_id: TransactionId,
        row: &RowFacts<'_>,
    ) -> Result<(), CliError> {
        let conflict = if is_content_reference(reference.as_str()) {
            None
        } else {
            let Some(conflict) = self.conflict(reference, transaction_id, row)? else {
                return Ok(());
            };
            Some(conflict)
        };
        self.rows.push((
            reference.clone(),
            SkippedRow {
                date: row.date,
                description: row.description.to_owned(),
                amount: row.amount,
                amount_display: display(row.amount, row.currency),
                currency: row.currency,
                direction: row.bank.map(|(_, direction)| direction),
                transaction_id,
                import_key: None,
                conflict,
            },
        ));
        Ok(())
    }

    fn conflict(
        &self,
        reference: &TransactionReference,
        id: TransactionId,
        row: &RowFacts<'_>,
    ) -> Result<Option<ReferenceConflict>, CliError> {
        let Some((account, direction)) = row.bank else {
            return Ok(None);
        };
        let (posted, entries) = get_transaction(self.company, id)?;
        let bank = entries.iter().find(|entry| entry.account_code == account);
        if posted.date == row.date
            && posted.currency == row.currency
            && posted.description.trim() == row.description.trim()
            && bank.is_some_and(|entry| entry.direction == direction && entry.amount == row.amount)
        {
            return Ok(None);
        }
        Ok(bank
            .or(entries.first())
            .map(|entry| entry.amount)
            .map(|amount| ReferenceConflict {
                reference: reference.as_str().to_owned(),
                date: posted.date,
                description: posted.description,
                amount,
                amount_display: display(amount, posted.currency),
            }))
    }

    /// Check that every confirmation was used, and give each remaining row the
    /// key that would import it. `in_batch` knows references this import adds
    /// that are not in the ledger yet.
    ///
    /// An import that confirms rows does not repeat the identical ones: the
    /// owner has just answered for them.
    pub(crate) fn finish(
        self,
        in_batch: impl Fn(&str) -> bool,
    ) -> Result<Vec<SkippedRow>, CliError> {
        let Self {
            reader,
            company,
            unused,
            confirmed,
            rows,
        } = self;
        if let Some(key) = unused.first() {
            return Err(CliError::Validation(format!(
                "'{key}' names no row that this import skips, so nothing was imported. Run the import without it and use an import_key that it reports"
            )));
        }
        let taken = |reference: &str| -> Result<bool, CliError> {
            Ok(in_batch(reference) || find_reference(reader, company.slug(), reference)?.is_some())
        };
        for reference in &confirmed {
            // A gap would make a later file with every occurrence post one twice.
            if let Some(row) = ContentReference::parse(reference)
                && let Some(earlier) = NonZeroUsize::new(row.occurrence.get() - 1)
                && !taken(&row.at(earlier))?
            {
                return Err(CliError::Validation(format!(
                    "'{}' can only follow '{}', so nothing was imported. Confirm the earlier one too",
                    row.key(row.occurrence),
                    row.key(earlier)
                )));
            }
        }
        let mut last: HashMap<String, NonZeroUsize> = HashMap::new();
        let mut checked = Vec::with_capacity(rows.len());
        for (reference, mut skipped) in rows {
            if let Some(row) = ContentReference::parse(reference.as_str()) {
                if !confirmed.is_empty() {
                    continue;
                }
                let mut free = last.get(row.content).copied().unwrap_or(row.occurrence);
                loop {
                    free = free.saturating_add(1);
                    if !taken(&row.at(free))? {
                        break;
                    }
                }
                last.insert(row.content.to_owned(), free);
                skipped.import_key = Some(row.key(free));
            }
            checked.push(skipped);
        }
        Ok(checked)
    }
}

fn display(amount: PositiveMinorUnits, currency: Currency) -> String {
    format_money(Money::from_minor(i128::from(amount), currency))
}

/// Plain-language lines that show the owner which skipped rows to check.
#[must_use]
pub fn notice(rows: &[SkippedRow]) -> Option<String> {
    let mut text = String::new();
    let identical = rows.iter().filter(|row| row.import_key.is_some()).count();
    if identical > 0 {
        let _ = write!(
            text,
            "Check {identical} skipped {}: identical to a transaction already in the books, with no \
             bank reference to tell a repeat from a second purchase. Overlapping files cause this \
             too. To import a row that is a separate transaction, repeat this import with its \
             --import-skipped option.",
            if identical == 1 { "row" } else { "rows" }
        );
        for row in rows {
            if let Some(key) = &row.import_key {
                let _ = write!(
                    text,
                    "\n  {}  {}  {}  matches transaction {}  --import-skipped {key}",
                    row.date,
                    row.description,
                    row.signed_amount(),
                    row.transaction_id
                );
            }
        }
    }
    let conflicts = rows.iter().filter(|row| row.conflict.is_some()).count();
    if conflicts > 0 {
        if !text.is_empty() {
            text.push('\n');
        }
        let _ = write!(
            text,
            "Check {conflicts} skipped {}: the reference in the file already belongs to a \
             transaction with other details. Post a row that is missing from the books with \
             bk txn post.",
            if conflicts == 1 { "row" } else { "rows" }
        );
        for row in rows {
            if let Some(posted) = &row.conflict {
                let _ = write!(
                    text,
                    "\n  {}  {}  {}  has reference {} of transaction {} ({} {} {})",
                    row.date,
                    row.description,
                    row.signed_amount(),
                    posted.reference,
                    row.transaction_id,
                    posted.date,
                    posted.description,
                    posted.amount_display
                );
            }
        }
    }
    (!text.is_empty()).then_some(text)
}
