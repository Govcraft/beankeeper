//! Amounts as banks print them: signs, parentheses, symbols, and CR or DR marks.

use std::ops::Range;

use beankeeper::types::Currency;

use super::text::Word;
use crate::commands::txn::parse_amount_to_minor;

/// Which way the bank marked the money as moving, from the customer's side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mark {
    /// `CR`: money in, or a balance in the customer's favor.
    Credit,
    /// `DR`: money out, or a balance the customer owes.
    Debit,
}

/// An amount with its place on the line.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PrintedAmount {
    /// Signed minor units as printed, before any mark is applied.
    pub(super) minor: i64,
    pub(super) mark: Option<Mark>,
    pub(super) symbol: Option<char>,
    /// The digits may continue a number before them, as in "1 234.56".
    pub(super) split: bool,
    pub(super) words: Range<usize>,
    pub(super) left: f64,
    pub(super) right: f64,
}

/// Every amount on a line, from left to right. A detached sign, symbol, or
/// mark belongs to the number one space away from it.
pub(super) fn read(words: &[Word], currency: Currency) -> Vec<PrintedAmount> {
    let mut amounts: Vec<PrintedAmount> = Vec::new();
    let mut index = 0;
    while index < words.len() {
        let prefix = words[index..]
            .windows(2)
            .take(2)
            .take_while(|pair| pair[0].text.chars().all(is_prefix) && adjoins(&pair[0], &pair[1]))
            .count();
        // Prefer the longest reading, so "- $ 5.00" is one negative amount.
        let found = (0..=prefix).find_map(|start| {
            let mut range = index + start..index + prefix + 1;
            let mut text = joined(words.get(range.clone())?);
            // A bracket that was left out could hide a minus sign.
            if start > 0 && joined(&words[index..range.start]).contains('(') {
                return None;
            }
            if text.contains('(')
                && !text.contains(')')
                && follows(words, range.end, |text| text == ")")
            {
                range.end += 1;
                text.push(')');
            }
            parse(&text, currency).map(|(minor, mark)| (range, text, minor, mark))
        });
        let Some((mut range, text, mut minor, mut mark)) = found else {
            // An open bracket makes the number behind it unreadable, not positive.
            let bracket = joined(&words[index..index + prefix]).contains('(');
            index += if bracket { prefix + 1 } else { 1 };
            continue;
        };
        if mark.is_none() && follows(words, range.end, |text| read_mark(text).is_some()) {
            mark = read_mark(&words[range.end].text);
            range.end += 1;
        }
        // A minus sign can trail the number, unless it belongs to the next one.
        if minor > 0
            && mark.is_none()
            && follows(words, range.end, |text| matches!(text, "-" | "−" | "–"))
            && !words.get(range.end + 1).is_some_and(|next| {
                next.text
                    .contains(|character: char| character.is_ascii_digit())
                    && adjoins(&words[range.end], next)
            })
        {
            minor = -minor;
            range.end += 1;
        }
        index = range.end;
        amounts.push(PrintedAmount {
            minor,
            mark,
            symbol: text
                .chars()
                .find(|character| matches!(character, '$' | '£' | '€')),
            split: continues_number(words, range.start, &text),
            left: words[range.start].left,
            right: words[range.end - 1].right,
            words: range,
        });
    }
    amounts
}

fn joined(words: &[Word]) -> String {
    words.iter().map(|word| word.text.as_str()).collect()
}

/// Whether at most one space separates two neighboring words.
pub(super) fn adjoins(left: &Word, right: &Word) -> bool {
    let character = |word: &Word| {
        let count = u32::try_from(word.text.chars().count()).unwrap_or(u32::MAX);
        (word.right - word.left) / f64::from(count.max(1))
    };
    right.left - left.right <= character(left).max(character(right)) * 1.5
}

fn follows(words: &[Word], end: usize, test: impl Fn(&str) -> bool) -> bool {
    end > 0
        && words
            .get(end)
            .is_some_and(|next| test(&next.text) && adjoins(&words[end - 1], next))
}

/// Whether a short number stands right before three digits and a fraction.
fn continues_number(words: &[Word], start: usize, text: &str) -> bool {
    start > 0
        && text.find('.') == Some(3)
        && text.starts_with(|character: char| character.is_ascii_digit())
        && {
            let before = &words[start - 1];
            let digits = before.text.trim_start_matches(is_prefix);
            (1..=3).contains(&digits.len())
                && digits.bytes().all(|byte| byte.is_ascii_digit())
                && adjoins(before, &words[start])
        }
}

/// Whether a word that is no amount looks like one in another notation, such
/// as "1.234,56" or "12.50EUR".
pub(super) fn resembles(text: &str) -> bool {
    let digit = |character: char| character.is_ascii_digit();
    let (Some(start), Some(end)) = (text.find(digit), text.rfind(digit)) else {
        return false;
    };
    let core = &text[start..=end];
    !text.contains(['%', '/', ':'])
        && text
            .chars()
            .filter(|character| character.is_alphabetic())
            .count()
            <= 3
        && core
            .chars()
            .all(|character| digit(character) || matches!(character, '.' | ',' | '\'' | '’'))
        && core
            .rsplit_once(['.', ','])
            .is_some_and(|(_, fraction)| fraction.len() == 2)
}

/// Whether the symbol can stand for the currency.
pub(super) fn symbol_fits(symbol: char, currency: Currency) -> bool {
    match symbol {
        '€' => currency == Currency::EUR,
        '£' => !matches!(
            currency.code(),
            "USD" | "EUR" | "CAD" | "AUD" | "NZD" | "CHF"
        ),
        _ => !matches!(
            currency.code(),
            "EUR" | "GBP" | "CHF" | "SEK" | "NOK" | "DKK"
        ),
    }
}

/// Whether a heading names another widely used currency, as in "Amount (EUR)".
pub(super) fn names_other_currency(words: &[Word], currency: Currency) -> bool {
    words.iter().any(|word| {
        let code = word
            .text
            .trim_matches(|character: char| !character.is_ascii_alphabetic());
        code != currency.code()
            && matches!(
                code,
                "USD" | "EUR" | "GBP" | "CAD" | "AUD" | "NZD" | "CHF" | "SEK" | "NOK" | "DKK"
            )
    })
}

const fn is_prefix(character: char) -> bool {
    matches!(character, '$' | '£' | '€' | '+' | '-' | '−' | '–' | '(')
}

fn read_mark(text: &str) -> Option<Mark> {
    match text
        .trim_end_matches(['.', ')'])
        .to_ascii_uppercase()
        .as_str()
    {
        "CR" => Some(Mark::Credit),
        "DR" | "OD" => Some(Mark::Debit),
        _ => None,
    }
}

/// Parse a number that prints every decimal place of its currency.
fn parse(text: &str, currency: Currency) -> Option<(i64, Option<Mark>)> {
    let start = text.find(|character: char| character.is_ascii_digit() || character == '.')?;
    let end = text.rfind(|character: char| character.is_ascii_digit())? + 1;
    let (prefix, digits, suffix) = (&text[..start], text.get(start..end)?, &text[end..]);
    if !prefix.chars().all(is_prefix) {
        return None;
    }
    let (whole, fraction) = digits.split_once('.')?;
    if fraction.len() != usize::from(currency.minor_units())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || !is_grouped(whole)
    {
        return None;
    }
    let minus = |text: &str| text.contains(['-', '−', '–']);
    let (closed, mark) = match suffix {
        ")" => (true, None),
        "" | "+" | "-" | "−" | "–" => (false, None),
        other => (false, Some(read_mark(other)?)),
    };
    if prefix.contains('(') != closed {
        return None;
    }
    let whole = if whole.is_empty() { "0" } else { whole };
    let magnitude = format!("{}.{fraction}", whole.replace(',', ""));
    let minor = parse_amount_to_minor(&magnitude, currency).ok()?;
    let negative = closed || minus(prefix) || (mark.is_none() && minus(suffix));
    Some((if negative { -minor } else { minor }, mark))
}

/// Digits without separators, or with a comma before every third digit.
fn is_grouped(whole: &str) -> bool {
    let mut groups = whole.split(',');
    let first = groups.next().unwrap_or_default();
    let digits = |group: &str| group.bytes().all(|byte| byte.is_ascii_digit());
    let mut rest = groups.peekable();
    digits(first)
        && (rest.peek().is_none() || (1..=3).contains(&first.len()))
        && rest.all(|group| group.len() == 3 && digits(group))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn printed(text: &str) -> Vec<(i64, Option<Mark>)> {
        let words = text
            .split_whitespace()
            .map(|text| Word {
                text: text.to_owned(),
                left: 0.0,
                right: 0.0,
            })
            .collect::<Vec<_>>();
        read(&words, Currency::USD)
            .into_iter()
            .map(|amount| (amount.minor, amount.mark))
            .collect()
    }

    #[test]
    fn amounts_are_read_in_the_forms_banks_print() {
        for (text, minor) in [
            ("1,234.56", 123_456),
            ("$1234.56", 123_456),
            (".45", 45),
            ("-130.49", -13_049),
            ("-$130.49", -13_049),
            ("$-130.49", -13_049),
            ("- $ 130.49", -13_049),
            ("130.49-", -13_049),
            ("($130.49)", -13_049),
            ("−130.49", -13_049),
            ("+ 130.49", 13_049),
        ] {
            assert_eq!(printed(text), [(minor, None)], "{text}");
        }
        for text in ["( 130.49 )", "($ 130.49)", "130.49 -"] {
            assert_eq!(printed(text), [(-13_049, None)], "{text}");
        }
        assert_eq!(printed("130.49CR"), [(13_049, Some(Mark::Credit))]);
        assert_eq!(printed("130.49 DR"), [(13_049, Some(Mark::Debit))]);
    }

    #[test]
    fn other_numbers_are_not_amounts() {
        for text in [
            "1234", "10/05", "12.5", "1.234,56", "1,23.45", "4.125%", "#12.34", "(12.34",
            "( 12.34", "v1.2.34", "é", "$", "-",
        ] {
            assert_eq!(printed(text), [], "{text}");
        }
        for text in ["1.234,56", "12.50EUR", "1'234.56", "12.34*"] {
            assert!(resembles(text), "{text}");
        }
        for text in ["4.12%", "10/05", "12.5", "1234", "STORE"] {
            assert!(!resembles(text), "{text}");
        }
    }
}
