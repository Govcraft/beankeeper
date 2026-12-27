//! Form 8582: the passive activity loss and its division among activities.
//!
//! Line and part numbers are the same on the 2025 and 2026 forms. Losses are
//! positive amounts throughout.

use std::collections::BTreeMap;

use super::terms::{FilingStatus, LossSource};
use crate::db::tax_facts::cents::{Cents, ratio, split};

/// Which part of Form 8582 lists an activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Part {
    /// Rental real estate with active participation.
    Iv,
    /// All other passive activities.
    V,
}

/// Origin of a loss, which a carried loss keeps until it is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct LossKind {
    pub(super) source: LossSource,
    /// Arose from rental real estate in a year of active participation.
    pub(super) active: bool,
}

/// Losses by origin.
pub(super) type Losses = BTreeMap<LossKind, Cents>;

/// One activity's line in Part IV or Part V.
#[derive(Debug, Clone)]
pub(super) struct Row {
    /// Position of the activity in the setup.
    pub(super) activity: usize,
    pub(super) part: Part,
    /// Column (a), by source.
    pub(super) income: BTreeMap<LossSource, Cents>,
    /// Column (b).
    pub(super) current: Losses,
    /// Column (c).
    pub(super) prior: Losses,
}

impl Row {
    pub(super) fn net_income(&self) -> Cents {
        self.income.values().sum()
    }

    pub(super) fn net_loss(&self) -> Cents {
        self.current.values().sum()
    }

    pub(super) fn carried(&self) -> Cents {
        self.prior.values().sum()
    }

    /// Column (e): the overall loss, or zero with an overall gain.
    pub(super) fn overall_loss(&self) -> Cents {
        (self.net_loss() + self.carried() - self.net_income()).max(0)
    }

    /// Divide an unallowed loss as Part IX does, first by source and then by
    /// origin, so that every part keeps its character next year.
    fn suspend(&self, unallowed: Cents) -> Losses {
        let losses = self.current.iter().chain(&self.prior);
        let mut by_source = BTreeMap::<LossSource, Losses>::new();
        for (kind, amount) in losses {
            *by_source
                .entry(kind.source)
                .or_default()
                .entry(*kind)
                .or_default() += amount;
        }
        let excess: Vec<Cents> = by_source
            .iter()
            .map(|(source, losses)| {
                let income = self.income.get(source).copied().unwrap_or_default();
                (losses.values().sum::<Cents>() - income).max(0)
            })
            .collect();
        split(unallowed, &excess)
            .into_iter()
            .zip(by_source.into_values())
            .flat_map(|(part, losses)| {
                let weights: Vec<Cents> = losses.values().copied().collect();
                losses.into_keys().zip(split(part, &weights))
            })
            .filter(|(_, amount)| *amount != 0)
            .collect()
    }
}

/// Lines 5 through 8 for one filing status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Allowance {
    /// Line 5: income at which nothing is left of the allowance.
    ceiling: Cents,
    /// Largest amount on line 8.
    maximum: Cents,
}

impl Allowance {
    /// Section 469(i)(2), (3) and (5). The amounts are not indexed.
    const fn for_status(status: FilingStatus) -> Option<Self> {
        match status {
            FilingStatus::MarriedSeparateTogether => None,
            FilingStatus::MarriedSeparateApart => Some(Self {
                ceiling: 7_500_000,
                maximum: 1_250_000,
            }),
            FilingStatus::Single
            | FilingStatus::HeadOfHousehold
            | FilingStatus::MarriedJoint
            | FilingStatus::SurvivingSpouse => Some(Self {
                ceiling: 15_000_000,
                maximum: 2_500_000,
            }),
        }
    }
}

/// Whether rental real estate can use Part IV at all.
pub(super) const fn allows_special_allowance(status: FilingStatus) -> bool {
    Allowance::for_status(status).is_some()
}

/// Lines 4 through 9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SpecialAllowance {
    pub(super) loss: Cents,
    pub(super) ceiling: Cents,
    /// Line 6, or none when it was not given.
    pub(super) modified_agi: Option<Cents>,
    pub(super) room: Cents,
    pub(super) limit: Cents,
    pub(super) allowed: Cents,
}

/// A row with its share of the unallowed loss.
#[derive(Debug, Clone)]
pub(super) struct RowResult {
    pub(super) row: Row,
    /// Part VI column (c).
    pub(super) special_allowance: Cents,
    /// Part VII column (c).
    pub(super) unallowed: Cents,
    pub(super) suspended: Losses,
}

impl RowResult {
    /// Part VIII column (c), or every loss of an activity with a gain.
    pub(super) fn allowed(&self) -> Cents {
        self.row.net_loss() + self.row.carried() - self.unallowed
    }
}

/// Totals of Part IV or Part V.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct PartTotals {
    pub(super) income: Cents,
    pub(super) loss: Cents,
    pub(super) prior: Cents,
}

impl PartTotals {
    fn of(rows: &[Row], part: Part) -> Self {
        rows.iter()
            .filter(|row| row.part == part)
            .fold(Self::default(), |total, row| Self {
                income: total.income + row.net_income(),
                loss: total.loss + row.net_loss(),
                prior: total.prior + row.carried(),
            })
    }

    /// Line 1d or 2d.
    pub(super) const fn combined(self) -> Cents {
        self.income - self.loss - self.prior
    }
}

/// A completed Form 8582.
#[derive(Debug, Clone)]
pub(super) struct Form8582 {
    pub(super) active: PartTotals,
    pub(super) other: PartTotals,
    pub(super) special: Option<SpecialAllowance>,
    pub(super) rows: Vec<RowResult>,
}

impl Form8582 {
    /// Line 3.
    pub(super) const fn combined(&self) -> Cents {
        self.active.combined() + self.other.combined()
    }

    /// Line 11. Without a loss on line 3 every loss is allowed.
    pub(super) fn allowed(&self) -> Cents {
        self.rows.iter().map(RowResult::allowed).sum()
    }
}

/// Complete the form. `modified_agi` is line 6 before the floor of zero.
pub(super) fn complete(
    rows: Vec<Row>,
    status: FilingStatus,
    modified_agi: Option<Cents>,
) -> Form8582 {
    let active = PartTotals::of(&rows, Part::Iv);
    let other = PartTotals::of(&rows, Part::V);
    let combined = active.combined() + other.combined();
    let special = Allowance::for_status(status)
        .filter(|_| combined < 0 && active.combined() < 0)
        .map(|allowance| {
            let loss = (-active.combined()).min(-combined);
            let modified_agi = modified_agi.map(|amount| amount.max(0));
            let room = modified_agi.map_or(0, |amount| (allowance.ceiling - amount).max(0));
            let limit = ratio(room, 1, 2).min(allowance.maximum);
            SpecialAllowance {
                loss,
                ceiling: allowance.ceiling,
                modified_agi,
                room,
                limit,
                allowed: loss.min(limit),
            }
        });
    let allowance = special.map_or(0, |special| special.allowed);
    let shares = split(
        allowance,
        &weights(&rows, |row| {
            if row.part == Part::Iv {
                row.overall_loss()
            } else {
                0
            }
        }),
    );
    let left: Vec<Cents> = rows
        .iter()
        .zip(&shares)
        .map(|(row, share)| row.overall_loss() - share)
        .collect();
    let unallowed = split((-combined).max(0) - allowance, &left);
    let rows = rows
        .into_iter()
        .zip(shares)
        .zip(unallowed)
        .map(|((row, special_allowance), unallowed)| RowResult {
            suspended: row.suspend(unallowed),
            row,
            special_allowance,
            unallowed,
        })
        .collect();
    Form8582 {
        active,
        other,
        special,
        rows,
    }
}

fn weights(rows: &[Row], weight: impl Fn(&Row) -> Cents) -> Vec<Cents> {
    rows.iter().map(weight).collect()
}
