//! One calendar year of posted US dollar activity, read for basis purposes.

use std::collections::BTreeMap;

use beankeeper::types::{AccountCode, AccountType};
use chrono::NaiveDate;
use rusqlite::params;

use super::{
    proration::{Cents, cents},
    terms::{BasisSetup, BasisYear},
};
use crate::{
    db::{calendar_date, companies::Company, ids::TransactionId, recategorized},
    error::CliError,
};

/// Net activity or a balance, with credits positive and debits negative.
#[derive(Debug, Clone)]
pub(super) struct AccountNet {
    pub(super) code: AccountCode,
    pub(super) name: String,
    pub(super) kind: AccountType,
    pub(super) net: Cents,
}

/// One transaction's net effect on an owner's account, credits positive.
#[derive(Debug, Clone, Copy)]
pub(super) struct Movement {
    pub(super) transaction: TransactionId,
    pub(super) date: NaiveDate,
    pub(super) amount: Cents,
}

pub(super) struct LedgerYear {
    /// Accounts with activity this year, without the excluded transactions.
    pub(super) activity: Vec<AccountNet>,
    /// Movements of accounts that hold one owner's money. Corrections that
    /// cancel within the year are left out.
    pub(super) movements: BTreeMap<AccountCode, Vec<Movement>>,
    /// December 31 balances of liability accounts, including every
    /// transaction posted up to then.
    pub(super) liabilities: Vec<AccountNet>,
    /// Accounts other than assets that moved in another currency.
    pub(super) foreign: Vec<AccountCode>,
}

const NET: &str = "SUM(CASE WHEN e.direction='credit' THEN e.amount ELSE -e.amount END)";

pub(super) fn read(
    company: &Company<'_>,
    setup: &BasisSetup,
    year: BasisYear,
) -> Result<LedgerYear, CliError> {
    let (start, end) = year.range()?;
    let excluded = encode(&setup.excluded_transactions)?;
    let activity = nets(
        company,
        "AND substr(t.date,1,10)>=?2 AND t.id NOT IN (SELECT value FROM json_each(?4))",
        (start, end, &excluded),
    )?;
    let liabilities = nets(
        company,
        "AND a.type='liability' AND ?2 IS NOT NULL AND ?4 IS NOT NULL",
        (start, end, &excluded),
    )?;
    let mut query = company.read().prepare(
        "SELECT DISTINCT e.account_code FROM posted_transactions t
         JOIN entries e ON e.company_slug=t.company_slug AND e.transaction_id=t.id
         JOIN accounts a ON a.company_slug=e.company_slug AND a.code=e.account_code
         WHERE t.company_slug=?1 AND t.currency<>'USD' AND a.type<>'asset'
           AND substr(t.date,1,10) BETWEEN ?2 AND ?3
         ORDER BY e.account_code",
    )?;
    let foreign = query
        .query_map(params![company.slug(), start, end], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(LedgerYear {
        activity,
        movements: movements(company, setup, (start, end), &excluded)?,
        liabilities,
        foreign,
    })
}

fn encode(value: &impl serde::Serialize) -> Result<String, CliError> {
    serde_json::to_string(value)
        .map_err(|_| CliError::Database("cannot encode an owner basis query".into()))
}

fn nets(
    company: &Company<'_>,
    condition: &str,
    (start, end, excluded): (NaiveDate, NaiveDate, &str),
) -> Result<Vec<AccountNet>, CliError> {
    let mut query = company.read().prepare(&format!(
        "SELECT a.code,a.name,a.type,{NET} FROM posted_transactions t
         JOIN entries e ON e.company_slug=t.company_slug AND e.transaction_id=t.id
         JOIN accounts a ON a.company_slug=e.company_slug AND a.code=e.account_code
         WHERE t.company_slug=?1 AND t.currency='USD' AND substr(t.date,1,10)<=?3 {condition}
         GROUP BY a.code ORDER BY a.code"
    ))?;
    let rows = query.query_map(params![company.slug(), start, end, excluded], |row| {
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

/// Read the owner accounts line by line. A recategorized or reversed line and
/// the line that cancels it share a pair, so both drop out when they fall in
/// the same year.
fn movements(
    company: &Company<'_>,
    setup: &BasisSetup,
    (start, end): (NaiveDate, NaiveDate),
    excluded: &str,
) -> Result<BTreeMap<AccountCode, Vec<Movement>>, CliError> {
    let accounts = encode(&setup.owner_accounts().collect::<Vec<_>>())?;
    let mut query = company.read().prepare(&format!(
        "WITH lines AS (
             SELECT t.id, t.date, e.account_code AS account,
                    CASE WHEN e.direction='credit' THEN e.amount ELSE -e.amount END AS amount,
                    correction.pair AS pair
             FROM posted_transactions t
             JOIN entries e ON e.company_slug=t.company_slug AND e.transaction_id=t.id
             {corrections}
             WHERE t.company_slug=?1 AND t.currency='USD'
               AND substr(t.date,1,10) BETWEEN ?2 AND ?3
               AND t.id NOT IN (SELECT value FROM json_each(?4))
               AND e.account_code IN (SELECT value FROM json_each(?5))
         )
         SELECT account,id,date,SUM(amount) FROM lines
         WHERE pair IS NULL OR (account,pair) NOT IN (
             SELECT account,pair FROM lines WHERE pair IS NOT NULL
             GROUP BY account,pair HAVING SUM(amount)=0)
         GROUP BY account,id HAVING SUM(amount)<>0
         ORDER BY substr(date,1,10),id",
        corrections = recategorized::correction_pair_join(company.read(), "e.id"),
    ))?;
    let rows = query.query_map(
        params![company.slug(), start, end, excluded, accounts],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                calendar_date::read(row, 2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )?;
    let mut movements = BTreeMap::<AccountCode, Vec<Movement>>::new();
    for row in rows {
        let (account, transaction, date, amount) = row?;
        movements.entry(account).or_default().push(Movement {
            transaction,
            date,
            amount: cents(amount)?,
        });
    }
    Ok(movements)
}
