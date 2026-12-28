//! Column headings, section titles, and balance labels of a statement table.

use super::{
    amounts::PrintedAmount,
    text::{Line, Word, join},
};

/// Which way money moved through the statement account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Flow {
    In,
    Out,
}

/// What the amounts under one heading mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ColumnKind {
    /// One amount column whose sign or section gives the direction.
    Amount,
    /// A column such as "Deposits" or "Withdrawals" with its own direction.
    Moved(Flow),
    /// The running balance after the row.
    Balance,
}

#[derive(Debug, Clone, PartialEq)]
struct Column {
    kind: ColumnKind,
    left: f64,
    right: f64,
}

/// A heading over text.
#[derive(Debug, Clone, Copy, PartialEq)]
struct TextColumn {
    left: f64,
    /// Amounts under it, such as fees, are not part of a description.
    is_figure: bool,
}

/// Where the rows print the reference the caller asked for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ReferencePlace {
    BeforeDate,
    Between(f64, f64),
}

/// How far an amount may stand from its heading, in heights of the heading.
const COLUMN_SLACK: f64 = 3.0;

/// The headings that apply to the rows below them.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Header {
    columns: Vec<Column>,
    /// Headings over text, such as "Description".
    text: Vec<TextColumn>,
    reference: Option<ReferencePlace>,
    /// Headings that name a date.
    dates: usize,
    height: f64,
}

impl Header {
    /// Recognize a heading line: it names a date and an amount and has no numbers.
    pub(super) fn read(line: &Line, reference: Option<&str>) -> Option<Self> {
        let names = line
            .words
            .iter()
            .map(|word| heading(&word.text))
            .collect::<Vec<_>>();
        if names.iter().any(|name| name.contains(char::is_numeric)) {
            return None;
        }
        let date = names.iter().position(|name| {
            name == "date" || name == "posted" || name.ends_with("_date") || name.ends_with("/date")
        })?;
        let columns = columns(line, &names);
        if columns.is_empty() {
            return None;
        }
        let reference = reference.and_then(|wanted| {
            let wanted = wanted.split_whitespace().map(heading).collect::<Vec<_>>();
            let start = names
                .windows(wanted.len().max(1))
                .position(|window| window == wanted)?;
            Some(if start < date {
                ReferencePlace::BeforeDate
            } else {
                let next = line.words.get(start + wanted.len());
                ReferencePlace::Between(
                    line.words[start].left - line.height,
                    next.map_or(f64::INFINITY, |word| word.left - line.height / 2.0),
                )
            })
        });
        let is_date = |index: usize| {
            matches!(
                names[index].as_str(),
                "date" | "posted" | "posting" | "post" | "trans" | "effective" | "value"
            ) || names[index].ends_with("date")
                || names.get(index + 1).is_some_and(|next| next == "date")
        };
        let text = line
            .words
            .iter()
            .enumerate()
            .filter(|&(index, word)| {
                names[index].contains(char::is_alphabetic)
                    && !is_date(index)
                    && !columns
                        .iter()
                        .any(|column| column.left <= word.left && word.right <= column.right)
            })
            .map(|(index, word)| TextColumn {
                left: word.left,
                is_figure: ["fee", "tax", "rate", "tip", "interest"]
                    .iter()
                    .any(|name| names[index].starts_with(name)),
            })
            .collect();
        let dates = names.iter().filter(|name| name.ends_with("date")).count()
            + names
                .windows(2)
                .filter(|pair| pair[0] == "posted" && pair[1] != "date")
                .count();
        Some(Self {
            columns,
            text,
            reference,
            dates,
            height: line.height,
        })
    }

    /// Whether the rows describe transactions instead of listing dates and amounts.
    pub(super) const fn has_text(&self) -> bool {
        !self.text.is_empty()
    }

    pub(super) const fn column_count(&self) -> usize {
        self.columns.len()
    }

    pub(super) const fn has_second_date(&self) -> bool {
        self.dates > 1
    }

    pub(super) fn lists_balances(&self) -> bool {
        !self.has_text()
            && self
                .columns
                .iter()
                .all(|column| column.kind == ColumnKind::Balance)
    }

    /// Whether the amounts are printed before the description.
    pub(super) fn is_amount_first(&self) -> bool {
        let first = self
            .columns
            .first()
            .map_or(f64::INFINITY, |column| column.left);
        self.has_text() && self.text.iter().all(|column| column.left > first)
    }

    pub(super) const fn has_reference(&self) -> bool {
        self.reference.is_some()
    }

    /// Split a row's words into its reference and its description.
    pub(super) fn split_reference(&self, leading: &[Word], body: &[Word]) -> (String, String) {
        match self.reference {
            Some(ReferencePlace::BeforeDate) => (join(leading), join(body)),
            Some(ReferencePlace::Between(left, right)) => {
                let (reference, description): (Vec<_>, Vec<_>) = body
                    .iter()
                    .cloned()
                    .partition(|word| word.left >= left && word.left < right);
                (join(&reference), join(&description))
            }
            None => (String::new(), join(body)),
        }
    }

    /// The amounts printed under an amount heading, with their columns. Any
    /// other amount must be under a text heading, where it is part of the text.
    ///
    /// # Errors
    ///
    /// Says why an amount cannot be placed without doubt.
    pub(super) fn assign<'a>(
        &self,
        amounts: &'a [PrintedAmount],
    ) -> Result<Vec<(ColumnKind, &'a PrintedAmount)>, &'static str> {
        let mut taken = vec![false; self.columns.len()];
        let mut assigned = Vec::new();
        for amount in amounts {
            match self.column(amount.left, amount.right) {
                Some(index) if std::mem::replace(&mut taken[index], true) => {
                    return Err("it has more than one amount under a heading");
                }
                Some(index) => assigned.push((self.columns[index].kind, amount)),
                None if self.is_figure(amount.left) => {
                    return Err("it has an amount under a heading that is not for its own amount");
                }
                None if self.is_text(amount.left) => {}
                None => return Err("its amounts do not line up with the headings"),
            }
        }
        if assigned.is_empty() {
            return Err("it has no amount under an amount heading");
        }
        Ok(assigned)
    }

    /// The only amount of a row when the statement has one amount column, after
    /// the text, and the amount stands to the right of its heading. Headings
    /// printed as a list, such as "(DATE | MERCHANT | AMOUNT)", do not line up.
    pub(super) fn beyond<'a>(&self, amounts: &'a [PrintedAmount]) -> Option<&'a PrintedAmount> {
        let ([column], [only]) = (&self.columns[..], amounts) else {
            return None;
        };
        (!self.is_amount_first() && only.left > column.right && !self.is_text(only.left))
            .then_some(only)
    }

    /// Whether something with these edges is printed under an amount heading.
    pub(super) fn covers(&self, left: f64, right: f64) -> bool {
        self.column(left, right).is_some()
    }

    fn column(&self, left: f64, right: f64) -> Option<usize> {
        nearest(
            self.columns
                .iter()
                .map(|column| (column.left, column.right)),
            (left, right),
            self.height * COLUMN_SLACK,
        )
    }

    /// Whether the last text heading before this place is over other figures.
    fn is_figure(&self, left: f64) -> bool {
        self.is_text(left)
            && self
                .text
                .iter()
                .filter(|column| column.left <= left + self.height)
                .max_by(|a, b| a.left.total_cmp(&b.left))
                .is_some_and(|column| column.is_figure)
    }

    /// Whether the last heading that starts before this place is over text.
    fn is_text(&self, left: f64) -> bool {
        let before = |starts: &mut dyn Iterator<Item = f64>| {
            starts
                .filter(|start| *start <= left + self.height)
                .fold(f64::NEG_INFINITY, f64::max)
        };
        before(&mut self.text.iter().map(|column| column.left))
            > before(&mut self.columns.iter().map(|column| column.left))
    }
}

/// The column nearest to an amount, unless even that one is too far away.
/// Banks align amounts with either edge or the middle of the heading.
fn nearest(
    columns: impl Iterator<Item = (f64, f64)>,
    (left, right): (f64, f64),
    slack: f64,
) -> Option<usize> {
    columns
        .enumerate()
        .map(|(index, column)| {
            let middle = f64::midpoint(column.0, column.1) - f64::midpoint(left, right);
            let distance = (column.0 - left)
                .abs()
                .min((column.1 - right).abs())
                .min(middle.abs());
            let overlaps = column.0 < right && left < column.1;
            (index, distance, overlaps)
        })
        .filter(|&(_, distance, overlaps)| overlaps || distance <= slack)
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(index, ..)| index)
}

/// Lines a table heading may wrap onto.
pub(super) const HEADING_LINES: usize = 3;

/// A summary table with an opening and a closing balance for each account.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct BalanceTable {
    columns: Vec<(Option<BalanceKind>, f64, f64)>,
    height: f64,
}

impl BalanceTable {
    /// Recognize headings, which can wrap: "Beginning" above "Balance".
    /// `lines` are the lines just above the table's rows.
    pub(super) fn read(lines: &[Line]) -> Option<Self> {
        (1..=lines.len().min(HEADING_LINES))
            .find_map(|count| Self::from_heading(&lines[lines.len() - count..]))
    }

    fn from_heading(lines: &[Line]) -> Option<Self> {
        let height = lines.iter().map(|line| line.height).fold(0.0, f64::max);
        let mut headings: Vec<(Vec<Word>, f64, f64)> = Vec::new();
        for phrase in lines.iter().flat_map(phrases) {
            let (first, last) = (phrase.first()?, phrase.last()?);
            let (mut left, mut right) = (first.left, last.right);
            let (above, mut rest): (Vec<_>, Vec<_>) = headings
                .into_iter()
                .partition(|heading| heading.1 < right && left < heading.2);
            let mut words = Vec::new();
            for (heading, start, end) in above {
                words.extend(heading);
                left = left.min(start);
                right = right.max(end);
            }
            words.extend(phrase);
            rest.push((words, left, right));
            headings = rest;
        }
        let columns = headings
            .into_iter()
            .map(|(words, left, right)| (balance_label(&words), left, right))
            .collect::<Vec<_>>();
        let once = |kind| {
            columns
                .iter()
                .filter(|column| column.0 == Some(kind))
                .count()
                == 1
        };
        (once(BalanceKind::Opening) && once(BalanceKind::Closing))
            .then_some(Self { columns, height })
    }

    /// The balances of a table row, or none when its amounts do not fit.
    pub(super) fn row<'a>(
        &self,
        amounts: &'a [PrintedAmount],
    ) -> Option<Vec<(BalanceKind, &'a PrintedAmount)>> {
        let mut taken = vec![false; self.columns.len()];
        let mut balances = Vec::new();
        for amount in amounts {
            let index = nearest(
                self.columns.iter().map(|column| (column.1, column.2)),
                (amount.left, amount.right),
                self.height * COLUMN_SLACK,
            )?;
            if std::mem::replace(&mut taken[index], true) {
                return None;
            }
            balances.extend(self.columns[index].0.map(|kind| (kind, amount)));
        }
        (balances.len() == 2).then_some(balances)
    }
}

/// Words of one line that stand closer together than table columns do.
pub(super) fn phrases(line: &Line) -> Vec<Vec<Word>> {
    let mut phrases: Vec<Vec<Word>> = Vec::new();
    for word in &line.words {
        match phrases.last_mut().filter(|phrase| {
            phrase
                .last()
                .is_some_and(|last| word.left - last.right < line.height)
        }) {
            Some(phrase) => phrase.push(word.clone()),
            None => phrases.push(vec![word.clone()]),
        }
    }
    phrases
}

fn heading(text: &str) -> String {
    text.trim_matches(|character: char| !character.is_alphanumeric())
        .to_lowercase()
}

/// The amount columns of a heading line. Neighboring words such as "Debit
/// Amount" or "Deposits / Credits" name one column.
fn columns(line: &Line, names: &[String]) -> Vec<Column> {
    let mut columns: Vec<(usize, Column)> = Vec::new();
    for (index, (word, name)) in line.words.iter().zip(names).enumerate() {
        let previous = index.checked_sub(1).map(|index| names[index].as_str());
        let Some(kind) = column_kind(name, previous) else {
            continue;
        };
        if let Some((last, column)) = columns.last_mut()
            && index - *last <= 2
            && word.left - column.right < line.height * 2.0
            && let Some(merged) = merge(column.kind, kind)
        {
            *last = index;
            column.kind = merged;
            column.right = word.right;
            continue;
        }
        columns.push((
            index,
            Column {
                kind,
                left: word.left,
                right: word.right,
            },
        ));
    }
    columns.into_iter().map(|(_, column)| column).collect()
}

fn merge(left: ColumnKind, right: ColumnKind) -> Option<ColumnKind> {
    match (left, right) {
        (left, right) if left == right => Some(left),
        (ColumnKind::Amount, ColumnKind::Moved(flow))
        | (ColumnKind::Moved(flow), ColumnKind::Amount) => Some(ColumnKind::Moved(flow)),
        _ => None,
    }
}

fn column_kind(name: &str, previous: Option<&str>) -> Option<ColumnKind> {
    let names = |stems: &[&str]| stems.iter().any(|stem| name.contains(stem));
    if name == "amount" || name.ends_with("_amount") {
        return Some(ColumnKind::Amount);
    }
    if name == "balance" {
        return Some(ColumnKind::Balance);
    }
    if matches!(previous, Some("money" | "paid")) && matches!(name, "in" | "out") {
        return Some(ColumnKind::Moved(if name == "in" {
            Flow::In
        } else {
            Flow::Out
        }));
    }
    match (
        names(&["deposit", "credit", "addition"]),
        names(&["withdrawal", "debit", "subtraction", "charge"]),
    ) {
        (true, true) => Some(ColumnKind::Amount),
        (true, false) => Some(ColumnKind::Moved(Flow::In)),
        (false, true) => Some(ColumnKind::Moved(Flow::Out)),
        (false, false) => None,
    }
}

/// What a section title says about the unsigned rows below it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Section {
    /// A title such as "Deposits and Other Credits".
    Moved(Flow),
    /// A title that names both directions.
    Mixed,
}

impl Section {
    pub(super) const fn flow(self) -> Option<Flow> {
        match self {
            Self::Moved(flow) => Some(flow),
            Self::Mixed => None,
        }
    }
}

/// A section's title without the marks of a repeated heading.
pub(super) fn title(words: &[Word]) -> String {
    words
        .iter()
        .map(|word| heading(&word.text))
        .filter(|name| !name.is_empty() && name != "continued")
        .collect::<Vec<_>>()
        .join(" ")
}

/// Read a line as a section title.
pub(super) fn section(words: &[Word]) -> Option<Section> {
    if words.len() > 7 {
        return None;
    }
    let names = words
        .iter()
        .map(|word| heading(&word.text))
        .collect::<Vec<_>>();
    let any = |titles: &[&str]| names.iter().any(|name| titles.contains(&name.as_str()));
    match (
        any(&["deposits", "credits", "additions"]),
        any(&[
            "withdrawals",
            "debits",
            "subtractions",
            "checks",
            "fees",
            "charges",
            "purchases",
            "advances",
        ]),
    ) {
        (false, false) => None,
        (true, true) => Some(Section::Mixed),
        (true, false) => Some(Section::Moved(Flow::In)),
        (false, true) => Some(Section::Moved(Flow::Out)),
    }
}

/// Which statement balance a label introduces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BalanceKind {
    Opening,
    Closing,
}

/// Whether a title says what kind of transactions follow, so that their dates
/// can start again without another account.
pub(super) fn names_transactions(words: &[Word]) -> bool {
    const KINDS: [&str; 16] = [
        "activity",
        "adjustment",
        "advance",
        "charge",
        "check",
        "credit",
        "debit",
        "deposit",
        "fee",
        "interest",
        "payment",
        "purchase",
        "transaction",
        "transfer",
        "withdrawal",
        "atm",
    ];
    words.len() <= 7
        && words.iter().any(|word| {
            let name = heading(&word.text);
            KINDS.contains(&name.strip_suffix('s').unwrap_or(&name))
        })
}

/// Whether a title says that the rows below it have not posted.
pub(super) fn is_pending(words: &[Word]) -> bool {
    words.len() <= 12
        && words.iter().any(|word| {
            matches!(
                heading(&word.text).as_str(),
                "pending" | "scheduled" | "upcoming" | "unposted" | "authorizations" | "future"
            )
        })
}

/// Something a statement prints when its balance is owed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OwedSign {
    /// A card, a loan, or a debt is mentioned.
    Mention,
    /// Words that only a statement of money owed prints about itself.
    Term,
    /// The labels that card statements give their balances.
    PreviousBalance,
    NewBalance,
}

impl OwedSign {
    pub(super) fn read(words: &[Word]) -> Vec<Self> {
        let names = words
            .iter()
            .map(|word| heading(&word.text))
            .collect::<Vec<_>>();
        let has = |phrases: &[&[&str]]| {
            phrases.iter().any(|phrase| {
                names
                    .windows(phrase.len())
                    .any(|window| window.iter().zip(*phrase).all(|(name, part)| name == part))
            })
        };
        let is_card = names.iter().enumerate().any(|(index, name)| {
            matches!(name.as_str(), "card" | "cardholder" | "cardmember")
                && !index
                    .checked_sub(1)
                    .is_some_and(|before| matches!(names[before].as_str(), "debit" | "atm"))
        });
        let mention = is_card
            || has(&[
                &["visa"],
                &["mastercard"],
                &["amex"],
                &["loan"],
                &["liability"],
                &["owed"],
            ]);
        let term = has(&[
            &["minimum", "payment"],
            &["payment", "due"],
            &["credit", "limit"],
            &["available", "credit"],
            &["line", "of", "credit"],
        ]);
        let previous = has(&[
            &["previous", "balance"],
            &["previous", "statement", "balance"],
        ]);
        let new = has(&[&["new", "balance"], &["new", "statement", "balance"]]);
        [
            (mention, Self::Mention),
            (term, Self::Term),
            (previous, Self::PreviousBalance),
            (new, Self::NewBalance),
        ]
        .into_iter()
        .filter_map(|(found, sign)| found.then_some(sign))
        .collect()
    }

    /// Whether the statement can only be about money owed.
    pub(super) fn is_certain(signs: &[Self]) -> bool {
        signs.contains(&Self::Term)
            || (signs.contains(&Self::PreviousBalance) && signs.contains(&Self::NewBalance))
    }
}

/// Whether a line's label says that it adds up other lines.
pub(super) fn is_total(words: &[Word]) -> bool {
    words.iter().any(|word| {
        matches!(
            heading(&word.text).as_str(),
            "total" | "totals" | "subtotal"
        )
    })
}

pub(super) fn mentions_balance(words: &[Word]) -> bool {
    words
        .iter()
        .any(|word| matches!(heading(&word.text).as_str(), "balance" | "balances"))
}

/// The amounts a summary line prints for money moved one way, such as "Total
/// Deposits and Additions $250.00".
pub(super) fn printed_total(words: &[Word], amounts: &[PrintedAmount]) -> Option<(Flow, i64)> {
    let [amount] = amounts else {
        return None;
    };
    let flow = section(&words[..amount.words.start])?.flow()?;
    Some((flow, amount.minor.abs()))
}

/// The balances a summary line prints, with each label's first amount.
pub(super) fn balances<'a>(
    words: &[Word],
    amounts: &'a [PrintedAmount],
) -> Vec<(BalanceKind, &'a PrintedAmount)> {
    let mut found = Vec::new();
    let mut from = 0;
    for amount in amounts {
        if let Some(kind) = balance_label(&words[from..amount.words.start]) {
            found.push((kind, amount));
        }
        from = amount.words.end;
    }
    found
}

/// Read a label such as "Previous Statement Balance" or "Ending Balance on
/// October 31", but not an average, available, or daily balance.
fn balance_label(words: &[Word]) -> Option<BalanceKind> {
    let names = words
        .iter()
        .map(|word| heading(&word.text))
        .collect::<Vec<_>>();
    let balance = names
        .iter()
        .position(|name| matches!(name.as_str(), "balance" | "liability"))?;
    let label = &names[balance.saturating_sub(3)..balance];
    let any = |titles: &[&str]| label.iter().any(|name| titles.contains(&name.as_str()));
    if any(&["average", "available", "daily", "minimum", "low", "lowest"]) {
        None
    } else if any(&["opening", "beginning", "starting", "previous", "prior"])
        || names.get(balance + 1).is_some_and(|name| name == "forward")
    {
        Some(BalanceKind::Opening)
    } else if any(&["closing", "ending", "new"]) {
        Some(BalanceKind::Closing)
    } else {
        None
    }
}

/// Whether a dated row states a balance instead of a movement. A longer
/// description, such as a purchase at "New Balance", stays a transaction.
pub(super) fn dated_balance(description: &[Word]) -> Option<BalanceKind> {
    let names = description
        .iter()
        .map(|word| heading(&word.text))
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>();
    match names.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["balance", "forward"] | ["balance", "brought" | "carried", "forward"] => {
            Some(BalanceKind::Opening)
        }
        [first, "balance" | "liability"]
        | [first, _, "balance" | "liability"]
        | [first, "balance", "forward"]
            if first != "new" =>
        {
            balance_label(description)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use beankeeper::types::Currency;

    /// A line in a fixed-width font, one unit to a character.
    fn line(text: &str) -> Line {
        let mut words: Vec<Word> = Vec::new();
        let mut open = false;
        for (index, character) in (0_u32..).zip(text.chars()) {
            let left = f64::from(index);
            match words.last_mut().filter(|_| open) {
                Some(word) if character != ' ' => {
                    word.text.push(character);
                    word.right = left + 1.0;
                }
                None if character != ' ' => words.push(Word {
                    text: character.to_string(),
                    left,
                    right: left + 1.0,
                }),
                _ => {}
            }
            open = character != ' ';
        }
        Line {
            words,
            baseline: 0.0,
            height: 1.6,
        }
    }

    #[test]
    fn wrapped_headings_name_their_balance_columns() {
        let heading = [
            line("                Beginning                 Ending"),
            line("Account           Balance    Deposits     Balance"),
        ];
        let row = line("Savings - 1002    200.00       10.00      210.00");
        let amounts = super::super::amounts::read(&row.words, Currency::USD);
        let found = BalanceTable::read(&heading).and_then(|table| {
            Some(
                table
                    .row(&amounts)?
                    .into_iter()
                    .map(|(kind, amount)| (kind, amount.minor))
                    .collect::<Vec<_>>(),
            )
        });
        assert_eq!(
            found,
            Some(vec![
                (BalanceKind::Opening, 20_000),
                (BalanceKind::Closing, 21_000)
            ])
        );
        assert_eq!(BalanceTable::read(&heading[1..]), None);
    }

    #[test]
    fn amounts_belong_to_the_heading_above_them() {
        let header = Header::read(&line("Date     Amount    Transaction Description"), None);
        let read = |text: &str| {
            let amounts = super::super::amounts::read(&line(text).words, Currency::USD);
            header.as_ref()?.assign(&amounts).ok().map(|found| {
                found
                    .iter()
                    .map(|(_, amount)| amount.minor)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(
            read("10/07   (40.00)   Cafe incl fee 0.25"),
            Some(vec![-4_000])
        );
        assert_eq!(
            read("10/07   (40.00)   Fee 0.25 at Cafe"),
            Some(vec![-4_000])
        );
        assert_eq!(read("10/07             Cafe incl fee 0.25"), None);

        let header = Header::read(&line("Date     Description      Amount"), None);
        let amounts = super::super::amounts::read(
            &line("10/07    Cafe              40.00            5.00").words,
            Currency::USD,
        );
        assert!(header.is_some_and(|header| header.assign(&amounts).is_err()));
    }
}
