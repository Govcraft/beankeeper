//! Bank and card statements read from a PDF.
//!
//! No bank's layout is built in. A row is a line that starts with a date and
//! prints an amount; headings, section titles, and signs give its direction.
//! The rows are then checked against the opening and closing balances the
//! statement prints, so a row that was missed or misread cannot pass unnoticed.

mod amounts;
mod dates;
mod layout;
mod text;

use std::collections::HashSet;
use std::fmt::{self, Write as _};

use beankeeper::types::{AccountType, Currency, Money};
use chrono::NaiveDate;
use serde::{Serialize, Serializer};

use self::{
    amounts::{Mark, PrintedAmount},
    dates::{DateFormats, PrintedDate},
    layout::{BalanceKind, ColumnKind, Flow, Header},
    text::{Document, Line, Word},
};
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
            .finish(owed)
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

    /// The rows with a report of what could not be verified.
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

/// A statement line that has an amount but was not imported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct UnreadLine {
    page: usize,
    text: String,
    /// Why a line that looks like a transaction could not be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    problem: Option<&'static str>,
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
    /// Lines with an amount that are not rows, such as totals.
    unread_lines: Vec<UnreadLine>,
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
            unread_lines: &'a [UnreadLine],
        }
        Wire {
            balance_check: self.balance_check,
            opening: OptionalMoneyField("opening_balance", self.opening),
            closing: OptionalMoneyField("closing_balance", self.closing),
            unread_lines: &self.unread_lines,
        }
        .serialize(serializer)
    }
}

impl StatementCheck {
    const fn is_matched(&self) -> bool {
        matches!(self.balance_check, BalanceStatus::Matched)
    }

    fn is_complete(&self) -> bool {
        self.is_matched() && self.unread_lines.iter().all(|line| line.problem.is_none())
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
        // Totals explain nothing once the balances match.
        let lines = self
            .unread_lines
            .iter()
            .filter(|line| line.problem.is_some() || !self.is_matched())
            .collect::<Vec<_>>();
        if lines.is_empty() {
            return Ok(());
        }
        f.write_str(" Lines with amounts that were not read as transactions:")?;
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

/// A row's movement before the whole statement settles what its sign means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Movement {
    /// The column gives the direction.
    Moved(Flow, i64),
    /// The sign, mark, or section gives the direction.
    Signed {
        minor: i64,
        mark: Option<Mark>,
        section: Option<Flow>,
    },
}

struct ReadRow {
    date: NaiveDate,
    description: String,
    movement: Movement,
    reference: Option<TransactionReference>,
}

/// The line a wrapped description may continue below.
#[derive(Clone, Copy)]
struct LastRow {
    description_left: f64,
    baseline: f64,
}

struct Reader<'a> {
    options: &'a ReadOptions<'a>,
    formats: DateFormats,
    period_end: Option<NaiveDate>,
    header: Option<Header>,
    reference_found: bool,
    section: Option<Flow>,
    last_row: Option<LastRow>,
    rows: Vec<ReadRow>,
    opening: Option<PrintedAmount>,
    closing: Option<PrintedAmount>,
    unread: Vec<UnreadLine>,
}

impl<'a> Reader<'a> {
    fn new(document: &Document, options: &'a ReadOptions<'a>) -> Result<Self, PdfStatementError> {
        let lines = || document.pages.iter().flat_map(|page| &page.lines);
        let starts = lines()
            .filter(|line| !amounts::read(&line.words, options.currency).is_empty())
            .flat_map(|line| date_starts(&line.words));
        let formats = DateFormats::detect(options.date_format, options.currency, starts)?;
        let period_end = lines()
            .find_map(|line| formats.period_end(&line.words))
            .or_else(|| lines().find_map(|line| formats.statement_date(&line.words)));
        Ok(Self {
            options,
            formats,
            period_end,
            header: None,
            reference_found: false,
            section: None,
            last_row: None,
            rows: Vec::new(),
            opening: None,
            closing: None,
            unread: Vec::new(),
        })
    }

    fn read(mut self, document: &Document) -> Result<Self, PdfStatementError> {
        if document.unsupported_font {
            self.unread.push(UnreadLine {
                page: 1,
                text: "(the whole document)".into(),
                problem: Some("some text uses a font that cannot be read"),
            });
        }
        for page in &document.pages {
            self.last_row = None;
            if page.lines.is_empty() && page.has_image {
                self.unread.push(UnreadLine {
                    page: page.number,
                    text: "(the whole page)".into(),
                    problem: Some("it is a picture without text"),
                });
            }
            for line in &page.lines {
                self.read_line(page.number, line);
            }
        }
        if self.rows.is_empty() && self.unread.iter().all(|line| line.problem.is_none()) {
            return Err(PdfStatementError::NoTransactions);
        }
        if let Some(name) = self.options.reference.filter(|_| !self.reference_found) {
            return Err(PdfStatementError::ReferenceHeading { name: name.into() });
        }
        Ok(self)
    }

    fn read_line(&mut self, page: usize, line: &Line) {
        if let Some(header) = Header::read(line, self.options.reference) {
            self.reference_found |= header.has_reference();
            self.header = Some(header);
            self.last_row = None;
            return;
        }
        let amounts = amounts::read(&line.words, self.options.currency);
        if amounts.is_empty() {
            if line.has_undecoded_text() && self.row_start(line).is_some() {
                self.unread.push(UnreadLine {
                    page,
                    text: line.text(),
                    problem: Some("it has characters that cannot be decoded"),
                });
            }
            self.read_text(line);
            return;
        }
        self.last_row = None;
        let Some((start, date)) = self.row_start(line) else {
            self.read_summary(page, line, &amounts);
            return;
        };
        let mut body = start + date.words;
        // Many statements print the posting date beside the transaction date.
        if let Some(posted) = self.formats.read(&line.words[body..]) {
            body += posted.words;
        }
        let problem = match self.read_row(line, start, body, &amounts) {
            Ok(Outcome::Row(row)) => match date.resolve(self.period_end) {
                Some(date) => {
                    self.last_row = line.words.get(body).map(|word| LastRow {
                        description_left: word.left,
                        baseline: line.baseline,
                    });
                    self.rows.push(ReadRow { date, ..row });
                    return;
                }
                None => Some("its date has no year and the statement period was not found"),
            },
            Ok(Outcome::Balance(kind, amount)) => {
                self.note_balance(kind, amount);
                return;
            }
            Ok(Outcome::Other) => None,
            Err(problem) => Some(problem),
        };
        self.unread.push(UnreadLine {
            page,
            text: line.text(),
            problem,
        });
    }

    /// The first word of the date that starts a row, and the date.
    fn row_start(&self, line: &Line) -> Option<(usize, PrintedDate)> {
        date_starts(&line.words)
            .enumerate()
            .find_map(|(start, words)| Some((start, self.formats.read(words)?)))
    }

    /// Read the parts of a dated line. `body` is the first word after its dates.
    fn read_row(
        &self,
        line: &Line,
        start: usize,
        body: usize,
        amounts: &[PrintedAmount],
    ) -> Result<Outcome, &'static str> {
        let amounts = &amounts[amounts.partition_point(|amount| amount.words.start < body)..];
        let trailing = trailing_amounts(&line.words, amounts);
        let (columns, printed) = match (trailing, amounts) {
            // Some banks print the amount before the description.
            ([], [only]) => (vec![ColumnKind::Amount], std::slice::from_ref(only)),
            ([], _) => return Err("its amount is not at the end of the line"),
            (trailing, _) => match &self.header {
                Some(header) => {
                    let columns = header
                        .assign(trailing)
                        .ok_or("its amounts do not line up with the headings")?;
                    let extra = trailing.len() - columns.len();
                    (columns, &trailing[extra..])
                }
                None => match trailing {
                    [_] => (vec![ColumnKind::Amount], trailing),
                    [_, _] => (vec![ColumnKind::Amount, ColumnKind::Balance], trailing),
                    _ => return Err("it has more amounts than an amount and a balance"),
                },
            },
        };
        let (Some(first), Some(last)) = (printed.first(), printed.last()) else {
            return Err("it has no amount");
        };
        let mut words = line.words[body..first.words.start].to_vec();
        if trailing.is_empty() {
            words.extend_from_slice(&line.words[last.words.end..]);
        }
        if let Some(kind) = layout::dated_balance(&words) {
            return Ok(Outcome::Balance(kind, last.clone()));
        }
        let leading = &line.words[..start];
        if self.has_second_entry(&words) {
            return if leading.is_empty() && !has_letters(&words) {
                Ok(Outcome::Other)
            } else {
                Err("it holds more than one entry")
            };
        }
        let (reference, description) = self.header.as_ref().map_or_else(
            || (String::new(), text::join(&words)),
            |header| header.split_reference(leading, &words),
        );
        let description = match (description.as_str(), leading) {
            ("", []) => return Ok(Outcome::Other),
            // A paid check is listed by its number alone.
            ("", [number, ..]) => format!("Check {}", number.text),
            _ => description,
        };
        let movement = self.movement(&columns, printed)?;
        let reference = match reference.as_str() {
            "" => None,
            reference => {
                super::reference::check_new(reference)
                    .map_err(|_| "its reference starts with the reserved prefix 'txn:'")?;
                Some(
                    reference
                        .parse()
                        .map_err(|_| "its reference cannot be used")?,
                )
            }
        };
        Ok(Outcome::Row(ReadRow {
            // The caller replaces the date once the year is known.
            date: NaiveDate::MIN,
            description,
            movement,
            reference,
        }))
    }

    /// The row's single movement, ignoring its running balance and empty columns.
    fn movement(
        &self,
        columns: &[ColumnKind],
        printed: &[PrintedAmount],
    ) -> Result<Movement, &'static str> {
        let moved = columns
            .iter()
            .zip(printed)
            .filter(|(kind, _)| **kind != ColumnKind::Balance)
            .collect::<Vec<_>>();
        let nonzero = moved.iter().filter(|(_, amount)| amount.minor != 0);
        let (kind, amount) = match nonzero.collect::<Vec<_>>()[..] {
            [only] => *only,
            [] => *moved.first().ok_or("it has a balance but no amount")?,
            _ => return Err("it has amounts in more than one column"),
        };
        Ok(match kind {
            ColumnKind::Moved(flow) => Movement::Moved(*flow, amount.minor),
            ColumnKind::Amount | ColumnKind::Balance => Movement::Signed {
                minor: amount.minor,
                mark: amount.mark,
                section: self.section,
            },
        })
    }

    /// Whether the words hold an amount followed by another date, as in a
    /// table of daily balances or checks printed side by side.
    fn has_second_entry(&self, words: &[Word]) -> bool {
        amounts::read(words, self.options.currency)
            .iter()
            .any(|amount| {
                date_starts(&words[amount.words.end..])
                    .any(|words| self.formats.read(words).is_some())
            })
    }

    /// Read a line without amounts: a period, a section, or a wrapped description.
    fn read_text(&mut self, line: &Line) {
        let left = line.words.first().map_or(0.0, |word| word.left);
        if let (Some(last), Some(row)) = (self.last_row, self.rows.last_mut())
            && (left - last.description_left).abs() < line.height
            && line.baseline - last.baseline < line.height * 1.8
            && has_letters(&line.words)
        {
            let _ = write!(row.description, " {}", line.text());
            self.last_row = Some(LastRow {
                baseline: line.baseline,
                ..last
            });
            return;
        }
        self.last_row = None;
        if let Some(end) = self.formats.period_end(&line.words) {
            self.period_end = Some(end);
        }
        if let Some(section) = layout::section(&line.words) {
            self.section = section.flow();
        }
    }

    fn read_summary(&mut self, page: usize, line: &Line, amounts: &[PrintedAmount]) {
        let balances = layout::balances(&line.words, amounts);
        if balances.is_empty() {
            self.unread.push(UnreadLine {
                page,
                text: line.text(),
                problem: None,
            });
        }
        for (kind, amount) in balances {
            self.note_balance(kind, amount.clone());
        }
    }

    /// Keep the first opening and the last closing balance, so a file with
    /// several consecutive statements is checked from end to end.
    fn note_balance(&mut self, kind: BalanceKind, amount: PrintedAmount) {
        match kind {
            BalanceKind::Opening => {
                self.opening.get_or_insert(amount);
            }
            BalanceKind::Closing => self.closing = Some(amount),
        }
    }

    fn finish(self, owed: bool) -> Result<PdfStatement, PdfStatementError> {
        let signs = Signs::of(&self.rows, self.options.positive_is_inflow);
        let mut references = HashSet::new();
        let rows = self
            .rows
            .into_iter()
            .map(|row| {
                if let Some(reference) = &row.reference
                    && !references.insert(reference.clone())
                {
                    return Err(PdfStatementError::DuplicateReference {
                        reference: reference.to_string(),
                    });
                }
                Ok(StatementRow {
                    date: row.date,
                    amount: signs.inflow(row.movement),
                    description: row.description,
                    reference: row.reference,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let money = |minor| Money::from_minor(minor, self.options.currency);
        // A card's balance grows when money goes out.
        let direction = if owed { -1 } else { 1 };
        let net = direction * rows.iter().map(|row| i128::from(row.amount)).sum::<i128>();
        let opening = self.opening.as_ref().map(|amount| balance(amount, owed));
        let closing = self.closing.as_ref().map(|amount| balance(amount, owed));
        let (balance_check, reversed) = match (opening, closing) {
            (Some(opening), Some(closing)) if opening + net == closing => {
                (BalanceStatus::Matched, false)
            }
            (Some(opening), Some(closing)) => (BalanceStatus::Mismatched, opening - net == closing),
            _ => (BalanceStatus::NotFound, false),
        };
        Ok(PdfStatement {
            rows,
            check: StatementCheck {
                balance_check,
                opening: opening.map(money),
                closing: closing.map(money),
                expected: opening.map(|opening| money(opening + net)),
                reversed,
                unread_lines: self.unread,
            },
        })
    }
}

/// What a dated line turned out to be.
enum Outcome {
    Row(ReadRow),
    Balance(BalanceKind, PrintedAmount),
    /// Dates and amounts without a description, such as daily balances.
    Other,
}

/// How the statement as a whole prints the direction of its amounts.
struct Signs {
    /// Some amount carries a minus sign, so an unsigned one is positive.
    signed: bool,
    /// The direction of unmarked rows when the bank marks only the other one.
    unmarked: Option<Flow>,
    positive_is_inflow: bool,
}

impl Signs {
    fn of(rows: &[ReadRow], positive_is_inflow: bool) -> Self {
        let has = |test: fn(i64, Option<Mark>) -> bool| {
            rows.iter().any(|row| match row.movement {
                Movement::Signed { minor, mark, .. } => test(minor, mark),
                Movement::Moved(..) => false,
            })
        };
        let marks = (
            has(|_, mark| mark == Some(Mark::Credit)),
            has(|_, mark| mark == Some(Mark::Debit)),
        );
        Self {
            signed: has(|minor, mark| minor < 0 && mark.is_none()),
            unmarked: match marks {
                (true, false) => Some(Flow::Out),
                (false, true) => Some(Flow::In),
                _ => None,
            },
            positive_is_inflow,
        }
    }

    /// Signed minor units, where positive is money into the account.
    fn inflow(&self, movement: Movement) -> i64 {
        let toward = |flow, minor: i64| match flow {
            Flow::In => minor.abs(),
            Flow::Out => -minor.abs(),
        };
        match movement {
            Movement::Moved(flow, minor) => toward(flow, minor),
            Movement::Signed {
                minor,
                mark: Some(mark),
                ..
            } => toward(
                match mark {
                    Mark::Credit => Flow::In,
                    Mark::Debit => Flow::Out,
                },
                minor,
            ),
            // The caller said what positive means, which outranks the layout.
            Movement::Signed { minor, .. } if !self.positive_is_inflow => -minor,
            Movement::Signed { minor, section, .. } => {
                match self.unmarked.or(section).filter(|_| !self.signed) {
                    Some(flow) => toward(flow, minor),
                    None => minor,
                }
            }
        }
    }
}

/// A printed balance in the account's normal direction.
fn balance(amount: &PrintedAmount, owed: bool) -> i128 {
    let magnitude = i128::from(amount.minor).abs();
    match amount.mark {
        None => amount.minor.into(),
        Some(Mark::Credit) if owed => -magnitude,
        Some(Mark::Debit) if !owed => -magnitude,
        Some(Mark::Credit | Mark::Debit) => magnitude,
    }
}

/// The places a row's date can start: first, or after a number that
/// identifies the row and symbols such as a check image mark.
fn date_starts(words: &[Word]) -> impl Iterator<Item = &[Word]> {
    let identifiers = words
        .iter()
        .take(2)
        .take_while(|word| {
            word.text
                .contains(|character: char| character.is_ascii_digit())
                || !word.text.contains(char::is_alphanumeric)
        })
        .count();
    (0..=identifiers.min(words.len().saturating_sub(1))).map(|start| &words[start..])
}

/// The amounts that end the line, ignoring footnote symbols after them.
fn trailing_amounts<'a>(words: &[Word], amounts: &'a [PrintedAmount]) -> &'a [PrintedAmount] {
    let mut end = words.len();
    while end > 0 && !words[end - 1].text.contains(char::is_alphanumeric) {
        end -= 1;
    }
    let mut start = amounts.len();
    while start > 0 && amounts[start - 1].words.end >= end {
        start -= 1;
        end = amounts[start].words.start;
    }
    &amounts[start..]
}

fn has_letters(words: &[Word]) -> bool {
    words
        .iter()
        .any(|word| word.text.contains(char::is_alphabetic))
}
