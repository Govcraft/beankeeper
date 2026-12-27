//! Postings that only move the company's own money, or that a review ruled out.

use std::collections::BTreeSet;

use beankeeper::types::{AccountCode, Currency};
use chrono::NaiveDate;
use rusqlite::params;

use super::Period;
use crate::{
    db::{calendar_date, companies::Company, connection::ReadConn, ids::TransactionId},
    error::CliError,
};

/// Longest gap between a bank withdrawal and the card posting it pays.
const MAX_TRANSFER_DAYS: u8 = 7;

/// Find postings in the period that are not payments to a vendor.
///
/// # Errors
/// Returns database errors, or invalid stored identifiers and dates.
pub(super) fn postings(
    reader: ReadConn<'_>,
    company: &Company<'_>,
    period: Period,
    currency: Currency,
) -> Result<BTreeSet<TransactionId>, CliError> {
    let mut postings = recorded(reader, company, period, currency)?;
    postings.extend(cleared_transfers(reader, company, period, currency)?);
    Ok(postings)
}

/// Postings the ledger already identifies: linked transfers, payments into an
/// account that receives statements, and reviews outside the 1099 boxes.
fn recorded(
    reader: ReadConn<'_>,
    company: &Company<'_>,
    period: Period,
    currency: Currency,
) -> Result<BTreeSet<TransactionId>, CliError> {
    let mut query = reader.prepare(
        "SELECT t.id FROM posted_transactions t
         WHERE t.company_slug = ?1 AND t.currency = ?2 AND t.date BETWEEN ?3 AND ?4
           AND (EXISTS (SELECT 1 FROM active_transaction_links link
                        WHERE link.company_slug = t.company_slug AND link.link_kind = 'transfer'
                          AND t.id IN (link.source_id, link.target_id))
             OR EXISTS (SELECT 1 FROM contractor_reviews r
                        WHERE r.company_slug = t.company_slug AND r.posting_id = t.id
                          AND (json_extract(r.payload, '$.service_use') = 'outside_box_one'
                            OR json_extract(r.payload, '$.method') IN ('payment_card', 'third_party_network')))
             OR NOT EXISTS (SELECT 1 FROM entries e JOIN accounts a
                              ON a.company_slug = e.company_slug AND a.code = e.account_code
                            WHERE e.company_slug = t.company_slug AND e.transaction_id = t.id
                              AND e.direction = 'debit'
                              AND NOT (a.type = 'liability' AND (
                                  EXISTS (SELECT 1 FROM bank_feed_connections f
                                          WHERE f.company_slug = a.company_slug AND f.account_code = a.code)
                                  OR EXISTS (SELECT 1 FROM statement_reconciliations s
                                             WHERE s.company_slug = a.company_slug AND s.account = a.code
                                               AND s.undo_receipt IS NULL)))))",
    )?;
    let rows = query.query_map(
        params![
            company.slug(),
            currency.code(),
            period.from().to_string(),
            period.to().to_string()
        ],
        |row| row.get(0),
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// One side of a transfer that passes through a clearing account.
struct Leg {
    posting: TransactionId,
    date: NaiveDate,
    clearing: AccountCode,
    amount: i64,
    /// True for the bank withdrawal, false for the payment into the liability.
    withdrawal: bool,
}

/// Pair each bank withdrawal into a clearing account with the liability
/// payment of the same amount that leaves it, such as a card's autopay.
///
/// A leg that names a vendor is a payment, so it never pairs.
fn cleared_transfers(
    reader: ReadConn<'_>,
    company: &Company<'_>,
    period: Period,
    currency: Currency,
) -> Result<BTreeSet<TransactionId>, CliError> {
    let mut query = reader.prepare(
        "SELECT t.id, t.date, clearing.account_code, clearing.amount, clearing.direction = 'debit'
         FROM posted_transactions t
         JOIN entries clearing ON clearing.company_slug = t.company_slug AND clearing.transaction_id = t.id
         JOIN accounts c ON c.company_slug = clearing.company_slug AND c.code = clearing.account_code
         JOIN entries other ON other.company_slug = t.company_slug AND other.transaction_id = t.id
              AND other.id <> clearing.id AND other.direction <> clearing.direction
         JOIN accounts o ON o.company_slug = other.company_slug AND o.code = other.account_code
         WHERE t.company_slug = ?1 AND t.currency = ?2
           AND t.date BETWEEN date(?3, '-' || ?5 || ' days') AND date(?4, '+' || ?5 || ' days')
           AND (SELECT COUNT(*) FROM entries e WHERE e.transaction_id = t.id) = 2
           AND c.type = 'asset' AND c.cash_class = 'non_cash'
           AND CASE clearing.direction
                 WHEN 'debit' THEN o.cash_class IN ('cash', 'cash_equivalent')
                 ELSE o.type = 'liability' END
           AND json_extract(CASE WHEN json_valid(t.metadata) THEN t.metadata END, '$.vendor_id') IS NULL
           AND NOT EXISTS (SELECT 1 FROM transaction_counterparties p
                           JOIN counterparties v ON v.company_slug = p.company_slug AND v.id = p.counterparty_id
                           WHERE p.company_slug = t.company_slug AND p.transaction_id = t.id
                             AND v.role IN ('vendor', 'both'))
         ORDER BY t.date, t.id",
    )?;
    let rows = query.query_map(
        params![
            company.slug(),
            currency.code(),
            period.from().to_string(),
            period.to().to_string(),
            MAX_TRANSFER_DAYS
        ],
        |row| {
            Ok(Leg {
                posting: row.get(0)?,
                date: calendar_date::read(row, 1)?,
                clearing: row.get(2)?,
                amount: row.get(3)?,
                withdrawal: row.get(4)?,
            })
        },
    )?;
    let (mut withdrawals, payments): (Vec<_>, Vec<_>) = rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .partition(|leg| leg.withdrawal);
    let mut paired = BTreeSet::new();
    for payment in payments {
        let matched = withdrawals.iter().position(|withdrawal| {
            withdrawal.clearing == payment.clearing
                && withdrawal.amount == payment.amount
                && (withdrawal.date - payment.date).num_days().unsigned_abs()
                    <= u64::from(MAX_TRANSFER_DAYS)
        });
        if let Some(index) = matched {
            paired.insert(withdrawals.remove(index).posting);
            paired.insert(payment.posting);
        }
    }
    Ok(paired)
}
