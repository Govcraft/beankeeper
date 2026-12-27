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
    pub(super) words: Range<usize>,
    pub(super) left: f64,
    pub(super) right: f64,
}

/// Every amount on a line, from left to right. A detached sign, symbol, or
/// mark belongs to the number beside it.
pub(super) fn read(words: &[Word], currency: Currency) -> Vec<PrintedAmount> {
    let mut amounts: Vec<PrintedAmount> = Vec::new();
    let mut index = 0;
    while index < words.len() {
        let prefix = words[index..]
            .iter()
            .take(2)
            .take_while(|word| word.text.chars().all(is_prefix))
            .count();
        // Prefer the longest reading, so "- $ 5.00" is one negative amount.
        let found = (0..=prefix).find_map(|start| {
            let end = index + prefix + 1;
            let text = words
                .get(index + start..end)?
                .iter()
                .map(|word| word.text.as_str())
                .collect::<String>();
            parse(&text, currency).map(|(minor, mark)| (index + start..end, minor, mark))
        });
        let Some((mut range, minor, mut mark)) = found else {
            index += 1;
            continue;
        };
        if mark.is_none()
            && let Some(next) = words.get(range.end)
            && let Some(detached) = read_mark(&next.text)
        {
            mark = Some(detached);
            range.end += 1;
        }
        index = range.end;
        amounts.push(PrintedAmount {
            minor,
            mark,
            left: words[range.start].left,
            right: words[range.end - 1].right,
            words: range,
        });
    }
    amounts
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
        assert_eq!(printed("130.49CR"), [(13_049, Some(Mark::Credit))]);
        assert_eq!(printed("130.49 DR"), [(13_049, Some(Mark::Debit))]);
    }

    #[test]
    fn other_numbers_are_not_amounts() {
        for text in [
            "1234", "10/05", "12.5", "1.234,56", "1,23.45", "4.125%", "#12.34", "(12.34",
            "v1.2.34", "é", "$", "-",
        ] {
            assert_eq!(printed(text), [], "{text}");
        }
    }
}
