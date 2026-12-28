//! Postings that only move the company's own money, or that a review ruled out.

use std::collections::BTreeSet;

use beankeeper::types::{AccountCode, Currency};
use chrono::NaiveDate;
use rusqlite::params;

use super::{Period, vendors::normalize_payee};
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
    /// Account on the other line: the bank, or the liability paid down.
    other: AccountCode,
    payee: Option<String>,
    /// An expense charged this liability by the same amount.
    bill: bool,
    /// True for the bank withdrawal, false for the payment into the liability.
    withdrawal: bool,
}

/// Pair each bank withdrawal into a clearing account with the liability
/// payment of the same amount that leaves it, such as a card's autopay.
///
/// A prepaid vendor whose bill is settled from the advance has the same shape,
/// so the withdrawal still counts when the ledger shows a bill behind it: a
/// payee of the pair was billed, or an expense charged the liability by the same
/// amount. A leg that names a vendor never pairs.
fn cleared_transfers(
    reader: ReadConn<'_>,
    company: &Company<'_>,
    period: Period,
    currency: Currency,
) -> Result<BTreeSet<TransactionId>, CliError> {
    let mut query = reader.prepare(
        "SELECT t.id, t.date, clearing.account_code, clearing.amount, clearing.direction = 'debit',
                other.account_code,
                CASE WHEN json_valid(t.metadata) THEN
                  CASE json_type(t.metadata, '$.payee') WHEN 'text' THEN json_extract(t.metadata, '$.payee') END END,
                o.type = 'liability' AND EXISTS (
                    SELECT 1 FROM entries bill
                    JOIN posted_transactions b ON b.company_slug = bill.company_slug AND b.id = bill.transaction_id
                    JOIN entries cost ON cost.company_slug = bill.company_slug
                         AND cost.transaction_id = bill.transaction_id AND cost.direction = 'debit'
                    JOIN accounts x ON x.company_slug = cost.company_slug AND x.code = cost.account_code
                    WHERE bill.company_slug = other.company_slug AND bill.account_code = other.account_code
                      AND bill.direction = 'credit' AND bill.amount = other.amount
                      AND b.currency = t.currency AND x.type = 'expense')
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
                other: row.get(5)?,
                payee: row.get::<_, Option<String>>(6)?.as_deref().map(payee_key),
                bill: row.get(7)?,
            })
        },
    )?;
    let (mut withdrawals, payments): (Vec<_>, Vec<_>) = rows
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .partition(|leg| leg.withdrawal);
    let billed = billed_payees(reader, company)?;
    let mut paired = BTreeSet::new();
    for payment in payments {
        let same_money = |withdrawal: &Leg| {
            withdrawal.clearing == payment.clearing
                && withdrawal.amount == payment.amount
                && (withdrawal.date - payment.date).num_days().unsigned_abs()
                    <= u64::from(MAX_TRANSFER_DAYS)
        };
        let has_bill = |withdrawal: &Leg| {
            payment.bill
                || [&withdrawal.payee, &payment.payee]
                    .into_iter()
                    .flatten()
                    .any(|payee| {
                        billed.contains(&(payee.clone(), None))
                            || billed.contains(&(payee.clone(), Some(payment.other.clone())))
                    })
        };
        if let Some(index) = withdrawals
            .iter()
            .position(|leg| same_money(leg) && !has_bill(leg))
        {
            paired.insert(withdrawals.remove(index).posting);
            paired.insert(payment.posting);
        } else if let Some(index) = withdrawals.iter().position(|leg| {
            same_money(leg)
                && leg.payee.is_some()
                && (payment.payee.is_none() || payment.payee == leg.payee)
        }) {
            // The advance is the payment; applying it moves no more money.
            // A payment that names someone else stays, so no vendor is lost.
            withdrawals.remove(index);
            paired.insert(payment.posting);
        }
    }
    Ok(paired)
}

/// Payees that charged an expense (no account), or a liability (its account).
fn billed_payees(
    reader: ReadConn<'_>,
    company: &Company<'_>,
) -> Result<BTreeSet<(String, Option<AccountCode>)>, CliError> {
    let mut query = reader.prepare(
        "SELECT DISTINCT json_extract(t.metadata, '$.payee'), CASE a.type WHEN 'liability' THEN a.code END
         FROM posted_transactions t
         JOIN entries e ON e.company_slug = t.company_slug AND e.transaction_id = t.id
         JOIN accounts a ON a.company_slug = e.company_slug AND a.code = e.account_code
         WHERE t.company_slug = ?1 AND json_valid(t.metadata)
           AND json_type(t.metadata, '$.payee') = 'text'
           AND ((a.type = 'expense' AND e.direction = 'debit')
             OR (a.type = 'liability' AND e.direction = 'credit'))",
    )?;
    let rows = query.query_map([company.slug()], |row| {
        Ok((payee_key(&row.get::<_, String>(0)?), row.get(1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn payee_key(payee: &str) -> String {
    normalize_payee(payee).to_lowercase()
}
