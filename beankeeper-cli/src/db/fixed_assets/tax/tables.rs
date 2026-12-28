//! Percentage tables from IRS Publication 946 (2025), Appendix A.
//!
//! Rates are thousandths of one percent, so 33.33% is `33_330` and 3.485% is
//! `3_485`. Every column in the publication adds up to exactly 100%, which the
//! tests check for each one.

/// Recovery periods with half-year and mid-quarter tables, in column order.
pub(super) const PERIODS: [u32; 6] = [3, 5, 7, 10, 15, 20];

type Column = &'static [u32];

/// Tables A-1 to A-5: 200% declining balance for 3 to 10 years and 150% for
/// 15 and 20 years. The rows are the half-year convention and then the four
/// quarters of the mid-quarter convention.
const DECLINING_BALANCE: [[Column; 6]; 5] = [
    [
        &[33_330, 44_450, 14_810, 7_410],
        &[20_000, 32_000, 19_200, 11_520, 11_520, 5_760],
        &[14_290, 24_490, 17_490, 12_490, 8_930, 8_920, 8_930, 4_460],
        &[
            10_000, 18_000, 14_400, 11_520, 9_220, 7_370, 6_550, 6_550, 6_560, 6_550, 3_280,
        ],
        &[
            5_000, 9_500, 8_550, 7_700, 6_930, 6_230, 5_900, 5_900, 5_910, 5_900, 5_910, 5_900,
            5_910, 5_900, 5_910, 2_950,
        ],
        &[
            3_750, 7_219, 6_677, 6_177, 5_713, 5_285, 4_888, 4_522, 4_462, 4_461, 4_462, 4_461,
            4_462, 4_461, 4_462, 4_461, 4_462, 4_461, 4_462, 4_461, 2_231,
        ],
    ],
    [
        &[58_330, 27_780, 12_350, 1_540],
        &[35_000, 26_000, 15_600, 11_010, 11_010, 1_380],
        &[25_000, 21_430, 15_310, 10_930, 8_750, 8_740, 8_750, 1_090],
        &[
            17_500, 16_500, 13_200, 10_560, 8_450, 6_760, 6_550, 6_550, 6_560, 6_550, 820,
        ],
        &[
            8_750, 9_130, 8_210, 7_390, 6_650, 5_990, 5_900, 5_910, 5_900, 5_910, 5_900, 5_910,
            5_900, 5_910, 5_900, 740,
        ],
        &[
            6_563, 7_000, 6_482, 5_996, 5_546, 5_130, 4_746, 4_459, 4_459, 4_459, 4_459, 4_460,
            4_459, 4_460, 4_459, 4_460, 4_459, 4_460, 4_459, 4_460, 565,
        ],
    ],
    [
        &[41_670, 38_890, 14_140, 5_300],
        &[25_000, 30_000, 18_000, 11_370, 11_370, 4_260],
        &[17_850, 23_470, 16_760, 11_970, 8_870, 8_870, 8_870, 3_340],
        &[
            12_500, 17_500, 14_000, 11_200, 8_960, 7_170, 6_550, 6_550, 6_560, 6_550, 2_460,
        ],
        &[
            6_250, 9_380, 8_440, 7_590, 6_830, 6_150, 5_910, 5_900, 5_910, 5_900, 5_910, 5_900,
            5_910, 5_900, 5_910, 2_210,
        ],
        &[
            4_688, 7_148, 6_612, 6_116, 5_658, 5_233, 4_841, 4_478, 4_463, 4_463, 4_463, 4_463,
            4_463, 4_463, 4_462, 4_463, 4_462, 4_463, 4_462, 4_463, 1_673,
        ],
    ],
    [
        &[25_000, 50_000, 16_670, 8_330],
        &[15_000, 34_000, 20_400, 12_240, 11_300, 7_060],
        &[10_710, 25_510, 18_220, 13_020, 9_300, 8_850, 8_860, 5_530],
        &[
            7_500, 18_500, 14_800, 11_840, 9_470, 7_580, 6_550, 6_550, 6_560, 6_550, 4_100,
        ],
        &[
            3_750, 9_630, 8_660, 7_800, 7_020, 6_310, 5_900, 5_900, 5_910, 5_900, 5_910, 5_900,
            5_910, 5_900, 5_910, 3_690,
        ],
        &[
            2_813, 7_289, 6_742, 6_237, 5_769, 5_336, 4_936, 4_566, 4_460, 4_460, 4_460, 4_460,
            4_461, 4_460, 4_461, 4_460, 4_461, 4_460, 4_461, 4_460, 2_788,
        ],
    ],
    [
        &[8_330, 61_110, 20_370, 10_190],
        &[5_000, 38_000, 22_800, 13_680, 10_940, 9_580],
        &[3_570, 27_550, 19_680, 14_060, 10_040, 8_730, 8_730, 7_640],
        &[
            2_500, 19_500, 15_600, 12_480, 9_980, 7_990, 6_550, 6_550, 6_560, 6_550, 5_740,
        ],
        &[
            1_250, 9_880, 8_890, 8_000, 7_200, 6_480, 5_900, 5_900, 5_900, 5_910, 5_900, 5_910,
            5_900, 5_910, 5_900, 5_170,
        ],
        &[
            938, 7_430, 6_872, 6_357, 5_880, 5_439, 5_031, 4_654, 4_458, 4_458, 4_458, 4_458,
            4_458, 4_458, 4_458, 4_458, 4_458, 4_459, 4_458, 4_459, 3_901,
        ],
    ],
];

/// Tables A-8 to A-12: the straight-line method, in the same layout.
const STRAIGHT_LINE: [[Column; 6]; 5] = [
    [
        &[16_670, 33_330, 33_330, 16_670],
        &[10_000, 20_000, 20_000, 20_000, 20_000, 10_000],
        &[7_140, 14_290, 14_290, 14_280, 14_290, 14_280, 14_290, 7_140],
        &[
            5_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 5_000,
        ],
        &[
            3_330, 6_670, 6_670, 6_670, 6_670, 6_670, 6_670, 6_660, 6_670, 6_660, 6_670, 6_660,
            6_670, 6_660, 6_670, 3_330,
        ],
        &[
            2_500, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000,
            5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 2_500,
        ],
    ],
    [
        &[29_170, 33_330, 33_330, 4_170],
        &[17_500, 20_000, 20_000, 20_000, 20_000, 2_500],
        &[
            12_500, 14_290, 14_280, 14_290, 14_280, 14_290, 14_280, 1_790,
        ],
        &[
            8_750, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 1_250,
        ],
        &[
            5_830, 6_670, 6_670, 6_670, 6_670, 6_670, 6_670, 6_660, 6_670, 6_660, 6_670, 6_660,
            6_670, 6_660, 6_670, 830,
        ],
        &[
            4_375, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000,
            5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 625,
        ],
    ],
    [
        &[20_830, 33_330, 33_340, 12_500],
        &[12_500, 20_000, 20_000, 20_000, 20_000, 7_500],
        &[8_930, 14_290, 14_280, 14_290, 14_280, 14_290, 14_280, 5_360],
        &[
            6_250, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 3_750,
        ],
        &[
            4_170, 6_670, 6_670, 6_670, 6_670, 6_670, 6_660, 6_670, 6_660, 6_670, 6_660, 6_670,
            6_660, 6_670, 6_660, 2_500,
        ],
        &[
            3_125, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000,
            5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 1_875,
        ],
    ],
    [
        &[12_500, 33_330, 33_340, 20_830],
        &[7_500, 20_000, 20_000, 20_000, 20_000, 12_500],
        &[5_360, 14_290, 14_280, 14_290, 14_280, 14_290, 14_280, 8_930],
        &[
            3_750, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 6_250,
        ],
        &[
            2_500, 6_670, 6_670, 6_670, 6_670, 6_670, 6_660, 6_670, 6_660, 6_670, 6_660, 6_670,
            6_660, 6_670, 6_660, 4_170,
        ],
        &[
            1_875, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000,
            5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 3_125,
        ],
    ],
    [
        &[4_170, 33_330, 33_330, 29_170],
        &[2_500, 20_000, 20_000, 20_000, 20_000, 17_500],
        &[
            1_790, 14_290, 14_280, 14_290, 14_280, 14_290, 14_280, 12_500,
        ],
        &[
            1_250, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 10_000, 8_750,
        ],
        &[
            830, 6_670, 6_670, 6_670, 6_670, 6_670, 6_670, 6_660, 6_670, 6_660, 6_670, 6_660,
            6_670, 6_660, 6_670, 5_830,
        ],
        &[
            625, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000,
            5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 5_000, 4_375,
        ],
    ],
];

/// Real property tables by the month placed in service. The middle years of
/// every table are level, apart from the last digit in Table A-6.
pub(super) struct MonthTable {
    first: [u32; 12],
    level: u32,
    /// Closing years, starting with the first year that is not level.
    last: &'static [[u32; 12]],
    years: usize,
}

/// Table A-6: residential rental property over 27.5 years.
const RESIDENTIAL: MonthTable = MonthTable {
    first: [
        3_485, 3_182, 2_879, 2_576, 2_273, 1_970, 1_667, 1_364, 1_061, 758, 455, 152,
    ],
    level: 3_636,
    last: &[
        [
            1_970, 2_273, 2_576, 2_879, 3_182, 3_485, 3_636, 3_636, 3_636, 3_636, 3_636, 3_636,
        ],
        [0, 0, 0, 0, 0, 0, 152, 455, 758, 1_061, 1_364, 1_667],
    ],
    years: 29,
};

/// Table A-7a: nonresidential real property over 39 years.
const NONRESIDENTIAL: MonthTable = MonthTable {
    first: [
        2_461, 2_247, 2_033, 1_819, 1_605, 1_391, 1_177, 963, 749, 535, 321, 107,
    ],
    level: 2_564,
    last: &[[
        107, 321, 535, 749, 963, 1_177, 1_391, 1_605, 1_819, 2_033, 2_247, 2_461,
    ]],
    years: 40,
};

/// Table A-13: residential rental property over 30 years under ADS.
const RESIDENTIAL_ADS: MonthTable = MonthTable {
    first: [
        3_204, 2_926, 2_649, 2_371, 2_093, 1_815, 1_528, 1_250, 972, 694, 417, 139,
    ],
    level: 3_333,
    last: &[[
        139, 417, 694, 972, 1_250, 1_528, 1_815, 2_093, 2_371, 2_649, 2_926, 3_204,
    ]],
    years: 31,
};

/// Table A-13a: real property over 40 years under ADS.
const REAL_ADS: MonthTable = MonthTable {
    first: [
        2_396, 2_188, 1_979, 1_771, 1_563, 1_354, 1_146, 938, 729, 521, 313, 104,
    ],
    level: 2_500,
    last: &[[
        104, 312, 521, 729, 937, 1_146, 1_354, 1_562, 1_771, 1_979, 2_187, 2_396,
    ]],
    years: 41,
};
use super::facts::TaxClass;

/// When property counts as placed in service or disposed of within a year.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Convention {
    HalfYear,
    MidQuarter,
    MidMonth,
}

impl Convention {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::HalfYear => "half-year",
            Self::MidQuarter => "mid-quarter",
            Self::MidMonth => "mid-month",
        }
    }
}

/// The published rates for one asset, by recovery year.
#[derive(Clone, Copy)]
pub(super) enum Rates {
    Column(Column),
    Month(&'static MonthTable, usize),
}

impl Rates {
    /// Select the table for a class. `month` counts from zero.
    pub(super) fn select(
        class: TaxClass,
        straight_line: bool,
        convention: Convention,
        month: usize,
    ) -> Self {
        let table = match class {
            TaxClass::ResidentialRental => &RESIDENTIAL,
            TaxClass::NonresidentialReal => &NONRESIDENTIAL,
            TaxClass::ResidentialRentalAds => &RESIDENTIAL_ADS,
            TaxClass::NonresidentialRealAds => &REAL_ADS,
            TaxClass::ThreeYear
            | TaxClass::FiveYear
            | TaxClass::SevenYear
            | TaxClass::TenYear
            | TaxClass::FifteenYear
            | TaxClass::TwentyYear
            | TaxClass::QualifiedImprovement => {
                let years = class.recovery_months() / 12;
                let column = PERIODS.iter().position(|p| *p == years).unwrap_or(0);
                let row = match convention {
                    Convention::MidQuarter => 1 + month / 3,
                    Convention::HalfYear | Convention::MidMonth => 0,
                };
                let tables = if straight_line || class == TaxClass::QualifiedImprovement {
                    &STRAIGHT_LINE
                } else {
                    &DECLINING_BALANCE
                };
                return Self::Column(tables[row][column]);
            }
        };
        Self::Month(table, month)
    }

    /// Number of tax years the recovery period touches.
    pub(super) const fn years(self) -> usize {
        match self {
            Self::Column(rates) => rates.len(),
            // Table A-6 ends a year earlier for property placed in service
            // from January through June.
            Self::Month(table, month) => {
                table.years - (table.last[table.last.len() - 1][month] == 0) as usize
            }
        }
    }

    /// Rate for a recovery year counted from one, or zero outside the period.
    pub(super) fn get(self, year: usize) -> u32 {
        match self {
            Self::Column(rates) => year
                .checked_sub(1)
                .and_then(|index| rates.get(index))
                .copied()
                .unwrap_or(0),
            Self::Month(table, month) => table.rate(year, month),
        }
    }
}

impl MonthTable {
    fn rate(&self, year: usize, month: usize) -> u32 {
        let closing = self.years + 1 - self.last.len();
        if year == 1 {
            self.first[month]
        } else if year >= closing {
            self.last.get(year - closing).map_or(0, |row| row[month])
        } else if year == 0 {
            0
        } else {
            self.level + u32::from(self.adds_last_digit(year, month))
        }
    }

    /// From the tenth year Table A-6 alternates between 3.636% and 3.637%.
    fn adds_last_digit(&self, year: usize, month: usize) -> bool {
        self.last.len() == 2 && year >= 10 && year.is_multiple_of(2) == (month < 6)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHOLE: u32 = 100_000;

    fn total(rates: Rates) -> u32 {
        (1..=rates.years()).map(|year| rates.get(year)).sum()
    }

    #[test]
    fn every_published_column_recovers_the_whole_basis() {
        for tables in [&DECLINING_BALANCE, &STRAIGHT_LINE] {
            for row in tables {
                for (column, period) in row.iter().zip(PERIODS) {
                    assert_eq!(column.len(), period as usize + 1);
                    assert_eq!(column.iter().sum::<u32>(), WHOLE, "{period} years");
                }
            }
        }
        for table in [&RESIDENTIAL, &NONRESIDENTIAL, &RESIDENTIAL_ADS, &REAL_ADS] {
            for month in 0..12 {
                assert_eq!(total(Rates::Month(table, month)), WHOLE, "month {month}");
            }
        }
    }

    #[test]
    fn residential_rates_match_table_a6_rows() {
        let january = Rates::Month(&RESIDENTIAL, 0);
        let july = Rates::Month(&RESIDENTIAL, 6);
        assert_eq!(january.years(), 28);
        assert_eq!(july.years(), 29);
        for (rates, year, rate) in [
            (january, 1, 3_485),
            (january, 9, 3_636),
            (january, 10, 3_637),
            (january, 27, 3_636),
            (january, 28, 1_970),
            (january, 29, 0),
            (july, 1, 1_667),
            (july, 10, 3_636),
            (july, 11, 3_637),
            (july, 29, 152),
        ] {
            assert_eq!(rates.get(year), rate, "year {year}");
        }
    }
}
