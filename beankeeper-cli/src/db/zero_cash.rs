//! Append-only identity for statement rows that moved no cash.

use rusqlite::params;

use super::Actor;
use super::audit::savepoint::AuditedTx;
use super::companies::CompanySlug;
use super::connection::{Db, ReadConn};
use crate::error::CliError;
use crate::identity::{Granted, Post};

/// One imported statement row whose cash amount was zero.
#[derive(Debug, Clone)]
pub struct ZeroCashRow {
    pub reference: String,
    pub date: chrono::NaiveDate,
    pub description: String,
    pub account: String,
}

/// Whether this company already recorded the zero-cash statement reference.
///
/// # Errors
/// Returns storage errors from the ledger.
pub fn exists(
    conn: ReadConn<'_>,
    company: &CompanySlug,
    reference: &str,
) -> Result<bool, CliError> {
    Ok(conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM statement_zero_cash_rows
             WHERE company_slug = ?1 AND reference = ?2
         )",
        params![company, reference],
        |row| row.get(0),
    )?)
}

/// Record a zero-cash statement row. A repeated reference is a no-op skip.
///
/// # Errors
/// Returns storage errors, or a validation error when the account is missing.
pub(in crate::db) fn record(
    tx: &AuditedTx<'_>,
    company: &CompanySlug,
    row: &ZeroCashRow,
) -> Result<bool, CliError> {
    if exists(tx.read(), company, &row.reference)? {
        return Ok(false);
    }
    tx.connection().execute(
        "INSERT INTO statement_zero_cash_rows(company_slug, reference, date, description, account)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            company,
            row.reference,
            row.date.to_string(),
            row.description,
            row.account
        ],
    )?;
    Ok(true)
}

/// Record a zero-cash statement row through the posting grant.
///
/// # Errors
/// Returns authorization or storage errors.
pub fn record_posted(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    row: &ZeroCashRow,
) -> Result<bool, CliError> {
    Granted::<Post>::with_db(db, actor, |grant| {
        grant.mutate("sp_zero_cash_statement", |tx, _actor| {
            record(tx, company, row)
        })
    })
}
