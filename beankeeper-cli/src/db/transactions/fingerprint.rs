//! Exact posting identity from the immutable journal fields.

use std::fmt::Write;

use super::{
    Company, Currency, DebitOrCredit, EntryRow, Money, NaiveDate, PositiveMinorUnits,
    PostTransactionParams, ReadConn, TransactionId, TransactionRow, get_transaction,
};
use crate::db::accounts::get_account;
use crate::error::CliError;
use crate::operation::Operation;
use crate::output::amounts::format_money;

#[derive(PartialEq, Eq)]
struct Line<'a> {
    account: &'a str,
    direction: DebitOrCredit,
    amount: PositiveMinorUnits,
}

/// Keep the canonical fields directly so comparison is exact and can explain
/// a conflict. Line order carries no posting meaning, but repeated lines do.
#[derive(PartialEq, Eq)]
struct PostingFingerprint<'a> {
    date: NaiveDate,
    currency: Currency,
    description: &'a str,
    lines: Vec<Line<'a>>,
}

impl<'a> PostingFingerprint<'a> {
    fn new(
        date: NaiveDate,
        currency: Currency,
        description: &'a str,
        mut lines: Vec<Line<'a>>,
    ) -> Self {
        lines.sort_unstable_by_key(|line| (line.account, line.direction.code(), line.amount));
        Self {
            date,
            currency,
            description,
            lines,
        }
    }

    fn original_line(&self, retry: &Self) -> Option<&Line<'a>> {
        self.lines
            .iter()
            .zip(&retry.lines)
            .find_map(|(original, requested)| (original != requested).then_some(original))
            .or_else(|| self.lines.get(retry.lines.len()))
            .or_else(|| {
                self.lines
                    .iter()
                    .find(|line| line.direction == DebitOrCredit::Debit)
            })
            .or_else(|| self.lines.first())
    }
}

impl<'a> From<&'a PostTransactionParams<'a>> for PostingFingerprint<'a> {
    fn from(request: &'a PostTransactionParams<'a>) -> Self {
        Self::new(
            request.date,
            request.currency,
            request.description,
            request
                .entries
                .iter()
                .map(|entry| Line {
                    account: &entry.account_code,
                    direction: entry.direction,
                    amount: entry.amount,
                })
                .collect(),
        )
    }
}

impl<'a> From<(&'a TransactionRow, &'a [EntryRow])> for PostingFingerprint<'a> {
    fn from((transaction, entries): (&'a TransactionRow, &'a [EntryRow])) -> Self {
        Self::new(
            transaction.date,
            transaction.currency,
            &transaction.description,
            entries
                .iter()
                .map(|entry| Line {
                    account: &entry.account_code,
                    direction: entry.direction,
                    amount: entry.amount,
                })
                .collect(),
        )
    }
}

pub(super) fn check_retry(
    reader: ReadConn<'_>,
    request: &PostTransactionParams<'_>,
    reference: &str,
    id: TransactionId,
) -> Result<(), CliError> {
    let company = Company::bind_retained(reader, request.company_slug.clone())?;
    let (transaction, entries) = get_transaction(&company, id)?;
    let stored = PostingFingerprint::from((&transaction, entries.as_slice()));
    let retry = PostingFingerprint::from(request);
    if stored == retry {
        return Ok(());
    }

    let mut message = format!("Reference '{reference}' belongs to a different transaction");
    if crate::identity::may_perform(reader, request.actor, Operation::TxnShow)? {
        let _ = write!(message, " (#{id}, dated {}", stored.date);
        if let Some(line) = stored.original_line(&retry) {
            let account = get_account(&company, line.account)?;
            let amount = format_money(Money::new(line.amount.into(), stored.currency));
            let _ = write!(
                message,
                ", {amount} {} {} to {} ({})",
                stored.currency,
                line.direction.code(),
                account.name,
                line.account,
            );
        }
        message.push(')');
    }
    message.push_str(". Use a new reference or reverse the original transaction.");
    Err(CliError::ReferenceConflict(message))
}
