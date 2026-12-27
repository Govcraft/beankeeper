//! # Beankeeper
//!
//! Idiomatic, ergonomic library of primitives for professional double-entry accounting.
//!
//! ## Core Invariant
//!
//! Every [`core::Transaction`] enforces the fundamental accounting equation:
//! **total debits must equal total credits**.
//!
//! ## Quick Start
//!
//! ```
//! use beankeeper::prelude::*;
//!
//! // Create accounts
//! let cash = Account::new(
//!     AccountCode::new("1000").unwrap(),
//!     "Cash",
//!     AccountType::Asset,
//! );
//! let revenue = Account::new(
//!     AccountCode::new("4000").unwrap(),
//!     "Sales Revenue",
//!     AccountType::Revenue,
//! );
//!
//! // Build a balanced transaction
//! let txn = JournalEntry::new(
//!         NaiveDate::from_ymd_opt(2024, 1, 15).unwrap(),
//!         "Sale of goods",
//!         Currency::USD,
//!     )
//!     .debit(&cash, Amount::new(500_00))
//!     .unwrap()
//!     .credit(&revenue, Amount::new(500_00))
//!     .unwrap()
//!     .post()
//!     .unwrap();
//!
//! assert_eq!(txn.description(), "Sale of goods");
//! ```
//!
//! ## Crate Structure
//!
//! - [`types`] — Fundamental accounting types (amounts, currencies, accounts, entries)
//! - [`core`] — Transaction building, validation, and the general ledger
//! - [`reporting`] — Trial balances and account balance summaries
//! - [`error`] — Top-level error type aggregating all domain errors

#[cfg(any(feature = "serde", feature = "rusqlite"))]
mod codecs;

pub mod core;
pub mod error;
pub mod loan;
pub mod reporting;
pub mod types;

/// Convenience re-exports for common usage.
pub mod prelude {
    pub use chrono::NaiveDate;

    pub use crate::core::{
        Frequency, InvestmentError, JournalEntry, Ledger, LotMethod, PositiveQuantity, Quantity,
        RecurrenceError, Transaction, TransactionError, allocate_cost, market_value,
        occurrence_date,
    };
    pub use crate::error::BeanError;
    pub use crate::loan::{
        AmortizationSchedule, AnnualRate, LenderPayment, LoanError, LoanPayment, LoanTerm,
        LoanTerms,
    };
    pub use crate::reporting::{AccountBalance, TrialBalance};
    pub use crate::types::{
        Account, AccountClassification, AccountCode, AccountCodeError, AccountType,
        AccountTypeError, Amount, AmountError, CashClass, CashClassError, ClearedEntry, Currency,
        CurrencyError, DebitCreditError, DebitOrCredit, DocumentType, DocumentTypeError, Entry,
        EntryError, IdempotencyKey, IdempotencyKeyError, Money, MoneyError, NonAssetCash,
        NonNegativeMoney, PositiveMoney, Sha256Hex, Sha256HexError, SourceDocument,
        SourceDocumentError,
    };
}
