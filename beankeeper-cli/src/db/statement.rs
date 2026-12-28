//! Typed inputs and read models for statement reconciliation.

use std::{cmp::Reverse, fmt, str::FromStr};

use beankeeper::types::{AccountCode, Currency, Money};
use chrono::{Datelike, Days, Months, NaiveDate};
use rusqlite::{
    Row, params,
    types::{ToSql, ToSqlOutput},
};
use serde::{Deserialize, Serialize};

use super::{
    companies::CompanySlug,
    connection::ReadConn,
    ids::EntryId,
    periods::PeriodDate,
    schema::{self, SchemaVersion},
};
use crate::{
    commands::{reference::TransactionReference, txn::MajorAmount},
    error::CliError,
};

/// The inclusive days one statement covers, closing on any calendar date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StatementPeriod {
    start: NaiveDate,
    end: PeriodDate,
}

impl TryFrom<(NaiveDate, PeriodDate)> for StatementPeriod {
    type Error = CliError;

    fn try_from((start, end): (NaiveDate, PeriodDate)) -> Result<Self, Self::Error> {
        if start > end.date() {
            return Err(CliError::Validation(format!(
                "period_start {start} is after period_end {end}"
            )));
        }
        Ok(Self { start, end })
    }
}

impl StatementPeriod {
    /// Resolve the first day after the last completed statement's closing date.
    ///
    /// Without an explicit start, consecutive month-end statements each cover
    /// their own calendar month, and any other statement continues from the day
    /// after the previous one. A first statement covers one monthly cycle.
    pub(super) fn following(
        previous: Option<NaiveDate>,
        start: Option<PeriodDate>,
        end: PeriodDate,
    ) -> Result<Self, CliError> {
        let next = previous.and_then(|date| date.succ_opt());
        let start = match (start, next) {
            (Some(start), _) => start.date(),
            (None, Some(next)) if next.day() != 1 || !is_month_end(end.date()) => next,
            (None, _) => cycle_start(end.date()),
        };
        (start, end).try_into()
    }

    pub(super) const fn start(self) -> NaiveDate {
        self.start
    }

    pub(super) const fn end(self) -> NaiveDate {
        self.end.date()
    }

    pub(super) const fn closing(self) -> PeriodDate {
        self.end
    }
}

fn is_month_end(date: NaiveDate) -> bool {
    date.succ_opt().is_none_or(|next| next.day() == 1)
}

fn month_end(date: NaiveDate) -> NaiveDate {
    let days = u32::from(date.num_days_in_month());
    date.with_day(days).unwrap_or(date)
}

/// First day of the monthly cycle that closes on `end`.
fn cycle_start(end: NaiveDate) -> NaiveDate {
    if is_month_end(end) {
        return end - Days::new(u64::from(end.day0()));
    }
    end.checked_sub_months(Months::new(1))
        .and_then(|date| date.succ_opt())
        .unwrap_or(end)
}

/// Closing date of the monthly cycle containing `date`, on the closing day of
/// a neighboring statement. Accounts without one follow calendar months.
fn cycle_end(date: NaiveDate, neighbor: Option<NaiveDate>) -> NaiveDate {
    let Some(closing) = neighbor.filter(|end| !is_month_end(*end)) else {
        return month_end(date);
    };
    let closing_in = |month: NaiveDate| {
        month
            .with_day(closing.day())
            .unwrap_or_else(|| month_end(month))
    };
    let this_month = closing_in(date);
    if date <= this_month {
        this_month
    } else {
        date.checked_add_months(Months::new(1))
            .map_or_else(|| month_end(date), closing_in)
    }
}

/// Company-local account, currency and closing date in the audit history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatementKey(AccountCode, Currency, PeriodDate);

impl From<(AccountCode, Currency, PeriodDate)> for StatementKey {
    fn from((account, currency, end): (AccountCode, Currency, PeriodDate)) -> Self {
        Self(account, currency, end)
    }
}

impl FromStr for StatementKey {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (account, rest) = raw.split_once('/').ok_or_else(invalid_key)?;
        let (currency, end) = rest.split_once('/').ok_or_else(invalid_key)?;
        Ok(Self(
            account.parse().map_err(|_| invalid_key())?,
            currency.parse().map_err(|_| invalid_key())?,
            end.parse()?,
        ))
    }
}

impl fmt::Display for StatementKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.0, self.1, self.2)
    }
}

impl Serialize for StatementKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

fn invalid_key() -> CliError {
    CliError::Database("invalid statement reconciliation key".into())
}

/// A nonblank identifier from a bank or card statement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct StatementRef(Box<str>);

impl FromStr for StatementRef {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw.trim().is_empty() {
            return Err(CliError::Validation(
                "statement_ref must not be blank".into(),
            ));
        }
        Ok(Self(raw.into()))
    }
}

impl TryFrom<String> for StatementRef {
    type Error = CliError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}

impl AsRef<str> for StatementRef {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StatementRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_ref())
    }
}

/// Which matched clearings to count on a statement.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementSelection {
    /// Include every eligible clearing dated in the statement period.
    #[default]
    Month,
    /// Include clearings on these entry IDs.
    Entries(crate::request::NonEmpty<EntryId>),
    /// Include clearings on the account from these transaction references.
    References(crate::request::NonEmpty<TransactionReference>),
}

impl TryFrom<(Option<Vec<EntryId>>, Option<Vec<TransactionReference>>)> for StatementSelection {
    type Error = CliError;

    fn try_from(
        (entries, references): (Option<Vec<EntryId>>, Option<Vec<TransactionReference>>),
    ) -> Result<Self, Self::Error> {
        match (entries, references) {
            (None, None) => Ok(Self::default()),
            (Some(entries), None) => Ok(Self::Entries(entries.try_into()?)),
            (None, Some(references)) => Ok(Self::References(references.try_into()?)),
            (Some(_), Some(_)) => Err(CliError::Validation(
                "choose either entry_ids or references".into(),
            )),
        }
    }
}

/// Whether the completed statement should also advance the company posting cutoff.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatementClose {
    /// Complete only the account's statement.
    #[default]
    LeaveOpen,
    /// Close company posting through the statement's closing date.
    ClosePeriod,
}

impl From<bool> for StatementClose {
    fn from(close: bool) -> Self {
        if close {
            Self::ClosePeriod
        } else {
            Self::LeaveOpen
        }
    }
}

impl From<Option<bool>> for StatementClose {
    fn from(close: Option<bool>) -> Self {
        close.map(Self::from).unwrap_or_default()
    }
}

/// A signed statement balance in the ledger's integer range, with its currency.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StatementBalance(i64, Currency);

impl TryFrom<(MajorAmount, Currency)> for StatementBalance {
    type Error = CliError;

    fn try_from((amount, currency): (MajorAmount, Currency)) -> Result<Self, Self::Error> {
        Ok(Self(amount.minor_units(currency)?, currency))
    }
}

impl TryFrom<Money> for StatementBalance {
    type Error = CliError;

    fn try_from(money: Money) -> Result<Self, Self::Error> {
        let minor = i64::try_from(money.amount().minor_units()).map_err(|_| Self::overflow())?;
        Ok(Self(minor, money.currency()))
    }
}

impl From<StatementBalance> for Money {
    fn from(balance: StatementBalance) -> Self {
        Self::from_minor(balance.0.into(), balance.1)
    }
}

impl ToSql for StatementBalance {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.0.to_sql()
    }
}

// The receipt wire format uses a single statement currency and integer amounts.
impl Serialize for StatementBalance {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_i64(self.0)
    }
}

impl StatementBalance {
    pub(super) const fn minor_units(self) -> i64 {
        self.0
    }

    pub(super) fn read(row: &Row<'_>, index: usize) -> rusqlite::Result<Self> {
        Ok(Self(row.get(index)?, row.get("currency")?))
    }

    pub(super) fn sum(
        currency: Currency,
        values: impl IntoIterator<Item = Result<Self, CliError>>,
    ) -> Result<Self, CliError> {
        let total =
            values
                .into_iter()
                .try_fold(Money::from_minor(0, currency), |total, value| {
                    total
                        .checked_add(value?.into())
                        .map_err(|error| Self::arithmetic_error(&error))
                })?;
        total.try_into()
    }

    pub(super) fn check_ending(self, actual: Self) -> Result<(), CliError> {
        if self == actual {
            return Ok(());
        }
        let delta = Money::from(self)
            .checked_sub(actual.into())
            .map_err(|error| Self::arithmetic_error(&error))?;
        Err(CliError::StatementDiscrepancy(StatementDiscrepancy {
            expected: self,
            actual,
            delta,
        }))
    }

    fn arithmetic_error(error: &beankeeper::types::MoneyError) -> CliError {
        match error {
            beankeeper::types::MoneyError::Overflow => Self::overflow(),
            _ => CliError::Validation(error.to_string()),
        }
    }

    fn overflow() -> CliError {
        CliError::Validation("statement balance exceeds the ledger's minor-unit range".into())
    }
}

/// An exact balance discrepancy in the statement's minor units.
#[derive(Clone, Copy, Debug)]
pub struct StatementDiscrepancy {
    expected: StatementBalance,
    actual: StatementBalance,
    delta: Money,
}

impl StatementDiscrepancy {
    /// Expected minus the actual ending balance.
    #[must_use]
    pub fn delta(self) -> i128 {
        self.delta.amount().minor_units()
    }

    pub(crate) fn details(self) -> serde_json::Value {
        let delta = i64::try_from(self.delta()).map_or_else(
            |_| serde_json::Value::String(self.delta().to_string()),
            serde_json::Value::from,
        );
        serde_json::json!({
            "currency": self.delta.currency(),
            "expected_ending_balance": self.expected,
            "actual_ending_balance": self.actual,
            "delta": delta,
        })
    }
}

impl fmt::Display for StatementDiscrepancy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "statement ending balance differs by {} {} minor units (expected {}, actual {})",
            self.delta(),
            self.delta.currency(),
            self.expected.0,
            self.actual.0,
        )
    }
}

impl std::error::Error for StatementDiscrepancy {}

/// An account and finished statement period with posted activity and no completed statement.
#[derive(Debug, Deserialize)]
pub struct UnreconciledMonth {
    account: AccountCode,
    account_name: String,
    currency: Currency,
    period_start: NaiveDate,
    period_end: NaiveDate,
}

impl fmt::Display for UnreconciledMonth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}, {}) needs its ",
            self.account_name, self.account, self.currency,
        )?;
        if is_month_end(self.period_end) {
            write!(f, "{} statement checked.", self.period_end.format("%B %Y"))
        } else {
            write!(f, "statement through {} checked.", self.period_end)
        }
    }
}

impl Serialize for UnreconciledMonth {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;

        let mut fields = serializer.serialize_struct("UnreconciledMonth", 6)?;
        fields.serialize_field("account", &self.account)?;
        fields.serialize_field("account_name", &self.account_name)?;
        fields.serialize_field("currency", &self.currency)?;
        fields.serialize_field("period_start", &self.period_start)?;
        fields.serialize_field("period_end", &self.period_end)?;
        fields.serialize_field("message", &self.to_string())?;
        fields.end()
    }
}

impl UnreconciledMonth {
    pub(crate) fn account(&self) -> &str {
        self.account.as_str()
    }

    pub(crate) const fn currency(&self) -> Currency {
        self.currency
    }

    pub(crate) const fn period_start(&self) -> NaiveDate {
        self.period_start
    }

    pub(crate) const fn period_end(&self) -> NaiveDate {
        self.period_end
    }
}

/// An active account that the books show cannot get a statement.
#[derive(Debug, Serialize)]
pub struct UntrackedAccount {
    account: AccountCode,
    account_name: String,
    currency: Currency,
}

impl fmt::Display for UntrackedAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}, {}) does not get statements.",
            self.account_name, self.account, self.currency,
        )
    }
}

/// SQL for the codes of company `?1`'s accounts that cannot get a statement.
///
/// Only a recorded role proves that: fixed asset cost and accumulated
/// depreciation, inventory, imported payroll liabilities, VAT, and the
/// receivable or payable of an issued document. An account that holds cash, has
/// a bank feed, or has been matched to a statement gets them whatever its role.
fn accounts_without_statements(reader: ReadConn<'_>) -> Result<String, CliError> {
    let version = reader.schema_version()?;
    let recorded = |sources: &[(SchemaVersion, &str)]| {
        sources
            .iter()
            .filter(|(since, _)| version >= *since)
            .map(|(_, source)| *source)
            .collect::<Vec<_>>()
            .join(" UNION ")
    };
    let roles = recorded(&[
        (
            schema::PAYROLL_SCHEMA_VERSION,
            "SELECT e.account_code FROM payroll_runs r
             JOIN entries e ON e.transaction_id = r.transaction_id
             WHERE r.company_slug = ?1",
        ),
        (
            schema::DOCUMENT_SCHEMA_VERSION,
            "SELECT control_account FROM book_documents WHERE company_slug = ?1",
        ),
        (
            schema::FIXED_ASSETS_SCHEMA_VERSION,
            "SELECT cost_account FROM fixed_assets WHERE company_slug = ?1
             UNION SELECT accumulated_account FROM fixed_assets WHERE company_slug = ?1",
        ),
        (
            schema::VAT_SCHEMA_VERSION,
            "SELECT json_extract(payload, '$.terms.output_account') FROM vat_rate_revisions
             WHERE company_slug = ?1
             UNION SELECT json_extract(payload, '$.terms.input_account') FROM vat_rate_revisions
             WHERE company_slug = ?1",
        ),
        (
            schema::INVENTORY_SCHEMA_VERSION,
            "SELECT stock_account FROM inventory_items WHERE company_slug = ?1
             UNION SELECT grni_account FROM inventory_items WHERE company_slug = ?1",
        ),
    ]);
    let statements = recorded(&[
        (
            schema::STATEMENT_BATCH_SCHEMA_VERSION,
            "SELECT json_extract(payload, '$.bank') FROM setup_statement_batches
             WHERE company_slug = ?1",
        ),
        (
            schema::STATEMENT_RECONCILIATION_SCHEMA_VERSION,
            "SELECT account FROM statement_reconciliations WHERE company_slug = ?1",
        ),
        (
            schema::CASH_CLASS_SCHEMA_VERSION,
            "SELECT code FROM accounts
             WHERE company_slug = ?1 AND cash_class IN ('cash', 'cash_equivalent')",
        ),
        (
            schema::BANK_FEED_SCHEMA_VERSION,
            "SELECT account_code FROM bank_feed_connections WHERE company_slug = ?1",
        ),
    ]);
    // SQLite accepts the empty lists that ledgers older than these records leave.
    Ok(format!(
        "SELECT code FROM accounts WHERE company_slug = ?1 AND code IN ({roles})
           AND code NOT IN ({statements})
           AND code NOT IN (SELECT e.account_code FROM entry_clearings c
                            JOIN entries e ON e.id = c.entry_id WHERE e.company_slug = ?1)"
    ))
}

pub(crate) fn untracked_accounts(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    account: Option<&AccountCode>,
    currency: Option<Currency>,
    as_of: NaiveDate,
) -> Result<Vec<UntrackedAccount>, CliError> {
    let without_statements = accounts_without_statements(reader)?;
    let mut statement = reader.prepare(&format!(
        "SELECT DISTINCT a.code, a.name, t.currency
         FROM posted_transactions t JOIN entries e
           ON e.transaction_id = t.id AND e.company_slug = t.company_slug
         JOIN accounts a ON a.company_slug = e.company_slug AND a.code = e.account_code
         WHERE t.company_slug = ?1 AND a.type IN ('asset', 'liability')
           AND (?2 IS NULL OR e.account_code = ?2) AND (?3 IS NULL OR t.currency = ?3)
           AND substr(t.date, 1, 10) <= ?4 AND a.code IN ({without_statements})
         ORDER BY a.code, t.currency"
    ))?;
    statement
        .query_map(params![company, account, currency, as_of], |row| {
            Ok(UntrackedAccount {
                account: row.get(0)?,
                account_name: row.get(1)?,
                currency: row.get(2)?,
            })
        })?
        .collect::<Result<_, _>>()
        .map_err(Into::into)
}

pub(crate) fn unreconciled_months(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    account: Option<&AccountCode>,
    currency: Option<Currency>,
    as_of: NaiveDate,
) -> Result<Vec<UnreconciledMonth>, CliError> {
    let without_statements = accounts_without_statements(reader)?;
    let completed = "FROM statement_reconciliations s WHERE s.company_slug = ?1
               AND s.account = d.account AND s.currency = d.currency AND s.undo_receipt IS NULL";
    // The nearest earlier statement sets the closing day, or else the next one.
    let (neighbor, uncovered) =
        if reader.schema_version()? >= schema::STATEMENT_RECONCILIATION_SCHEMA_VERSION {
            (
                format!(
                    "COALESCE((SELECT MAX(s.period_end) {completed} AND s.period_end < d.date),
                              (SELECT MIN(s.period_end) {completed} AND s.period_end > d.date))"
                ),
                format!(
                    "WHERE NOT EXISTS (SELECT 1 {completed}
                       AND d.date BETWEEN s.period_start AND s.period_end)"
                ),
            )
        } else {
            ("NULL".into(), String::new())
        };
    let mut statement = reader.prepare(&format!(
        "WITH active_days AS (
             SELECT DISTINCT e.account_code AS account, a.name AS account_name, t.currency AS currency,
                    substr(t.date, 1, 10) AS date
             FROM posted_transactions t JOIN entries e
               ON e.transaction_id = t.id AND e.company_slug = t.company_slug
             JOIN accounts a ON a.company_slug = e.company_slug AND a.code = e.account_code
             WHERE t.company_slug = ?1 AND a.type IN ('asset', 'liability')
               AND (?2 IS NULL OR e.account_code = ?2) AND (?3 IS NULL OR t.currency = ?3)
               AND substr(t.date, 1, 10) <= ?4 AND a.code NOT IN ({without_statements})
         )
         SELECT d.account, d.account_name, d.currency, d.date, {neighbor}
         FROM active_days d {uncovered}
         ORDER BY d.account, d.currency, d.date"
    ))?;
    let mut months = statement
        .query_map(params![company, account, currency, as_of], |row| {
            let period_end = cycle_end(row.get(3)?, row.get(4)?);
            Ok(UnreconciledMonth {
                account: row.get(0)?,
                account_name: row.get(1)?,
                currency: row.get(2)?,
                period_start: cycle_start(period_end),
                period_end,
            })
        })?
        .filter(|month| {
            month
                .as_ref()
                .map_or(true, |month| month.period_end < as_of)
        })
        .collect::<Result<Vec<_>, _>>()?;
    months.dedup_by(|next, kept| {
        next.period_end == kept.period_end
            && next.currency == kept.currency
            && next.account == kept.account
    });
    // The sort is stable, so accounts and currencies stay ordered within a date.
    months.sort_by_key(|month| Reverse(month.period_end));
    Ok(months)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{error::ErrorCode, output::json::EnvelopeError};

    #[test]
    fn monthly_cycles_follow_the_closing_day() -> Result<(), CliError> {
        let date = |raw: &str| raw.parse::<PeriodDate>().map(PeriodDate::date);
        for (day, neighbor, start, end) in [
            ("2026-02-10", None, "2026-02-01", "2026-02-28"),
            ("2026-02-10", Some("2026-01-31"), "2026-02-01", "2026-02-28"),
            ("2026-01-18", Some("2025-10-18"), "2025-12-19", "2026-01-18"),
            ("2026-12-19", Some("2026-10-18"), "2026-12-19", "2027-01-18"),
            ("2026-01-31", Some("2026-01-30"), "2026-02-01", "2026-02-28"),
        ] {
            let closing = cycle_end(date(day)?, neighbor.map(date).transpose()?);
            assert_eq!(closing, date(end)?, "{day} {neighbor:?}");
            assert_eq!(cycle_start(closing), date(start)?, "{day} {neighbor:?}");
        }
        Ok(())
    }

    #[test]
    fn envelope_error_preserves_statement_discrepancy_details() {
        let expected = StatementBalance(10_000, Currency::USD);
        let actual = StatementBalance(9_999, Currency::USD);
        let Err(error) = expected.check_ending(actual) else {
            panic!("different statement balances should produce an error");
        };

        let payload = EnvelopeError::from(&error);
        assert_eq!(payload.code, ErrorCode::StatementDiscrepancy);
        assert_eq!(payload.message, error.to_string());
        assert_eq!(
            payload.details,
            Some(serde_json::json!({
                "currency": "USD",
                "expected_ending_balance": 10000,
                "actual_ending_balance": 9999,
                "delta": 1,
            })),
        );
    }
}
