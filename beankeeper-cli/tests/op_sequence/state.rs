//! Read-only oracles for the persisted state of the generated ledger.

use std::collections::BTreeMap;

use beankeeper::types::Currency;
use beankeeper_cli::db::{
    self, Db, companies::Company, connection::ReadConn, verification::VerifiedLedger,
};
use rusqlite::{OptionalExtension, params, types::Value};

use super::{BOOK, CUTOFF, TestResult};

type Rows = Vec<Vec<Value>>;

#[derive(Debug, PartialEq)]
pub(super) struct Snapshot(BTreeMap<String, Rows>);

impl Snapshot {
    pub(super) fn read(db: &Db) -> TestResult<Self> {
        let reader = db.read();
        let tables: Vec<String> = reader
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'table'")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut snapshot = BTreeMap::new();
        for table in tables {
            let name = table.replace('"', "\"\"");
            let sql = format!("SELECT * FROM \"{name}\"");
            snapshot.insert(table, rows(reader, &sql, [])?);
        }
        Ok(Self(snapshot))
    }

    pub(super) fn assert_unchanged(&self, current: &Self) {
        assert_eq!(
            self.0.keys().collect::<Vec<_>>(),
            current.0.keys().collect::<Vec<_>>()
        );
        for (table, rows) in &self.0 {
            assert_eq!(current.0.get(table), Some(rows), "Rows changed in {table}");
        }
    }

    pub(super) fn assert_restored(&self, current: &Self, before_restore: &Self) -> TestResult<()> {
        // Restore replaces the books while keeping the live audit chain and
        // keeping sequence counters high enough to avoid recycling retired IDs.
        for (table, saved) in &self.0 {
            if matches!(table.as_str(), "audit_log" | "sqlite_sequence") {
                continue;
            }
            assert_eq!(current.0.get(table), Some(saved), "Restore changed {table}");
        }
        let before = before_restore
            .0
            .get("audit_log")
            .ok_or("Missing live audit log")?;
        let after = current
            .0
            .get("audit_log")
            .ok_or("Missing restored audit log")?;
        assert_eq!(
            after.len(),
            before.len() + 1,
            "Restore must add one audit row"
        );
        assert_eq!(
            &after[..before.len()],
            before,
            "Restore rewrote audit history"
        );
        Ok(())
    }
}

pub(super) fn assert_healthy(db: &Db) -> TestResult<()> {
    VerifiedLedger::read(db)?;
    let reader = db.read();
    let company = Company::bind(reader, BOOK.parse()?)?;
    let currencies = reader
        .prepare("SELECT DISTINCT currency FROM posted_transactions WHERE company_slug = ?1")?
        .query_map([BOOK], |row| row.get::<_, Currency>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for currency in currencies {
        let balances = db::compute_trial_balance(&company, None, None, None, currency)?;
        let (debits, credits) = balances
            .iter()
            .try_fold((0_i128, 0_i128), |(debits, credits), row| {
                Some((
                    debits.checked_add(i128::from(row.debit_total))?,
                    credits.checked_add(i128::from(row.credit_total))?,
                ))
            })
            .ok_or("Trial balance totals overflowed")?;
        assert_eq!(debits, credits, "{currency} trial balance in minor units");
    }
    Ok(())
}

/// A close protects the cutoff and the contents of the posted journals through
/// that date. Once close certificates land, capture their stored evidence here
/// so the same comparisons also protect it between commands and across restores.
#[derive(Debug, PartialEq)]
pub(super) struct PeriodState {
    pub(super) cutoff: Option<String>,
    lock: Rows,
    transactions: Rows,
    entries: Rows,
}

impl PeriodState {
    pub(super) fn read(db: &Db) -> TestResult<Self> {
        let reader = db.read();
        let lock = rows(
            reader,
            "SELECT * FROM period_locks WHERE company_slug = ?1",
            [BOOK],
        )?;
        let cutoff = reader
            .query_row(
                "SELECT closed_through FROM period_locks WHERE company_slug = ?1",
                [BOOK],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let transactions = rows(
            reader,
            "SELECT * FROM posted_transactions WHERE company_slug = ?1 AND date <= ?2",
            params![BOOK, CUTOFF],
        )?;
        let entries = rows(
            reader,
            "SELECT e.* FROM entries e JOIN posted_transactions t ON t.id = e.transaction_id
             WHERE t.company_slug = ?1 AND t.date <= ?2",
            params![BOOK, CUTOFF],
        )?;
        Ok(Self {
            cutoff,
            lock,
            transactions,
            entries,
        })
    }

    pub(super) fn assert_journals_unchanged(&self, after: &Self) {
        assert_eq!(
            after.transactions, self.transactions,
            "Journals through {CUTOFF}"
        );
        assert_eq!(
            after.entries, self.entries,
            "Journal lines through {CUTOFF}"
        );
    }

    pub(super) fn assert_lock_unchanged(&self, after: &Self) {
        assert_eq!(after.lock, self.lock, "Period lock changed");
        if self.cutoff.is_some() {
            self.assert_journals_unchanged(after);
        }
    }
}

fn rows(
    reader: ReadConn<'_>,
    query: &str,
    params: impl rusqlite::Params,
) -> rusqlite::Result<Rows> {
    let mut statement = reader.prepare(query)?;
    let mut rows: Rows = statement
        .query_map(params, |row| {
            (0..row.as_ref().column_count())
                .map(|column| row.get(column))
                .collect()
        })?
        .collect::<rusqlite::Result<_>>()?;
    // Compare content independently of physical row order, including for tables
    // with composite keys. For the audit log the first column is a numeric ID.
    rows.sort_by_cached_key(|row| {
        let id = match row.first() {
            Some(Value::Integer(id)) => Some(*id),
            _ => None,
        };
        (id, format!("{row:?}"))
    });
    Ok(rows)
}
