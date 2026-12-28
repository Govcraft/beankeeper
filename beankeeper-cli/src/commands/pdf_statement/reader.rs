//! Turns the lines of a statement into rows, balances, and unread lines.

use std::{collections::BTreeSet, fmt::Write as _};

use chrono::NaiveDate;

use super::{
    PdfStatementError, ReadOptions, UnreadLine,
    accounts::{Accounts, StatementAccount},
    amounts::{self, Mark, PrintedAmount},
    dates::{DateFormats, Period, PrintedDate},
    explain::{self, Furniture},
    layout::{self, BalanceKind, BalanceTable, ColumnKind, Flow, HEADING_LINES, Header, OwedSign},
    surroundings::Surroundings,
    text::{self, Document, Line, Page, Word},
};
use crate::commands::reference::{TransactionReference, check_new};

/// A row's movement before the whole statement settles what its sign means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Movement {
    /// The column gives the direction.
    Moved(Flow, i64),
    /// The sign, mark, or section gives the direction.
    Signed {
        minor: i64,
        mark: Option<Mark>,
        /// The section's position in [`Reading::sections`].
        section: Option<usize>,
    },
}

/// A transaction as printed, with everything needed to prove it.
pub(super) struct ReadRow {
    pub(super) date: NaiveDate,
    pub(super) description: String,
    pub(super) movement: Movement,
    pub(super) reference: Option<TransactionReference>,
    /// The running balance after the row.
    pub(super) balance: Option<PrintedAmount>,
    pub(super) account: Option<usize>,
    pub(super) page: usize,
    pub(super) text: String,
    /// The lines between the last row and this one, if there are any.
    pub(super) above: Option<Interruption>,
}

/// Lines without a transaction between two rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Interruption {
    /// The last title, unless a line there names a kind of transaction.
    pub(super) title: String,
    pub(super) names_transactions: bool,
}

/// A line that is not a row or a balance.
pub(super) struct Unread {
    /// The account it belongs to, if that is known.
    pub(super) account: Option<usize>,
    pub(super) line: UnreadLine,
    /// Its amounts in minor units, which must follow from the rows.
    pub(super) figures: Vec<i64>,
}

/// The account a printed balance belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Account(usize),
    /// No account heading precedes it.
    Unknown,
    /// All accounts together.
    Total,
}

pub(super) struct PrintedBalance {
    pub(super) kind: BalanceKind,
    pub(super) amount: PrintedAmount,
    pub(super) scope: Scope,
    /// How many rows were read before it.
    pub(super) at: usize,
}

/// A section title and the direction it gives unsigned rows.
pub(super) struct SectionTitle {
    pub(super) title: String,
    pub(super) flow: Option<Flow>,
}

/// Everything read from the document.
pub(super) struct Reading {
    pub(super) rows: Vec<ReadRow>,
    pub(super) unread: Vec<Unread>,
    pub(super) balances: Vec<PrintedBalance>,
    pub(super) accounts: Accounts,
    /// The first page that names each account.
    pub(super) first_named: Vec<(usize, usize)>,
    pub(super) sections: Vec<SectionTitle>,
    /// Printed totals of money moved one way, in minor units.
    pub(super) totals: Vec<(Flow, i64)>,
    /// Signs that a balance is owed, with the account they were printed under.
    pub(super) owed: Vec<(Option<usize>, OwedSign)>,
    /// How many different statement periods the document prints.
    pub(super) periods: usize,
}

/// The line a wrapped description may continue below.
#[derive(Clone, Copy)]
struct LastRow {
    description_left: f64,
    baseline: f64,
}

/// What a dated line turned out to be.
enum Outcome {
    Row(Box<ReadRow>),
    Balance(BalanceKind, PrintedAmount),
    /// Dates and amounts without a description in a list of daily balances.
    DailyBalance,
}

/// What the titles above say that a list holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Listing {
    Transactions,
    Balances,
    /// Transactions that have not posted.
    Pending,
}

impl Listing {
    /// Headings or rows of transactions end a list of balances.
    const fn without_balances(self) -> Self {
        match self {
            Self::Balances | Self::Transactions => Self::Transactions,
            Self::Pending => Self::Pending,
        }
    }
}

pub(super) struct Reader<'a> {
    options: &'a ReadOptions<'a>,
    formats: DateFormats,
    periods: Vec<Period>,
    header: Option<Header>,
    reference_found: bool,
    section: Option<usize>,
    last_row: Option<LastRow>,
    /// The edges of the last row's amounts.
    last_edges: Vec<(f64, f64)>,
    /// Rows may follow, so an amount without a date could be one of them.
    in_table: bool,
    listing: Listing,
    /// The left edge of the last row.
    last_left: Option<f64>,
    /// The lines without amounts just above, which may be table headings.
    headings: Vec<Line>,
    surroundings: Surroundings,
    balance_table: Option<BalanceTable>,
    interruption: Option<Interruption>,
    reading: Reading,
}

impl<'a> Reader<'a> {
    pub(super) fn new(
        document: &Document,
        options: &'a ReadOptions<'a>,
    ) -> Result<Self, PdfStatementError> {
        let lines = document
            .pages
            .iter()
            .flat_map(|page| &page.lines)
            .map(|line| line.words.as_slice())
            .collect::<Vec<_>>();
        let starts = lines
            .iter()
            .filter(|words| !amounts::read(words, options.currency).is_empty())
            .flat_map(|words| date_starts(words));
        let formats = DateFormats::detect(options.date_format, starts, &lines)?;
        let periods = lines
            .iter()
            .filter_map(|words| formats.period(words))
            .collect::<Vec<_>>();
        let distinct = periods
            .iter()
            .copied()
            .map(Period::end)
            .collect::<BTreeSet<_>>()
            .len();
        Ok(Self {
            options,
            formats,
            periods,
            header: None,
            reference_found: false,
            section: None,
            last_row: None,
            last_edges: Vec::new(),
            in_table: false,
            listing: Listing::Transactions,
            last_left: None,
            headings: Vec::new(),
            surroundings: Surroundings::new(Furniture::read(&document.pages)),
            balance_table: None,
            interruption: None,
            reading: Reading {
                rows: Vec::new(),
                unread: Vec::new(),
                balances: Vec::new(),
                accounts: Accounts::default(),
                first_named: Vec::new(),
                sections: Vec::new(),
                totals: Vec::new(),
                owed: Vec::new(),
                periods: distinct,
            },
        })
    }

    pub(super) fn read(mut self, document: &Document) -> Result<Reading, PdfStatementError> {
        if document.unsupported_font {
            self.doubt(
                1,
                "(the whole document)".into(),
                "some text uses a font that cannot be read",
            );
        }
        for page in &document.pages {
            self.last_row = None;
            self.headings.clear();
            if let Some(gap) = page.gap {
                self.doubt(page.number, "(the whole page)".into(), gap);
            }
            if is_repeated(document, page) {
                self.doubt(
                    page.number,
                    "(the whole page)".into(),
                    "it repeats an earlier page",
                );
            }
            let mut lines = page.lines.iter().peekable();
            while let Some(line) = lines.next() {
                self.read_line(page.number, line, lines.peek().copied());
            }
        }
        for (page, text) in self.surroundings.take_unknown() {
            self.doubt(page, text, explain::TRAILING_TEXT);
        }
        let unread = &self.reading.unread;
        if self.reading.rows.is_empty() && unread.iter().all(|unread| unread.line.problem.is_none())
        {
            return Err(PdfStatementError::NoTransactions);
        }
        if let Some(name) = self.options.reference.filter(|_| !self.reference_found) {
            return Err(PdfStatementError::ReferenceHeading { name: name.into() });
        }
        Ok(self.reading)
    }

    /// Stop the import whichever account the caller chose.
    fn doubt(&mut self, page: usize, text: String, problem: &'static str) {
        self.reading.unread.push(Unread {
            account: None,
            line: UnreadLine {
                page,
                text,
                problem: Some(problem),
            },
            figures: Vec::new(),
        });
    }

    fn unread(&mut self, page: usize, line: &Line, problem: Option<&'static str>) {
        self.reading.unread.push(Unread {
            account: self.reading.accounts.current,
            line: UnreadLine {
                page,
                text: line.text(),
                problem,
            },
            figures: Vec::new(),
        });
    }

    /// Keep a line whose amounts must follow from the rows.
    fn figures(&mut self, page: usize, line: &Line, amounts: &[PrintedAmount]) {
        self.unread(page, line, None);
        if let Some(unread) = self.reading.unread.last_mut() {
            unread.figures = amounts.iter().map(|amount| amount.minor).collect();
        }
    }

    fn read_line(&mut self, page: usize, line: &Line, next: Option<&Line>) {
        if explain::is_not_posted(&line.words) {
            self.doubt(page, line.text(), explain::NOT_POSTED);
        }
        if let Some(header) = Header::read(line, self.options.reference) {
            self.read_header(page, line, header);
            return;
        }
        let amounts = amounts::read(&line.words, self.options.currency);
        let start = self.row_start(line);
        if start.is_none() {
            let account = self.reading.accounts.current;
            let signs = OwedSign::read(&line.words);
            self.reading
                .owed
                .extend(signs.into_iter().map(|sign| (account, sign)));
        }
        if amounts.is_empty() {
            let body = start.as_ref().map(|(start, date)| start + date.words);
            if let Some(problem) = self.missed_amount(line, body) {
                self.unread(page, line, Some(problem));
            }
            self.read_text(page, line, next);
            return;
        }
        self.last_row = None;
        self.headings.clear();
        let Some((start, date)) = start else {
            self.read_summary(page, line, &amounts);
            return;
        };
        let mut body = start + date.words;
        // Many statements print the posting date beside the transaction date.
        if self.header.as_ref().is_none_or(Header::has_second_date)
            && let Some(posted) = self.formats.read(&line.words[body..])
        {
            body += posted.words;
        }
        let read =
            self.read_row(page, line, start, body, &amounts)
                .and_then(|outcome| match outcome {
                    Outcome::Row(row) => Ok(Outcome::Row(Box::new(ReadRow {
                        date: date.resolve(&self.periods)?,
                        ..*row
                    }))),
                    other => Ok(other),
                });
        match read {
            Ok(Outcome::Row(row)) => self.keep_row(line, body, &amounts, *row),
            Ok(Outcome::Balance(kind, amount)) => {
                let scope = self.scope();
                self.note_balance(page, line, kind, amount, scope);
            }
            Ok(Outcome::DailyBalance) => self.figures(page, line, &amounts),
            Err(problem) => self.unread(page, line, Some(problem)),
        }
    }

    fn read_header(&mut self, page: usize, line: &Line, header: Header) {
        self.reference_found |= header.has_reference();
        self.surroundings.start_table();
        let names = line
            .words
            .iter()
            .filter(|word| {
                // The caller vouches for the reference heading.
                self.options.reference.is_none_or(|name| {
                    !name
                        .split_whitespace()
                        .any(|part| part.eq_ignore_ascii_case(&word.text))
                })
            })
            .cloned()
            .collect::<Vec<_>>();
        if !explain::is_explained(&names) {
            self.doubt(page, line.text(), "one of its headings is not known");
        }
        self.last_row = None;
        self.headings.clear();
        self.balance_table = None;
        self.interruption.get_or_insert_default();
        self.in_table = header.has_text();
        if header.has_text() {
            self.listing = self.listing.without_balances();
        } else if header.lists_balances() {
            self.listing = Listing::Balances;
        }
        self.header = Some(header);
        if amounts::names_other_currency(&line.words, self.options.currency) {
            self.unread(page, line, Some(OTHER_CURRENCY));
        }
    }

    fn keep_row(&mut self, line: &Line, body: usize, amounts: &[PrintedAmount], row: ReadRow) {
        // A wrapped description continues below its first word.
        self.last_row = line
            .words
            .iter()
            .enumerate()
            .skip(body)
            .find(|(index, _)| !amounts.iter().any(|amount| amount.words.contains(index)))
            .map(|(_, word)| LastRow {
                description_left: word.left,
                baseline: line.baseline,
            });
        self.last_edges = amounts
            .iter()
            .map(|amount| (amount.left, amount.right))
            .collect();
        self.last_left = line.words.first().map(|word| word.left);
        self.in_table = true;
        self.listing = self.listing.without_balances();
        self.balance_table = None;
        self.interruption = None;
        self.surroundings.start_table();
        for (page, text) in self.surroundings.take_unknown() {
            self.doubt(page, text, explain::UNKNOWN_TEXT);
        }
        self.reading.rows.push(row);
    }

    /// The first word of the date that starts a row, and the date.
    fn row_start(&self, line: &Line) -> Option<(usize, PrintedDate)> {
        date_starts(&line.words)
            .enumerate()
            .find_map(|(start, words)| Some((start, self.formats.read(words)?)))
    }

    /// Why a line without a readable amount may still be a transaction. `body`
    /// is the first word after its date, if it has one.
    fn missed_amount(&self, line: &Line, body: Option<usize>) -> Option<&'static str> {
        let words = &line.words[body.unwrap_or(0)..];
        let has_digit = |word: &Word| word.text.contains(|c: char| c.is_ascii_digit());
        let is_in_column = |word: &Word| {
            self.in_table
                && self
                    .header
                    .as_ref()
                    .is_some_and(|header| header.covers(word.left, word.right))
        };
        let is_page = |index: usize| {
            index
                .checked_sub(1)
                .is_some_and(|before| matches!(words[before].text.as_str(), "of" | "Page" | "page"))
        };
        if body.is_none() {
            let garbled = words.iter().any(|word| {
                has_digit(word) && word.text.contains(['.', ',']) && is_in_column(word)
            });
            return garbled.then_some(UNREADABLE_AMOUNT);
        }
        if line.has_undecoded_text() {
            return Some(UNDECODED);
        }
        if words.iter().enumerate().any(|(index, word)| {
            amounts::resembles(&word.text)
                || (has_digit(word) && is_in_column(word) && !is_page(index))
        }) {
            return Some(UNREADABLE_AMOUNT);
        }
        // The amount could be drawn instead of printed.
        let left = line.words.first().map_or(0.0, |word| word.left);
        let starts_like_row = self
            .last_left
            .is_some_and(|last| (left - last).abs() < line.height / 2.0);
        (self.in_table
            && starts_like_row
            && has_letters(words)
            && self.formats.period(&line.words).is_none())
        .then_some("it has a date but no amount")
    }

    /// Read the parts of a dated line. `body` is the first word after its dates.
    fn read_row(
        &self,
        page: usize,
        line: &Line,
        start: usize,
        body: usize,
        amounts: &[PrintedAmount],
    ) -> Result<Outcome, &'static str> {
        if line.has_undecoded_text() {
            return Err(UNDECODED);
        }
        let leading = &line.words[..start];
        let body_words = &line.words[body..];
        if self.has_second_entry(body_words) {
            return if self.listing == Listing::Balances
                && leading.is_empty()
                && !has_letters(body_words)
            {
                Ok(Outcome::DailyBalance)
            } else {
                Err("it holds more than one entry")
            };
        }
        let amounts = &amounts[amounts.partition_point(|amount| amount.words.start < body)..];
        let columns = self.row_amounts(line, body, amounts)?;
        let mut words = line
            .words
            .iter()
            .enumerate()
            .skip(body)
            .filter(|(index, _)| {
                !columns
                    .iter()
                    .any(|(_, amount)| amount.words.contains(index))
            })
            .map(|(_, word)| word.clone())
            .collect::<Vec<_>>();
        if words
            .last()
            .is_some_and(|word| matches!(word.text.as_str(), "*" | "**" | "†" | "‡"))
        {
            return Err("a mark beside it refers to a note that may change what it means");
        }
        // Check image symbols are not a description.
        while words
            .last()
            .is_some_and(|word| !word.text.contains(char::is_alphanumeric))
        {
            words.pop();
        }
        if let Some(kind) = layout::dated_balance(&words) {
            let (_, last) = columns.last().ok_or(NO_AMOUNT)?;
            return Ok(Outcome::Balance(kind, (*last).clone()));
        }
        let (reference, description) = self.header.as_ref().map_or_else(
            || (String::new(), text::join(&words)),
            |header| header.split_reference(leading, &words),
        );
        let description = match (description.as_str(), leading) {
            ("", []) if self.listing == Listing::Balances => return Ok(Outcome::DailyBalance),
            ("", []) => return Err("it has no description"),
            // A paid check is listed by its number alone.
            ("", [number, ..]) => format!("Check {}", number.text),
            _ => description,
        };
        for (_, amount) in &columns {
            self.check_amount(line, amount, amounts)?;
        }
        if self.listing == Listing::Pending {
            return Err("the title above it says that it has not posted");
        }
        if self.surroundings.in_summary() {
            return Err("the title above it announces a summary, which can repeat other rows");
        }
        Ok(Outcome::Row(Box::new(ReadRow {
            // The caller replaces the date once the year is known.
            date: NaiveDate::MIN,
            description,
            movement: self.movement(&columns)?,
            reference: read_reference(&reference)?,
            balance: columns
                .iter()
                .find(|(kind, _)| *kind == ColumnKind::Balance)
                .map(|(_, amount)| (*amount).clone()),
            account: self.reading.accounts.current,
            page,
            text: line.text(),
            above: self.interruption.clone(),
        })))
    }

    /// Tell a row's amounts from numbers in its description.
    fn row_amounts<'b>(
        &self,
        line: &Line,
        body: usize,
        amounts: &'b [PrintedAmount],
    ) -> Result<Vec<(ColumnKind, &'b PrintedAmount)>, &'static str> {
        if let Some(header) = &self.header {
            let unread = line.words[body..].iter().enumerate().any(|(index, word)| {
                amounts::resembles(&word.text)
                    && header.covers(word.left, word.right)
                    && !amounts
                        .iter()
                        .any(|amount| amount.words.contains(&(body + index)))
            });
            if unread {
                return Err(UNREADABLE_AMOUNT);
            }
            // Every amount beyond its heading must end where the last one did.
            let beyond = header.beyond(amounts).filter(|amount| {
                !header.covers(amount.left, amount.right)
                    && (self.last_edges.is_empty() || self.ends_like_last(amount, line.height))
            });
            return match beyond {
                Some(amount) => Ok(vec![(ColumnKind::Amount, amount)]),
                None => header.assign(amounts),
            };
        }
        let trailing = trailing_amounts(&line.words, amounts);
        match (amounts, trailing) {
            ([], _) => Err(NO_AMOUNT),
            ([only], [_]) => Ok(vec![(ColumnKind::Amount, only)]),
            // Some banks print the amount before the description.
            ([only], []) if only.words.start == body => Ok(vec![(ColumnKind::Amount, only)]),
            _ => Err("no heading says which number is its amount"),
        }
    }

    /// Refuse an amount whose sign, size, or currency is in doubt.
    fn check_amount(
        &self,
        line: &Line,
        amount: &PrintedAmount,
        amounts: &[PrintedAmount],
    ) -> Result<(), &'static str> {
        if amount.split {
            return Err("its amount may continue the number before it");
        }
        if !self.fits_currency(amount) {
            return Err(OTHER_CURRENCY);
        }
        let is_sign = |index: usize| {
            line.words.get(index).is_some_and(|word| {
                word.text
                    .chars()
                    .all(|character| matches!(character, '+' | '-' | '−' | '–' | '(' | ')'))
                    // A dash can also mark an empty column.
                    && !self.header.as_ref().is_some_and(|header| {
                        header.column_count() > 1 && header.covers(word.left, word.right)
                    })
                    && !amounts.iter().any(|other| other.words.contains(&index))
            })
        };
        if amount.words.start.checked_sub(1).is_some_and(is_sign) || is_sign(amount.words.end) {
            return Err("a sign beside its amount may or may not belong to it");
        }
        Ok(())
    }

    fn fits_currency(&self, amount: &PrintedAmount) -> bool {
        amount
            .symbol
            .is_none_or(|symbol| amounts::symbol_fits(symbol, self.options.currency))
    }

    /// The row's single movement, ignoring its running balance and empty columns.
    fn movement(&self, columns: &[(ColumnKind, &PrintedAmount)]) -> Result<Movement, &'static str> {
        let moved = columns
            .iter()
            .filter(|(kind, _)| *kind != ColumnKind::Balance)
            .collect::<Vec<_>>();
        let nonzero = moved.iter().filter(|(_, amount)| amount.minor != 0);
        let (kind, amount) = match nonzero.collect::<Vec<_>>()[..] {
            [only] => **only,
            [] => **moved.first().ok_or("it has a balance but no amount")?,
            _ => return Err("it has amounts in more than one column"),
        };
        match kind {
            // A minus sign in a column with a direction may be a reversal.
            ColumnKind::Moved(Flow::In) if amount.minor < 0 => {
                Err("it has a negative amount in a column for money in")
            }
            ColumnKind::Moved(flow) => Ok(Movement::Moved(flow, amount.minor)),
            ColumnKind::Amount | ColumnKind::Balance => Ok(Movement::Signed {
                minor: amount.minor,
                mark: amount.mark,
                section: self.section,
            }),
        }
    }

    /// Whether the words hold another date with its own amount, as in a
    /// table of daily balances or checks printed side by side.
    fn has_second_entry(&self, words: &[Word]) -> bool {
        let amounts = amounts::read(words, self.options.currency);
        let is_date = |index: usize| {
            words
                .get(index..)
                .and_then(|words| self.formats.read(words))
        };
        if self.header.as_ref().is_some_and(Header::is_amount_first) {
            return (0..words.len()).any(|index| {
                is_date(index).is_some_and(|date| {
                    amounts
                        .iter()
                        .any(|amount| amount.words.start == index + date.words)
                })
            });
        }
        amounts.iter().any(|amount| {
            words.get(amount.words.end..).is_some_and(|words| {
                date_starts(words).any(|words| self.formats.read(words).is_some())
            })
        })
    }

    /// Read a line without amounts: a heading or a wrapped description.
    fn read_text(&mut self, page: usize, line: &Line, next: Option<&Line>) {
        let left = line.words.first().map_or(0.0, |word| word.left);
        if let (Some(last), Some(row)) = (self.last_row, self.reading.rows.last_mut())
            && (left - last.description_left).abs() < line.height / 2.0
            && line.baseline - last.baseline < line.height * 1.8
            && has_letters(&line.words)
            && !is_title(line, last.baseline, next)
        {
            let _ = write!(row.description, " {}", line.text());
            self.last_row = Some(LastRow {
                baseline: line.baseline,
                ..last
            });
            return;
        }
        self.last_row = None;
        let interruption = self.interruption.get_or_insert_default();
        interruption.names_transactions |= layout::names_transactions(&line.words);
        if has_letters(&line.words) {
            interruption.title = line.text();
        }
        if self
            .headings
            .last()
            .is_some_and(|above| line.baseline - above.baseline > line.height * 2.5)
        {
            self.headings.clear();
        }
        if self.headings.is_empty() {
            self.balance_table = None;
        }
        self.headings.push(line.clone());
        if self.headings.len() > HEADING_LINES {
            self.headings.remove(0);
        }
        if let Some(table) = BalanceTable::read(&self.headings) {
            self.balance_table = Some(table);
            self.in_table = false;
            self.surroundings.note(page, line);
            return;
        }
        if let Some(account) = StatementAccount::read(&line.words)
            .filter(|account| account.is_numbered() || !explain::is_summary(&line.words))
        {
            if self.is_certain_heading(line, &account) {
                self.enter_account(page, account);
            } else {
                self.surroundings.doubt(page, line);
            }
            return;
        }
        self.surroundings.note(page, line);
        if layout::is_pending(&line.words) {
            self.listing = Listing::Pending;
            return;
        }
        if layout::names_transactions(&line.words) {
            self.listing = Listing::Transactions;
        }
        if let Some(section) = layout::section(&line.words) {
            self.enter_section(layout::title(&line.words), section.flow());
            self.listing = self.listing.without_balances();
        }
        if line.words.len() <= 7 && layout::mentions_balance(&line.words) {
            self.listing = Listing::Balances;
        }
    }

    /// Whether a heading leaves no doubt about which account it names.
    fn is_certain_heading(&mut self, line: &Line, account: &StatementAccount) -> bool {
        let accounts = &self.reading.accounts;
        let is_certain = if accounts.is_current(account) {
            self.surroundings.knows_names(&line.words)
        } else {
            // A kind alone does not say which numbered account it means, and
            // the number in a letterhead does not end another account's rows.
            (account.is_numbered() || !accounts.has_numbered())
                && (accounts.current.is_none() || !self.surroundings.is_furniture(line))
                && (!accounts.knows(account) || self.surroundings.knows_names(&line.words))
        };
        if is_certain {
            self.surroundings.enter_account(&line.words);
        }
        is_certain
    }

    fn enter_account(&mut self, page: usize, account: StatementAccount) {
        if self.reading.accounts.enter(account) {
            self.section = None;
            self.listing = Listing::Transactions;
            self.in_table = false;
        }
        if let Some(index) = self.reading.accounts.current {
            self.name_account(page, index);
        }
    }

    fn name_account(&mut self, page: usize, index: usize) {
        let first = &mut self.reading.first_named;
        if first.iter().all(|(known, _)| *known != index) {
            first.push((index, page));
        }
    }

    fn enter_section(&mut self, title: String, flow: Option<Flow>) {
        let sections = &mut self.reading.sections;
        let known = sections.iter().position(|section| section.title == title);
        self.section = Some(known.unwrap_or_else(|| {
            sections.push(SectionTitle { title, flow });
            sections.len() - 1
        }));
    }

    fn scope(&self) -> Scope {
        self.reading
            .accounts
            .current
            .map_or(Scope::Unknown, Scope::Account)
    }

    fn read_summary(&mut self, page: usize, line: &Line, amounts: &[PrintedAmount]) {
        self.interruption.get_or_insert_default();
        let label = &line.words[..amounts.first().map_or(0, |amount| amount.words.start)];
        let account = StatementAccount::read(label);
        let is_total = layout::is_total(label);
        let table = self
            .balance_table
            .as_ref()
            .and_then(|table| table.row(amounts));
        let is_table = table.is_some();
        let balances = table.unwrap_or_else(|| layout::balances(&line.words, amounts));
        let names_account = account.is_some();
        let labels = self.read_labels(page, line, amounts, names_account);
        self.surroundings.start_figures();
        let scope = match account {
            Some(account) if is_table => {
                let index = self.reading.accounts.find_or_add(account);
                self.name_account(page, index);
                Scope::Account(index)
            }
            Some(account) => {
                if self.is_certain_heading(line, &account) {
                    self.enter_account(page, account);
                } else {
                    self.doubt(
                        page,
                        line.text(),
                        "it does not say clearly which account it is about",
                    );
                }
                self.scope()
            }
            None if is_total => Scope::Total,
            None => self.scope(),
        };
        if balances.is_empty() {
            self.read_figures(page, line, amounts, &labels, is_total);
        } else if !names_account && !explain::is_label(&labels) {
            self.doubt(page, line.text(), explain::UNKNOWN_LABEL);
        }
        // Rows do not follow a total or the closing balance without a heading or a date.
        if is_total
            || balances
                .iter()
                .any(|(kind, _)| *kind == BalanceKind::Closing)
        {
            self.in_table = false;
        }
        for (kind, amount) in balances {
            self.note_balance(page, line, kind, amount.clone(), scope);
        }
    }

    /// The words beside each amount. Words in other places of the line, such as
    /// an address next to the balances, are read as lines of their own.
    fn read_labels(
        &mut self,
        page: usize,
        line: &Line,
        amounts: &[PrintedAmount],
        names_account: bool,
    ) -> Vec<Word> {
        let mut labels = Vec::new();
        let mut from = 0;
        let ends = amounts
            .iter()
            .map(|amount| (amount.words.start, amount.words.end))
            .chain([(line.words.len(), line.words.len())]);
        for (start, end) in ends {
            let words = line.words[from..start].to_vec();
            let is_last = start == line.words.len();
            from = end;
            let mut phrases = layout::phrases(&Line {
                words,
                ..line.clone()
            });
            if !is_last || names_account {
                labels.extend(phrases.pop().unwrap_or_default());
            }
            if names_account {
                continue;
            }
            for words in phrases {
                self.surroundings.note(
                    page,
                    &Line {
                        words,
                        ..line.clone()
                    },
                );
            }
        }
        labels
    }

    /// Read a line whose amounts are not balances, such as a total.
    fn read_figures(
        &mut self,
        page: usize,
        line: &Line,
        amounts: &[PrintedAmount],
        labels: &[Word],
        is_total: bool,
    ) {
        self.reading
            .totals
            .extend(layout::printed_total(&line.words, amounts));
        if !is_total && self.is_undated_row(line, amounts) {
            let problem = "it has an amount in the transaction table but no date";
            self.unread(page, line, Some(problem));
        } else if explain::is_prose(line, amounts) || explain::is_figure(labels) {
            self.unread(page, line, None);
        } else if explain::is_label(labels) {
            self.figures(page, line, amounts);
        } else {
            self.doubt(page, line.text(), explain::UNKNOWN_LABEL);
        }
    }

    /// Whether a line without a date has its amount where the rows have theirs.
    fn is_undated_row(&self, line: &Line, amounts: &[PrintedAmount]) -> bool {
        self.in_table
            && !layout::mentions_balance(&line.words)
            && amounts
                .iter()
                .filter(|amount| amount.minor != 0)
                .any(|amount| {
                    self.header
                        .as_ref()
                        .is_some_and(|header| header.covers(amount.left, amount.right))
                        || self.ends_like_last(amount, line.height)
                })
    }

    /// Whether an amount ends where an amount of the last row ended.
    fn ends_like_last(&self, amount: &PrintedAmount, height: f64) -> bool {
        self.last_edges
            .iter()
            .any(|(_, right)| (right - amount.right).abs() < height / 2.0)
    }

    fn note_balance(
        &mut self,
        page: usize,
        line: &Line,
        kind: BalanceKind,
        amount: PrintedAmount,
        scope: Scope,
    ) {
        if !self.fits_currency(&amount)
            || amounts::names_other_currency(&line.words, self.options.currency)
        {
            self.unread(page, line, Some(OTHER_CURRENCY));
            return;
        }
        self.reading.balances.push(PrintedBalance {
            kind,
            amount,
            scope,
            at: self.reading.rows.len(),
        });
    }
}

const NO_AMOUNT: &str = "it has no amount";
const OTHER_CURRENCY: &str = "it is in another currency than the import";
const UNREADABLE_AMOUNT: &str = "its amount is printed in a form that cannot be read";
const UNDECODED: &str = "it has characters that cannot be decoded";

fn read_reference(reference: &str) -> Result<Option<TransactionReference>, &'static str> {
    if reference.is_empty() {
        return Ok(None);
    }
    check_new(reference).map_err(|_| "its reference starts with the reserved prefix 'txn:'")?;
    reference
        .parse()
        .map(Some)
        .map_err(|_| "its reference cannot be used")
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

/// Whether text below a row is about the page or the rows that follow, so it
/// does not continue the row's description.
fn is_title(line: &Line, above: f64, next: Option<&Line>) -> bool {
    explain::is_page_note(&line.words)
        || next.is_some_and(|next| {
            Header::read(next, None).is_some()
                || (next.baseline - line.baseline) < (line.baseline - above) - line.height / 10.0
        })
}

/// Whether an earlier page has the same lines, so its rows would count twice.
fn is_repeated(document: &Document, page: &Page) -> bool {
    let same = |other: &Page| {
        other.lines.len() == page.lines.len()
            && other
                .lines
                .iter()
                .zip(&page.lines)
                .all(|(other, line)| other.text() == line.text())
    };
    !page.lines.is_empty()
        && document
            .pages
            .iter()
            .take_while(|other| other.number < page.number)
            .any(same)
}

fn has_letters(words: &[Word]) -> bool {
    words
        .iter()
        .any(|word| word.text.contains(char::is_alphabetic))
}
