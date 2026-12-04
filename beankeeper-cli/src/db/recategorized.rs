//! Read-side views of audited corrections.
//!
//! A recategorization leaves its original journal untouched and posts a
//! balanced correction: an offsetting line on the old account and one or more
//! replacement lines. While the correction stands (its receipt has not been
//! undone), the moved original line and the offsetting line are superseded.
//! They net to zero on the old account, and the replacement lines carry the
//! amount under the accounts that hold it now. A split may keep part of the
//! amount on the old account; that retained line is a replacement line, not
//! part of the superseded pair.
//!
//! Nothing here writes. Stored journals, audit history and receipts are
//! unchanged; listings and reports only choose which lines to count.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write,
};

use beankeeper::types::Currency;
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, ToSql, params, params_from_iter};
use serde::{Deserialize, Serialize};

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
    /// Append a filter that drops superseded lines from an entry-level query.
    ///
    /// A move's pair (the moved original line and the correction line that
    /// offsets it) is dropped only when both transactions fall inside the
    /// query's date window, the same rule the net totals use. A move that
    /// crosses the window leaves both lines listed as stored. The caller binds
    /// the company slug as `?1`, supplies a fixed SQL column name, and passes
    /// the placeholders already bound to the window's dates.
    pub(super) fn exclude_superseded(
        self,
        sql: &mut String,
        reader: ReadConn<'_>,
        entry_id: &str,
        window: DateWindow<'_>,
    ) {
        if self == Self::Hide {
            let lines = move_pair_lines(reader, window);
            let _ = write!(
                sql,
                " AND {entry_id} NOT IN (SELECT entry_id FROM ({lines}))"
            );
        }
    }
}

/// Placeholders for the inclusive dates of a query window, such as `?4`.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct DateWindow<'a> {
    /// Placeholder bound to the first date, if the window has one.
    pub from: Option<&'a str>,
    /// Placeholder bound to the last date, if the window has one.
    pub to: Option<&'a str>,
}

impl DateWindow<'_> {
    /// Conditions that hold when both transactions of a move are inside the window.
    fn contains_move(self) -> String {
        let mut conditions = String::new();
        for (bound, operator) in [(self.from, ">="), (self.to, "<=")] {
            if let Some(bound) = bound {
                let _ = write!(
                    conditions,
                    " AND original.date {operator} {bound} AND correction.date {operator} {bound}"
                );
            }
        }
        conditions
    }
}

/// An `EXISTS` test that holds when the transaction in `transaction_id` is the
/// correction of an active move and an ancestor transaction matches `predicate`.
///
/// The predicate refers to the original transaction as `original`. The caller
/// binds the company slug as `?1` and any placeholders the predicate uses.
pub(super) fn correction_of_original_matching(
    reader: ReadConn<'_>,
    transaction_id: &str,
    predicate: &str,
) -> String {
    format!(
        "EXISTS (
             WITH RECURSIVE moves AS NOT MATERIALIZED ({}),
             ancestors(id) AS (
                 SELECT original_id FROM moves WHERE correction_id = {transaction_id}
                 UNION
                 SELECT moves.original_id FROM moves JOIN ancestors ON moves.correction_id = ancestors.id
             )
             SELECT 1 FROM ancestors JOIN transactions original ON original.id = ancestors.id
             WHERE original.company_slug = ?1 AND ({predicate})
         )",
        active_moves(reader)
    )
}

/// Recategorizations recorded in the audit history.
///
/// Columns: `entry_id`, `original_id`, `correction_id`, `from_account`, the
/// moved line's `direction` and `amount`, `receipt_id`, and `movement`, the
/// receipt's movement JSON. The caller binds the company slug as `?1`.
fn recorded_moves(reader: ReadConn<'_>) -> String {
    format!(
        "SELECT CAST(json_extract(event.after, '$.movement.entry_id') AS INTEGER) AS entry_id,
                CAST(event.entity_id AS INTEGER) AS original_id,
                event.related_posting AS correction_id,
                json_extract(event.after, '$.movement.from_account') AS from_account,
                json_extract(event.after, '$.movement.direction') AS direction,
                json_extract(event.after, '$.movement.amount') AS amount,
                event.id AS receipt_id,
                json_extract(event.after, '$.movement') AS movement
         FROM {audit} event
         WHERE event.company_slug = ?1 AND event.entity = 'transaction'
           AND event.action = 'recategorize' AND event.related_posting IS NOT NULL",
        audit = reader.bookkeeping_audit()
    )
}

/// Recategorizations whose correction has not been reversed by an undo.
fn active_moves(reader: ReadConn<'_>) -> String {
    format!(
        "{} AND CAST(event.related_posting AS TEXT) NOT IN (
             SELECT original_id FROM posting_reversals WHERE company_slug = ?1
         )",
        recorded_moves(reader)
    )
}

/// The moved original line and the correction line that offsets it, one row
/// per entry, for active moves whose transactions both fall inside `window`.
///
/// The offset is the correction's first line on the source account on the
/// opposite side for the moved amount. A split may keep part of the amount on
/// the source account, on either side; those retained lines hold money and
/// stay out of the pair. Columns: `entry_id` and `pair`. The caller binds the
/// company slug as `?1`.
fn move_pair_lines(reader: ReadConn<'_>, window: DateWindow<'_>) -> String {
    pair_lines(&active_moves(reader), window)
}

fn pair_lines(moves: &str, window: DateWindow<'_>) -> String {
    let moves = format!(
        "({moves}) moved
         JOIN transactions original ON original.id = moved.original_id
         JOIN transactions correction ON correction.id = moved.correction_id"
    );
    let inside = window.contains_move();
    format!(
        "SELECT moved.entry_id AS entry_id, 'move:' || moved.receipt_id AS pair
         FROM {moves} WHERE 1 {inside}
         UNION ALL
         SELECT line.id, 'move:' || moved.receipt_id
         FROM {moves}
         JOIN entries line ON line.id = ({OFFSET_ENTRY_ID})
         WHERE 1 {inside}"
    )
}

/// Exclude recategorization and reversal pairs that had both posted by ?3.
pub(crate) fn exclude_resolved_as_of(sql: &mut String, reader: ReadConn<'_>) {
    let at = "?3";
    let effective = format!(
        "SELECT moves.* FROM ({}) moves
         WHERE NOT EXISTS (
             SELECT 1 FROM posting_reversals r
             JOIN transactions undo ON undo.id = r.reversal_id
             WHERE r.company_slug = ?1 AND r.original_id = CAST(moves.correction_id AS TEXT)
               AND undo.date <= {at}
         )",
        recorded_moves(reader)
    );
    let pairs = pair_lines(
        &effective,
        DateWindow {
            from: None,
            to: Some(at),
        },
    );
    let _ = write!(
        sql,
        " AND e.id NOT IN (SELECT entry_id FROM ({pairs}))
          AND t.id NOT IN (
             SELECT CAST(r.original_id AS INTEGER) FROM posting_reversals r
             JOIN transactions undo ON undo.id = r.reversal_id
             WHERE r.company_slug = ?1 AND undo.date <= {at}
             UNION ALL
             SELECT r.reversal_id FROM posting_reversals r
             WHERE r.company_slug = ?1 AND r.reversal_id IS NOT NULL
          )",
    );
}

/// The offset line for the recategorization named by the SQL alias `moved`.
/// Seek by transaction so common amounts cannot turn this into a ledger scan.
const OFFSET_ENTRY_ID: &str = "SELECT MIN(offset_line.id)
     FROM entries offset_line INDEXED BY idx_entries_transaction_id
     WHERE offset_line.transaction_id = moved.correction_id
       AND offset_line.account_code = moved.from_account
       AND offset_line.direction <> moved.direction
       AND offset_line.amount = moved.amount";

/// The line that offsets the source of a correction. It cannot be
/// recategorized because it must continue cancelling the earlier source line.
pub(super) fn recategorization_offset(
    company: &Company<'_>,
    correction: TransactionId,
) -> Result<Option<EntryId>, CliError> {
    let reader = company.read();
    let offset = reader
        .query_row(
            &format!(
                "SELECT ({OFFSET_ENTRY_ID}) FROM ({}) moved WHERE moved.correction_id = ?2",
                recorded_moves(reader)
            ),
            params![company.slug(), correction],
            |row| row.get::<_, Option<EntryId>>(0),
        )
        .optional()?;
    match offset {
        None => Ok(None),
        Some(Some(entry)) => Ok(Some(entry)),
        Some(None) => Err(CliError::Database(format!(
            "recategorization posting #{correction} lacks its offset entry"
        ))),
    }
}

/// Entry IDs superseded by an active move, whatever their dates: each moved
/// original line and the correction line that offsets it.
///
/// Replacement lines, including a split line kept on the source account, are
/// live and not listed. The caller binds the company slug as `?1`.
pub(super) fn superseded_entries(reader: ReadConn<'_>) -> String {
    format!(
        "SELECT entry_id FROM ({})",
        move_pair_lines(reader, DateWindow::default())
    )
}

/// Lines of active move pairs and reversed pairs, one row per entry.
///
/// Columns: `entry_id` and `pair`, a key shared by the lines that cancel each
/// other out. The caller binds the company slug as `?1`.
fn correction_lines(reader: ReadConn<'_>) -> String {
    let moves = move_pair_lines(reader, DateWindow::default());
    format!(
        "SELECT entry_id, MIN(pair) AS pair FROM (
             {moves}
             UNION ALL
             SELECT line.id, 'reversal:' || r.original_id FROM posting_reversals r
             JOIN entries line ON line.transaction_id = CAST(r.original_id AS INTEGER)
             WHERE r.company_slug = ?1 AND r.reversal_id IS NOT NULL
             UNION ALL
             SELECT line.id, 'reversal:' || r.original_id FROM posting_reversals r
             JOIN entries line ON line.transaction_id = r.reversal_id
             WHERE r.company_slug = ?1
         ) GROUP BY entry_id"
    )
}

/// A `LEFT JOIN` clause adding `correction.pair` for the entry column named
/// by `entry_id`. The caller binds the company slug as `?1`.
pub(crate) fn correction_pair_join(reader: ReadConn<'_>, entry_id: &str) -> String {
    format!(
        "LEFT JOIN ({}) correction ON correction.entry_id = {entry_id}",
        correction_lines(reader)
    )
}

/// Correction pair keys for every paired line in a company, read once.
///
/// Reports that walk many accounts look lines up here instead of joining the
/// audit history once per account.
///
/// # Errors
/// Returns [`CliError::Sqlite`] on database errors.
pub fn correction_pairs(
    reader: ReadConn<'_>,
    company: &str,
) -> Result<HashMap<i64, String>, CliError> {
    let mut statement = reader.prepare(&correction_lines(reader))?;
    let rows = statement.query_map(params![company], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The original transaction that each recategorization correction in `ids` corrects.
///
/// Undone corrections are included, so a listing that shows them can still
/// name their original.
///
/// # Errors
/// Returns [`CliError::Sqlite`] on database errors.
pub fn corrected_originals(
    company: &Company<'_>,
    ids: &[TransactionId],
) -> Result<HashMap<TransactionId, TransactionId>, CliError> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let reader = company.read();
    let ids = serde_json::to_string(ids)
        .map_err(|error| CliError::General(format!("transaction ids: {error}")))?;
    let mut statement = reader.prepare(&format!(
        "SELECT event.related_posting, CAST(event.entity_id AS INTEGER) FROM {audit} event
         WHERE event.company_slug = ?1 AND event.entity = 'transaction'
           AND event.action = 'recategorize'
           AND event.related_posting IN (SELECT value FROM json_each(?2))",
        audit = reader.bookkeeping_audit()
    ))?;
    let rows = statement.query_map(params![company.slug(), ids], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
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

/// A posted line that an active recategorization moved to other accounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MovedLine {
    /// The original entry, which stays on the stored journal.
    pub entry_id: EntryId,
    /// The account the line was posted to.
    pub from_account: String,
    /// The immediate destination accounts, in request order without repeats.
    /// Inspect the correction for any follow-up moves. A split lists every
    /// destination, including the source account when it keeps part of the amount.
    pub to_accounts: Vec<String>,
    /// Whether the move split the line across several destination lines.
    pub split: bool,
    /// The correcting transaction that moved it.
    pub correction_id: TransactionId,
    /// The audit receipt that can undo the move.
    pub receipt_id: ReceiptId,
    /// The correcting transaction's date.
    pub date: NaiveDate,
}

/// The destination part of a stored recategorization movement.
#[derive(Deserialize)]
struct Destinations {
    to_account: Option<String>,
    split: Option<Vec<SplitDestination>>,
}

#[derive(Deserialize)]
struct SplitDestination {
    account: String,
}

impl Destinations {
    /// Destination accounts in request order without repeats, and whether it was a split.
    fn accounts(self) -> (Vec<String>, bool) {
        match (self.to_account, self.split) {
            (_, Some(lines)) => {
                let mut accounts: Vec<String> = Vec::with_capacity(lines.len());
                for line in lines {
                    if !accounts.contains(&line.account) {
                        accounts.push(line.account);
                    }
                }
                (accounts, true)
            }
            (to_account, None) => (to_account.into_iter().collect(), false),
        }
    }
}

/// Lists the active recategorizations of lines on one transaction.
///
/// # Errors
/// Returns [`CliError::Sqlite`] on database errors, or [`CliError::Database`]
/// if a stored movement cannot be read.
pub fn moved_lines(
    company: &Company<'_>,
    original: TransactionId,
) -> Result<Vec<MovedLine>, CliError> {
    let reader = company.read();
    let mut statement = reader.prepare(&format!(
        "SELECT moved.entry_id, moved.from_account, moved.movement, moved.correction_id,
                moved.receipt_id, correction.date
         FROM ({}) moved JOIN transactions correction ON correction.id = moved.correction_id
         WHERE moved.original_id = ?2
         ORDER BY moved.entry_id, moved.receipt_id",
        active_moves(reader)
    ))?;
    let rows = statement.query_map(params![company.slug(), original], |row| {
        Ok((
            row.get::<_, EntryId>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, TransactionId>(3)?,
            row.get::<_, ReceiptId>(4)?,
            super::calendar_date::read(row, 5)?,
        ))
    })?;
    rows.map(|row| {
        let (entry_id, from_account, movement, correction_id, receipt_id, date) = row?;
        let destinations: Destinations = serde_json::from_str(&movement).map_err(|error| {
            CliError::Database(format!(
                "invalid recategorization receipt #{receipt_id}: {error}"
            ))
        })?;
        let (to_accounts, split) = destinations.accounts();
        Ok(MovedLine {
            entry_id,
            from_account,
            to_accounts,
            split,
            correction_id,
            receipt_id,
            date,
        })
    })
    .collect()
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

    #[test]
    fn destinations_read_single_and_split_movements() -> Result<(), serde_json::Error> {
        let single: Destinations = serde_json::from_str(r#"{"to_account":"4100"}"#)?;
        assert_eq!(single.accounts(), (vec!["4100".to_owned()], false));
        let split: Destinations = serde_json::from_str(
            r#"{"split":[{"account":"5100"},{"account":"6100"},{"account":"5100"}]}"#,
        )?;
        assert_eq!(
            split.accounts(),
            (vec!["5100".to_owned(), "6100".to_owned()], true)
        );
        Ok(())
    }

    #[test]
    fn a_window_needs_both_transactions_of_a_move_inside_it() {
        assert_eq!(DateWindow::default().contains_move(), "");
        let window = DateWindow {
            from: Some("?4"),
            to: Some("?5"),
        };
        assert_eq!(
            window.contains_move(),
            " AND original.date >= ?4 AND correction.date >= ?4 \
             AND original.date <= ?5 AND correction.date <= ?5"
        );
    }
}
