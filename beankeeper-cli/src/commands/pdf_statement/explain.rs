//! What the text around the rows means, when that is certain.
//!
//! Matching balances cannot show that rows which add up to zero belong to the
//! account or were posted at all; only the text above them can. So a line is
//! explained by words that statements print about themselves and by amounts
//! that follow from the rows. Every other line is in doubt.

use std::collections::BTreeSet;

use super::{
    amounts::PrintedAmount,
    layout::BalanceKind,
    reader::{Reading, Scope},
    text::{Line, Page, Word},
};

/// Words that name parts of a statement, in singular form. A word belongs here
/// only if a title made of these words alone cannot hide that rows are not
/// posted, repeat other rows, or belong to another account.
#[rustfmt::skip]
const VOCABULARY: &[&str] = &[
    "a", "account", "activity", "added", "addition", "adjustment", "advance", "amount", "an",
    "and", "annual", "are", "atm", "available", "average", "balance", "bank", "banking",
    "beginning", "billing", "brought", "by", "card", "carried", "cash", "charge", "charged",
    "check", "checking", "cleared", "close", "closing", "code", "continued", "convention",
    "credit", "customer", "cutoff", "cycle", "daily", "date", "day", "debit", "deducted",
    "deduction", "deposit", "description", "detail", "direct", "due", "during", "earned",
    "effective", "electronic", "ending", "entering", "fee", "finance", "for", "forward", "from",
    "history", "id", "in", "interest", "into", "item", "ledger", "less", "liability", "limit",
    "line", "loan", "low", "lowest", "maintenance", "merchant", "minimum", "minus", "miscellaneous",
    "money", "month", "monthly", "name", "negative", "net", "new", "no", "number", "of",
    "on", "online", "opening", "order", "other", "our", "out", "overdraft", "page", "paid",
    "particular", "past", "payee", "payment", "percentage", "period", "plus", "point", "positive",
    "post", "posted", "posting", "previous", "prior", "purchase", "rate", "received", "reference",
    "ref", "refund", "running", "sale", "savings", "saving", "section", "sequence",
    "service", "sign", "standard", "starting", "statement", "subtotal", "subtraction",
    "summary", "the", "this", "through", "to", "total", "tran", "transaction", "transfer", "txn",
    "type", "value", "window", "wire", "with", "withdrawal", "year", "ytd", "your",
];

/// Words that explain an amount beside them, which is then checked against the
/// rows, but not a title: "Transactions after closing" are not in the balance.
const LABEL_WORDS: [&str; 6] = ["after", "as", "before", "current", "returned", "since"];

const MONTHS: [&str; 12] = [
    "january",
    "february",
    "march",
    "april",
    "may",
    "june",
    "july",
    "august",
    "september",
    "october",
    "november",
    "december",
];

/// Why a line without a known meaning stops the import.
pub(super) const UNKNOWN_TEXT: &str =
    "nothing explains this line, and it could change what the rows below it are";
pub(super) const UNKNOWN_LABEL: &str = "nothing explains what this amount is";
pub(super) const TRAILING_TEXT: &str =
    "nothing explains this line, and it could be a note about the rows above it";
pub(super) const NOT_POSTED: &str = "it may say that a transaction has not posted";
const UNKNOWN_AMOUNT: &str = "its amount does not follow from the rows and balances";

/// The words of a line in lower case, split where print joins two words.
fn tokens(words: &[Word]) -> impl Iterator<Item = &str> {
    words.iter().flat_map(|word| {
        // A date or a hidden account number stays whole.
        let parts: Box<dyn Iterator<Item = &str>> = if word
            .text
            .contains(|character: char| character.is_ascii_digit())
        {
            Box::new(std::iter::once(word.text.as_str()))
        } else {
            Box::new(
                word.text
                    .split(|character: char| !character.is_alphanumeric()),
            )
        };
        parts.filter(|part| {
            part.contains(char::is_alphanumeric) || part.contains(char::REPLACEMENT_CHARACTER)
        })
    })
}

fn is_known(token: &str) -> bool {
    let token = token
        .trim_matches(|character: char| !character.is_alphanumeric() && character != '%')
        .to_lowercase();
    if token.contains(|character: char| character.is_ascii_digit()) {
        return is_date_or_count(&token);
    }
    // More than one account is never what a single account's line says.
    if matches!(
        token.as_str(),
        "accounts" | "banks" | "customers" | "statements"
    ) {
        return false;
    }
    let singular = token.strip_suffix('s').unwrap_or(&token);
    VOCABULARY.contains(&token.as_str())
        || VOCABULARY.contains(&singular)
        || MONTHS
            .iter()
            .any(|month| *month == token || (token.len() == 3 && month.starts_with(&token)))
}

/// Digits that cannot be an account number: a date, a year, a rate, or a count.
fn is_date_or_count(token: &str) -> bool {
    let digits = token.chars().filter(char::is_ascii_digit).count();
    let plain = digits == token.len();
    let is_year = plain && digits == 4 && (token.starts_with("19") || token.starts_with("20"));
    let is_date = !plain
        && digits <= 8
        && token
            .chars()
            .filter(|character| matches!(character, '/' | '-' | '.'))
            .count()
            <= 2
        && token
            .chars()
            .all(|character| character.is_ascii_digit() || matches!(character, '/' | '-' | '.'))
        && token
            .split(['/', '-', '.'])
            .all(|part| matches!(part.len(), 1 | 2 | 4));
    let is_percentage = token.ends_with('%');
    let is_ordinal = ["st", "nd", "rd", "th"]
        .iter()
        .any(|suffix| token.strip_suffix(suffix).is_some_and(|day| day.len() <= 2));
    is_year || is_date || is_percentage || is_ordinal || (plain && digits <= 3)
}

/// Whether every word is one that statements print about themselves.
pub(super) fn is_explained(words: &[Word]) -> bool {
    tokens(words).all(is_known)
}

/// Whether every word beside an amount is one that statements print.
pub(super) fn is_label(words: &[Word]) -> bool {
    tokens(words).all(|token| {
        is_known(token)
            || LABEL_WORDS
                .iter()
                .any(|word| token.eq_ignore_ascii_case(word))
    })
}

/// The words of a line that have no known meaning.
pub(super) fn unknown_words(words: &[Word]) -> BTreeSet<String> {
    tokens(words)
        .filter(|token| {
            !token.contains(|character: char| character.is_ascii_digit()) && !is_known(token)
        })
        .map(str::to_lowercase)
        .collect()
}

fn has(words: &[Word], wanted: &str) -> bool {
    tokens(words).any(|token| token.eq_ignore_ascii_case(wanted))
}

/// Whether text says that something is not, or not yet, part of the balance.
pub(super) fn is_not_posted(words: &[Word]) -> bool {
    let tokens = tokens(words).map(str::to_lowercase).collect::<Vec<_>>();
    let has = |wanted: &[&str]| tokens.iter().any(|token| wanted.contains(&token.as_str()));
    has(&[
        "pending",
        "hold",
        "holds",
        "held",
        "declined",
        "unposted",
        "unsettled",
        "uncleared",
        "preauthorization",
        "authorization",
        "authorizations",
        "memo",
    ]) || (has(&["not", "no", "yet"]) && has(&["post", "posted", "posting", "cleared", "settled"]))
}

/// Whether a title announces a summary, whose rows repeat other rows.
pub(super) fn is_summary(words: &[Word]) -> bool {
    has(words, "summary")
}

/// Whether a line only helps the reader turn the pages.
pub(super) fn is_page_note(words: &[Word]) -> bool {
    (has(words, "continued") || has(words, "page"))
        && tokens(words).all(|token| is_known(token) || token.eq_ignore_ascii_case("next"))
}

/// Whether a label names a figure that is not money moved in this period, such
/// as an available credit or a total for the year.
pub(super) fn is_figure(label: &[Word]) -> bool {
    let has = |wanted: &str| has(label, wanted);
    is_label(label)
        && ([
            "average",
            "available",
            "limit",
            "minimum",
            "lowest",
            "ytd",
            "rate",
        ]
        .iter()
        .any(|word| has(word))
            || (has("year") && has("date"))
            || (has("past") && has("due")))
}

/// Whether the amounts stand inside running prose, such as a notice about fees.
pub(super) fn is_prose(line: &Line, amounts: &[PrintedAmount]) -> bool {
    let is_lower = |word: &Word| word.text.starts_with(|c: char| c.is_ascii_lowercase());
    let lower = line.words.iter().filter(|word| is_lower(word)).count();
    line.words.len() >= 8
        && lower * 2 > line.words.len()
        && amounts.iter().all(|amount| {
            let beside = |index: Option<usize>| {
                index
                    .and_then(|index| line.words.get(index))
                    .filter(|word| is_lower(word))
            };
            beside(amount.words.start.checked_sub(1))
                .is_some_and(|word| amount.left - word.right < line.height)
                && beside(Some(amount.words.end))
                    .is_none_or(|word| word.left - amount.right < line.height)
        })
}

/// Text at the same height on every page, such as a letterhead. Numbers may
/// differ, as in "Page 1 of 3".
pub(super) struct Furniture(Vec<(String, f64)>);

impl Furniture {
    pub(super) fn read(pages: &[Page]) -> Self {
        let [first, rest @ ..] = pages else {
            return Self(Vec::new());
        };
        if rest.is_empty() {
            return Self(Vec::new());
        }
        Self(
            first
                .lines
                .iter()
                .map(|line| (shape(line), line.baseline))
                .filter(|(text, baseline)| {
                    rest.iter().all(|page| {
                        page.lines.iter().any(|line| {
                            (line.baseline - baseline).abs() < line.height && shape(line) == *text
                        })
                    })
                })
                .collect(),
        )
    }

    pub(super) fn contains(&self, line: &Line) -> bool {
        let text = shape(line);
        self.0.iter().any(|(known, baseline)| {
            (line.baseline - baseline).abs() < line.height && *known == text
        })
    }
}

fn shape(line: &Line) -> String {
    line.text()
        .chars()
        .map(|character| {
            if character.is_ascii_digit() {
                '0'
            } else {
                character
            }
        })
        .collect()
}

/// Every amount a statement can print about rows without being one of them.
struct Figures(BTreeSet<i128>);

impl Figures {
    /// Collect the balances after each row, and the totals by direction,
    /// section, page, and kind of charge. `rows` are positions in the reading.
    fn of(reading: &Reading, amounts: &[i64], account: Option<usize>) -> Self {
        let rows = reading
            .rows
            .iter()
            .zip(amounts)
            .filter(|(row, _)| account.is_none() || row.account == account)
            .map(|(row, &amount)| (row, i128::from(amount)))
            .collect::<Vec<_>>();
        let mut found = BTreeSet::from([0]);
        let net = rows.iter().map(|(_, amount)| amount).sum::<i128>();
        found.insert(net.abs());
        for balance in reading
            .balances
            .iter()
            .filter(|balance| account.is_none_or(|index| balance.scope == Scope::Account(index)))
        {
            // An owed balance grows when money goes out.
            for direction in [1, -1] {
                let start = i128::from(balance.amount.minor).abs()
                    - if balance.kind == BalanceKind::Closing {
                        net * direction
                    } else {
                        0
                    };
                let mut oldest_first = start;
                let mut newest_first = start + net * direction;
                found.extend([oldest_first.abs(), newest_first.abs()]);
                for (_, amount) in &rows {
                    oldest_first += amount * direction;
                    newest_first -= amount * direction;
                    found.extend([oldest_first.abs(), newest_first.abs()]);
                }
            }
        }
        let mut total = |test: &dyn Fn(&super::reader::ReadRow) -> bool| {
            for incoming in [true, false] {
                let sum = rows
                    .iter()
                    .filter(|(row, amount)| (*amount > 0) == incoming && test(row))
                    .map(|(_, amount)| amount)
                    .sum::<i128>();
                found.insert(sum.abs());
            }
        };
        total(&|_| true);
        for page in rows
            .iter()
            .map(|(row, _)| row.page)
            .collect::<BTreeSet<_>>()
        {
            total(&|row| row.page == page);
        }
        for section in 0..reading.sections.len() {
            total(&|row| row.movement.section() == Some(section));
        }
        for kind in ["interest", "fee", "charge", "check"] {
            total(&|row| row.description.to_lowercase().contains(kind));
        }
        Self(found)
    }
}

/// Give every line whose amounts do not follow from the rows a problem.
/// `amounts` are the rows' amounts as money into the account.
pub(super) fn check_amounts(reading: &mut Reading, amounts: &[i64]) {
    let all = Figures::of(reading, amounts, None);
    let by_account = reading
        .unread
        .iter()
        .filter_map(|unread| unread.account)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|account| (account, Figures::of(reading, amounts, Some(account))))
        .collect::<Vec<_>>();
    for unread in &mut reading.unread {
        let known = |minor: &i64| {
            let minor = i128::from(*minor).abs();
            all.0.contains(&minor)
                || by_account.iter().any(|(account, figures)| {
                    Some(*account) == unread.account && figures.0.contains(&minor)
                })
        };
        if unread.line.problem.is_none() && !unread.figures.iter().all(known) {
            unread.line.problem = Some(UNKNOWN_AMOUNT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<Word> {
        text.split_whitespace()
            .map(|text| Word {
                text: text.to_owned(),
                left: 0.0,
                right: 0.0,
            })
            .collect()
    }

    #[test]
    fn statement_titles_are_explained() {
        for text in [
            "DEPOSITS AND OTHER CREDITS (continued)",
            "Checks Paid",
            "Daily Ending Balance",
            "ATM & Debit Card Withdrawals",
            "Page 2 of 3",
            "Statement period 10/01/2026 - 10/31/2026",
            "Statement Period: October 1, 2026 through October 31, 2026",
            "Sign convention: Negative (-) = Purchase/Charge; Positive (+) = Payment/Refund Credit",
            "--------------------",
        ] {
            assert!(is_explained(&words(text)), "{text}");
        }
    }

    #[test]
    fn titles_that_change_what_rows_mean_are_not() {
        for text in [
            "Pending transactions",
            "Memo posted items",
            "Transactions in process",
            "Processing transactions",
            "Holds",
            "Declined transactions",
            "Transactions after the closing date",
            "Transactions since your last statement",
            "Recent card activity not yet posted",
            "Beginning balance (all accounts)",
            "Combined Opening Balance",
            "REGULAR SHARES ID 0001",
            "Holiday Fund 1000000002",
            "Account 123456 Tax",
            "Card 4810",
        ] {
            assert!(!is_explained(&words(text)), "{text}");
        }
    }
}
