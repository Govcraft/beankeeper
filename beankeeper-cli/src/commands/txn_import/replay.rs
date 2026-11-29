//! What a skipped journal replay found in the books.
//!
//! A skipped replay never writes. It returns the existing transaction's lines
//! and, for every submitted line that named a project, whether the stored line
//! already carries that attribution. The caller can then attribute the line
//! with `project_split` instead of assuming the replay recorded it.

use beankeeper::types::DebitOrCredit;
use chrono::NaiveDate;
use serde::Serialize;

use super::{ImportedEntry, PreparedEntry};
use crate::db::{
    amounts::PositiveMinorUnits,
    companies::Company,
    ids::{EntryId, TransactionId},
    projects::{self, BillableState, ProjectId, SplitInput},
    transactions,
};
use crate::error::CliError;

/// How the existing transaction's line compares with a requested project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AttributionState {
    /// The stored line already gives its full amount to the project, with the
    /// requested billable state.
    Attributed,
    /// The stored line has no project split.
    Unattributed,
    /// The stored line has another distribution: other projects, a partial
    /// share or another billable state.
    Different,
    /// No line of the existing transaction has this account, direction and amount.
    Unmatched,
}

/// A submitted line that named a project, compared with the existing transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ReplayAttribution {
    /// Position of the line in the submitted journal, starting at 1.
    line: usize,
    account_code: String,
    project: ProjectId,
    billable: BillableState,
    state: AttributionState,
    /// Existing transaction that the replay matched.
    transaction_id: TransactionId,
    /// Stored line paired with the submitted line, when one matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    entry: Option<EntryId>,
    /// Date of the existing transaction, the earliest valid split date.
    #[serde(skip)]
    posted_on: NaiveDate,
}

impl ReplayAttribution {
    /// A plain-language line for terminal output.
    pub(super) fn notice(&self) -> String {
        let Self {
            line,
            account_code,
            project,
            billable,
            state,
            transaction_id,
            entry,
            posted_on,
        } = self;
        let place = |entry: &EntryId| {
            format!(
                "Line {line} ({account_code}) is entry {entry} of existing transaction \
                 {transaction_id}"
            )
        };
        match (state, entry) {
            (AttributionState::Unmatched, _) | (_, None) => format!(
                "Line {line} ({account_code}) matches no line of existing transaction \
                 {transaction_id}, so nothing was attributed to project {project}. \
                 Review it with: bk txn show {transaction_id}"
            ),
            (AttributionState::Attributed, Some(entry)) => {
                format!("{} and already carries project {project}.", place(entry))
            }
            (AttributionState::Unattributed, Some(entry)) => {
                let billable = match billable {
                    BillableState::Billable => " --billable billable",
                    BillableState::Internal => "",
                };
                format!(
                    "{} and has no project split. Attribute it with: bk project split \
                     {entry} --transaction-id {transaction_id} --account {account_code} \
                     --date {posted_on} --project {project}{billable}",
                    place(entry)
                )
            }
            (AttributionState::Different, Some(entry)) => format!(
                "{} and has a different project distribution. Nothing was changed. \
                 Review it with: bk txn show {transaction_id}",
                place(entry)
            ),
        }
    }
}

/// The identity used to pair a submitted line with a stored line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LineKey<'a> {
    account: &'a str,
    direction: DebitOrCredit,
    amount: PositiveMinorUnits,
}

/// Pair each submitted line with the first unused stored line that has the same
/// account, direction and amount. Identical journals pair in posting order.
pub(super) fn pair_lines(stored: &[LineKey<'_>], submitted: &[LineKey<'_>]) -> Vec<Option<usize>> {
    let mut used = vec![false; stored.len()];
    submitted
        .iter()
        .map(|line| {
            let position = stored
                .iter()
                .zip(&used)
                .position(|(candidate, taken)| !taken && candidate == line)?;
            used[position] = true;
            Some(position)
        })
        .collect()
}

/// Compare a stored line's current shares with one project for the full line.
pub(super) fn compare(
    current: &[SplitInput],
    line_amount: PositiveMinorUnits,
    project: &ProjectId,
    billable: BillableState,
) -> AttributionState {
    match current {
        [] => AttributionState::Unattributed,
        [only]
            if &only.project == project
                && only.amount_minor == line_amount
                && only.billable == billable =>
        {
            AttributionState::Attributed
        }
        _ => AttributionState::Different,
    }
}

/// The existing transaction's lines and the state of each requested project.
pub(super) struct Replay {
    pub(super) entries: Vec<ImportedEntry>,
    pub(super) attribution: Vec<ReplayAttribution>,
}

/// Describe the existing transaction that a skipped replay matched.
///
/// # Errors
/// Returns a storage or project decoding error.
pub(super) fn describe(
    company: &Company<'_>,
    existing: TransactionId,
    submitted: &[PreparedEntry],
) -> Result<Replay, CliError> {
    let (posting, stored) = transactions::get_transaction(company, existing)?;
    let pairs = pair_lines(
        &stored
            .iter()
            .map(|row| LineKey {
                account: &row.account_code,
                direction: row.direction,
                amount: row.amount,
            })
            .collect::<Vec<_>>(),
        &submitted
            .iter()
            .map(|line| LineKey {
                account: &line.account_code,
                direction: line.direction,
                amount: line.amount,
            })
            .collect::<Vec<_>>(),
    );
    let attribution = submitted
        .iter()
        .zip(pairs)
        .enumerate()
        .filter_map(|(index, (line, paired))| {
            line.project
                .as_ref()
                .map(|target| (index, line, paired, target))
        })
        .map(|(index, line, paired, target)| {
            let row = paired.map(|position| &stored[position]);
            let state = match row {
                // A posted journal never skips onto a pending hold: that
                // reference conflict is rejected before this point.
                None => AttributionState::Unmatched,
                Some(row) => {
                    let current = projects::current_distribution(company, row.id)?
                        .map(|distribution| {
                            distribution
                                .splits
                                .into_iter()
                                .map(|split| split.assignment)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    compare(&current, row.amount, &target.project, target.billable)
                }
            };
            Ok(ReplayAttribution {
                line: index + 1,
                account_code: line.account_code.clone(),
                project: target.project.clone(),
                billable: target.billable,
                state,
                transaction_id: existing,
                entry: row.map(|row| row.id),
                posted_on: posting.date,
            })
        })
        .collect::<Result<Vec<_>, CliError>>()?;
    let entries = stored
        .into_iter()
        .map(|row| ImportedEntry {
            id: row.id,
            account_code: row.account_code,
            direction: row.direction,
            project_split: None,
        })
        .collect();
    Ok(Replay {
        entries,
        attribution,
    })
}

#[cfg(test)]
mod tests {
    use mti::prelude::{MagicTypeIdExt, V7};

    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn minor(value: i64) -> Result<PositiveMinorUnits, CliError> {
        PositiveMinorUnits::try_from(value)
    }

    fn project() -> Result<ProjectId, Box<dyn std::error::Error>> {
        Ok("project".create_type_id::<V7>().to_string().parse()?)
    }

    fn key(account: &str, direction: DebitOrCredit, amount: i64) -> Result<LineKey<'_>, CliError> {
        Ok(LineKey {
            account,
            direction,
            amount: minor(amount)?,
        })
    }

    fn share(
        project: &ProjectId,
        amount: i64,
        billable: BillableState,
    ) -> Result<SplitInput, CliError> {
        Ok(SplitInput {
            project: project.clone(),
            amount_minor: minor(amount)?,
            billable,
        })
    }

    #[test]
    fn identical_journals_pair_in_posting_order() -> TestResult {
        let lines = [
            key("5000", DebitOrCredit::Debit, 100)?,
            key("5000", DebitOrCredit::Debit, 100)?,
            key("1000", DebitOrCredit::Credit, 200)?,
        ];
        assert_eq!(pair_lines(&lines, &lines), vec![Some(0), Some(1), Some(2)]);
        Ok(())
    }

    #[test]
    fn changed_lines_stay_unmatched_and_reordered_lines_still_pair() -> TestResult {
        let stored = [
            key("5000", DebitOrCredit::Debit, 100)?,
            key("1000", DebitOrCredit::Credit, 100)?,
        ];
        let submitted = [
            key("1000", DebitOrCredit::Credit, 100)?,
            key("5000", DebitOrCredit::Debit, 99)?,
            key("5000", DebitOrCredit::Credit, 100)?,
            key("5000", DebitOrCredit::Debit, 100)?,
            key("5000", DebitOrCredit::Debit, 100)?,
        ];
        assert_eq!(
            pair_lines(&stored, &submitted),
            vec![Some(1), None, None, Some(0), None]
        );
        Ok(())
    }

    #[test]
    fn only_the_same_whole_line_share_counts_as_attributed() -> TestResult {
        let oak = project()?;
        let pine = project()?;
        let line = minor(4000)?;
        let internal = BillableState::Internal;
        let billable = BillableState::Billable;
        assert_eq!(
            compare(&[], line, &oak, internal),
            AttributionState::Unattributed
        );
        assert_eq!(
            compare(&[share(&oak, 4000, internal)?], line, &oak, internal),
            AttributionState::Attributed
        );
        for current in [
            vec![share(&oak, 4000, billable)?],
            vec![share(&oak, 3000, internal)?],
            vec![share(&pine, 4000, internal)?],
            vec![share(&oak, 2000, internal)?, share(&pine, 2000, internal)?],
        ] {
            assert_eq!(
                compare(&current, line, &oak, internal),
                AttributionState::Different,
                "{current:?}"
            );
        }
        Ok(())
    }
}
