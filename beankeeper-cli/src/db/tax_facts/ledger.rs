//! Posted US dollar activity, read for tax purposes.

use beankeeper::types::{AccountCode, AccountType};
use chrono::NaiveDate;
use rusqlite::{Params, params};

use super::cents::{Cents, cents};
use crate::{
    db::{companies::Company, ids::TransactionId},
    error::CliError,
};

/// Net activity or a balance, with credits positive and debits negative.
#[derive(Debug, Clone)]
pub(in crate::db) struct AccountNet {
    pub(in crate::db) code: AccountCode,
    pub(in crate::db) name: String,
    pub(in crate::db) kind: AccountType,
    pub(in crate::db) net: Cents,
}

/// Every account that moved between two dates, without the excluded
/// transactions.
pub(in crate::db) fn activity(
    company: &Company<'_>,
    (start, end): (NaiveDate, NaiveDate),
    excluded: &[TransactionId],
) -> Result<Vec<AccountNet>, CliError> {
    nets(
        company,
        "substr(t.date,1,10) BETWEEN ?2 AND ?3
         AND t.id NOT IN (SELECT value FROM json_each(?4))",
        params![company.slug(), start, end, encode(&excluded)?],
    )
}

/// Balances of one type of account at the end of a day, including every
/// transaction posted up to then.
pub(in crate::db) fn balances(
    company: &Company<'_>,
    end: NaiveDate,
    kind: AccountType,
) -> Result<Vec<AccountNet>, CliError> {
    nets(
        company,
        "substr(t.date,1,10)<=?2 AND a.type=?3",
        params![company.slug(), end, kind.code()],
    )
}

/// Accounts other than assets that moved in another currency.
pub(in crate::db) fn foreign(
    company: &Company<'_>,
    (start, end): (NaiveDate, NaiveDate),
) -> Result<Vec<AccountCode>, CliError> {
    let mut query = company.read().prepare(
        "SELECT DISTINCT e.account_code FROM posted_transactions t
         JOIN entries e ON e.company_slug=t.company_slug AND e.transaction_id=t.id
         JOIN accounts a ON a.company_slug=e.company_slug AND a.code=e.account_code
         WHERE t.company_slug=?1 AND t.currency<>'USD' AND a.type<>'asset'
           AND substr(t.date,1,10) BETWEEN ?2 AND ?3
         ORDER BY e.account_code",
    )?;
    let rows = query.query_map(params![company.slug(), start, end], |row| row.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Encode a list for use with `json_each`.
pub(in crate::db) fn encode(value: &impl serde::Serialize) -> Result<String, CliError> {
    serde_json::to_string(value)
        .map_err(|_| CliError::Database("cannot encode a tax ledger query".into()))
}

fn nets(
    company: &Company<'_>,
    condition: &str,
    values: impl Params,
) -> Result<Vec<AccountNet>, CliError> {
    let mut query = company.read().prepare(&format!(
        "SELECT a.code,a.name,a.type,
                SUM(CASE WHEN e.direction='credit' THEN e.amount ELSE -e.amount END)
         FROM posted_transactions t
         JOIN entries e ON e.company_slug=t.company_slug AND e.transaction_id=t.id
         JOIN accounts a ON a.company_slug=e.company_slug AND a.code=e.account_code
         WHERE t.company_slug=?1 AND t.currency='USD' AND {condition}
         GROUP BY a.code ORDER BY a.code"
    ))?;
    let rows = query.query_map(values, |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get::<_, i64>(3)?))
    })?;
    rows.map(|row| {
        let (code, name, kind, net) = row?;
        Ok(AccountNet {
            code,
            name,
            kind,
            net: cents(net)?,
        })
    })
    .collect()
}
