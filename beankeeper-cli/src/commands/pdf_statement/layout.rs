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

/// Where the rows print the reference the caller asked for.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ReferencePlace {
    BeforeDate,
    Between(f64, f64),
}

/// The headings that apply to the rows below them.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Header {
    columns: Vec<Column>,
    reference: Option<ReferencePlace>,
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
        Some(Self { columns, reference })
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

    /// The column of each trailing amount, or none when they do not line up.
    /// Extra amounts on the left belong to the description.
    pub(super) fn assign(&self, amounts: &[PrintedAmount]) -> Option<Vec<ColumnKind>> {
        let mut taken = vec![false; self.columns.len()];
        amounts
            .iter()
            .skip(amounts.len().saturating_sub(self.columns.len()))
            .map(|amount| {
                let (index, column) =
                    self.columns.iter().enumerate().min_by(|(_, a), (_, b)| {
                        a.distance(amount).total_cmp(&b.distance(amount))
                    })?;
                (!std::mem::replace(&mut taken[index], true)).then_some(column.kind)
            })
            .collect()
    }
}

impl Column {
    /// Banks align amounts with either edge or the middle of the heading.
    fn distance(&self, amount: &PrintedAmount) -> f64 {
        let middle = f64::midpoint(self.left, self.right);
        (self.left - amount.left)
            .abs()
            .min((self.right - amount.right).abs())
            .min((middle - f64::midpoint(amount.left, amount.right)).abs())
    }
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
        ["balance", "forward"] | ["balance", "brought", "forward"] => Some(BalanceKind::Opening),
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
