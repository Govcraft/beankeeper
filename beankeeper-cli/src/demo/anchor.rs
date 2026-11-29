//! The calendar date that generated demo books are dated relative to.

use chrono::{Datelike, Days, Local, Months, NaiveDate};

/// The last date a generated demo posting may use.
///
/// Every demo date is derived from the anchor, so a fixed anchor always
/// generates the same dates and amounts. Hosts pass [`DemoAnchor::today`] for
/// books that look current; tests pass a fixed date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DemoAnchor(NaiveDate);

impl DemoAnchor {
    /// Anchor generation to an explicit calendar date.
    #[must_use]
    pub const fn new(date: NaiveDate) -> Self {
        Self(date)
    }

    /// Anchor generation to today's date in local time.
    #[must_use]
    pub fn today() -> Self {
        Self(Local::now().date_naive())
    }

    /// The anchor date itself.
    #[must_use]
    pub const fn date(self) -> NaiveDate {
        self.0
    }

    /// Day `day` of the month `months_back` months before the anchor's month.
    ///
    /// The day is clamped to the month's last day and the result never falls
    /// after the anchor, so dates that are ordered within a month stay ordered.
    #[must_use]
    pub fn month_day(self, months_back: u32, day: u32) -> NaiveDate {
        self.0
            .with_day(1)
            .and_then(|first| first.checked_sub_months(Months::new(months_back)))
            .and_then(|first| {
                let last = first
                    .checked_add_months(Months::new(1))
                    .and_then(|next| next.pred_opt())?;
                first.with_day(day.clamp(1, last.day()))
            })
            .map_or(self.0, |date| date.min(self.0))
    }

    /// The date `days` calendar days before the anchor.
    #[must_use]
    pub fn days_before(self, days: u32) -> NaiveDate {
        self.0
            .checked_sub_days(Days::new(u64::from(days)))
            .unwrap_or(self.0)
    }

    /// The date `days` calendar days after the anchor, for terms such as due dates.
    #[must_use]
    pub fn days_after(self, days: u32) -> NaiveDate {
        self.0
            .checked_add_days(Days::new(u64::from(days)))
            .unwrap_or(self.0)
    }
}

impl From<NaiveDate> for DemoAnchor {
    fn from(date: NaiveDate) -> Self {
        Self::new(date)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(value: &str) -> NaiveDate {
        value
            .parse()
            .unwrap_or_else(|error| panic!("{value}: {error}"))
    }

    #[test]
    fn month_days_clamp_to_month_end_and_the_anchor() {
        let anchor = DemoAnchor::new(date("2026-03-15"));
        assert_eq!(anchor.month_day(0, 1), date("2026-03-01"));
        assert_eq!(anchor.month_day(0, 25), date("2026-03-15"));
        assert_eq!(anchor.month_day(1, 31), date("2026-02-28"));
        assert_eq!(anchor.month_day(2, 31), date("2026-01-31"));
        assert_eq!(anchor.month_day(0, 0), date("2026-03-01"));
    }

    #[test]
    fn leap_day_and_year_boundary_anchors_stay_on_real_dates() {
        let leap = DemoAnchor::new(date("2028-02-29"));
        assert_eq!(leap.month_day(0, 31), date("2028-02-29"));
        assert_eq!(leap.month_day(1, 31), date("2028-01-31"));
        assert_eq!(leap.month_day(12, 30), date("2027-02-28"));
        let january = DemoAnchor::new(date("2027-01-01"));
        assert_eq!(january.month_day(0, 9), date("2027-01-01"));
        assert_eq!(january.month_day(1, 9), date("2026-12-09"));
        assert_eq!(january.month_day(2, 31), date("2026-11-30"));
        assert_eq!(january.days_before(30), date("2026-12-02"));
        assert_eq!(january.days_after(30), date("2027-01-31"));
    }

    #[test]
    fn clamping_preserves_order_within_a_month() {
        for day in 1..=31 {
            let anchor = DemoAnchor::new(date("2026-01-01").with_day(day).unwrap_or_default());
            for (earlier, later) in [(1, 3), (3, 9), (9, 25), (25, 31)] {
                assert!(anchor.month_day(0, earlier) <= anchor.month_day(0, later));
                assert!(anchor.month_day(0, later) <= anchor.date());
            }
        }
    }

    #[test]
    fn extreme_dates_fall_back_to_the_anchor() {
        let anchor = DemoAnchor::new(NaiveDate::MIN);
        assert_eq!(anchor.month_day(3, 1), NaiveDate::MIN);
        assert_eq!(anchor.days_before(1), NaiveDate::MIN);
        assert_eq!(
            DemoAnchor::new(NaiveDate::MAX).days_after(1),
            NaiveDate::MAX
        );
    }
}
