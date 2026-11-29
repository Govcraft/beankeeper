//! Validation for the ledger's user-supplied idempotency reference.

use std::{fmt, str::FromStr};

use serde::{Deserialize, Serialize};

use crate::error::CliError;

/// The original nonempty reference, trimmed once for storage and lookup.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TransactionReference(Box<str>);

impl TransactionReference {
    /// Return the normalized reference used for retries and lookups.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TransactionReference {
    type Error = EmptyReference;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}

impl From<TransactionReference> for String {
    fn from(reference: TransactionReference) -> Self {
        reference.0.into_string()
    }
}

impl fmt::Display for TransactionReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, PartialEq, Eq)]
/// A reference is empty after trimming surrounding whitespace.
pub struct EmptyReference;

impl fmt::Display for EmptyReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("reference must not be empty")
    }
}

impl std::error::Error for EmptyReference {}

impl From<EmptyReference> for CliError {
    fn from(error: EmptyReference) -> Self {
        Self::Validation(error.to_string())
    }
}

/// Prefix reserved for the explicit transaction-ID form of a settlement link,
/// `txn:<id>`, matched without regard to ASCII case after trimming.
///
/// New transaction references may not start with it, so `"txn:122"` in a link
/// can never also be a reference created from this release on. Existing
/// stored references are left alone and remain selectable.
pub const RESERVED_PREFIX: &str = "txn:";

/// Whether `reference` starts with [`RESERVED_PREFIX`] (any ASCII case,
/// after trimming surrounding whitespace).
#[must_use]
pub fn is_reserved(reference: &str) -> bool {
    reference
        .trim()
        .get(..RESERVED_PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(RESERVED_PREFIX))
}

/// A new transaction reference starts with [`RESERVED_PREFIX`].
#[derive(Debug, PartialEq, Eq)]
pub struct ReservedReference(Box<str>);

impl fmt::Display for ReservedReference {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "reference '{}' starts with the reserved prefix '{RESERVED_PREFIX}', which \
             settlement links use for transaction IDs; choose a reference that does not \
             start with '{RESERVED_PREFIX}'",
            self.0
        )
    }
}

impl std::error::Error for ReservedReference {}

impl From<ReservedReference> for CliError {
    fn from(error: ReservedReference) -> Self {
        Self::Validation(error.to_string())
    }
}

/// Accept `reference` for a new transaction, refusing the reserved prefix.
///
/// # Errors
///
/// Returns [`ReservedReference`] when the reference starts with
/// [`RESERVED_PREFIX`] in any ASCII case.
pub fn check_new(reference: &str) -> Result<(), ReservedReference> {
    if is_reserved(reference) {
        Err(ReservedReference(reference.trim().into()))
    } else {
        Ok(())
    }
}

impl FromStr for TransactionReference {
    type Err = EmptyReference;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.is_empty() {
            return Err(EmptyReference);
        }
        // Existing ledger references are part of the public wire format.
        // Retaining the original key preserves retries and reference lookups.
        Ok(Self(value.into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_references_round_trip_after_trimming() -> Result<(), EmptyReference> {
        let reference: TransactionReference = "  RENT-2026-03  ".parse()?;
        assert_eq!(reference.as_str(), "RENT-2026-03");
        Ok(())
    }

    #[test]
    fn only_the_txn_prefix_in_any_case_is_reserved() {
        for reserved in ["txn:122", "TXN:INV-5", " Txn:", "tXn:abc"] {
            assert!(is_reserved(reserved), "{reserved:?}");
            assert!(check_new(reserved).is_err(), "{reserved:?}");
        }
        for allowed in [
            "txn",
            "txn-122",
            "INV-txn:5",
            "#122",
            "122",
            "tx:1",
            "ｔxn:1",
        ] {
            assert!(!is_reserved(allowed), "{allowed:?}");
            assert_eq!(check_new(allowed), Ok(()), "{allowed:?}");
        }
    }

    #[test]
    fn reserved_reference_error_names_the_prefix() {
        let error = check_new(" TXN:7 ").err().map(|e| e.to_string());
        assert_eq!(
            error.as_deref(),
            Some(
                "reference 'TXN:7' starts with the reserved prefix 'txn:', which settlement \
                 links use for transaction IDs; choose a reference that does not start with \
                 'txn:'"
            )
        );
    }

    #[test]
    fn empty_and_whitespace_only_references_are_invalid() {
        for reference in ["", "   "] {
            assert_eq!(
                reference.parse::<TransactionReference>(),
                Err(EmptyReference)
            );
        }
    }
}
