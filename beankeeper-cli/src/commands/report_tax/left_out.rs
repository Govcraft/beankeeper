//! Which payments the 1099 vendor summary leaves out, and why.
//!
//! A payment counts unless the books show that it is not a vendor's. Each one
//! left out keeps its payee, reason, amount and transaction IDs.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use beankeeper::types::{AccountType, Currency, Money};
use chrono::{Days, NaiveDate};
use rusqlite::params;
use serde::Serialize;
use serde_json::Value;

use super::{
    Period, TaxEntry, add, overflow,
    vendors::{Tally, normalize_payee},
};
use crate::{
    db::{companies::Company, connection::ReadConn, ids::TransactionId},
    error::CliError,
    output::amounts::MoneyField,
};

/// Longest gap between a bank withdrawal and the card posting it pays.
const MAX_TRANSFER_DAYS: u8 = 7;

/// Why the vendor summary does not count a payment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeftOutReason {
    /// The vendor's total is under the report threshold.
    BelowThreshold,
    /// The posting names no payee, vendor ID or vendor counterparty.
    NoPayee,
    /// The payment method or a contractor review says a card or processor paid.
    CardOrProcessor,
    /// A contractor review found the payment outside the 1099 boxes.
    OutsideBoxOne,
    /// The posting is one side of a linked transfer.
    LinkedTransfer,
    /// The money moved between the company's own cash accounts.
    OwnTransfer,
    /// The money paid down a card or loan that receives statements.
    CardOrLoanPayment,
    /// An advance already counted was applied to the vendor's bill.
    AdvanceApplied,
    /// Money came in, such as a customer receipt or a refund.
    MoneyReceived,
    /// A card or another liability was charged, so no cash was paid yet.
    ChargedToLiability,
    /// No account shows money leaving the company.
    NoPayment,
}

impl LeftOutReason {
    /// Whether money left an account, rather than arrived or was only owed.
    pub(super) const fn moves_money(self) -> bool {
        !matches!(
            self,
            Self::MoneyReceived | Self::ChargedToLiability | Self::NoPayment
        )
    }
}

impl fmt::Display for LeftOutReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::BelowThreshold => "vendor total under the threshold",
            Self::NoPayee => "no payee recorded",
            Self::CardOrProcessor => "paid by card or processor",
            Self::OutsideBoxOne => "reviewed as outside the 1099 boxes",
            Self::LinkedTransfer => "linked transfer",
            Self::OwnTransfer => "transfer between own cash accounts",
            Self::CardOrLoanPayment => "payment to own card or loan",
            Self::AdvanceApplied => "advance already counted",
            Self::MoneyReceived => "money received",
            Self::ChargedToLiability => "charged to a card or other liability",
            Self::NoPayment => "no money paid",
        })
    }
}

/// Which left-out payments a caller wants listed. The totals cover them all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeftOutDetail {
    /// Every payment.
    Every,
    /// Only the payments where money left an account.
    MoneyPaid,
}

impl From<bool> for LeftOutDetail {
    fn from(detail: bool) -> Self {
        if detail { Self::Every } else { Self::MoneyPaid }
    }
}

/// Everything the summary leaves out for one reason.
#[derive(Serialize)]
pub struct LeftOutTotal {
    /// Why the payments are not counted.
    pub reason: LeftOutReason,
    /// Number of payments left out.
    pub payment_count: i64,
    #[serde(flatten)]
    total: MoneyField,
}

impl LeftOutTotal {
    /// Add up rows by reason, in the order of [`LeftOutReason`].
    pub(super) fn sum(rows: &[LeftOutRow], currency: Currency) -> Result<Vec<Self>, CliError> {
        let mut reasons = BTreeMap::<LeftOutReason, (i64, i64)>::new();
        for row in rows {
            let (count, total) = reasons.entry(row.reason).or_default();
            add(count, row.payment_count)?;
            let amount =
                i64::try_from(row.total().amount().minor_units()).map_err(|_| overflow())?;
            add(total, amount)?;
        }
        Ok(reasons
            .into_iter()
            .map(|(reason, (payment_count, total))| Self {
                reason,
                payment_count,
                total: MoneyField::from_minor("total", total, currency),
            })
            .collect())
    }

    /// Total left out in the report currency.
    #[must_use]
    pub const fn total(&self) -> Money {
        self.total.money()
    }
}

/// Payments to one payee that the summary leaves out for one reason.
#[derive(Serialize)]
pub struct LeftOutRow {
    /// Display name, or none when the posting names no payee.
    pub payee: Option<String>,
    /// Why the payments are not counted.
    pub reason: LeftOutReason,
    /// Number of payments left out.
    pub payment_count: i64,
    #[serde(flatten)]
    total: MoneyField,
    /// Payee text on the postings, which can differ from the display name.
    pub recorded_payees: BTreeSet<String>,
    /// IDs of the transactions, oldest ID first.
    pub transaction_ids: Vec<TransactionId>,
}

impl LeftOutRow {
    pub(super) fn new(
        payee: Option<String>,
        reason: LeftOutReason,
        tally: Tally,
        currency: Currency,
    ) -> Self {
        Self {
            payee,
            reason,
            payment_count: tally.payment_count,
            total: MoneyField::from_minor("total", tally.total, currency),
            recorded_payees: tally.recorded_payees,
            transaction_ids: tally.transaction_ids,
        }
    }

    /// Total left out in the report currency.
    #[must_use]
    pub const fn total(&self) -> Money {
        self.total.money()
    }
}

/// The lines of one posted transaction.
pub(super) struct Posting<'a> {
    pub(super) id: TransactionId,
    pub(super) date: NaiveDate,
    pub(super) metadata: Option<Value>,
    /// The linked party, when the company can buy from it.
    pub(super) vendor: Option<(&'a str, Option<&'a str>)>,
    lines: Vec<&'a TaxEntry>,
}

impl<'a> Posting<'a> {
    /// Group entries by transaction, in ID order.
    pub(super) fn group(entries: &'a [TaxEntry]) -> Vec<Self> {
        let mut postings = BTreeMap::<TransactionId, Self>::new();
        for entry in entries {
            postings
                .entry(entry.transaction_id)
                .or_insert_with(|| Self {
                    id: entry.transaction_id,
                    date: entry.date,
                    metadata: entry
                        .metadata
                        .as_deref()
                        .and_then(|raw| serde_json::from_str(raw).ok()),
                    vendor: entry
                        .vendor_party_id
                        .as_deref()
                        .map(|id| (id, entry.vendor_party_name.as_deref())),
                    lines: Vec::new(),
                })
                .lines
                .push(entry);
        }
        postings.into_values().collect()
    }

    /// Total of the debit lines, counting a split once.
    pub(super) fn amount(&self) -> Result<i64, CliError> {
        let mut total = 0;
        for entry in self.lines.iter().filter(|entry| entry.direction.is_debit()) {
            add(&mut total, entry.amount)?;
        }
        Ok(total)
    }

    pub(super) fn text(&self, key: &str) -> Option<String> {
        self.metadata
            .as_ref()?
            .get(key)?
            .as_str()
            .map(normalize_payee)
            .filter(|value| !value.is_empty())
    }

    fn payee_key(&self) -> Option<String> {
        self.text("payee").map(|payee| payee.to_lowercase())
    }

    fn names_vendor(&self) -> bool {
        self.vendor.is_some() || self.text("vendor_id").is_some()
    }

    fn has(&self, debit: bool, account_type: AccountType) -> bool {
        self.lines
            .iter()
            .any(|entry| entry.direction.is_debit() == debit && entry.account_type == account_type)
    }

    /// The debit and credit lines of a posting that has just the two.
    fn pair(&self) -> Option<(&'a TaxEntry, &'a TaxEntry)> {
        match self.lines[..] {
            [first, second] if first.direction != second.direction => {
                Some(if first.direction.is_debit() {
                    (first, second)
                } else {
                    (second, first)
                })
            }
            _ => None,
        }
    }

    fn processor_settled(&self) -> bool {
        let method = self.metadata.as_ref().and_then(|metadata| {
            metadata
                .get("payment_method")
                .or_else(|| metadata.get("method"))
                .and_then(Value::as_str)
        });
        matches!(
            method,
            Some("payment_card" | "third_party_network" | "card" | "tpso")
        )
    }

    /// Why applying this advance to a bill does not count, or none when the
    /// advance itself was left out, so that only the bill's payment can count.
    fn applied_reason(&self, recorded: Option<LeftOutReason>) -> Option<LeftOutReason> {
        match recorded {
            Some(LeftOutReason::CardOrProcessor) => recorded,
            Some(_) => None,
            None if self.processor_settled() => Some(LeftOutReason::CardOrProcessor),
            None => Some(LeftOutReason::AdvanceApplied),
        }
    }

    /// Whether the accounts show that no vendor was paid.
    fn direction(&self) -> Result<Option<LeftOutReason>, CliError> {
        // Classified cash settles the direction. Without it, a customer paying
        // an invoice and a vendor being paid for equipment look the same.
        if self.lines.iter().any(|entry| entry.is_cash) {
            let (mut paid, mut received) = (0, 0);
            for entry in self.lines.iter().filter(|entry| entry.is_cash) {
                let side = if entry.direction.is_debit() {
                    &mut received
                } else {
                    &mut paid
                };
                add(side, entry.amount)?;
            }
            return Ok(match paid.cmp(&received) {
                std::cmp::Ordering::Greater => None,
                std::cmp::Ordering::Equal => Some(LeftOutReason::OwnTransfer),
                std::cmp::Ordering::Less => Some(LeftOutReason::MoneyReceived),
            });
        }
        // An owner can pay a vendor from outside the books.
        let owner_paid =
            self.has(false, AccountType::Equity) && self.has(true, AccountType::Expense);
        Ok(if self.has(false, AccountType::Asset) || owner_paid {
            None
        } else if self.has(false, AccountType::Liability) {
            Some(LeftOutReason::ChargedToLiability)
        } else if self.has(true, AccountType::Asset) {
            Some(LeftOutReason::MoneyReceived)
        } else {
            Some(LeftOutReason::NoPayment)
        })
    }
}

/// Facts outside a posting's own lines that show it paid no vendor.
pub(super) struct Evidence {
    /// Linked transfers, contractor reviews and paired transfers.
    postings: BTreeMap<TransactionId, LeftOutReason>,
    /// Card and loan accounts, shown by the statements they receive.
    statement_liabilities: BTreeSet<String>,
    /// Payees the books charge for something.
    billed: BTreeSet<String>,
}

impl Evidence {
    pub(super) fn load(
        reader: ReadConn<'_>,
        company: &Company<'_>,
        postings: &[Posting<'_>],
    ) -> Result<Self, CliError> {
        let mut evidence = Self {
            postings: BTreeMap::new(),
            statement_liabilities: statement_liabilities(reader, company)?,
            billed: billed_payees(reader, company)?,
        };
        let recorded = recorded(reader, company)?;
        evidence.pair_transfers(postings, &recorded);
        // What the user recorded wins over what the lines suggest.
        evidence.postings.extend(recorded);
        Ok(evidence)
    }

    /// The reason to leave a payment out, or none when it counts.
    pub(super) fn reason(&self, posting: &Posting<'_>) -> Result<Option<LeftOutReason>, CliError> {
        if let Some(reason) = self.postings.get(&posting.id) {
            return Ok(Some(*reason));
        }
        if posting.processor_settled() {
            return Ok(Some(LeftOutReason::CardOrProcessor));
        }
        if self.pays_statement_liability(posting) {
            return Ok(Some(LeftOutReason::CardOrLoanPayment));
        }
        posting.direction()
    }

    fn pays_statement_liability(&self, posting: &Posting<'_>) -> bool {
        posting
            .lines
            .iter()
            .filter(|entry| entry.direction.is_debit())
            .all(|entry| self.statement_liabilities.contains(&entry.account_code))
            && !self.may_be_vendor(posting)
    }

    fn may_be_vendor(&self, posting: &Posting<'_>) -> bool {
        posting.names_vendor()
            || posting
                .payee_key()
                .is_some_and(|payee| self.billed.contains(&payee))
    }

    /// Pair each payment that leaves a clearing account for a liability with
    /// the bank withdrawal of the same amount that funded it.
    ///
    /// Only a card or loan that receives statements proves an own transfer. For
    /// any other liability the withdrawal counts, as it may be a vendor's
    /// advance, and applying it to the bill does not count again.
    fn pair_transfers(
        &mut self,
        postings: &[Posting<'_>],
        recorded: &BTreeMap<TransactionId, LeftOutReason>,
    ) {
        let clears = |entry: &TaxEntry| entry.account_type == AccountType::Asset && !entry.is_cash;
        let mut withdrawals = postings
            .iter()
            .filter_map(|posting| Some((posting, posting.pair()?.0, posting.pair()?.1)))
            .filter(|(_, into, bank)| clears(into) && bank.is_cash)
            .map(|(posting, into, _)| (posting, into))
            .collect::<Vec<_>>();
        withdrawals.sort_by_key(|(posting, _)| (posting.date, posting.id));
        let mut payments = postings
            .iter()
            .filter_map(|posting| Some((posting, posting.pair()?.0, posting.pair()?.1)))
            .filter(|(_, paid, from)| paid.account_type == AccountType::Liability && clears(from))
            .collect::<Vec<_>>();
        payments.sort_by_key(|(posting, ..)| (posting.date, posting.id));
        for (payment, _, from) in payments {
            let funds = |(withdrawal, into): &(&Posting<'_>, &TaxEntry)| {
                into.account_code == from.account_code
                    && into.amount == from.amount
                    && (withdrawal.date - payment.date).num_days().unsigned_abs()
                        <= u64::from(MAX_TRANSFER_DAYS)
            };
            let candidates = withdrawals
                .iter()
                .enumerate()
                .filter(|(_, leg)| funds(leg))
                .map(|(index, (withdrawal, _))| (index, *withdrawal))
                .collect::<Vec<_>>();
            let Some(&(first, withdrawal)) = candidates.first() else {
                continue;
            };
            if self.pays_statement_liability(payment) {
                // Two payees with the same amount leave the source in doubt.
                let one_payee = candidates
                    .iter()
                    .all(|(_, other)| other.payee_key() == withdrawal.payee_key());
                if one_payee && !self.may_be_vendor(withdrawal) {
                    self.postings
                        .insert(withdrawal.id, LeftOutReason::CardOrLoanPayment);
                    withdrawals.remove(first);
                }
            } else if !payment.names_vendor()
                && let Some((index, reason)) = candidates.iter().find_map(|(index, advance)| {
                    let payee = advance.payee_key()?;
                    payment
                        .payee_key()
                        .is_none_or(|paid| paid == payee)
                        .then(|| advance.applied_reason(recorded.get(&advance.id).copied()))
                        .flatten()
                        .map(|reason| (*index, reason))
                })
            {
                self.postings.insert(payment.id, reason);
                withdrawals.remove(index);
            }
        }
    }
}

/// The period, widened so that a transfer across its edge still pairs.
pub(super) fn transfer_period(period: Period) -> Result<Period, CliError> {
    let days = Days::new(u64::from(MAX_TRANSFER_DAYS));
    Period::new(
        period
            .from()
            .checked_sub_days(days)
            .unwrap_or(period.from()),
        period.to().checked_add_days(days).unwrap_or(period.to()),
    )
}

/// Transfers the user linked and payments a contractor review ruled out.
fn recorded(
    reader: ReadConn<'_>,
    company: &Company<'_>,
) -> Result<BTreeMap<TransactionId, LeftOutReason>, CliError> {
    let mut postings = BTreeMap::new();
    let mut links = reader.prepare(
        "SELECT source_id, target_id FROM active_transaction_links
         WHERE company_slug = ?1 AND link_kind = 'transfer'",
    )?;
    let rows = links.query_map([company.slug()], |row| Ok([row.get(0)?, row.get(1)?]))?;
    for row in rows {
        postings.extend(row?.map(|id| (id, LeftOutReason::LinkedTransfer)));
    }
    let mut reviews = reader.prepare(
        "SELECT posting_id, json_extract(payload, '$.service_use') = 'outside_box_one'
         FROM contractor_reviews
         WHERE company_slug = ?1
           AND (json_extract(payload, '$.service_use') = 'outside_box_one'
             OR json_extract(payload, '$.method') IN ('payment_card', 'third_party_network'))",
    )?;
    let rows = reviews.query_map([company.slug()], |row| {
        let reason = if row.get(1)? {
            LeftOutReason::OutsideBoxOne
        } else {
            LeftOutReason::CardOrProcessor
        };
        Ok((row.get(0)?, reason))
    })?;
    for row in rows {
        let (id, reason) = row?;
        postings.insert(id, reason);
    }
    Ok(postings)
}

/// Liabilities with a bank feed, a reconciled statement or lines cleared
/// against one. An account that holds typed bills is payables, not a card.
fn statement_liabilities(
    reader: ReadConn<'_>,
    company: &Company<'_>,
) -> Result<BTreeSet<String>, CliError> {
    let mut query = reader.prepare(
        "SELECT a.code FROM accounts a
         WHERE a.company_slug = ?1 AND a.type = 'liability'
           AND NOT EXISTS (SELECT 1 FROM book_documents d
                           WHERE d.company_slug = a.company_slug AND d.control_account = a.code)
           AND (EXISTS (SELECT 1 FROM bank_feed_connections f
                        WHERE f.company_slug = a.company_slug AND f.account_code = a.code)
             OR EXISTS (SELECT 1 FROM statement_reconciliations s
                        WHERE s.company_slug = a.company_slug AND s.account = a.code
                          AND s.undo_receipt IS NULL)
             OR EXISTS (SELECT 1 FROM entry_clearings c JOIN entries e ON e.id = c.entry_id
                        WHERE c.company_slug = a.company_slug AND e.company_slug = a.company_slug
                          AND e.account_code = a.code AND c.statement_ref IS NOT NULL))",
    )?;
    let rows = query.query_map(params![company.slug()], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Payees on a posting that charged an expense or a liability, at any date.
fn billed_payees(
    reader: ReadConn<'_>,
    company: &Company<'_>,
) -> Result<BTreeSet<String>, CliError> {
    let mut query = reader.prepare(
        "SELECT DISTINCT json_extract(t.metadata, '$.payee')
         FROM posted_transactions t
         JOIN entries e ON e.company_slug = t.company_slug AND e.transaction_id = t.id
         JOIN accounts a ON a.company_slug = e.company_slug AND a.code = e.account_code
         WHERE t.company_slug = ?1
           AND CASE WHEN json_valid(t.metadata) THEN json_type(t.metadata, '$.payee') END = 'text'
           AND ((a.type = 'expense' AND e.direction = 'debit')
             OR (a.type = 'liability' AND e.direction = 'credit'))",
    )?;
    let rows = query.query_map([company.slug()], |row| {
        Ok(normalize_payee(&row.get::<_, String>(0)?).to_lowercase())
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
