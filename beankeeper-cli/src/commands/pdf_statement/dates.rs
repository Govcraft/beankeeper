//! Dates as banks print them, including rows that leave out the year.

use chrono::{Datelike, Days, NaiveDate};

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

/// The longest statement period, a quarter with some room.
const LONGEST_PERIOD: u64 = 100;
/// The period assumed before a statement date that is printed alone.
const USUAL_PERIOD: u64 = 31;
/// How long before a period a purchase can be made and still post in it.
const LATE_POSTING: u64 = 60;
/// Words that say a range of dates is the statement's own.
const PERIOD_LABELS: [&str; 7] = [
    "statement",
    "billing",
    "cycle",
    "closing",
    "opening/closing",
    "activity",
    "beginning",
];

/// The dates one statement covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Period {
    start: NaiveDate,
    end: NaiveDate,
}

impl Period {
    pub(super) const fn end(self) -> NaiveDate {
        self.end
    }
}

/// The date formats that apply to one statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DateFormats(Vec<String>);

/// A printed date and the number of words it takes up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PrintedDate {
    pub(super) words: usize,
    value: PrintedValue,
    /// The same date when the word read as its year may belong to the
    /// description, as in "Mar 03 2027 ELM ST CAFE".
    without_year: Option<Yearless>,
}

/// Text and format of a date without a year.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Yearless {
    text: String,
    format: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrintedValue {
    Full(NaiveDate),
    Yearless(Yearless),
}

impl DateFormats {
    /// Use the caller's format, or settle whether numeric dates put the day or
    /// the month first. Every date that starts a row must fit the order, and
    /// when both orders fit, only one may agree with the statement period.
    ///
    /// # Errors
    ///
    /// Returns [`PdfStatementError::AmbiguousDates`] when neither the rows nor
    /// the period settle the order.
    pub(super) fn detect<'a>(
        requested: &str,
        starts: impl Iterator<Item = &'a [Word]>,
        lines: &[&[Word]],
    ) -> Result<Self, PdfStatementError> {
        if requested != DEFAULT_FORMAT {
            return Ok(Self(vec![requested.to_owned()]));
        }
        let certain = Self::from_formats(&CERTAIN);
        let (month_first, day_first) = (
            Self::from_formats(&MONTH_FIRST),
            Self::from_formats(&DAY_FIRST),
        );
        let (mut months, mut days) = (0_usize, 0_usize);
        let mut numeric = Vec::new();
        for words in starts.filter(|words| certain.read(words).is_none()) {
            let (month, day) = (month_first.read(words), day_first.read(words));
            months += usize::from(month.is_some());
            days += usize::from(day.is_some());
            if month.is_some() || day.is_some() {
                numeric.push(words);
            }
        }
        let with_order = |order: &Self| Self(certain.0.iter().chain(&order.0).cloned().collect());
        let (month_first, day_first) = (with_order(&month_first), with_order(&day_first));
        Ok(match (months == numeric.len(), days == numeric.len()) {
            (true, true) if !numeric.is_empty() => {
                let fits = |order: &Self, allowance| {
                    let periods = lines
                        .iter()
                        .filter_map(|words| order.period(words))
                        .collect::<Vec<_>>();
                    !periods.is_empty()
                        && numeric.iter().all(|words| {
                            order
                                .read(words)
                                .is_some_and(|date| date.is_within(&periods, allowance))
                        })
                };
                let settled = [LATE_POSTING, 0].into_iter().find_map(|allowance| {
                    match (fits(&month_first, allowance), fits(&day_first, allowance)) {
                        (true, false) => Some(true),
                        (false, true) => Some(false),
                        _ => None,
                    }
                });
                match settled {
                    Some(true) => month_first,
                    Some(false) => day_first,
                    None => return Err(PdfStatementError::AmbiguousDates),
                }
            }
            (true, _) => month_first,
            // When neither order fits every row, the rows that fail stay unread.
            (false, false) if months >= days => month_first,
            (false, _) => day_first,
        })
    }

    fn from_formats(formats: &[&str]) -> Self {
        Self(formats.iter().map(|&format| format.to_owned()).collect())
    }

    /// The date that starts at the first word, preferring one with a year.
    pub(super) fn read(&self, words: &[Word]) -> Option<PrintedDate> {
        let printed = |format: &String| {
            let count = format.split_whitespace().count();
            let text = super::text::join(words.get(..count)?);
            let text = text
                .trim_start_matches('(')
                .trim_end_matches([',', ':', ';', ')']);
            let value = if format.contains("%y") || format.contains("%Y") {
                PrintedValue::Full(parse(text, format)?)
            } else {
                // Any leap year accepts every calendar day.
                parse(&format!("{text} 2000"), &format!("{format} %Y"))?;
                PrintedValue::Yearless(Yearless {
                    text: text.to_owned(),
                    format: format.clone(),
                })
            };
            Some((count, value))
        };
        let (mut full, mut yearless) = (None, None);
        for (words, value) in self.0.iter().filter_map(printed) {
            match value {
                PrintedValue::Full(_) => full = full.or(Some((words, value))),
                PrintedValue::Yearless(date) => yearless = yearless.or(Some((words, date))),
            }
        }
        match (full, yearless) {
            (Some((words, value)), yearless) => Some(PrintedDate {
                words,
                value,
                without_year: yearless.map(|(_, date)| date),
            }),
            (None, Some((words, date))) => Some(PrintedDate {
                words,
                value: PrintedValue::Yearless(date),
                without_year: None,
            }),
            (None, None) => None,
        }
    }

    /// The statement period a line prints, such as "October 1 - October 31,
    /// 2026" or "Statement Date: 10/31/2026". A range that is not labeled as
    /// the statement's, or is longer than a statement covers, is a notice.
    pub(super) fn period(&self, words: &[Word]) -> Option<Period> {
        let words = split_ranges(words);
        self.range(&words).or_else(|| self.statement_date(&words))
    }

    fn range(&self, words: &[Word]) -> Option<Period> {
        words.iter().enumerate().find_map(|(index, word)| {
            if !matches!(
                word.text.to_lowercase().as_str(),
                "-" | "–" | "—" | "to" | "through" | "thru"
            ) {
                return None;
            }
            let end = self.full(&words[index + 1..])?;
            let (first, start) = (0..index).find_map(|first| {
                let date = self.read(&words[first..index])?;
                (first + date.words == index).then_some((first, date))
            })?;
            let start = match start.value {
                PrintedValue::Full(date) => date,
                PrintedValue::Yearless(date) => date.latest(end)?,
            };
            let label = words[..first].iter().map(label).collect::<Vec<_>>();
            let labeled = matches!(
                label.iter().map(String::as_str).collect::<Vec<_>>()[..],
                [] | ["for" | "from" | "period"]
            ) || label
                .iter()
                .any(|name| PERIOD_LABELS.contains(&name.as_str()));
            (labeled && start <= end && end <= start.checked_add_days(Days::new(LONGEST_PERIOD))?)
                .then_some(Period { start, end })
        })
    }

    /// Read "Statement Date" or "Closing Date" with nothing between the label
    /// and the date. Without the word "statement" the label must start the line.
    fn statement_date(&self, words: &[Word]) -> Option<Period> {
        (1..words.len()).find_map(|index| {
            let end = self.full(&words[index..])?;
            let names = words[..index].iter().map(label).collect::<Vec<_>>();
            let phrase = names
                .iter()
                .rev()
                .take_while(|name| {
                    matches!(
                        name.as_str(),
                        "statement" | "closing" | "ending" | "end" | "period" | "date" | "billing"
                    )
                })
                .count();
            let phrase = &names[index - phrase..];
            let has = |wanted: &str| phrase.iter().any(|name| name == wanted);
            ((has("statement") && phrase.len() > 1)
                || (has("closing") && has("date") && phrase.len() == index))
                .then_some(Period {
                    start: end.checked_sub_days(Days::new(USUAL_PERIOD))?,
                    end,
                })
        })
    }

    fn full(&self, words: &[Word]) -> Option<NaiveDate> {
        match self.read(words)?.value {
            PrintedValue::Full(date) => Some(date),
            PrintedValue::Yearless(_) => None,
        }
    }
}

impl PrintedDate {
    /// The calendar date. A missing year must follow from the statement
    /// periods without doubt, because no balance can reveal a wrong one.
    ///
    /// # Errors
    ///
    /// Says why the year is not certain.
    pub(super) fn resolve(&self, periods: &[Period]) -> Result<NaiveDate, &'static str> {
        match &self.value {
            PrintedValue::Yearless(date) => date.resolve(periods),
            PrintedValue::Full(_)
                if !periods.is_empty() && !self.is_within(periods, LATE_POSTING) =>
            {
                Err("its date is outside the statement period")
            }
            PrintedValue::Full(date) => match &self.without_year {
                Some(yearless)
                    if yearless
                        .resolve(periods)
                        .is_ok_and(|resolved| resolved != *date) =>
                {
                    Err("its year does not fit the statement period")
                }
                _ => Ok(*date),
            },
        }
    }
}

impl PrintedDate {
    /// Whether the date falls in a period, or up to `allowance` days before it.
    fn is_within(&self, periods: &[Period], allowance: u64) -> bool {
        periods.iter().any(|period| {
            let Some(earliest) = period.start.checked_sub_days(Days::new(allowance)) else {
                return false;
            };
            let date = match &self.value {
                PrintedValue::Full(date) => Some(*date),
                PrintedValue::Yearless(date) => date.latest(period.end),
            };
            date.is_some_and(|date| (earliest..=period.end).contains(&date))
        })
    }
}

impl Yearless {
    fn resolve(&self, periods: &[Period]) -> Result<NaiveDate, &'static str> {
        if periods.is_empty() {
            return Err("its date has no year and the statement period was not found");
        }
        let mut dates = periods.iter().filter_map(|period| {
            let earliest = period.start.checked_sub_days(Days::new(LATE_POSTING))?;
            self.latest(period.end).filter(|date| *date >= earliest)
        });
        let date = dates
            .next()
            .ok_or("its date has no year and is outside the statement period")?;
        if dates.all(|other| other == date) {
            Ok(date)
        } else {
            Err("its date has no year and fits statement periods in different years")
        }
    }

    /// The latest such day that is not after the given date.
    fn latest(&self, end: NaiveDate) -> Option<NaiveDate> {
        [end.year(), end.year() - 1]
            .into_iter()
            .filter_map(|year| {
                parse(
                    &format!("{} {year}", self.text),
                    &format!("{} %Y", self.format),
                )
            })
            .find(|date| *date <= end)
    }
}

/// A word without the punctuation around it, for comparing with labels.
fn label(word: &Word) -> String {
    word.text
        .trim_matches(|character: char| !character.is_alphanumeric())
        .to_lowercase()
}

/// Separate a range printed without spaces, such as "09/19/26-10/18/26".
fn split_ranges(words: &[Word]) -> Vec<Word> {
    words
        .iter()
        .flat_map(|word| {
            let parts = word
                .text
                .split_once(['–', '—'])
                .or_else(|| {
                    word.text
                        .split_once('-')
                        .filter(|_| word.text.contains('/'))
                })
                .filter(|(start, end)| !start.is_empty() && !end.is_empty());
            let texts = parts.map_or_else(
                || vec![word.text.as_str()],
                |(start, end)| vec![start, "-", end],
            );
            texts.into_iter().map(|text| Word {
                text: text.to_owned(),
                ..word.clone()
            })
        })
        .collect()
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

    fn detect(rows: &[&str], lines: &[&str]) -> Result<DateFormats, PdfStatementError> {
        let rows = rows.iter().map(|row| words(row)).collect::<Vec<_>>();
        let lines = lines.iter().map(|line| words(line)).collect::<Vec<_>>();
        DateFormats::detect(
            DEFAULT_FORMAT,
            rows.iter().map(Vec::as_slice),
            &lines.iter().map(Vec::as_slice).collect::<Vec<_>>(),
        )
    }

    #[test]
    fn dates_are_read_in_the_forms_banks_print() -> Result<(), PdfStatementError> {
        let formats = detect(&[], &[])?;
        let october = [formats.period(&words("October 1 - October 31, 2026"))]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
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
                date.and_then(|date| date.resolve(&october).ok()),
                NaiveDate::from_ymd_opt(2026, 10, 5),
                "{text}"
            );
        }
        for text in ["STORE 10/05", "13/45 STORE", "1234 STORE", "12.50 STORE"] {
            assert_eq!(formats.read(&words(text)), None, "{text}");
        }
        Ok(())
    }

    fn periods(formats: &DateFormats, lines: &[&str]) -> Vec<Period> {
        lines
            .iter()
            .filter_map(|line| formats.period(&words(line)))
            .collect()
    }

    #[test]
    fn a_missing_year_comes_from_the_statement_periods() -> Result<(), PdfStatementError> {
        let formats = detect(&[], &[])?;
        let resolve = |text: &str, lines: &[&str]| {
            formats
                .read(&words(text))
                .and_then(|date| date.resolve(&periods(&formats, lines)).ok())
        };
        let day = NaiveDate::from_ymd_opt;
        for line in [
            "Statement period December 19, 2026 to January 18, 2027",
            "December 19 - January 18, 2027",
            "Opening/Closing Date 12/19/26-01/18/27",
            "for December 19, 2026 to January 18, 2027 Account 12",
            "Account 12 Statement Closing Date: 01/18/2027",
        ] {
            assert_eq!(resolve("12/24", &[line]), day(2026, 12, 24), "{line}");
            assert_eq!(resolve("01/02", &[line]), day(2027, 1, 2), "{line}");
            assert_eq!(resolve("07/02", &[line]), None, "{line}");
        }
        let consecutive = ["11/19/26 - 12/18/26", "12/19/26 - 01/18/27"];
        assert_eq!(resolve("12/01", &consecutive), day(2026, 12, 1));
        assert_eq!(resolve("01/02", &consecutive), day(2027, 1, 2));
        assert_eq!(resolve("12/24", &[]), None);

        let years = ["02/19/26 - 03/18/26", "02/19/27 - 03/18/27"];
        assert_eq!(resolve("03/03", &years), None);
        assert_eq!(resolve("Mar 03 2027 ELM ST CAFE", &years[..1]), None);
        assert_eq!(resolve("Mar 03 2026 CAFE", &years[..1]), day(2026, 3, 3));
        Ok(())
    }

    #[test]
    fn dates_in_notices_are_not_statement_periods() -> Result<(), PdfStatementError> {
        let formats = detect(&[], &[])?;
        for line in [
            "0% intro APR on balance transfers through 06/30/2027",
            "Offer valid from April 1, 2026 to May 31, 2027",
            "Offer valid from March 1, 2027 to March 31, 2027",
            "Promotional period 03/01/2027 - 03/31/2027",
            "Offer closing date 03/31/2027",
            "Get a $50 statement credit by 03/31/2027",
            "New statement balance due 03/31/2027",
            "Rates ending 03/31/2027",
        ] {
            assert_eq!(formats.period(&words(line)), None, "{line}");
        }
        Ok(())
    }

    #[test]
    fn rows_settle_whether_the_day_or_month_comes_first() -> Result<(), PdfStatementError> {
        let october = NaiveDate::from_ymd_opt(2026, 10, 5);
        let resolve = |formats: &DateFormats, text| {
            formats
                .read(&words(text))
                .and_then(|date| date.resolve(&[]).ok())
        };
        let formats = detect(&["05/10/2026", "23/10/2026"], &[])?;
        assert_eq!(resolve(&formats, "05/10/2026"), october);
        let formats = detect(&["10/05/2026"], &["October 1 - October 31, 2026"])?;
        assert_eq!(resolve(&formats, "10/05/2026"), october);
        let formats = detect(&["05/10"], &["1 October 2026 to 31 October 2026"])?;
        assert_eq!(
            formats.read(&words("05/10")).map(|date| date.is_within(
                &periods(&formats, &["1 October 2026 to 31 October 2026"]),
                0
            )),
            Some(true)
        );
        assert!(matches!(
            detect(&["05/10/2026"], &[]),
            Err(PdfStatementError::AmbiguousDates)
        ));
        Ok(())
    }

    #[test]
    fn a_printed_year_must_fit_the_statement_period() -> Result<(), PdfStatementError> {
        let formats = detect(&["10/25/2026"], &[])?;
        let periods = periods(&formats, &["10/01/2026 - 10/31/2026"]);
        for (text, fits) in [
            ("10/05/2026", true),
            ("09/28/2026", true),
            ("11/02/2026", false),
            ("10/05/2025", false),
        ] {
            let date = formats.read(&words(text));
            assert_eq!(
                date.is_some_and(|date| date.resolve(&periods).is_ok()),
                fits,
                "{text}"
            );
        }
        Ok(())
    }
}
