//! Building blocks shared by the recorded tax facts of owner basis and passive
//! losses: tax years, keys, exact cents and posted activity.
//!
//! Each feature stores one setup per company and one set of facts per year.
//! [`super::audit::tax_facts`] keeps both in the audit history.

pub(in crate::db) mod cents;
pub(in crate::db) mod ledger;
pub mod lines;

use std::{collections::BTreeMap, fmt, str::FromStr};

use beankeeper::types::{AccountCode, AccountType};
use chrono::NaiveDate;
use rusqlite::params;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{companies::Company, ids::TransactionId};
use crate::error::CliError;
use cents::MAX_MINOR;

pub(in crate::db) fn invalid(message: impl Into<String>) -> CliError {
    CliError::Validation(message.into())
}

pub(in crate::db) fn require_amount(amount: i64, minimum: i64, name: &str) -> Result<(), CliError> {
    if (minimum..=MAX_MINOR).contains(&amount) {
        return Ok(());
    }
    Err(invalid(if minimum < 0 {
        format!("{name} is outside the supported range")
    } else {
        format!("{name} must be zero or more cents, within the supported range")
    }))
}

pub(in crate::db) fn require_text(text: &str, name: &str) -> Result<(), CliError> {
    if text.trim().is_empty() || text.chars().count() > 200 || text.chars().any(char::is_control) {
        return Err(invalid(format!(
            "{name} must be 1 to 200 printable characters"
        )));
    }
    Ok(())
}

/// Calendar tax year whose rules were checked against IRS sources: 2025 or
/// 2026.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "u16", into = "u16")]
pub struct FactYear(#[schemars(range(min = 2025, max = 2026))] u16);

impl FactYear {
    pub(in crate::db) const LAST: u16 = 2026;

    /// First and last day of the calendar tax year.
    pub(in crate::db) fn range(self) -> Result<(NaiveDate, NaiveDate), CliError> {
        let year = i32::from(self.0);
        NaiveDate::from_ymd_opt(year, 1, 1)
            .zip(NaiveDate::from_ymd_opt(year, 12, 31))
            .ok_or_else(|| invalid("tax year is outside the calendar range"))
    }

    /// Every supported year from this one through `last`.
    pub(in crate::db) fn through(self, last: Self) -> impl Iterator<Item = Self> {
        (self.0..=last.0).map(Self)
    }
}

impl TryFrom<u16> for FactYear {
    type Error = CliError;

    fn try_from(raw: u16) -> Result<Self, Self::Error> {
        if (2025..=Self::LAST).contains(&raw) {
            Ok(Self(raw))
        } else {
            Err(invalid(format!(
                "tax worksheets support tax years 2025 and 2026, not {raw}"
            )))
        }
    }
}

impl From<FactYear> for u16 {
    fn from(year: FactYear) -> Self {
        year.0
    }
}

impl FromStr for FactYear {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.parse::<u16>()
            .map_err(|_| invalid("tax year must be four digits"))?
            .try_into()
    }
}

impl fmt::Display for FactYear {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Short lowercase key you choose, such as alice or note-1: 1 to 40 letters,
/// digits or hyphens, starting with a letter or digit.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct FactKey(String);

impl TryFrom<String> for FactKey {
    type Error = CliError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        let valid = (1..=40).contains(&raw.len())
            && !raw.starts_with('-')
            && raw
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
        if valid {
            Ok(Self(raw))
        } else {
            Err(invalid(format!(
                "key {raw:?} must be 1 to 40 lowercase letters, digits or hyphens"
            )))
        }
    }
}

impl From<FactKey> for String {
    fn from(key: FactKey) -> Self {
        key.0
    }
}

impl fmt::Display for FactKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// A company's account codes with their types.
pub(in crate::db) struct Chart(BTreeMap<AccountCode, AccountType>);

impl Chart {
    pub(in crate::db) fn read(company: &Company<'_>) -> Result<Self, CliError> {
        let mut query = company
            .read()
            .prepare("SELECT code,type FROM accounts WHERE company_slug=?1")?;
        let rows = query.query_map([company.slug()], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(Self(rows.collect::<rusqlite::Result<_>>()?))
    }

    /// Refuse an account that is missing or has another type.
    pub(in crate::db) fn require(
        &self,
        account: &AccountCode,
        allowed: &[AccountType],
    ) -> Result<(), CliError> {
        let kind = self
            .0
            .get(account)
            .ok_or_else(|| invalid(format!("account {account} does not exist")))?;
        if allowed.contains(kind) {
            return Ok(());
        }
        let allowed: Vec<&str> = allowed.iter().map(|kind| kind.code()).collect();
        Err(invalid(format!(
            "account {account} is a {} account; this use needs {}",
            kind.code(),
            allowed.join(" or ")
        )))
    }
}

/// Refuse excluded transactions that this company never posted.
pub(in crate::db) fn require_posted(
    company: &Company<'_>,
    excluded: &[TransactionId],
) -> Result<(), CliError> {
    for id in excluded {
        let posted: bool = company.read().query_row(
            "SELECT EXISTS(SELECT 1 FROM posted_transactions WHERE company_slug=?1 AND id=?2)",
            params![company.slug(), id],
            |row| row.get(0),
        )?;
        if !posted {
            return Err(invalid(format!(
                "excluded transaction {id} is not a posted transaction of this company"
            )));
        }
    }
    Ok(())
}
