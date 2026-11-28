//! Read-side views of audited corrections.
//!
//! A recategorization leaves its original journal untouched and posts a
//! balanced correction: an offsetting line on the old account and a
//! replacement line on the new one. While the correction stands (its receipt
//! has not been undone), the moved original line and the offsetting line are
//! superseded. They net to zero on the old account, and the replacement line
//! carries the amount under the account that holds it now.
//!
//! Nothing here writes. Stored journals, audit history and receipts are
//! unchanged; listings and reports only choose which lines to count.

use std::{collections::BTreeMap, fmt::Write};

use beankeeper::types::Currency;
use chrono::NaiveDate;
use rusqlite::{ToSql, params, params_from_iter};
use serde::Serialize;

use super::{
    companies::Company,
    connection::ReadConn,
    ids::{EntryId, ReceiptId, TransactionId},
};
use crate::error::CliError;

/// Whether entry-filtered transaction listings include lines superseded by an
/// active recategorization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecategorizationVisibility {
    /// Hide moved original lines and their offsetting correction lines.
    #[default]
    Hide,
    /// Include every stored line.
    Include,
}

impl From<bool> for RecategorizationVisibility {
    fn from(include_recategorized: bool) -> Self {
        if include_recategorized {
            Self::Include
        } else {
            Self::default()
        }
    }
}

impl RecategorizationVisibility {
    // The caller binds the company slug as ?1 and supplies a fixed SQL column name.
    pub(super) fn exclude_superseded(self, sql: &mut String, reader: ReadConn<'_>, entry_id: &str) {
        if self == Self::Hide {
            let lines = correction_lines(reader, Corrections::Recategorizations);
            let _ = write!(
                sql,
                " AND {entry_id} NOT IN (SELECT entry_id FROM ({lines}))"
            );
        }
    }
}

/// Which audited corrections pair up superseded lines.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Corrections {
    /// Active recategorizations only.
    Recategorizations,
    /// Active recategorizations and reversed pairs.
    All,
}

/// Recategorizations whose correction has not been reversed by an undo.
///
/// Columns: `entry_id`, `original_id`, `correction_id`, `from_account`,
/// `to_account`, `receipt_id`. The caller binds the company slug as `?1`.
fn active_moves(reader: ReadConn<'_>) -> String {
    format!(
        "SELECT CAST(json_extract(event.after, '$.movement.entry_id') AS INTEGER) AS entry_id,
                CAST(event.entity_id AS INTEGER) AS original_id,
                event.related_posting AS correction_id,
                json_extract(event.after, '$.movement.from_account') AS from_account,
                json_extract(event.after, '$.movement.to_account') AS to_account,
                event.id AS receipt_id
         FROM {audit} event
         WHERE event.company_slug = ?1 AND event.entity = 'transaction'
           AND event.action = 'recategorize' AND event.related_posting IS NOT NULL
           AND CAST(event.related_posting AS TEXT) NOT IN (
               SELECT original_id FROM posting_reversals WHERE company_slug = ?1
           )",
        audit = reader.bookkeeping_audit()
    )
}

/// Lines that belong to a correction pair, one row per entry.
///
/// Columns: `entry_id` and `pair`, a key shared by the lines that cancel each
/// other out. The caller binds the company slug as `?1`.
fn correction_lines(reader: ReadConn<'_>, corrections: Corrections) -> String {
    let moves = active_moves(reader);
    let reversals = if corrections == Corrections::All {
        "UNION ALL
         SELECT line.id, 'reversal:' || r.original_id FROM posting_reversals r
         JOIN entries line ON line.transaction_id = CAST(r.original_id AS INTEGER)
         WHERE r.company_slug = ?1 AND r.reversal_id IS NOT NULL
         UNION ALL
         SELECT line.id, 'reversal:' || r.original_id FROM posting_reversals r
         JOIN entries line ON line.transaction_id = r.reversal_id
         WHERE r.company_slug = ?1"
    } else {
        ""
    };
    format!(
        "SELECT entry_id, MIN(pair) AS pair FROM (
             SELECT moved.entry_id AS entry_id, 'move:' || moved.receipt_id AS pair
             FROM ({moves}) moved
             UNION ALL
             SELECT line.id, 'move:' || moved.receipt_id FROM ({moves}) moved
             JOIN entries line ON line.transaction_id = moved.correction_id
              AND line.account_code = moved.from_account
             {reversals}
         ) GROUP BY entry_id"
    )
}

/// A `LEFT JOIN` clause adding `correction.pair` for the entry column named
/// by `entry_id`. The caller binds the company slug as `?1`.
pub(crate) fn correction_pair_join(reader: ReadConn<'_>, entry_id: &str) -> String {
    format!(
        "LEFT JOIN ({}) correction ON correction.entry_id = {entry_id}",
        correction_lines(reader, Corrections::All)
    )
}

/// Debit and credit activity for one account, gross and net of corrections.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActivityTotals {
    /// Every posted debit in the window.
    pub debits: i64,
    /// Every posted credit in the window.
    pub credits: i64,
    /// Debits without correction pairs that cancel within the window.
    pub net_debits: i64,
    /// Credits without correction pairs that cancel within the window.
    pub net_credits: i64,
}

/// Totals activity, removing each correction pair whose lines cancel.
///
/// Each item is an optional pair key with a debit and a credit amount. A pair
/// is removed from the net totals only when all of its lines are present and
/// balance, so a reversal or move that falls outside the window stays counted
/// and the net balance always equals the gross balance.
///
/// # Errors
/// Returns [`CliError::Validation`] if a total leaves the ledger's range.
pub fn net_of_corrections<K: Ord>(
    lines: impl IntoIterator<Item = (Option<K>, i64, i64)>,
) -> Result<ActivityTotals, CliError> {
    let mut gross = (0_i128, 0_i128);
    let mut pairs: BTreeMap<K, (i128, i128)> = BTreeMap::new();
    for (pair, debit, credit) in lines {
        gross.0 += i128::from(debit);
        gross.1 += i128::from(credit);
        if let Some(pair) = pair {
            let totals = pairs.entry(pair).or_default();
            totals.0 += i128::from(debit);
            totals.1 += i128::from(credit);
        }
    }
    let mut net = gross;
    for (debit, credit) in pairs.into_values() {
        if debit == credit {
            net.0 -= debit;
            net.1 -= credit;
        }
    }
    let total = |value: i128| {
        i64::try_from(value).map_err(|_| {
            CliError::Validation("account activity exceeds the supported minor-unit range".into())
        })
    };
    Ok(ActivityTotals {
        debits: total(gross.0)?,
        credits: total(gross.1)?,
        net_debits: total(net.0)?,
        net_credits: total(net.1)?,
    })
}

/// Computes one account's activity in one currency, gross and net of corrections.
///
/// Date filters are inclusive. Totals are returned in minor units.
///
/// # Errors
/// Returns [`CliError::Sqlite`] on database errors, or a validation error if
/// a total cannot be represented.
pub fn compute_account_activity(
    company: &Company<'_>,
    code: &str,
    from_date: Option<NaiveDate>,
    to_date: Option<NaiveDate>,
    currency: Currency,
) -> Result<ActivityTotals, CliError> {
    let reader = company.read();
    let mut sql = format!(
        "SELECT correction.pair, \
         COALESCE(SUM(CASE WHEN e.direction = 'debit' THEN e.amount ELSE 0 END), 0), \
         COALESCE(SUM(CASE WHEN e.direction = 'credit' THEN e.amount ELSE 0 END), 0) \
         FROM entries e \
         JOIN posted_transactions t ON t.id = e.transaction_id AND t.company_slug = e.company_slug \
         {} \
         WHERE e.company_slug = ?1 AND e.account_code = ?2 AND t.currency = ?3",
        correction_pair_join(reader, "e.id")
    );
    let currency_code = currency.code();
    let mut bindings: Vec<&dyn ToSql> = vec![company.slug(), &code, &currency_code];
    super::push_transaction_dates(
        &mut sql,
        &mut bindings,
        from_date.as_ref(),
        to_date.as_ref(),
    );
    sql.push_str(" GROUP BY correction.pair");
    let mut statement = reader.prepare(&sql)?;
    let groups = statement
        .query_map(params_from_iter(bindings), |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    net_of_corrections(groups)
}

/// A posted line that an active recategorization moved to another account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MovedLine {
    /// The original entry, which stays on the stored journal.
    pub entry_id: EntryId,
    /// The account the line was posted to.
    pub from_account: String,
    /// The account that holds the line now.
    pub to_account: String,
    /// The correcting transaction that moved it.
    pub correction_id: TransactionId,
    /// The audit receipt that can undo the move.
    pub receipt_id: ReceiptId,
    /// The correcting transaction's date.
    pub date: NaiveDate,
}

/// Lists the active recategorizations of lines on one transaction.
///
/// # Errors
/// Returns [`CliError::Sqlite`] on database errors.
pub fn moved_lines(
    company: &Company<'_>,
    original: TransactionId,
) -> Result<Vec<MovedLine>, CliError> {
    let reader = company.read();
    let mut statement = reader.prepare(&format!(
        "SELECT moved.entry_id, moved.from_account, moved.to_account, moved.correction_id,
                moved.receipt_id, correction.date
         FROM ({}) moved JOIN transactions correction ON correction.id = moved.correction_id
         WHERE moved.original_id = ?2
         ORDER BY moved.entry_id, moved.receipt_id",
        active_moves(reader)
    ))?;
    let rows = statement.query_map(params![company.slug(), original], |row| {
        Ok(MovedLine {
            entry_id: row.get(0)?,
            from_account: row.get(1)?,
            to_account: row.get(2)?,
            correction_id: row.get(3)?,
            receipt_id: row.get(4)?,
            date: super::calendar_date::read(row, 5)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    type Line = (Option<&'static str>, i64, i64);

    #[test]
    fn cancelling_pairs_leave_net_totals() -> Result<(), CliError> {
        let lines: [Line; 4] = [
            (None, 500, 0),
            (Some("move:1"), 1_250, 0),
            (Some("move:1"), 0, 1_250),
            (None, 0, 200),
        ];
        let totals = net_of_corrections(lines)?;
        assert_eq!(
            totals,
            ActivityTotals {
                debits: 1_750,
                credits: 1_450,
                net_debits: 500,
                net_credits: 200,
            }
        );
        Ok(())
    }

    #[test]
    fn a_pair_with_one_side_outside_the_window_stays_counted() -> Result<(), CliError> {
        let lines: [Line; 2] = [(Some("move:1"), 1_250, 0), (Some("reversal:9"), 0, 300)];
        let totals = net_of_corrections(lines)?;
        assert_eq!((totals.net_debits, totals.net_credits), (1_250, 300));
        assert_eq!(
            totals.debits - totals.credits,
            totals.net_debits - totals.net_credits
        );
        Ok(())
    }

    #[test]
    fn drained_account_nets_to_zero_activity() -> Result<(), CliError> {
        let lines: Vec<Line> = vec![
            (Some("move:1"), 100, 0),
            (Some("move:1"), 0, 100),
            (Some("move:2"), 40, 0),
            (Some("move:2"), 0, 40),
        ];
        let totals = net_of_corrections(lines)?;
        assert_eq!((totals.debits, totals.credits), (140, 140));
        assert_eq!((totals.net_debits, totals.net_credits), (0, 0));
        Ok(())
    }

    #[test]
    fn empty_activity_is_zero() -> Result<(), CliError> {
        assert_eq!(
            net_of_corrections(Vec::<Line>::new())?,
            ActivityTotals::default()
        );
        Ok(())
    }
}
