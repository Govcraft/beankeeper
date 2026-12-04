//! What a bulk correction will do to each selected line, and the lines it cannot change.
//!
//! A plan is computed for every selected line before anything is written. Its
//! [`LineEffect`] is part of the line's [`super::LineKey`], so the selection
//! token and a proposal's frozen selection cover the previewed effect as well
//! as the line: a changed link, attribution or rule outcome is a changed
//! selection.

use std::fmt;

use beankeeper::types::{AccountCode, AccountType, DebitOrCredit};
use chrono::NaiveDate;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::{
    db::{
        audit::rule_actions::{ActionPlan, Attribution},
        companies::Company,
        counterparties::CounterpartyId,
        ids::{EntryId, TransactionId},
        projects::ProjectId,
        rules::{Flow, RuleId},
    },
    error::{CliError, ErrorCode},
};

use super::SAMPLE_LINES;

/// The previewed effect of a bulk correction on one line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LineEffect {
    /// An association, given the counterparty the transaction is linked to now.
    Link {
        /// The counterparty linked when the line was previewed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        linked: Option<CounterpartyId>,
    },
    /// An attribution, given the entry's project attribution now.
    Attribution {
        /// The attribution when the line was previewed.
        current: AttributionState,
    },
    /// A rule's move or actions.
    Rule(RuleMove),
}

impl LineEffect {
    /// The stable text the selection token digests.
    pub(super) fn digest_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// An entry's project attribution, as previewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AttributionState {
    /// Not attributed to any project.
    None,
    /// Attributed in full to one project.
    Project {
        /// The project.
        project: ProjectId,
    },
    /// Split across projects or only partly attributed.
    Split,
}

impl From<&Attribution> for AttributionState {
    fn from(attribution: &Attribution) -> Self {
        match attribution {
            Attribution::None => Self::None,
            Attribution::Only(project) => Self::Project {
                project: project.clone(),
            },
            Attribution::Other => Self::Split,
        }
    }
}

/// How a rule changes a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleChange {
    /// The line moves to the rule's account, then the actions apply.
    Move,
    /// The line is already on the rule's account; only missing actions apply.
    ActionsOnly,
}

/// The planned outcome of one rule on one line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleMove {
    /// The rule version that fires.
    pub rule: RuleId,
    /// Move or actions only.
    pub change: RuleChange,
    /// The rule's account.
    pub to_account: AccountCode,
    /// Counterparty the rule links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<CounterpartyId>,
    /// Project the rule attributes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<ProjectId>,
    /// The date the move is posted on, when it is later than the line's
    /// date: the date an earlier move of the line was undone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub move_date: Option<NaiveDate>,
}

impl RuleMove {
    pub(super) fn of(
        rule: &crate::db::rules::Rule,
        (change, move_date): (RuleChange, Option<NaiveDate>),
        planned: &ActionPlan,
    ) -> Self {
        Self {
            rule: rule.id().clone(),
            change,
            to_account: rule.account_code().clone(),
            link: planned.link.clone(),
            project: planned.project.clone(),
            move_date,
        }
    }
}

/// What a bulk attribution does with one entry's current attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AttributionStatus {
    /// The entry had no project and is attributed now.
    Attributed,
    /// The entry was already attributed in full to this project.
    AlreadyAttributed,
    /// An attribution to another project is replaced.
    Replaced,
    /// An attribution to another project is kept.
    SkippedAttributedElsewhere,
}

impl AttributionStatus {
    /// Decide the change for an entry attributed as `current`.
    ///
    /// `exact` says whether the current attribution already is the requested
    /// full split, including its billing state.
    #[must_use]
    pub fn of(current: &Attribution, target: &ProjectId, exact: bool, replace: bool) -> Self {
        match current {
            _ if exact => Self::AlreadyAttributed,
            Attribution::None => Self::Attributed,
            Attribution::Only(project) if project == target => Self::Attributed,
            Attribution::Only(_) | Attribution::Other if replace => Self::Replaced,
            Attribution::Only(_) | Attribution::Other => Self::SkippedAttributedElsewhere,
        }
    }

    pub(super) const fn writes(self) -> bool {
        matches!(self, Self::Attributed | Self::Replaced)
    }
}

/// The entries a bulk attribution attributes, keeps and replaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AttributionCounts {
    /// Entries with no project that are attributed.
    pub newly_attributed: usize,
    /// Entries already attributed in full to this project.
    pub already_attributed: usize,
    /// Attributions to another project that are replaced.
    pub replaced: usize,
    /// Attributions to another project that are kept.
    pub skipped_attributed_elsewhere: usize,
}

impl FromIterator<AttributionStatus> for AttributionCounts {
    fn from_iter<I: IntoIterator<Item = AttributionStatus>>(statuses: I) -> Self {
        let mut counts = Self::default();
        for status in statuses {
            let count = match status {
                AttributionStatus::Attributed => &mut counts.newly_attributed,
                AttributionStatus::AlreadyAttributed => &mut counts.already_attributed,
                AttributionStatus::Replaced => &mut counts.replaced,
                AttributionStatus::SkippedAttributedElsewhere => {
                    &mut counts.skipped_attributed_elsewhere
                }
            };
            *count += 1;
        }
        counts
    }
}

/// One line a guard refused, named so the owner can find it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BlockedLine {
    /// The line's transaction.
    pub transaction_id: TransactionId,
    /// The line's entry, absent for an association.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<EntryId>,
    /// The transaction date.
    pub date: NaiveDate,
    /// The error code the single-line form returns.
    pub code: ErrorCode,
    /// Why the line cannot be changed.
    pub reason: String,
}

impl BlockedLine {
    fn label(&self) -> String {
        let entry = self
            .entry_id
            .map_or_else(String::new, |entry| format!(" entry {entry}"));
        format!(
            "transaction #{}{entry} on {}: {}",
            self.transaction_id, self.date, self.reason
        )
    }
}

/// Lines a guard refused: the total and a bounded sample.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BlockedLines {
    /// Every refused line.
    pub count: usize,
    /// The first refused lines, at most ten.
    pub lines: Vec<BlockedLine>,
    /// Whether more lines were refused than listed.
    pub truncated: bool,
}

impl BlockedLines {
    pub(super) fn push(&mut self, line: BlockedLine) {
        self.count += 1;
        if self.lines.len() < SAMPLE_LINES {
            self.lines.push(line);
        } else {
            self.truncated = true;
        }
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The distinct reasons, in order of first appearance.
    pub(super) fn describe(&self) -> String {
        let listed = self
            .lines
            .iter()
            .map(BlockedLine::label)
            .collect::<Vec<_>>()
            .join("; ");
        if self.truncated {
            format!("{listed}; and {} more", self.count - self.lines.len())
        } else {
            listed
        }
    }
}

/// A bulk correction refused because single-line guards block some lines.
///
/// Nothing was changed. The code is the first blocked line's code, so a
/// caller that handles the single form's error handles this one too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinesBlocked {
    /// What the batch would have done, in the past tense.
    done: &'static str,
    blocked: BlockedLines,
}

impl LinesBlocked {
    pub(super) const fn new(done: &'static str, blocked: BlockedLines) -> Self {
        Self { done, blocked }
    }

    /// The first blocked line's error code.
    #[must_use]
    pub fn code(&self) -> ErrorCode {
        self.blocked
            .lines
            .first()
            .map_or(ErrorCode::Validation, |line| line.code)
    }

    /// Structured details for JSON envelopes and MCP errors.
    #[must_use]
    pub fn details(&self) -> serde_json::Value {
        serde_json::json!({
            "blocked_count": self.blocked.count,
            "blocked_lines": self.blocked.lines,
            "blocked_truncated": self.blocked.truncated,
        })
    }
}

impl fmt::Display for LinesBlocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.blocked.count;
        write!(
            f,
            "{count} line{} cannot be changed, so nothing was {}: {}. Fix those lines or narrow the filters to leave them out, then try again",
            if count == 1 { "" } else { "s" },
            self.done,
            self.blocked.describe()
        )
    }
}

impl std::error::Error for LinesBlocked {}

impl From<LinesBlocked> for CliError {
    fn from(blocked: LinesBlocked) -> Self {
        Self::LinesBlocked(blocked)
    }
}

/// Rules were applied to the bank or card side of transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementAccount {
    account: AccountCode,
    kind: AccountType,
}

impl StatementAccount {
    /// Structured details for JSON envelopes and MCP errors.
    #[must_use]
    pub fn details(&self) -> serde_json::Value {
        serde_json::json!({
            "account": self.account.as_str(),
            "account_type": self.kind.code(),
        })
    }
}

impl fmt::Display for StatementAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "account {} is an {} account. Rules are not applied to asset or liability accounts, because those hold the bank or card side of each transaction. To move lines that sit on this account, use txn bulk recategorize (txn_bulk_recategorize) with this account as the source",
            self.account,
            self.kind.code()
        )
    }
}

impl std::error::Error for StatementAccount {}

impl From<StatementAccount> for CliError {
    fn from(account: StatementAccount) -> Self {
        Self::RuleStatementAccount(account)
    }
}

/// Whether an account kind is the statement side that imports keep fixed.
pub(super) const fn is_statement_kind(kind: AccountType) -> bool {
    matches!(kind, AccountType::Asset | AccountType::Liability)
}

/// Refuse to apply rules to a bank or card account.
///
/// # Errors
/// Returns [`StatementAccount`] for an asset or liability account, or a
/// not-found error for a missing account.
pub(super) fn refuse_statement_account(
    company: &Company<'_>,
    account: &AccountCode,
) -> Result<(), CliError> {
    let kind: AccountType = company
        .read()
        .query_row(
            "SELECT type FROM accounts WHERE company_slug = ?1 AND code = ?2",
            params![company.slug(), account.as_str()],
            |row| row.get(0),
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => {
                CliError::NotFound(format!("account '{account}' not found"))
            }
            other => other.into(),
        })?;
    if is_statement_kind(kind) {
        return Err(StatementAccount {
            account: account.clone(),
            kind,
        }
        .into());
    }
    Ok(())
}

/// Source account and flow from the transaction's unambiguous statement side.
///
/// The statement side is the one other line on an asset or liability
/// account. With none, or more than one, the direction is unknown and a
/// direction condition does not hold. It also does not hold for a line on
/// the same side as the statement line, such as a fee posted beside the bank
/// line, because that line is not the bank line's counterpart.
///
/// # Errors
/// Returns storage errors.
pub(super) fn statement_side(
    company: &Company<'_>,
    transaction: TransactionId,
    (entry, side): (EntryId, DebitOrCredit),
) -> Result<Option<(Flow, String)>, CliError> {
    let reader = company.read();
    let mut statement = reader.prepare(
        "SELECT e.direction, e.account_code FROM entries e JOIN accounts a
           ON a.company_slug = e.company_slug AND a.code = e.account_code
         WHERE e.company_slug = ?1 AND e.transaction_id = ?2 AND e.id <> ?3
           AND a.type IN ('asset', 'liability')",
    )?;
    let sides = statement
        .query_map(params![company.slug(), transaction, entry], |row| {
            Ok((row.get::<_, DebitOrCredit>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(match <[_; 1]>::try_from(sides) {
        Ok([(direction, account)]) if direction != side => {
            Some((Flow::of_bank(direction), account))
        }
        _ => None,
    })
}

/// Split a single-line error into a reported guard refusal or a fatal error.
///
/// Storage and authorization failures are not about one line and stop the batch.
pub(super) fn guard_refusal(error: CliError) -> Result<(ErrorCode, String), CliError> {
    match error {
        CliError::Database(_)
        | CliError::Sqlite(_)
        | CliError::Io(_)
        | CliError::General(_)
        | CliError::SchemaMismatch { .. }
        | CliError::Unauthorized(_)
        | CliError::Forbidden(_)
        | CliError::WriteDenied { .. } => Err(error),
        other => Ok((other.code(), other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(transaction: i64, code: ErrorCode) -> Result<BlockedLine, CliError> {
        Ok(BlockedLine {
            transaction_id: crate::db::ids::fixture_id(transaction)?,
            entry_id: Some(crate::db::ids::fixture_id(transaction * 10)?),
            date: NaiveDate::from_ymd_opt(2026, 3, 1)
                .ok_or_else(|| CliError::General("date".into()))?,
            code,
            reason: format!("reason {transaction}"),
        })
    }

    #[test]
    fn blocked_lines_count_all_but_sample_ten() -> Result<(), CliError> {
        let mut blocked = BlockedLines::default();
        for transaction in 1..=12 {
            blocked.push(line(transaction, ErrorCode::RecategorizeBlocked)?);
        }
        assert_eq!(blocked.count, 12);
        assert_eq!(blocked.lines.len(), SAMPLE_LINES);
        assert!(blocked.truncated);
        let error = LinesBlocked::new("recategorized", blocked);
        assert_eq!(error.code(), ErrorCode::RecategorizeBlocked);
        let message = error.to_string();
        assert!(message.starts_with("12 lines cannot be changed, so nothing was recategorized"));
        assert!(message.contains("transaction #1 entry 10 on 2026-03-01: reason 1"));
        assert!(message.contains("and 2 more"));
        assert_eq!(error.details()["blocked_count"], 12);
        assert_eq!(
            error.details()["blocked_lines"][0]["code"],
            "RECATEGORIZE_BLOCKED"
        );
        Ok(())
    }

    #[test]
    fn storage_and_permission_errors_are_never_line_refusals() {
        assert!(guard_refusal(CliError::Database("x".into())).is_err());
        assert!(guard_refusal(CliError::Forbidden("x".into())).is_err());
        let refusal = guard_refusal(CliError::Validation("closed".into()));
        assert!(matches!(refusal, Ok((ErrorCode::Validation, reason)) if reason == "closed"));
    }

    #[test]
    fn attribution_statuses_keep_other_projects_unless_replacing() -> Result<(), CliError> {
        use mti::prelude::{MagicTypeIdExt, V7};
        let project = |name: &str| -> Result<ProjectId, CliError> {
            Ok(name.create_type_id::<V7>().to_string().parse()?)
        };
        let (target, other) = (project("project")?, project("project")?);
        let elsewhere = Attribution::Only(other);
        assert_eq!(
            AttributionStatus::of(&Attribution::None, &target, false, false),
            AttributionStatus::Attributed
        );
        assert_eq!(
            AttributionStatus::of(&Attribution::Only(target.clone()), &target, true, false),
            AttributionStatus::AlreadyAttributed
        );
        assert_eq!(
            AttributionStatus::of(&elsewhere, &target, false, false),
            AttributionStatus::SkippedAttributedElsewhere
        );
        assert_eq!(
            AttributionStatus::of(&elsewhere, &target, false, true),
            AttributionStatus::Replaced
        );
        assert_eq!(
            AttributionStatus::of(&Attribution::Other, &target, false, false),
            AttributionStatus::SkippedAttributedElsewhere
        );
        let counts: AttributionCounts = [
            AttributionStatus::Attributed,
            AttributionStatus::SkippedAttributedElsewhere,
            AttributionStatus::SkippedAttributedElsewhere,
        ]
        .into_iter()
        .collect();
        assert_eq!(counts.newly_attributed, 1);
        assert_eq!(counts.skipped_attributed_elsewhere, 2);
        Ok(())
    }
}
