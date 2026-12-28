//! Bank and card statements read from a PDF.
//!
//! No bank's layout is built in. A row is a line that starts with a date and
//! prints an amount; headings, section titles, and signs give its direction.
//! The rows are then checked against the balances and totals the statement
//! prints. Whatever those cannot settle is refused, never guessed.

mod accounts;
mod amounts;
mod dates;
mod explain;
mod layout;
mod proof;
mod reader;
mod surroundings;
mod text;

use std::fmt;

use beankeeper::types::{AccountType, Currency, Money};
use chrono::NaiveDate;
use serde::{Serialize, Serializer};

use self::{reader::Reader, text::Document};
use super::reference::TransactionReference;
use crate::error::CliError;
use crate::output::amounts::{OptionalMoneyField, format_money_grouped};

/// The first bytes of every PDF file.
pub(crate) const SIGNATURE: &[u8] = b"%PDF-";
/// Unread lines an error message quotes before it only counts them.
const QUOTED_LINES: usize = 10;

/// PDF statement errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PdfStatementError {
    /// The file is not a PDF or is damaged.
    Unreadable,
    /// The PDF needs a password to open.
    PasswordProtected,
    /// The PDF has pictures of pages instead of text.
    NoText,
    /// No line has both a date and an amount.
    NoTransactions,
    /// The account is not one a bank or card statement can describe.
    AccountType { code: String },
    /// The currency prints whole numbers, which look like any other number.
    Currency(Currency),
    /// Numeric dates could be day first or month first.
    AmbiguousDates,
    /// The requested reference heading is not in the statement.
    ReferenceHeading { name: String },
    /// Two rows print the same reference.
    DuplicateReference { reference: String },
    /// The rows of several accounts would post to one.
    SeveralAccounts { accounts: String },
    /// The account the caller chose is not in the statement.
    UnknownAccount { wanted: String, accounts: String },
    /// The rows could not be shown to be complete.
    Incomplete { check: Box<StatementCheck> },
}

impl fmt::Display for PdfStatementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable => f.write_str("the file is not a readable PDF"),
            Self::PasswordProtected => f.write_str(
                "the PDF is password protected; save a copy without a password and import that",
            ),
            Self::NoText => f.write_str(
                "the PDF contains no text, so it is probably a scan; download the statement from the bank as PDF, CSV, or OFX",
            ),
            Self::NoTransactions => f.write_str(
                "no transactions were found in the PDF: no line starts with a date and has an amount",
            ),
            Self::AccountType { code } => write!(
                f,
                "statement account '{code}' must be an asset or liability"
            ),
            Self::Currency(currency) => write!(
                f,
                "PDF statements in {currency} are not supported because its amounts have no decimal places"
            ),
            Self::AmbiguousDates => f.write_str(
                "the statement's dates could be day first or month first; set the date format (--date-format), for example '%d/%m/%Y'",
            ),
            Self::ReferenceHeading { name } => {
                write!(f, "PDF heading '{name}' not found")
            }
            Self::DuplicateReference { reference } => write!(
                f,
                "reference '{reference}' appears on more than one row of the PDF; import without a reference column (--reference-col)"
            ),
            Self::SeveralAccounts { accounts } => write!(
                f,
                "the PDF holds more than one account: {accounts}; choose one by its number or last digits (--statement-account)"
            ),
            Self::UnknownAccount { wanted, accounts } if accounts.is_empty() => write!(
                f,
                "account '{wanted}' was not found because the PDF names no account above its rows"
            ),
            Self::UnknownAccount { wanted, accounts } => write!(
                f,
                "account '{wanted}' was not found in the PDF, which holds: {accounts}"
            ),
            Self::Incomplete { check } => write!(
                f,
                "the PDF statement was not imported because its rows could not be verified. {check}"
            ),
        }
    }
}

impl std::error::Error for PdfStatementError {}

impl From<PdfStatementError> for CliError {
    fn from(error: PdfStatementError) -> Self {
        Self::Validation(error.to_string())
    }
}

/// How to read one statement.
pub(crate) struct ReadOptions<'a> {
    pub(crate) account: (&'a str, AccountType),
    pub(crate) currency: Currency,
    pub(crate) date_format: &'a str,
    pub(crate) reference: Option<&'a str>,
    /// Whether an unmarked positive amount is money into the account.
    pub(crate) positive_is_inflow: bool,
    /// Whether the caller chose that meaning instead of leaving the default.
    pub(crate) positive_is_certain: bool,
    /// The account to read when the statement covers several.
    pub(crate) statement_account: Option<&'a str>,
}

/// One transaction of a statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatementRow {
    pub(crate) date: NaiveDate,
    pub(crate) description: String,
    /// Signed minor units; positive is money into the account.
    pub(crate) amount: i64,
    pub(crate) reference: Option<TransactionReference>,
}

/// The rows of a statement and what is known about their completeness.
#[derive(Debug)]
pub(crate) struct PdfStatement {
    rows: Vec<StatementRow>,
    check: StatementCheck,
}

impl PdfStatement {
    /// Read every transaction in a PDF statement for one account.
    ///
    /// # Errors
    ///
    /// Returns [`PdfStatementError`] when the PDF has no readable transactions.
    pub(crate) fn read(bytes: &[u8], options: &ReadOptions<'_>) -> Result<Self, PdfStatementError> {
        let (code, account_type) = options.account;
        let owed = match account_type {
            AccountType::Asset => false,
            AccountType::Liability => true,
            _ => {
                return Err(PdfStatementError::AccountType {
                    code: code.to_owned(),
                });
            }
        };
        if options.currency.minor_units() == 0 {
            return Err(PdfStatementError::Currency(options.currency));
        }
        let document = Document::try_from(bytes)?;
        if document.pages.iter().all(|page| page.lines.is_empty()) {
            return Err(PdfStatementError::NoText);
        }
        Reader::new(&document, options)?
            .read(&document)?
            .settle(options, owed)
    }

    /// The rows and their proof, once the printed balances show none is missing.
    ///
    /// # Errors
    ///
    /// Returns [`PdfStatementError::Incomplete`] with every problem found.
    pub(crate) fn verified(self) -> Result<(Vec<StatementRow>, StatementCheck), PdfStatementError> {
        if self.check.is_complete() {
            Ok((self.rows, self.check))
        } else {
            Err(PdfStatementError::Incomplete {
                check: Box::new(self.check),
            })
        }
    }

    /// The rows with a report of what could not be verified, for a preview only.
    pub(crate) fn unverified(self) -> (Vec<StatementRow>, StatementCheck) {
        (self.rows, self.check)
    }
}

/// Whether the rows account for the change between the printed balances.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BalanceStatus {
    /// The opening balance and the rows add up to the closing balance.
    Matched,
    /// They do not add up.
    Mismatched,
    /// The statement's opening or closing balance was not found.
    NotFound,
}

/// A statement line that was not imported, but has an amount or is in doubt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct UnreadLine {
    page: usize,
    text: String,
    /// Why the line stops the import.
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<&'static str>,
}

/// An account of the same statement that was not imported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct OtherAccount {
    account: String,
    rows: usize,
}

/// Evidence that a PDF statement was read completely, or what is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementCheck {
    balance_check: BalanceStatus,
    opening: Option<Money>,
    closing: Option<Money>,
    /// The closing balance the opening balance and the rows add up to.
    expected: Option<Money>,
    /// The balances match once every unmarked amount changes direction.
    reversed: bool,
    /// Doubts that matching balances do not remove.
    problems: Vec<String>,
    /// Lines with an amount that are not rows, such as totals.
    unread_lines: Vec<UnreadLine>,
    /// The account the rows belong to, when the statement names it.
    account: Option<String>,
    other_accounts: Vec<OtherAccount>,
}

impl Serialize for StatementCheck {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Wire<'a> {
            balance_check: BalanceStatus,
            #[serde(flatten)]
            opening: OptionalMoneyField,
            #[serde(flatten)]
            closing: OptionalMoneyField,
            problems: &'a [String],
            unread_lines: &'a [UnreadLine],
            account: Option<&'a str>,
            other_accounts: &'a [OtherAccount],
        }
        Wire {
            balance_check: self.balance_check,
            opening: OptionalMoneyField("opening_balance", self.opening),
            closing: OptionalMoneyField("closing_balance", self.closing),
            problems: &self.problems,
            unread_lines: &self.unread_lines,
            account: self.account.as_deref(),
            other_accounts: &self.other_accounts,
        }
        .serialize(serializer)
    }
}

impl StatementCheck {
    const fn is_matched(&self) -> bool {
        matches!(self.balance_check, BalanceStatus::Matched)
    }

    fn is_complete(&self) -> bool {
        self.is_matched()
            && self.problems.is_empty()
            && self.unread_lines.iter().all(|line| line.problem.is_none())
    }
}

impl fmt::Display for StatementCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let money = |money: Option<Money>| money.map(format_money_grouped).unwrap_or_default();
        match self.balance_check {
            BalanceStatus::Matched => write!(
                f,
                "The rows match the statement's opening balance {} and closing balance {}.",
                money(self.opening),
                money(self.closing)
            )?,
            BalanceStatus::Mismatched => {
                write!(
                    f,
                    "The opening balance {} and the rows add up to {}, but the statement's closing balance is {}.",
                    money(self.opening),
                    money(self.expected),
                    money(self.closing)
                )?;
                if self.reversed {
                    f.write_str(
                        " They match when positive amounts mean the opposite; change what positive means (--positive-amount).",
                    )?;
                }
            }
            BalanceStatus::NotFound => f.write_str(
                "The statement's opening and closing balances were not both found, so missing rows could not be ruled out.",
            )?,
        }
        for problem in &self.problems {
            write!(f, "\n{problem}")?;
        }
        for other in &self.other_accounts {
            write!(
                f,
                "\nNot imported: {} rows of the {}.",
                other.rows, other.account
            )?;
        }
        // Totals explain nothing once the balances match.
        let mut lines = self
            .unread_lines
            .iter()
            .filter(|line| line.problem.is_some() || !self.is_matched())
            .collect::<Vec<_>>();
        lines.sort_by_key(|line| line.problem.is_none());
        if lines.is_empty() {
            return Ok(());
        }
        f.write_str("\nLines that were not read as transactions:")?;
        for line in lines.iter().take(QUOTED_LINES) {
            write!(f, "\n  page {}: {}", line.page, line.text)?;
            if let Some(problem) = line.problem {
                write!(f, " ({problem})")?;
            }
        }
        if let Some(more) = lines
            .len()
            .checked_sub(QUOTED_LINES)
            .filter(|&more| more > 0)
        {
            write!(f, "\n  and {more} more")?;
        }
        Ok(())
    }
}
