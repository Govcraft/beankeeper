//! Post both journals of one same-currency intercompany movement together.

use beankeeper::types::{AccountCode, Currency, DebitOrCredit};
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use super::{
    ConflictStrategy, PostEntryParams, PostTransactionParams, Posting, PostingOutcome,
    PostingSource, duplicate_reference, find_reference, post_with_receipt,
};
use crate::commands::reference::{TransactionReference, check_new};
use crate::db::{
    amounts::PositiveMinorUnits,
    audit::savepoint::AuditedTx,
    companies::CompanySlug,
    connection::ReadConn,
    holds::EntryStatus,
    ids::{ReceiptId, TransactionId},
    metadata,
};
use crate::error::CliError;
use crate::identity::{Granted, Post};

#[derive(Debug, Clone)]
pub(crate) struct BookSide {
    company: CompanySlug,
    debit: AccountCode,
    credit: AccountCode,
}

impl BookSide {
    pub(crate) fn new(
        company: CompanySlug,
        debit: AccountCode,
        credit: AccountCode,
    ) -> Result<Self, CliError> {
        if debit == credit {
            return Err(CliError::Validation(format!(
                "intercompany posting needs different debit and credit accounts in '{company}'"
            )));
        }
        Ok(Self {
            company,
            debit,
            credit,
        })
    }

    fn entries(&self, amount: PositiveMinorUnits) -> [PostEntryParams; 2] {
        [
            (&self.debit, DebitOrCredit::Debit),
            (&self.credit, DebitOrCredit::Credit),
        ]
        .map(|(code, direction)| PostEntryParams {
            account_code: code.as_str().to_owned(),
            direction,
            amount,
            memo: None,
            tax_category: None,
        })
    }
}

/// Joint terms and separate account selections for a two-book posting.
pub struct IntercompanyPosting {
    books: [BookSide; 2],
    amount: PositiveMinorUnits,
    currency: Currency,
    date: NaiveDate,
    description: String,
    reference: TransactionReference,
}

impl IntercompanyPosting {
    pub(crate) fn new(
        books: [BookSide; 2],
        amount: PositiveMinorUnits,
        currency: Currency,
        date: NaiveDate,
        description: String,
        reference: TransactionReference,
    ) -> Result<Self, CliError> {
        if books[0].company == books[1].company {
            return Err(CliError::Validation(
                "intercompany posting needs two different companies".into(),
            ));
        }
        if description.trim().is_empty() {
            return Err(CliError::Validation(
                "intercompany posting description must not be empty".into(),
            ));
        }
        check_new(reference.as_str())?;
        Ok(Self {
            books,
            amount,
            currency,
            date,
            description,
            reference,
        })
    }

    pub(crate) const fn company(&self) -> &CompanySlug {
        &self.books[0].company
    }

    pub(crate) fn post(&self, grant: Granted<'_, Post>) -> Result<IntercompanyResult, CliError> {
        grant.mutate("sp_intercompany_post", |tx, actor| {
            let entries = self.books.each_ref().map(|book| book.entries(self.amount));
            let [first, second] = std::array::from_fn(|index| PostTransactionParams {
                company_slug: &self.books[index].company,
                description: &self.description,
                metadata: None,
                currency: self.currency,
                date: self.date,
                entries: &entries[index],
                correlate: None,
                reference: Some(self.reference.as_str()),
                on_conflict: ConflictStrategy::Skip,
                actor,
            });
            let reader = tx.read();
            let reference = self.reference.as_str();
            match (
                find_reference(reader, first.company_slug, reference)?,
                find_reference(reader, second.company_slug, reference)?,
            ) {
                (None, None) => commit_pair(tx, &first, &second),
                (Some(first_id), Some(second_id)) => {
                    retry_pair(reader, &first, &second, [first_id, second_id], reference)
                }
                _ => Err(reference_conflict(reference)),
            }
        })
    }
}

#[derive(Serialize)]
pub(crate) struct IntercompanyResult {
    pub(crate) skipped: bool,
    pub(crate) transactions: [IntercompanySide; 2],
}

#[derive(Serialize)]
pub(crate) struct IntercompanySide {
    pub(crate) company: CompanySlug,
    pub(crate) transaction_id: TransactionId,
    pub(crate) receipt_id: ReceiptId,
}

impl IntercompanySide {
    fn new(company: &CompanySlug, transaction_id: TransactionId, receipt_id: ReceiptId) -> Self {
        Self {
            company: company.clone(),
            transaction_id,
            receipt_id,
        }
    }
}

fn commit_pair(
    tx: &AuditedTx<'_>,
    first: &PostTransactionParams<'_>,
    second: &PostTransactionParams<'_>,
) -> Result<IntercompanyResult, CliError> {
    let first_side = post_side(tx, first)?;
    // The normal posting path adds and audits the reciprocal correlation. If
    // either side fails any account, period, or spend check the pair rolls back.
    let second = PostTransactionParams {
        correlate: Some(first_side.transaction_id.into()),
        ..*second
    };
    Ok(IntercompanyResult {
        skipped: false,
        transactions: [first_side, post_side(tx, &second)?],
    })
}

fn post_side(
    tx: &AuditedTx<'_>,
    params: &PostTransactionParams<'_>,
) -> Result<IntercompanySide, CliError> {
    match post_with_receipt(
        tx,
        &Posting::Direct(params, EntryStatus::Posted),
        PostingSource::Command,
    )? {
        PostingOutcome::Created(id, receipt) => {
            Ok(IntercompanySide::new(params.company_slug, id, receipt))
        }
        PostingOutcome::Skipped(_) => Err(CliError::Database(
            "intercompany reference appeared during a reserved write".into(),
        )),
    }
}

fn retry_pair(
    reader: ReadConn<'_>,
    first: &PostTransactionParams<'_>,
    second: &PostTransactionParams<'_>,
    [first_id, second_id]: [TransactionId; 2],
    reference: &str,
) -> Result<IntercompanyResult, CliError> {
    let first_side = replay_side(reader, first, first_id, second_id)?;
    let second_side = replay_side(reader, second, second_id, first_id)?;
    match (first_side, second_side) {
        (Some(first_side), Some(second_side)) => Ok(IntercompanyResult {
            skipped: true,
            transactions: [first_side, second_side],
        }),
        _ => Err(reference_conflict(reference)),
    }
}

fn replay_side(
    reader: ReadConn<'_>,
    params: &PostTransactionParams<'_>,
    id: TransactionId,
    partner: TransactionId,
) -> Result<Option<IntercompanySide>, CliError> {
    let correlate = metadata::sql_correlate("t.metadata");
    let audit = reader.bookkeeping_audit();
    let receipt = reader
        .query_row(
            &format!(
                "SELECT a.id FROM transactions t JOIN {audit} a
               ON a.company_slug = t.company_slug AND a.entity_id = CAST(t.id AS TEXT)
             WHERE t.id = ?1 AND {correlate} = ?2
               AND a.entity = 'transaction' AND a.action = 'create'"
            ),
            params![id, partner],
            |row| row.get(0),
        )
        .optional()?;
    let Some(receipt) = receipt else {
        return Ok(None);
    };
    if duplicate_reference(reader, params, EntryStatus::Posted)? != Some(id) {
        return Ok(None);
    }
    Ok(Some(IntercompanySide::new(
        params.company_slug,
        id,
        receipt,
    )))
}

fn reference_conflict(reference: &str) -> CliError {
    CliError::ReferenceConflict(format!(
        "reference '{reference}' already belongs to a different posting or pair; use a new reference"
    ))
}
