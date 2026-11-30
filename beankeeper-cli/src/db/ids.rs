//! Numeric ledger identifiers shared by `SQLite`, the terminal, and MCP.

use std::{borrow::Cow, fmt, num::NonZeroI64, str::FromStr};

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

use crate::error::CliError;

macro_rules! row_ids {
    ($($(#[$doc:meta])* $name:ident => $label:literal, $description:literal),+ $(,)?) => {$(
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(NonZeroI64);

        impl $name {
            /// Positive numeric identifier stored in `SQLite`.
            #[must_use]
            pub const fn get(self) -> i64 {
                self.0.get()
            }
        }

        impl TryFrom<i64> for $name {
            type Error = CliError;

            fn try_from(raw: i64) -> Result<Self, Self::Error> {
                match NonZeroI64::new(raw) {
                    Some(id) if raw > 0 => Ok(Self(id)),
                    _ => Err(CliError::Validation(concat!($label, " must be positive").into())),
                }
            }
        }

        impl FromStr for $name {
            type Err = CliError;

            fn from_str(raw: &str) -> Result<Self, Self::Err> {
                raw.parse::<i64>()
                    .map_err(|error| CliError::Validation(format!("invalid {}: {error}", $label)))?
                    .try_into()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_i64(self.get())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                Self::try_from(i64::deserialize(deserializer)?).map_err(de::Error::custom)
            }
        }

        impl JsonSchema for $name {
            fn schema_name() -> Cow<'static, str> {
                stringify!($name).into()
            }

            fn json_schema(_: &mut SchemaGenerator) -> Schema {
                json_schema!({"type": "integer", "format": "int64", "minimum": 1, "description": $description})
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                Self::try_from(value.as_i64()?)
                    .map_err(|error| FromSqlError::Other(Box::new(error)))
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(ToSqlOutput::from(self.get()))
            }
        }
    )+};
}

row_ids! {
    /// An immutable posted transaction identifier.
    TransactionId => "transaction ID",
        "Transaction ID: the positive integer returned when the transaction was posted and listed by txn_list and txn_show.",
    /// A transaction identifier used as the other side of a correlation.
    PartnerTransactionId => "partner transaction ID",
        "Transaction ID of the matching entry this transaction mirrors, as returned by txn_post or txn_list for that entry.",
    /// An entry identifier within a posted transaction.
    ///
    /// ```compile_fail
    /// use beankeeper_cli::db::ids::{EntryId, TransactionId};
    /// fn wrong_id(entry: EntryId) -> TransactionId { entry }
    /// ```
    EntryId => "entry ID",
        "Entry ID: one debit or credit line of a posted transaction, as shown by txn_show and txn_list.",
    /// An identifier for a clearing applied to a posted entry.
    ClearingId => "clearing ID",
        "Clearing ID returned by txn_clear.",
    /// A monthly budget row identifier.
    BudgetId => "budget ID",
        "Budget row ID listed by budget_list.",
    /// An attachment record identifier.
    AttachmentId => "attachment ID",
        "Attachment record ID shown by txn_show.",
    /// An audit log row identifier.
    AuditRowId => "audit row ID",
        "Audit log row ID listed by audit_log.",
    /// The audit row that anchors a company receipt.
    ReceiptId => "receipt ID",
        "Receipt ID: the positive integer returned by an audited change and listed by audit_receipts and changes_since.",
    /// A frozen statement batch awaiting or bearing owner approval.
    StatementBatchId => "statement batch ID",
        "Statement batch ID returned by ledger_setup_statement_preview.",
}

impl From<ReceiptId> for AuditRowId {
    fn from(id: ReceiptId) -> Self {
        Self(id.0)
    }
}

impl From<AuditRowId> for ReceiptId {
    fn from(id: AuditRowId) -> Self {
        Self(id.0)
    }
}

impl ReceiptId {
    pub(crate) fn predecessor(self) -> Option<AuditRowId> {
        NonZeroI64::new(self.get() - 1).map(AuditRowId)
    }
}

impl From<TransactionId> for PartnerTransactionId {
    fn from(id: TransactionId) -> Self {
        Self(id.0)
    }
}

#[cfg(test)]
pub(crate) fn fixture_id<T: TryFrom<i64, Error = CliError>>(id: i64) -> Result<T, CliError> {
    id.try_into()
}
