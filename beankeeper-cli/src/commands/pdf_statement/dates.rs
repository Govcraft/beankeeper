//! Dates as banks print them, including rows that leave out the year.

use beankeeper::types::Currency;
use chrono::{Datelike, Months, NaiveDate};

use super::{PdfStatementError, text::Word};

/// The `--date-format` default, which for a PDF means "recognize the dates".
const DEFAULT_FORMAT: &str = "%Y-%m-%d";
/// Formats that name the month or put the year first, so the order is certain.
const CERTAIN: [&str; 14] = [
    DEFAULT_FORMAT,
    "%Y/%m/%d",
    "%B %d, %Y",
    "%B %d %Y",
    "%d %B %Y",
    "%d-%B-%Y",
    "%d-%B-%y",
    "%d/%B/%Y",
    "%B %d",
    "%B. %d",
    "%d %B",
    "%d-%B",
    "%B-%d",
    "%d/%B",
];
const MONTH_FIRST: [&str; 6] = [
    "%m/%d/%Y", "%m/%d/%y", "%m-%d-%Y", "%m-%d-%y", "%m/%d", "%m-%d",
];
const DAY_FIRST: [&str; 8] = [
    "%d/%m/%Y", "%d/%m/%y", "%d-%m-%Y", "%d-%m-%y", "%d.%m.%Y", "%d.%m.%y", "%d/%m", "%d-%m",
];

/// The date formats that apply to one statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DateFormats(Vec<String>);

/// A printed date and the number of words it takes up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrintedDate {
    pub(super) words: usize,
    value: PrintedValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrintedValue {
    Full(NaiveDate),
    /// Text and format of a date without a year.
    Yearless(String, String),
}

impl DateFormats {
    /// Use the caller's format, or settle whether numeric dates put the day or
    /// the month first from every date that starts a statement row.
    ///
    /// # Errors
    ///
    /// Returns [`PdfStatementError::AmbiguousDates`] when the rows fit both
    /// orders and the currency does not settle it.
    pub(super) fn detect<'a>(
        requested: &str,
        currency: Currency,
        starts: impl Iterator<Item = &'a [Word]>,
    ) -> Result<Self, PdfStatementError> {
        if requested != DEFAULT_FORMAT {
            return Ok(Self(vec![requested.to_owned()]));
        }
        let certain = Self::from_formats(&CERTAIN);
        let (month_first, day_first) = (
            Self::from_formats(&MONTH_FIRST),
            Self::from_formats(&DAY_FIRST),
        );
        let (mut months, mut days, mut numeric) = (0_usize, 0_usize, 0_usize);
        for words in starts {
            if certain.read(words).is_some() {
                continue;
            }
            let (month, day) = (month_first.read(words), day_first.read(words));
            months += usize::from(month.is_some());
            days += usize::from(day.is_some());
            numeric += usize::from(month.is_some() || day.is_some());
        }
        let order = match (months == numeric, days == numeric) {
            (true, true) if numeric > 0 && currency != Currency::USD => {
                return Err(PdfStatementError::AmbiguousDates);
            }
            (true, _) => month_first,
            // When neither order fits every row, the rows that fail stay unread.
            (false, false) if months >= days => month_first,
            (false, _) => day_first,
        };
        Ok(Self(certain.0.into_iter().chain(order.0).collect()))
    }

    fn from_formats(formats: &[&str]) -> Self {
        Self(formats.iter().map(|&format| format.to_owned()).collect())
    }

    /// The date that starts at the first word, preferring one with a year.
    pub(super) fn read(&self, words: &[Word]) -> Option<PrintedDate> {
        let printed = |format: &String| {
            let count = format.split_whitespace().count();
            let text = super::text::join(words.get(..count)?);
            let text = text.trim_end_matches([',', ':', ';']);
            let value = if format.contains("%y") || format.contains("%Y") {
                PrintedValue::Full(parse(text, format)?)
            } else {
                // Any leap year accepts every calendar day.
                parse(&format!("{text} 2000"), &format!("{format} %Y"))?;
                PrintedValue::Yearless(text.to_owned(), format.clone())
            };
            Some(PrintedDate {
                words: count,
                value,
            })
        };
        let mut yearless = None;
        for date in self.0.iter().filter_map(printed) {
            match date.value {
                PrintedValue::Full(_) => return Some(date),
                PrintedValue::Yearless(..) => yearless = yearless.or(Some(date)),
            }
        }
        yearless
    }

    /// The closing date of a printed period such as "October 1 - October 31, 2026".
    pub(super) fn period_end(&self, words: &[Word]) -> Option<NaiveDate> {
        words.iter().enumerate().find_map(|(index, word)| {
            let text = word.text.to_lowercase();
            let rest = &words[index + 1..];
            match text.as_str() {
                "-" | "–" | "—" | "to" | "through" | "thru" => self.full(rest),
                _ => None,
            }
        })
    }

    /// The date a line labels as the statement's own date.
    pub(super) fn statement_date(&self, words: &[Word]) -> Option<NaiveDate> {
        let label = words.iter().position(|word| {
            let text = word.text.to_lowercase();
            ["closing", "statement", "ending"].contains(&text.as_str())
        })?;
        (label + 1..words.len())
            .take(4)
            .find_map(|index| self.full(&words[index..]))
    }

    fn full(&self, words: &[Word]) -> Option<NaiveDate> {
        match self.read(words)?.value {
            PrintedValue::Full(date) => Some(date),
            PrintedValue::Yearless(..) => None,
        }
    }
}

impl PrintedDate {
    /// The calendar date, taking a missing year from the statement period:
    /// the latest such day that is not after the period ends.
    pub(super) fn resolve(&self, period_end: Option<NaiveDate>) -> Option<NaiveDate> {
        match &self.value {
            PrintedValue::Full(date) => Some(*date),
            PrintedValue::Yearless(text, format) => {
                let end = period_end?;
                [end.year(), end.year() - 1]
                    .into_iter()
                    .filter_map(|year| parse(&format!("{text} {year}"), &format!("{format} %Y")))
                    .find(|date| *date <= end)
                    .filter(|date| {
                        end.checked_sub_months(Months::new(12))
                            .is_some_and(|start| *date > start)
                    })
            }
        }
    }
}

/// Parse a date, refusing two-digit years read as the first century.
fn parse(text: &str, format: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text, format)
        .ok()
        .filter(|date| date.year() >= 1970)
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

    fn detect(currency: Currency, rows: &[&str]) -> Result<DateFormats, PdfStatementError> {
        let rows = rows.iter().map(|row| words(row)).collect::<Vec<_>>();
        DateFormats::detect(DEFAULT_FORMAT, currency, rows.iter().map(Vec::as_slice))
    }

    #[test]
    fn dates_are_read_in_the_forms_banks_print() -> Result<(), PdfStatementError> {
        let formats = detect(Currency::USD, &[])?;
        for (text, count) in [
            ("2026-10-05 STORE", 1),
            ("10/05/2026 STORE", 1),
            ("10/05/26 STORE", 1),
            ("October 5, 2026 STORE", 3),
            ("Oct 5 2026 STORE", 3),
            ("5 Oct 2026 STORE", 3),
            ("05-Oct-26 STORE", 1),
            ("10/05 STORE", 1),
            ("Oct 05 STORE", 2),
            ("5 Oct STORE", 2),
        ] {
            let date = formats.read(&words(text));
            assert_eq!(date.as_ref().map(|date| date.words), Some(count), "{text}");
            assert_eq!(
                date.and_then(|date| date.resolve(NaiveDate::from_ymd_opt(2026, 10, 31))),
                NaiveDate::from_ymd_opt(2026, 10, 5),
                "{text}"
            );
        }
        for text in ["STORE 10/05", "13/45 STORE", "1234 STORE", "12.50 STORE"] {
            assert_eq!(formats.read(&words(text)), None, "{text}");
        }
        Ok(())
    }

    #[test]
    fn a_missing_year_comes_from_the_period_end() -> Result<(), PdfStatementError> {
        let formats = detect(Currency::USD, &[])?;
        let end = formats.period_end(&words(
            "Statement period December 19, 2026 to January 18, 2027",
        ));
        assert_eq!(end, NaiveDate::from_ymd_opt(2027, 1, 18));
        let resolve = |text| {
            formats
                .read(&words(text))
                .and_then(|date| date.resolve(end))
        };
        assert_eq!(resolve("12/24"), NaiveDate::from_ymd_opt(2026, 12, 24));
        assert_eq!(resolve("01/02"), NaiveDate::from_ymd_opt(2027, 1, 2));
        assert_eq!(
            formats
                .read(&words("12/24"))
                .and_then(|date| date.resolve(None)),
            None
        );
        Ok(())
    }

    #[test]
    fn rows_settle_whether_the_day_or_month_comes_first() -> Result<(), PdfStatementError> {
        let october = NaiveDate::from_ymd_opt(2026, 10, 5);
        let resolve = |formats: &DateFormats, text| {
            formats
                .read(&words(text))
                .and_then(|date| date.resolve(None))
        };
        let formats = detect(Currency::GBP, &["05/10/2026", "23/10/2026"])?;
        assert_eq!(resolve(&formats, "05/10/2026"), october);
        let formats = detect(Currency::USD, &["10/05/2026"])?;
        assert_eq!(resolve(&formats, "10/05/2026"), october);
        assert!(matches!(
            detect(Currency::GBP, &["05/10/2026"]),
            Err(PdfStatementError::AmbiguousDates)
        ));
        Ok(())
    }
}
