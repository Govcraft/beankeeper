//! Correct many posted lines with one filter, one atomic write and one receipt.
//!
//! The reusable flow is selector, then matched lines, then one audited batch:
//!
//! 1. A [`LineSelector`] holds the filters `txn_list` accepts.
//! 2. [`BulkRequest::selection`] resolves it to the lines `txn_list` shows for
//!    the same filters. Lines a correction cannot change are counted by
//!    [`Exclusion`] reason; the rest, at most [`MAX_BULK_LINES`], are matched
//!    and identified by a [`SelectionToken`].
//! 3. [`BulkRequest::apply`] runs inside an open audited write scope and posts
//!    one correction per line exactly as the single form does. Recategorized
//!    lines share one batch receipt that `audit_undo` reverses as a unit.
//!    A token passed with [`BulkRequest::expect_selection`] makes the apply
//!    fail unless it still selects the previewed lines.
//! 4. A proposal stores a [`FrozenSelection`] of the exact matched lines, and
//!    approval applies those lines or nothing.
//!
//! Callers outside a write scope use `corrections::bulk`, which applies the
//! posting policy (direct, propose-only and dry run) around these steps.

use std::{
    fmt::{self, Write as _},
    str::FromStr,
};

use beankeeper::types::{AccountCode, Currency, DebitOrCredit, Money};
use chrono::NaiveDate;
use mti::prelude::{MagicTypeIdExt, V7};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser::SerializeMap as _};
use sha2::{Digest, Sha256};

use super::{
    counterparties, projects,
    recategorize::{self, BatchTag, LineMove, Recategorization, RecategorizeBlock},
    receipts::ReceiptId,
    rule_actions::{
        self, ActionAuthority, ActionFacts, ActionPlan, Attribution, CategorizedLine, RecordedRule,
        RuleEffects,
    },
    savepoint::AuditedTx,
};

mod plan;

use crate::{
    commands::reference::TransactionReference,
    db::{
        Actor,
        amounts::PositiveMinorUnits,
        companies::Company,
        counterparties::CounterpartyId,
        ids::{EntryId, TransactionId},
        metadata_filter::MetadataFilter,
        projects::{BillableState, EntryDistribution, ProjectId, SplitInput},
        rules::{self, InactiveRuleNotice, InactiveRuleNotices, LineFacts, Rule, RuleBook, RuleId},
        transactions::{self, ConflictStrategy, ListTransactionParams, TransactionValueFilter},
    },
    error::CliError,
    output::amounts::MoneyField,
};
pub use plan::{
    AttributionCounts, AttributionState, AttributionStatus, BlockedLine, BlockedLines, LineEffect,
    LinesBlocked, RuleChange, RuleMove, StatementAccount,
};

/// The most lines one bulk correction may change, matching `txn_import`.
pub const MAX_BULK_LINES: usize = crate::commands::txn_import::MAX_JOURNAL_BATCH;

/// Lines listed in a dry run before the sample is truncated.
const SAMPLE_LINES: usize = 10;

/// A selector matched more lines than one bulk correction may change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchLimit {
    limit: usize,
    matched: i64,
}

impl BatchLimit {
    /// Structured details for JSON envelopes and MCP errors.
    #[must_use]
    pub fn details(&self) -> serde_json::Value {
        serde_json::json!({ "limit": self.limit, "matched": self.matched })
    }
}

impl fmt::Display for BatchLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the selector matches {} lines, more than the limit of {} for one bulk correction. Narrow the filters, for example with a date range, and run each part separately",
            self.matched, self.limit
        )
    }
}

impl std::error::Error for BatchLimit {}

impl From<BatchLimit> for CliError {
    fn from(limit: BatchLimit) -> Self {
        Self::BatchLimit(limit)
    }
}

/// The lines a bulk correction would change are not the ones that were reviewed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionChanged {
    /// The selector now matches a different set than the dry run's token.
    Token {
        /// Lines the dry run matched.
        previewed: usize,
        /// Lines the selector matches now.
        current: usize,
    },
    /// Some lines frozen in a proposal can no longer be changed.
    Frozen {
        /// Lines frozen when the proposal was filed.
        previewed: usize,
        /// Frozen lines that are still eligible.
        current: usize,
        /// Frozen lines that are no longer eligible.
        ineligible: Vec<LineKey>,
    },
}

impl SelectionChanged {
    /// Structured details for JSON envelopes and MCP errors.
    #[must_use]
    pub fn details(&self) -> serde_json::Value {
        match self {
            Self::Token { previewed, current } => {
                serde_json::json!({ "previewed": previewed, "current": current })
            }
            Self::Frozen {
                previewed,
                current,
                ineligible,
            } => serde_json::json!({
                "previewed": previewed,
                "current": current,
                "ineligible": ineligible,
            }),
        }
    }
}

impl fmt::Display for SelectionChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token { previewed, current } => write!(
                f,
                "the selection changed since the dry run: it matched {previewed} lines and now matches {current}. Nothing was changed. Run the dry run again, review it, and pass its new selection_token"
            ),
            Self::Frozen {
                previewed,
                current,
                ineligible,
            } => {
                let listed = ineligible
                    .iter()
                    .map(LineKey::label)
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    f,
                    "{} of the {previewed} proposed lines can no longer be changed ({listed}), so only {current} are still eligible. Nothing was changed. Reject this proposal and propose the correction again",
                    ineligible.len()
                )
            }
        }
    }
}

impl std::error::Error for SelectionChanged {}

impl From<SelectionChanged> for CliError {
    fn from(changed: SelectionChanged) -> Self {
        Self::SelectionChanged(changed)
    }
}

/// The filters `txn_list` accepts, resolved to minor units for one currency.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSelector {
    /// Entry account. Required to pick the line for recategorize and attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountCode>,
    /// First transaction date, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<NaiveDate>,
    /// Last transaction date, inclusive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<NaiveDate>,
    /// Case-insensitive literal substring of the transaction description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Currency with optional entry amount bounds in that currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<TransactionValueFilter>,
    /// Exact transaction reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<TransactionReference>,
    /// Case-insensitive literal substring of the transaction metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<String>,
    /// Exact matches on top-level metadata keys, combined with AND.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub meta: Vec<MetadataFilter>,
    /// Exact entry tax category.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tax_category: Option<String>,
    /// Entry direction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<DebitOrCredit>,
}

impl LineSelector {
    fn params(&self) -> ListTransactionParams<'_> {
        ListTransactionParams {
            account_filter: self.account.as_ref().map(AccountCode::as_str),
            from_date: self.from,
            to_date: self.to,
            description_like: self.description.as_deref(),
            value_filter: self.value.clone(),
            reference_filter: self.reference.as_ref().map(TransactionReference::as_str),
            metadata_like: self.metadata.as_deref(),
            meta_eq: &self.meta,
            tax_category_filter: self.tax_category.as_deref(),
            direction_filter: self.direction,
            ..ListTransactionParams::default()
        }
    }

    /// Whether any filter narrows the selection below the whole company.
    ///
    /// A direction or a bare currency still leaves most of a ledger, so it
    /// does not count on its own.
    fn narrows(&self) -> bool {
        self.account.is_some()
            || self.from.is_some()
            || self.to.is_some()
            || self.description.is_some()
            || self
                .value
                .as_ref()
                .is_some_and(TransactionValueFilter::has_bounds)
            || self.reference.is_some()
            || self.metadata.is_some()
            || !self.meta.is_empty()
            || self.tax_category.is_some()
    }

    /// Refuse a selector that matches everything or matches by accident.
    fn check(&self) -> Result<(), CliError> {
        for (name, value) in [
            ("description", &self.description),
            ("metadata", &self.metadata),
            ("tax_category", &self.tax_category),
        ] {
            if value.as_deref().is_some_and(|text| text.trim().is_empty()) {
                return Err(CliError::Validation(format!(
                    "the {name} filter of a bulk correction must not be empty"
                )));
            }
        }
        if !self.narrows() {
            return Err(CliError::Validation(
                "a bulk correction needs at least one narrowing filter: account, from, to, description, an amount bound, reference, metadata, meta or tax_category".into(),
            ));
        }
        Ok(())
    }
}

/// The correction applied to every matched line or transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BulkChange {
    /// Move each matched line from the selector account to another account.
    Recategorize {
        /// Account to receive each line.
        to_account: AccountCode,
        /// Posting date. Defaults to each source transaction's date.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        date: Option<NaiveDate>,
        /// Tax category for each destination line.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tax_category: Option<String>,
        /// Description for each correcting posting.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// Link each matched transaction to a customer or vendor.
    Associate {
        /// Customer or vendor to link.
        counterparty: CounterpartyId,
        /// Replace links to other customers or vendors instead of skipping them.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace_existing: bool,
    },
    /// Attribute each matched entry in full to one project.
    Attribute {
        /// Project to receive the full amount of each entry.
        project: ProjectId,
        /// Effective date. Defaults to each entry's transaction date.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        date: Option<NaiveDate>,
        /// Whether each split may be billed to the project's customer.
        #[serde(default)]
        billable: BillableState,
        /// Replace attributions to other projects instead of skipping them.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        replace_existing: bool,
    },
    /// Move each matched line to the account of the first categorization rule
    /// that fires for it, and apply that rule's counterparty and project.
    ApplyRules {
        /// Apply only this rule. Defaults to every active rule in priority order.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rule: Option<RuleId>,
    },
}

/// The kind of a bulk correction, as reported in results.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkKind {
    /// Lines moved between accounts.
    Recategorize,
    /// Transactions linked to a customer or vendor.
    Associate,
    /// Entries attributed to a project.
    Attribute,
    /// Lines categorized by rules.
    ApplyRules,
}

impl BulkKind {
    const fn noun(self) -> &'static str {
        match self {
            Self::Associate => "transaction",
            Self::Recategorize | Self::Attribute | Self::ApplyRules => "line",
        }
    }

    const fn verb(self) -> &'static str {
        match self {
            Self::Recategorize => "recategorize",
            Self::Associate => "link",
            Self::Attribute => "attribute",
            Self::ApplyRules => "categorize",
        }
    }

    /// What the kind did, in the past tense.
    const fn done(self) -> &'static str {
        match self {
            Self::Recategorize => "recategorized",
            Self::Associate => "linked",
            Self::Attribute => "attributed",
            Self::ApplyRules => "categorized",
        }
    }

    /// Whether this kind posts journal entries under one batch receipt.
    const fn posts(self) -> bool {
        matches!(self, Self::Recategorize | Self::ApplyRules)
    }
}

impl BulkChange {
    const fn kind(&self) -> BulkKind {
        match self {
            Self::Recategorize { .. } => BulkKind::Recategorize,
            Self::Associate { .. } => BulkKind::Associate,
            Self::Attribute { .. } => BulkKind::Attribute,
            Self::ApplyRules { .. } => BulkKind::ApplyRules,
        }
    }
}

/// Why a line that `txn_list` shows for the selector is left out of a batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Exclusion {
    /// The transaction is a pending card hold.
    PendingHold,
    /// An active recategorization already moved the line, or the line offsets one.
    Recategorized,
    /// The line belongs to a recategorization posting, which recategorize refuses to move.
    CorrectionPosting,
}

impl Exclusion {
    const fn code(self) -> &'static str {
        match self {
            Self::PendingHold => "pending_hold",
            Self::Recategorized => "recategorized",
            Self::CorrectionPosting => "correction_posting",
        }
    }

    fn parse(code: &str) -> Result<Self, CliError> {
        [
            Self::PendingHold,
            Self::Recategorized,
            Self::CorrectionPosting,
        ]
        .into_iter()
        .find(|exclusion| exclusion.code() == code)
        .ok_or_else(|| CliError::Database(format!("unknown bulk exclusion '{code}'")))
    }

    const fn message(self) -> &'static str {
        match self {
            Self::PendingHold => "pending card holds cannot be corrected until they settle",
            Self::Recategorized => {
                "an active recategorization already moved the line, or the line offsets one; undo that receipt to change it"
            }
            Self::CorrectionPosting => {
                "the line belongs to a recategorization posting, which txn_recategorize does not move; undo that receipt and correct the original line"
            }
        }
    }
}

/// How many listed lines were left out of a batch for one reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Excluded {
    reason: Exclusion,
    count: usize,
    message: &'static str,
}

impl Excluded {
    const fn new(reason: Exclusion, count: usize) -> Self {
        Self {
            reason,
            count,
            message: reason.message(),
        }
    }

    /// Why the lines were left out.
    #[must_use]
    pub const fn reason(&self) -> Exclusion {
        self.reason
    }

    /// How many lines were left out for this reason.
    #[must_use]
    pub const fn count(&self) -> usize {
        self.count
    }
}

/// The lines a selector matches now, and the listed lines it leaves out.
#[derive(Debug, Clone)]
pub struct Selection {
    lines: Vec<MatchedLine>,
    excluded: Vec<Excluded>,
}

impl Selection {
    /// Matched lines in date order.
    #[must_use]
    pub fn lines(&self) -> &[MatchedLine] {
        &self.lines
    }

    /// Listed lines left out, by reason.
    #[must_use]
    pub fn excluded(&self) -> &[Excluded] {
        &self.excluded
    }

    /// The digest that identifies exactly these matched lines.
    #[must_use]
    pub fn token(&self) -> SelectionToken {
        SelectionToken::of(
            self.lines
                .iter()
                .map(LineKey::from)
                .collect::<Vec<_>>()
                .iter(),
        )
    }
}

/// A validated bulk correction: what to select, what to change, and how to retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkRequest {
    selector: LineSelector,
    change: BulkChange,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reference: Option<TransactionReference>,
    #[serde(default)]
    conflict: ConflictStrategy,
    /// The previewed selection an apply must still match. Never stored.
    #[serde(skip)]
    expected: Option<SelectionToken>,
}

impl BulkRequest {
    /// Validate a bulk correction.
    ///
    /// Every selector needs a narrowing filter and no empty text filter.
    /// Recategorize and attribute need a selector account so the changed line
    /// is unambiguous in each matched transaction. A batch reference and
    /// conflict strategy apply only to recategorization postings.
    ///
    /// # Errors
    /// Returns [`CliError::Validation`] when a required field is missing or
    /// the selector is too broad.
    pub fn new(
        selector: LineSelector,
        change: BulkChange,
        reference: Option<TransactionReference>,
        conflict: Option<ConflictStrategy>,
    ) -> Result<Self, CliError> {
        let kind = change.kind();
        if kind != BulkKind::Associate && selector.account.is_none() {
            return Err(CliError::Validation(
                "a source account is required to select one line in each matched transaction"
                    .into(),
            ));
        }
        selector.check()?;
        if !kind.posts() && (reference.is_some() || conflict.is_some()) {
            return Err(CliError::Validation(
                "reference and on_conflict apply only to bulk recategorization".into(),
            ));
        }
        Ok(Self {
            selector,
            change,
            reference,
            conflict: conflict.unwrap_or_default(),
            expected: None,
        })
    }

    /// Require the apply to select exactly the lines a dry run returned.
    ///
    /// When the current selection differs, nothing is written and the apply
    /// returns [`SelectionChanged::Token`].
    #[must_use]
    pub fn expect_selection(mut self, token: Option<SelectionToken>) -> Self {
        self.expected = token;
        self
    }

    /// The kind of correction this request applies.
    #[must_use]
    pub const fn kind(&self) -> BulkKind {
        self.change.kind()
    }

    /// Whether this request posts journal entries and uses the posting policy.
    pub(crate) const fn posts(&self) -> bool {
        self.kind().posts()
    }

    /// Whether two requests ask for the same change, ignoring the retry strategy.
    pub(crate) fn same_intent(&self, other: &Self) -> bool {
        self.selector == other.selector
            && self.change == other.change
            && self.reference == other.reference
    }

    /// Resolve the selector to matched lines in date order.
    ///
    /// # Errors
    /// Returns [`BatchLimit`] when more than [`MAX_BULK_LINES`] match.
    pub fn select(&self, company: &Company<'_>) -> Result<Vec<MatchedLine>, CliError> {
        Ok(self.selection(company)?.lines)
    }

    /// Resolve the selector to the lines `txn_list` shows for the same filters.
    ///
    /// Reversed pairs never match, and with an entry filter a line moved by an
    /// active recategorization is replaced by its correction's live lines,
    /// exactly as `txn_list` lists them. Listed lines the correction cannot
    /// change are counted in [`Selection::excluded`] instead of matched:
    /// pending holds, lines superseded by an active move (a period window can
    /// list them), and for recategorization the lines of a correction posting,
    /// which the single form refuses to move again. A split line kept on the
    /// source account is a live line there, so associate and attribute match it.
    ///
    /// # Errors
    /// Returns [`BatchLimit`] when more than [`MAX_BULK_LINES`] match.
    pub fn selection(&self, company: &Company<'_>) -> Result<Selection, CliError> {
        SelectionQuery::build(self, company, None)?.run(company, Some(MAX_BULK_LINES))
    }

    /// The current state of exactly these lines, still filtered by the selector.
    fn selection_of(&self, company: &Company<'_>, keys: &[LineKey]) -> Result<Selection, CliError> {
        let ids: Vec<i64> = keys
            .iter()
            .map(|key| key.entry_id.map_or(key.transaction_id.get(), EntryId::get))
            .collect();
        let ids = serde_json::to_string(&ids)
            .map_err(|error| CliError::General(format!("bulk line IDs: {error}")))?;
        SelectionQuery::build(self, company, Some(ids))?.run(company, None)
    }

    /// Apply the change to every matched line inside the caller's write scope.
    ///
    /// Each line is changed exactly as the single form would change it. A
    /// line a guard refuses fails the whole batch with [`LinesBlocked`], which
    /// names every refused line; `rule apply` instead leaves such lines out
    /// and reports them. Any other failure returns an error, and the caller's
    /// savepoint discards the batch.
    ///
    /// # Errors
    /// Returns selection, validation, period or storage errors, and
    /// [`SelectionChanged`] when an expected token no longer matches.
    pub(in crate::db) fn apply(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
    ) -> Result<BulkOutcome, CliError> {
        if let Some(recorded) = self.recorded(company)? {
            return Ok(recorded);
        }
        let selection = self.selection(company)?;
        let planned = self.plan(tx, actor, company, selection, None)?;
        if let Some(expected) = &self.expected {
            let current = planned.selection.token();
            if current != *expected {
                return Err(SelectionChanged::Token {
                    previewed: expected.count(),
                    current: current.count(),
                }
                .into());
            }
        }
        self.apply_planned(tx, actor, company, planned)
    }

    /// Apply the change to exactly the lines frozen in a proposal.
    ///
    /// New lines that match the selector are never picked up. If any frozen
    /// line is no longer eligible, or its previewed effect changed, nothing
    /// is written.
    ///
    /// # Errors
    /// Returns [`SelectionChanged::Frozen`] for ineligible or changed lines,
    /// [`LinesBlocked`] when a guard refuses a frozen line, or the same errors
    /// as [`Self::apply`].
    pub(in crate::db) fn apply_frozen(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        frozen: &FrozenSelection,
    ) -> Result<BulkOutcome, CliError> {
        if let Some(recorded) = self.recorded(company)? {
            return Ok(recorded);
        }
        let current = self.selection_of(company, &frozen.lines)?;
        let mut planned = self.plan(tx, actor, company, current, Some(frozen))?;
        if !planned.report.blocked.is_empty() {
            return Err(LinesBlocked::new(self.kind().done(), planned.report.blocked).into());
        }
        let (lines, work) = frozen.resolve(planned.selection.lines, planned.work)?;
        planned.selection = Selection {
            lines,
            excluded: Vec::new(),
        };
        planned.work = work;
        self.apply_planned(tx, actor, company, planned)
    }

    /// Validate the batch as a dry run and summarize what it would change.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::apply`]. Nothing is written.
    pub(in crate::db) fn preview(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
    ) -> Result<BulkOutcome, CliError> {
        tx.preview_nested("sp_bulk_preview", |tx| self.apply(tx, actor, company))
            .map(BulkOutcome::into_dry_run)
    }

    /// Decide what the change does to each selected line.
    ///
    /// For `rule apply`, lines no rule changes are dropped and counted, and
    /// lines a guard refuses are dropped and reported, so the selection holds
    /// exactly the lines that will change. With a frozen selection, each line
    /// is planned with the rule version frozen for it.
    fn plan(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        selection: Selection,
        frozen: Option<&FrozenSelection>,
    ) -> Result<Planned, CliError> {
        let Selection {
            lines: selected,
            excluded,
        } = selection;
        let mut report = PlanReport::default();
        let mut lines = Vec::with_capacity(selected.len());
        let mut work = Vec::with_capacity(selected.len());
        match &self.change {
            BulkChange::Recategorize { .. } => {
                for line in selected {
                    lines.push(line);
                    work.push(LineWork::Move);
                }
            }
            BulkChange::Associate {
                counterparty,
                replace_existing,
            } => {
                for mut line in selected {
                    let status =
                        LinkStatus::of(line.linked.as_ref(), counterparty, *replace_existing);
                    line.effect = Some(LineEffect::Link {
                        linked: line.linked.clone(),
                    });
                    lines.push(line);
                    work.push(LineWork::Link(status));
                }
            }
            BulkChange::Attribute {
                project,
                billable,
                replace_existing,
                ..
            } => {
                for mut line in selected {
                    let entry = line.entry_id()?;
                    let current = rule_actions::attribution(company, entry)?;
                    let exact = attributed_in_full(
                        company,
                        entry,
                        &SplitInput {
                            project: project.clone(),
                            amount_minor: line.amount,
                            billable: *billable,
                        },
                    )?;
                    let status = AttributionStatus::of(&current, project, exact, *replace_existing);
                    line.effect = Some(LineEffect::Attribution {
                        current: AttributionState::from(&current),
                    });
                    lines.push(line);
                    work.push(LineWork::Attribute(status));
                }
            }
            BulkChange::ApplyRules { rule } => {
                (lines, work) = self.plan_rules(
                    tx,
                    actor,
                    company,
                    (selected, rule.as_ref(), frozen),
                    &mut report,
                )?;
            }
        }
        Ok(Planned {
            selection: Selection { lines, excluded },
            work,
            report,
        })
    }

    /// Plan `rule apply`: fire each line's rule and keep the lines that change.
    fn plan_rules(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        (selected, rule, frozen): (Vec<MatchedLine>, Option<&RuleId>, Option<&FrozenSelection>),
        report: &mut PlanReport,
    ) -> Result<(Vec<MatchedLine>, Vec<LineWork>), CliError> {
        let mut lines = Vec::with_capacity(selected.len());
        let mut work = Vec::with_capacity(selected.len());
        if let Some(account) = &self.selector.account {
            plan::refuse_statement_account(company, account)?;
        }
        let book = match (frozen, rule) {
            (Some(_), _) => None,
            (None, Some(id)) => Some(RuleBook::of_active(vec![rules::get_active_rule(
                company, id,
            )?])),
            (None, None) => Some(RuleBook::load(company)?),
        };
        let authority = match frozen {
            Some(_) => ActionAuthority::Allowed,
            None => ActionAuthority::of(tx, actor)?,
        };
        let mut notices = InactiveRuleNotices::default();
        for line in selected {
            let book = match &book {
                Some(book) => std::borrow::Cow::Borrowed(book),
                None => match frozen.and_then(|frozen| frozen.rule_for(&line)) {
                    Some(id) => match rules::get_active_rule(company, id) {
                        Ok(rule) => std::borrow::Cow::Owned(RuleBook::of_active(vec![rule])),
                        Err(error) => {
                            // The frozen rule version was amended, deleted or
                            // lost a target: the line drops out, and the frozen
                            // selection names it as changed.
                            plan::guard_refusal(error)?;
                            continue;
                        }
                    },
                    None => std::borrow::Cow::Owned(RuleBook::default()),
                },
            };
            match plan_rule_line(company, &line, &book, &mut notices)? {
                RulePlanned::NotMatched => report.not_matched += 1,
                RulePlanned::Unchanged => report.unchanged += 1,
                RulePlanned::Blocked(refusal) => report.block(&line, refusal),
                RulePlanned::Change(change) => {
                    if authority == ActionAuthority::Denied && change.rule.has_actions() {
                        return Err(CliError::Forbidden(format!(
                            "rule {} links a counterparty or attributes a project, which this credential may not do (it lacks the capability counterparty_associate and project_split require). Use a credential with bookkeeping access, or apply a rule without actions",
                            change.rule.id()
                        )));
                    }
                    let mut line = line;
                    line.rule = Some(change.rule.id().clone());
                    line.change = Some(change.change);
                    line.effect = Some(LineEffect::Rule(RuleMove::of(
                        &change.rule,
                        (change.change, change.move_date),
                        &change.actions,
                    )));
                    lines.push(line);
                    work.push(LineWork::Rule(change));
                }
            }
        }
        report.inactive_rules = notices.finish();
        report.rules = true;
        self.probe_rules(tx, actor, company, (lines, work), report)
    }

    /// Try each planned rule change alone and leave out the lines a guard refuses.
    fn probe_rules(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        (lines, work): (Vec<MatchedLine>, Vec<LineWork>),
        report: &mut PlanReport,
    ) -> Result<(Vec<MatchedLine>, Vec<LineWork>), CliError> {
        let mut kept_lines = Vec::with_capacity(lines.len());
        let mut kept_work = Vec::with_capacity(work.len());
        for (line, planned) in lines.into_iter().zip(work) {
            let LineWork::Rule(change) = &planned else {
                kept_lines.push(line);
                kept_work.push(planned);
                continue;
            };
            let probe = tx.preview_nested("sp_rule_probe", |tx| {
                Ok(self
                    .apply_rule_line(tx, actor, company, (&line, change), None)
                    .map(drop))
            })?;
            match probe {
                Ok(()) => {
                    kept_lines.push(line);
                    kept_work.push(planned);
                }
                Err(error) => report.block(&line, plan::guard_refusal(error)?),
            }
        }
        Ok((kept_lines, kept_work))
    }

    fn apply_planned(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        planned: Planned,
    ) -> Result<BulkOutcome, CliError> {
        let Planned {
            selection,
            work,
            report,
        } = planned;
        let results = match &self.change {
            BulkChange::Recategorize {
                to_account,
                date,
                tax_category,
                description,
            } => {
                let template = LineMove {
                    to_account: to_account.clone(),
                    date: *date,
                    tax_category: tax_category.clone(),
                    description: description.clone(),
                    reference: None,
                };
                let batch = self.batch(company, selection.lines.iter())?;
                self.guarded(tx, &selection.lines, |tx, position, line| {
                    let (reference, tag) = batch.member(position, None);
                    let change = LineMove {
                        reference,
                        ..template.clone()
                    };
                    self.recategorize_line(tx, actor, company, (line, change), tag)
                })?
            }
            BulkChange::Associate { counterparty, .. } => {
                self.guarded(tx, &selection.lines, |tx, position, line| {
                    let LineWork::Link(status) = work[position] else {
                        return Err(planned_mismatch());
                    };
                    associate(tx, actor, company, line, counterparty, status)
                })?
            }
            BulkChange::Attribute {
                project,
                date,
                billable,
                ..
            } => self.guarded(tx, &selection.lines, |tx, position, line| {
                let LineWork::Attribute(status) = work[position] else {
                    return Err(planned_mismatch());
                };
                let target = ProjectTarget {
                    project,
                    date: *date,
                    billable: *billable,
                };
                attribute(tx, actor, company, line, &target, status)
            })?,
            BulkChange::ApplyRules { .. } => {
                self.apply_rules(tx, actor, company, &selection.lines, &work)?
            }
        };
        BulkOutcome::new(self.kind(), selection, results, Recorded::No, report)
    }

    /// Change each line in its own savepoint and collect every guard refusal.
    ///
    /// Any refusal fails the batch with [`LinesBlocked`] naming every refused
    /// line; storage errors stop at once.
    fn guarded(
        &self,
        tx: &AuditedTx<'_>,
        lines: &[MatchedLine],
        mut change: impl FnMut(&AuditedTx<'_>, usize, &MatchedLine) -> Result<LineResult, CliError>,
    ) -> Result<Vec<LineResult>, CliError> {
        let mut results = Vec::with_capacity(lines.len());
        let mut blocked = BlockedLines::default();
        for (position, line) in lines.iter().enumerate() {
            match tx.nested("sp_bulk_line", |tx| change(tx, position, line)) {
                Ok(result) => results.push(result),
                Err(error) => blocked.push(blocked_line(line, plan::guard_refusal(error)?)),
            }
        }
        if blocked.is_empty() {
            Ok(results)
        } else {
            Err(LinesBlocked::new(self.kind().done(), blocked).into())
        }
    }

    /// Categorize each planned line: moves first under one batch receipt,
    /// then each line's actions, then the actions of lines already on the
    /// rule's account.
    fn apply_rules(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        lines: &[MatchedLine],
        work: &[LineWork],
    ) -> Result<Vec<LineResult>, CliError> {
        let moves = |(_, planned): &(&MatchedLine, &LineWork)| matches!(planned, LineWork::Rule(change) if change.change == RuleChange::Move);
        let batch = self.batch(
            company,
            lines.iter().zip(work).filter(moves).map(|(line, _)| line),
        )?;
        let mut position = 0;
        lines
            .iter()
            .zip(work)
            .map(|(line, planned)| {
                let LineWork::Rule(change) = planned else {
                    return Err(planned_mismatch());
                };
                let member = (change.change == RuleChange::Move).then(|| {
                    let at = position;
                    position += 1;
                    batch.member(at, Some(RecordedRule::of(&change.rule, &change.actions)))
                });
                self.apply_rule_line(tx, actor, company, (line, change), member)
                    .map_err(|error| line_failed(line, error))
            })
            .collect()
    }

    /// Move one line to its rule's account, when planned, and apply the
    /// rule's actions to the categorized entry.
    fn apply_rule_line(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        (line, change): (&MatchedLine, &RuleLine),
        tag: Option<(Option<TransactionReference>, BatchTag)>,
    ) -> Result<LineResult, CliError> {
        let entry = line.entry.as_ref().ok_or_else(planned_mismatch)?;
        let (mut result, categorized) = match change.change {
            RuleChange::ActionsOnly => (
                LineResult::from_receipt(None),
                CategorizedLine {
                    transaction: line.transaction_id,
                    entry: entry.entry_id,
                },
            ),
            RuleChange::Move => {
                let (reference, tag) = tag.unwrap_or_else(|| (None, probe_tag()));
                let to_account = change.rule.account_code().clone();
                let movement = LineMove {
                    to_account,
                    date: change.move_date,
                    tax_category: None,
                    description: None,
                    reference,
                };
                let result = self.recategorize_line(tx, actor, company, (line, movement), tag)?;
                let posting = result.posting_id.ok_or_else(planned_mismatch)?;
                let categorized = CategorizedLine::find(
                    company,
                    line.transaction_id,
                    posting,
                    &change.rule,
                    entry.direction,
                )?;
                (result, categorized)
            }
        };
        result.effects =
            rule_actions::apply(tx, actor, company, categorized, change.actions.clone())?;
        if change.change == RuleChange::ActionsOnly {
            result.skipped = result.effects.counterparty_receipt_id.is_none()
                && result.effects.project_receipt_id.is_none();
        }
        Ok(result)
    }

    /// The batch key, intent and member references shared by the moves of one
    /// request, refusing a batch whose derived references are already in use.
    fn batch<'l>(
        &self,
        company: &Company<'_>,
        members: impl Iterator<Item = &'l MatchedLine>,
    ) -> Result<Batch, CliError> {
        let intent = serde_json::to_string(&BatchIntent::from(self))
            .map_err(|error| CliError::General(format!("bulk request: {error}")))?;
        let references = members
            .enumerate()
            .map(|(position, line)| self.member_reference(position, line))
            .collect::<Result<Vec<_>, CliError>>()?;
        check_member_references(company, &references)?;
        Ok(Batch {
            key: "bulk".create_type_id::<V7>().to_string(),
            intent,
            references,
        })
    }

    /// The reference of one batch member: the batch reference first, then
    /// `REFERENCE:ENTRY_ID` for each later line.
    fn member_reference(
        &self,
        position: usize,
        line: &MatchedLine,
    ) -> Result<Option<TransactionReference>, CliError> {
        let Some(reference) = self.reference.as_ref() else {
            return Ok(None);
        };
        if position == 0 {
            return Ok(Some(reference.clone()));
        }
        let entry = line.entry_id()?;
        format!("{reference}:{entry}").parse().map(Some).map_err(|_| {
            CliError::Validation(format!(
                "posting reference '{reference}' is too long to derive a reference for each line of the batch"
            ))
        })
    }

    fn recategorize_line(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        (line, change): (&MatchedLine, LineMove),
        tag: BatchTag,
    ) -> Result<LineResult, CliError> {
        let Some(from_account) = &self.selector.account else {
            return Err(CliError::Validation(
                "a source account is required for bulk recategorization".into(),
            ));
        };
        let request = Recategorization::line(
            line.transaction_id,
            line.entry_id()?,
            from_account.clone(),
            change,
        );
        let applied = request.apply_in_batch(tx, actor, company, tag)?;
        Ok(LineResult {
            posting_id: Some(applied.posting()),
            receipt_id: Some(applied.receipt()),
            link: None,
            attribution: None,
            skipped: false,
            effects: RuleEffects::default(),
        })
    }

    /// The recorded batch for an exact retry by reference, if one exists.
    ///
    /// A recorded batch is returned as skipped in every mode, including a dry
    /// run and a propose-only request, even after it was undone or when the
    /// selector would now match other lines. It reports the same lines,
    /// rules and action receipts as the original apply, and how many of its
    /// moves are still in effect.
    ///
    /// # Errors
    /// Returns [`RecategorizeBlock::ReferenceConflict`] when the reference is
    /// in use by another request, or the default conflict strategy is used.
    pub(in crate::db) fn recorded(
        &self,
        company: &Company<'_>,
    ) -> Result<Option<BulkOutcome>, CliError> {
        let Some(reference) = &self.reference else {
            return Ok(None);
        };
        let Some(posting) =
            transactions::find_reference(company.read(), company.slug(), reference.as_str())?
        else {
            return Ok(None);
        };
        if self.conflict == ConflictStrategy::Error {
            return Err(RecategorizeBlock::ReferenceConflict.into());
        }
        let intent = serde_json::to_string(&BatchIntent::from(self))
            .map_err(|error| CliError::General(format!("bulk request: {error}")))?;
        let lead = recategorize::batch_member_at(company, posting)?
            .filter(|member| member.tag.intent.as_deref() == Some(intent.as_str()))
            .ok_or(RecategorizeBlock::ReferenceConflict)?;
        let members = recategorize::batch_members(company, &lead.tag.key)?;
        let postings: Vec<_> = members
            .iter()
            .map(|member| (member.applied.receipt(), member.applied.posting()))
            .collect();
        let in_effect =
            super::receipts::members_in_effect(company.read(), company.slug(), &postings)?;
        let mut lines = Vec::with_capacity(members.len());
        let mut results = Vec::with_capacity(members.len());
        let report = PlanReport {
            rules: self.kind() == BulkKind::ApplyRules,
            ..PlanReport::default()
        };
        for member in members {
            let rule = member.tag.rule.clone();
            let applied = member.applied.into_retry();
            let mut line = MatchedLine::moved(company, &applied)?;
            let mut effects = RuleEffects::default();
            if let Some(recorded) = rule {
                let categorized = categorized_move(company, &line, applied.posting())?;
                effects = recorded.effects(company, categorized, applied.receipt())?;
                line.rule = Some(recorded.rule);
                line.change = Some(RuleChange::Move);
            }
            lines.push(line);
            results.push(LineResult {
                posting_id: Some(applied.posting()),
                receipt_id: Some(applied.receipt()),
                link: None,
                attribution: None,
                skipped: true,
                effects,
            });
        }
        let total = postings.len();
        BulkOutcome::new(
            self.kind(),
            Selection {
                lines,
                excluded: Vec::new(),
            },
            results,
            Recorded::Yes { total, in_effect },
            report,
        )
        .map(Some)
    }
}

/// The key, intent and member references shared by the moves of one batch.
struct Batch {
    key: String,
    intent: String,
    references: Vec<Option<TransactionReference>>,
}

impl Batch {
    /// The posting reference and batch membership of the move at `position`.
    fn member(
        &self,
        position: usize,
        rule: Option<RecordedRule>,
    ) -> (Option<TransactionReference>, BatchTag) {
        let tag = BatchTag {
            key: self.key.clone(),
            position,
            size: self.references.len(),
            intent: (position == 0).then(|| self.intent.clone()),
            rule,
        };
        (self.references.get(position).cloned().flatten(), tag)
    }
}

/// The batch membership of a rolled-back probe of one move.
fn probe_tag() -> BatchTag {
    BatchTag {
        key: "probe".into(),
        position: 0,
        size: 1,
        intent: None,
        rule: None,
    }
}

/// The planned change to every selected line, and what the plan left out.
struct Planned {
    selection: Selection,
    work: Vec<LineWork>,
    report: PlanReport,
}

/// Lines a `rule apply` plan left out, and inactive rules it passed over.
#[derive(Debug, Clone, Default)]
struct PlanReport {
    /// Whether this report belongs to `rule apply`.
    rules: bool,
    not_matched: usize,
    unchanged: usize,
    blocked: BlockedLines,
    inactive_rules: Vec<InactiveRuleNotice>,
}

impl PlanReport {
    fn block(&mut self, line: &MatchedLine, refusal: (crate::error::ErrorCode, String)) {
        self.blocked.push(blocked_line(line, refusal));
    }
}

fn blocked_line(
    line: &MatchedLine,
    (code, reason): (crate::error::ErrorCode, String),
) -> BlockedLine {
    BlockedLine {
        transaction_id: line.transaction_id,
        entry_id: line.entry.as_ref().map(|entry| entry.entry_id),
        date: line.date,
        code,
        reason,
    }
}

/// An apply-time failure of one line, wrapped with the line's identity.
fn line_failed(line: &MatchedLine, error: CliError) -> CliError {
    match plan::guard_refusal(error) {
        Ok(refusal) => {
            let mut blocked = BlockedLines::default();
            blocked.push(blocked_line(line, refusal));
            LinesBlocked::new(BulkKind::ApplyRules.done(), blocked).into()
        }
        Err(error) => error,
    }
}

/// The entry a recorded move put on its destination account.
fn categorized_move(
    company: &Company<'_>,
    line: &MatchedLine,
    posting: TransactionId,
) -> Result<CategorizedLine, CliError> {
    let moved = line.entry.as_ref().ok_or_else(planned_mismatch)?;
    let entry = company
        .read()
        .query_row(
            "SELECT id FROM entries WHERE company_slug = ?1 AND transaction_id = ?2
               AND direction = ?3 AND account_code <> ?4 ORDER BY id LIMIT 1",
            params![
                company.slug(),
                posting,
                moved.direction,
                moved.account.as_str()
            ],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(planned_mismatch)?;
    Ok(CategorizedLine {
        transaction: line.transaction_id,
        entry,
    })
}

fn planned_mismatch() -> CliError {
    CliError::Database("a bulk line was applied without its planned change".into())
}

/// The planned change to one selected line.
#[derive(Debug, Clone)]
enum LineWork {
    /// Move the line to the request's account.
    Move,
    /// Link the transaction, keep it, or replace its link.
    Link(LinkStatus),
    /// Attribute the entry, keep it, or replace its attribution.
    Attribute(AttributionStatus),
    /// Apply a rule.
    Rule(Box<RuleLine>),
}

/// A rule's planned change to one line.
#[derive(Debug, Clone)]
struct RuleLine {
    rule: Rule,
    change: RuleChange,
    actions: ActionPlan,
    /// The move's date when it is later than the line's date.
    move_date: Option<NaiveDate>,
}

/// What the rules do to one line.
enum RulePlanned {
    NotMatched,
    Unchanged,
    Blocked((crate::error::ErrorCode, String)),
    Change(Box<RuleLine>),
}

/// Plan the first active rule that fires for a posted line.
///
/// The direction is read from the statement-side line, and a transaction
/// linked to a counterparty uses that link.
fn plan_rule_line(
    company: &Company<'_>,
    line: &MatchedLine,
    book: &RuleBook,
    notices: &mut InactiveRuleNotices,
) -> Result<RulePlanned, CliError> {
    let Some(entry) = &line.entry else {
        return Ok(RulePlanned::NotMatched);
    };
    let linked = rule_actions::linked_counterparty(company, line.transaction_id)?;
    let statement = plan::statement_side(
        company,
        line.transaction_id,
        (entry.entry_id, entry.direction),
    )?;
    let facts = LineFacts {
        description: &line.description,
        direction: statement.as_ref().map(|(flow, _)| *flow),
        bank_account: statement.as_ref().map(|(_, account)| account.as_str()),
        amount: Some(line.money()),
        counterparty: linked.as_ref(),
    };
    let firing = book.fire(&facts);
    notices.note(&firing);
    let Some(rule) = firing.rule else {
        return Ok(RulePlanned::NotMatched);
    };
    let mut move_date = None;
    let change = if rule.account_code() == &entry.account {
        RuleChange::ActionsOnly
    } else {
        let elsewhere: bool = company.read().query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE company_slug = ?1 AND transaction_id = ?2
               AND id <> ?3 AND account_code = ?4)",
            params![
                company.slug(),
                line.transaction_id,
                entry.entry_id,
                rule.account_code().as_str()
            ],
            |row| row.get(0),
        )?;
        if elsewhere {
            return Ok(RulePlanned::Blocked((
                crate::error::ErrorCode::Validation,
                format!(
                    "rule {} selects account '{}', which is already on this transaction",
                    rule.id(),
                    rule.account_code()
                ),
            )));
        }
        match rule_move_date(company, line, entry.entry_id)? {
            Ok(date) => move_date = date,
            Err(refusal) => return Ok(RulePlanned::Blocked(refusal)),
        }
        RuleChange::Move
    };
    let attribution = match change {
        RuleChange::Move => Attribution::None,
        RuleChange::ActionsOnly => rule_actions::attribution(company, entry.entry_id)?,
    };
    let project_currency = rule
        .set_project()
        .map(|project| {
            crate::db::projects::find_project(company, project).map(|found| found.terms.currency)
        })
        .transpose()?;
    let actions = rule_actions::plan(
        rule,
        &ActionFacts {
            linked: linked.clone(),
            line_currency: line.currency,
            project_currency,
            attribution,
            authority: ActionAuthority::Allowed,
        },
    );
    if change == RuleChange::ActionsOnly && !actions.writes() {
        return Ok(RulePlanned::Unchanged);
    }
    Ok(RulePlanned::Change(Box::new(RuleLine {
        rule: rule.clone(),
        change,
        actions,
        move_date,
    })))
}

/// The date a rule moves a line on, when it differs from the line's date.
///
/// A move is dated on the line's date, or on the date the line's last move
/// was undone when that is later, which the recategorize guard requires. A
/// line in a closed period is refused, so a move never carries it into
/// another period.
///
/// # Errors
/// Returns storage errors; a closed period is a refusal for the line.
fn rule_move_date(
    company: &Company<'_>,
    line: &MatchedLine,
    entry: EntryId,
) -> Result<Result<Option<NaiveDate>, (crate::error::ErrorCode, String)>, CliError> {
    if let Err(error) =
        crate::db::periods::check_open_date(company.read(), company.slug(), line.date)
    {
        return Ok(Err(plan::guard_refusal(error)?));
    }
    let history = recategorize::MoveHistory::load(company, line.transaction_id, Some(entry))?;
    Ok(Ok(later_undo(line.date, &history)))
}

/// The undo date of a line's last move, when it is later than the line's date.
fn later_undo(date: NaiveDate, history: &recategorize::MoveHistory) -> Option<NaiveDate> {
    match *history {
        recategorize::MoveHistory::UndoneOn(undo) if undo > date => Some(undo),
        _ => None,
    }
}
/// Refuse a batch whose derived member references are already in use.
fn check_member_references(
    company: &Company<'_>,
    references: &[Option<TransactionReference>],
) -> Result<(), CliError> {
    for reference in references.iter().flatten() {
        if transactions::find_reference(company.read(), company.slug(), reference.as_str())?
            .is_some()
        {
            return Err(RecategorizeBlock::ReferenceConflict.into());
        }
    }
    Ok(())
}

/// The SQL that lists a selector's lines with an exclusion reason for each.
struct SelectionQuery {
    inner: String,
    values: Vec<Box<dyn rusqlite::types::ToSql>>,
}

impl SelectionQuery {
    /// Build the selection from the shared `txn_list` query, optionally
    /// restricted to a JSON array of entry IDs (transaction IDs for associate).
    fn build(
        request: &BulkRequest,
        company: &Company<'_>,
        restrict: Option<String>,
    ) -> Result<Self, CliError> {
        let params = request.selector.params();
        let joined = params.needs_entries_join();
        let (mut from, mut values, next) = transactions::build_list_query(company, &params);
        let reader = company.read();
        let superseded = format!(
            "e.id IN ({})",
            crate::db::recategorized::superseded_entries(reader)
        );
        let kind = request.kind();
        if let Some(ids) = restrict {
            let column = if kind == BulkKind::Associate {
                "t.id"
            } else {
                "e.id"
            };
            let _ = write!(
                from,
                " AND {column} IN (SELECT value FROM json_each(?{next}))"
            );
            values.push(Box::new(ids));
        }
        let inner = if kind == BulkKind::Associate {
            let total = "(SELECT SUM(x.amount) FROM entries x
                 WHERE x.company_slug = t.company_slug AND x.transaction_id = t.id
                   AND x.direction = 'debit')";
            let (debit, credit, moved) = if joined {
                (
                    format!(
                        "SUM(CASE WHEN e.direction = 'debit' AND NOT ({superseded}) THEN e.amount ELSE 0 END)"
                    ),
                    format!(
                        "SUM(CASE WHEN e.direction = 'credit' AND NOT ({superseded}) THEN e.amount ELSE 0 END)"
                    ),
                    format!(
                        "WHEN MIN(CASE WHEN {superseded} THEN 1 ELSE 0 END) = 1 THEN 'recategorized'"
                    ),
                )
            } else {
                (total.to_owned(), total.to_owned(), String::new())
            };
            format!(
                "SELECT t.id AS transaction_id, t.date AS date, t.description AS description,
                        t.currency AS currency, {total} AS amount, NULL AS entry_id,
                        NULL AS account, NULL AS direction, {debit} AS debit, {credit} AS credit,
                        (SELECT link.counterparty_id FROM transaction_counterparties link
                         WHERE link.company_slug = t.company_slug AND link.transaction_id = t.id)
                          AS linked,
                        CASE WHEN t.posting_status <> 'posted' THEN 'pending_hold' {moved}
                             ELSE NULL END AS exclusion
                 {from} GROUP BY t.id"
            )
        } else {
            if !joined {
                return Err(CliError::Validation(
                    "a source account is required to select one line in each matched transaction"
                        .into(),
                ));
            }
            let correction = if kind.posts() {
                format!(
                    "WHEN EXISTS (SELECT 1 FROM {audit} fix WHERE fix.company_slug = ?1
                       AND fix.action = 'recategorize' AND fix.related_posting = t.id)
                     THEN 'correction_posting'",
                    audit = reader.bookkeeping_audit()
                )
            } else {
                String::new()
            };
            format!(
                "SELECT t.id AS transaction_id, t.date AS date, t.description AS description,
                        t.currency AS currency, e.amount AS amount, e.id AS entry_id,
                        e.account_code AS account, e.direction AS direction,
                        CASE WHEN e.direction = 'debit' THEN e.amount ELSE 0 END AS debit,
                        CASE WHEN e.direction = 'credit' THEN e.amount ELSE 0 END AS credit,
                        NULL AS linked,
                        CASE WHEN t.posting_status <> 'posted' THEN 'pending_hold'
                             WHEN {superseded} THEN 'recategorized' {correction}
                             ELSE NULL END AS exclusion
                 {from}"
            )
        };
        Ok(Self { inner, values })
    }

    fn run(self, company: &Company<'_>, limit: Option<usize>) -> Result<Selection, CliError> {
        let Self { inner, values } = self;
        let refs: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(AsRef::as_ref).collect();
        let reader = company.read();
        let mut statement = reader.prepare(&format!(
            "SELECT exclusion, COUNT(*) FROM ({inner}) WHERE exclusion IS NOT NULL GROUP BY exclusion"
        ))?;
        let mut excluded = statement
            .query_map(refs.as_slice(), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .map(|row| {
                let (code, count) = row?;
                let count = usize::try_from(count).map_err(|error| {
                    CliError::Database(format!("bulk exclusion count: {error}"))
                })?;
                Ok(Excluded::new(Exclusion::parse(&code)?, count))
            })
            .collect::<Result<Vec<_>, CliError>>()?;
        excluded.sort_by_key(|excluded| excluded.reason);
        let eligible = format!("SELECT * FROM ({inner}) WHERE exclusion IS NULL");
        let bound = limit.map_or_else(String::new, |limit| format!(" LIMIT {}", limit + 1));
        let mut statement = reader.prepare(&format!(
            "SELECT transaction_id, date, description, currency, amount, entry_id, account,
                    direction, debit, credit, linked
             FROM ({eligible}) ORDER BY date, transaction_id, entry_id{bound}"
        ))?;
        let lines = statement
            .query_map(refs.as_slice(), MatchedLine::read)?
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(limit) = limit
            && lines.len() > limit
        {
            let matched = reader.query_row(
                &format!("SELECT COUNT(*) FROM ({eligible})"),
                refs.as_slice(),
                |row| row.get(0),
            )?;
            return Err(BatchLimit { limit, matched }.into());
        }
        Ok(Selection { lines, excluded })
    }
}

/// The parts of a request that identify a batch for an exact retry.
#[derive(Serialize)]
struct BatchIntent<'a> {
    selector: &'a LineSelector,
    change: &'a BulkChange,
    reference: Option<&'a TransactionReference>,
}

impl<'a> From<&'a BulkRequest> for BatchIntent<'a> {
    fn from(request: &'a BulkRequest) -> Self {
        Self {
            selector: &request.selector,
            change: &request.change,
            reference: request.reference.as_ref(),
        }
    }
}

/// What a bulk association does with one transaction's current link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkStatus {
    /// The transaction had no customer or vendor and is linked now.
    Linked,
    /// The transaction was already linked to this customer or vendor.
    AlreadyLinked,
    /// A link to another customer or vendor was replaced.
    Replaced,
    /// A link to another customer or vendor was kept.
    SkippedLinkedElsewhere,
}

impl LinkStatus {
    /// Decide the change for a transaction linked to `current`.
    #[must_use]
    pub fn of(current: Option<&CounterpartyId>, target: &CounterpartyId, replace: bool) -> Self {
        match current {
            None => Self::Linked,
            Some(current) if current == target => Self::AlreadyLinked,
            Some(_) if replace => Self::Replaced,
            Some(_) => Self::SkippedLinkedElsewhere,
        }
    }

    const fn writes(self) -> bool {
        matches!(self, Self::Linked | Self::Replaced)
    }
}

/// The transactions a bulk association links, keeps and replaces.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct AssociationCounts {
    /// Transactions with no customer or vendor that are linked.
    pub newly_linked: usize,
    /// Transactions already linked to this customer or vendor.
    pub already_linked: usize,
    /// Links to another customer or vendor that are replaced.
    pub replaced: usize,
    /// Links to another customer or vendor that are kept.
    pub skipped_linked_elsewhere: usize,
}

impl FromIterator<LinkStatus> for AssociationCounts {
    fn from_iter<I: IntoIterator<Item = LinkStatus>>(statuses: I) -> Self {
        let mut counts = Self::default();
        for status in statuses {
            let count = match status {
                LinkStatus::Linked => &mut counts.newly_linked,
                LinkStatus::AlreadyLinked => &mut counts.already_linked,
                LinkStatus::Replaced => &mut counts.replaced,
                LinkStatus::SkippedLinkedElsewhere => &mut counts.skipped_linked_elsewhere,
            };
            *count += 1;
        }
        counts
    }
}

fn associate(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &Company<'_>,
    line: &MatchedLine,
    counterparty: &CounterpartyId,
    status: LinkStatus,
) -> Result<LineResult, CliError> {
    if !status.writes() {
        return Ok(LineResult {
            link: Some(status),
            ..LineResult::from_receipt(None)
        });
    }
    let result = counterparties::associate(
        tx.connection(),
        actor,
        company,
        counterparty.clone(),
        line.transaction_id,
    )?;
    let counterparties::PartyMutationResult::Association { receipt_id, .. } = result else {
        return Err(CliError::Database(
            "counterparty association returned another change".into(),
        ));
    };
    Ok(LineResult {
        link: Some(status),
        ..LineResult::from_receipt(receipt_id)
    })
}

/// The project, date and billing state of an attribution.
struct ProjectTarget<'a> {
    project: &'a ProjectId,
    date: Option<NaiveDate>,
    billable: BillableState,
}

fn attribute(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &Company<'_>,
    line: &MatchedLine,
    target: &ProjectTarget<'_>,
    status: AttributionStatus,
) -> Result<LineResult, CliError> {
    let ProjectTarget {
        project,
        date,
        billable,
    } = *target;
    if !status.writes() {
        return Ok(LineResult {
            attribution: Some(status),
            ..LineResult::from_receipt(None)
        });
    }
    let split = SplitInput {
        project: project.clone(),
        amount_minor: line.amount,
        billable,
    };
    let change = projects::set_splits(
        tx,
        actor,
        company,
        line.entry_id()?,
        date.unwrap_or(line.date),
        vec![split],
    )?;
    let projects::ProjectChange::Split { receipt_id, .. } = change else {
        return Err(CliError::Database(
            "project attribution returned another change".into(),
        ));
    };
    Ok(LineResult {
        attribution: Some(status),
        ..LineResult::from_receipt(Some(receipt_id))
    })
}

/// Whether the entry's current distribution already is exactly this full split.
fn attributed_in_full(
    company: &Company<'_>,
    entry: EntryId,
    split: &SplitInput,
) -> Result<bool, CliError> {
    let current: Option<String> = company
        .read()
        .query_row(
            "SELECT data FROM project_distributions WHERE company_slug = ?1 AND entry_id = ?2
             ORDER BY effective_on DESC LIMIT 1",
            params![company.slug(), entry],
            |row| row.get(0),
        )
        .optional()?;
    let Some(current) = current else {
        return Ok(false);
    };
    let current: EntryDistribution = crate::db::projects::decode(&current)?;
    Ok(current.unallocated_minor == 0
        && matches!(current.splits.as_slice(), [only] if only.assignment == *split))
}

/// The entry that identifies a matched line.
#[derive(Debug, Clone, Serialize)]
pub struct EntryLine {
    /// Matched entry.
    pub entry_id: EntryId,
    /// The entry's account.
    pub account: AccountCode,
    /// The entry's side.
    pub direction: DebitOrCredit,
}

/// Debit and credit minor units a matched line contributes to the totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Sides {
    debit: i64,
    credit: i64,
}

impl Sides {
    fn of(direction: DebitOrCredit, amount: PositiveMinorUnits) -> Self {
        let amount = amount.minor_units();
        match direction {
            DebitOrCredit::Debit => Self {
                debit: amount,
                credit: 0,
            },
            DebitOrCredit::Credit => Self {
                debit: 0,
                credit: amount,
            },
        }
    }
}

/// One line or transaction matched by a selector.
#[derive(Debug, Clone, Serialize)]
pub struct MatchedLine {
    /// Matched transaction.
    pub transaction_id: TransactionId,
    /// Transaction date.
    pub date: NaiveDate,
    /// Transaction description.
    pub description: String,
    /// Matched entry, for line changes.
    #[serde(flatten)]
    pub entry: Option<EntryLine>,
    /// Entry amount, or the transaction's debit total, in minor units.
    #[serde(skip)]
    pub amount: PositiveMinorUnits,
    /// Transaction currency.
    pub currency: Currency,
    /// The customer or vendor the transaction is linked to now, for associations.
    #[serde(
        rename = "linked_counterparty",
        skip_serializing_if = "Option::is_none"
    )]
    pub linked: Option<CounterpartyId>,
    /// The categorization rule that fired for this line, when rules were applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<RuleId>,
    /// Whether the rule moves the line or only applies its actions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<RuleChange>,
    /// The previewed effect the selection token covers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect: Option<LineEffect>,
    #[serde(skip)]
    sides: Sides,
}

impl MatchedLine {
    fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        let entry = row
            .get::<_, Option<EntryId>>(5)?
            .map(|entry_id| {
                Ok::<_, rusqlite::Error>(EntryLine {
                    entry_id,
                    account: row.get(6)?,
                    direction: row.get(7)?,
                })
            })
            .transpose()?;
        Ok(Self {
            transaction_id: row.get(0)?,
            date: row.get(1)?,
            description: row.get(2)?,
            currency: row.get(3)?,
            amount: row.get(4)?,
            entry,
            sides: Sides {
                debit: row.get(8)?,
                credit: row.get(9)?,
            },
            linked: row.get(10)?,
            rule: None,
            change: None,
            effect: None,
        })
    }

    fn moved(company: &Company<'_>, applied: &recategorize::Applied) -> Result<Self, CliError> {
        let (entry_id, account, direction, amount, currency) = applied.moved_line();
        let (date, description) = company.read().query_row(
            "SELECT date, description FROM transactions WHERE company_slug = ?1 AND id = ?2",
            params![company.slug(), applied.original()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(Self {
            transaction_id: applied.original(),
            date,
            description,
            entry: Some(EntryLine {
                entry_id,
                account: account.clone(),
                direction,
            }),
            amount,
            currency,
            linked: None,
            rule: None,
            change: None,
            effect: None,
            sides: Sides::of(direction, amount),
        })
    }

    fn entry_id(&self) -> Result<EntryId, CliError> {
        self.entry
            .as_ref()
            .map(|entry| entry.entry_id)
            .ok_or_else(|| {
                CliError::Database("a bulk line change was selected without its entry".into())
            })
    }

    fn money(&self) -> Money {
        Money::from_minor(i128::from(self.amount.minor_units()), self.currency)
    }
}

/// The identity and amount of one matched line, as frozen in a proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineKey {
    /// Matched transaction.
    pub transaction_id: TransactionId,
    /// Matched entry, absent for an association.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<EntryId>,
    /// Entry amount, or the transaction's debit total, in minor units.
    pub amount: PositiveMinorUnits,
    /// Transaction currency.
    pub currency: Currency,
    /// The previewed effect: the link, attribution or rule outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<LineEffect>,
}

impl LineKey {
    /// Whether two keys name the same line, whatever its effect.
    fn same_line(&self, other: &Self) -> bool {
        self.transaction_id == other.transaction_id && self.entry_id == other.entry_id
    }

    fn label(&self) -> String {
        self.entry_id.map_or_else(
            || format!("transaction #{}", self.transaction_id),
            |entry| format!("entry {entry} of transaction #{}", self.transaction_id),
        )
    }
}

impl From<&MatchedLine> for LineKey {
    fn from(line: &MatchedLine) -> Self {
        Self {
            transaction_id: line.transaction_id,
            entry_id: line.entry.as_ref().map(|entry| entry.entry_id),
            amount: line.amount,
            currency: line.currency,
            effect: line.effect.clone(),
        }
    }
}

/// A stable digest of the ordered matched lines, returned by a dry run.
///
/// Passing it back to the apply guarantees that the batch changes exactly the
/// previewed lines. It reads as `COUNT-SHA256HEX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SelectionToken {
    count: usize,
    digest: [u8; 32],
}

impl SelectionToken {
    /// The token for these lines, in order.
    #[must_use]
    pub fn of<'a>(lines: impl IntoIterator<Item = &'a LineKey>) -> Self {
        let mut hash = Sha256::new();
        let mut count = 0;
        for line in lines {
            count += 1;
            let entry = line
                .entry_id
                .map_or_else(|| "-".to_owned(), |entry| entry.to_string());
            let effect = line
                .effect
                .as_ref()
                .map_or_else(String::new, |effect| format!(":{}", effect.digest_text()));
            hash.update(
                format!(
                    "{}:{entry}:{}:{}{effect}\n",
                    line.transaction_id,
                    line.amount.minor_units(),
                    line.currency.code()
                )
                .as_bytes(),
            );
        }
        Self {
            count,
            digest: hash.finalize().into(),
        }
    }

    /// Number of lines the token covers.
    #[must_use]
    pub const fn count(&self) -> usize {
        self.count
    }
}

impl fmt::Display for SelectionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.count, hex::encode(self.digest))
    }
}

impl FromStr for SelectionToken {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || {
            CliError::Validation(format!(
                "selection token '{value}' is not a token returned by a bulk dry run"
            ))
        };
        let (count, digest) = value.split_once('-').ok_or_else(invalid)?;
        if digest.len() != 64 || digest.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return Err(invalid());
        }
        let mut bytes = [0_u8; 32];
        hex::decode_to_slice(digest, &mut bytes).map_err(|_| invalid())?;
        Ok(Self {
            count: count.parse().map_err(|_| invalid())?,
            digest: bytes,
        })
    }
}

impl Serialize for SelectionToken {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SelectionToken {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(de::Error::custom)
    }
}

/// Totals of the matched lines in one currency.
///
/// `amount` sums each line's unsigned amount. `debit` and `credit` sum the
/// lines on each side, and `net` is debits less credits, so opposite lines
/// that cancel out report a net of zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct CurrencyTotal {
    currency: Currency,
    amount: i64,
    debit: i64,
    credit: i64,
}

impl CurrencyTotal {
    /// Per-currency totals in order of first appearance.
    ///
    /// # Errors
    /// Returns [`CliError::Validation`] if a total leaves the minor-unit range.
    fn of(lines: &[MatchedLine]) -> Result<Vec<Self>, CliError> {
        let mut totals: Vec<Self> = Vec::new();
        for line in lines {
            let index = totals
                .iter()
                .position(|total| total.currency == line.currency)
                .unwrap_or_else(|| {
                    totals.push(Self {
                        currency: line.currency,
                        amount: 0,
                        debit: 0,
                        credit: 0,
                    });
                    totals.len() - 1
                });
            let total = &mut totals[index];
            let add = |sum: i64, amount: i64| {
                sum.checked_add(amount).ok_or_else(|| {
                    CliError::Validation(
                        "bulk correction totals exceed the minor-unit range".into(),
                    )
                })
            };
            total.amount = add(total.amount, line.amount.minor_units())?;
            total.debit = add(total.debit, line.sides.debit)?;
            total.credit = add(total.credit, line.sides.credit)?;
        }
        Ok(totals)
    }

    /// Debits less credits, in minor units.
    #[must_use]
    pub fn net(&self) -> i128 {
        i128::from(self.debit) - i128::from(self.credit)
    }

    fn describe(&self) -> String {
        let money = |minor: i128| Money::from_minor(minor, self.currency).to_string();
        format!(
            "debits {}, credits {}, net {}",
            money(self.debit.into()),
            money(self.credit.into()),
            money(self.net())
        )
    }
}

impl Serialize for CurrencyTotal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(9))?;
        map.serialize_entry("currency", &self.currency)?;
        for (key, minor) in [
            ("amount", i128::from(self.amount)),
            ("debit", i128::from(self.debit)),
            ("credit", i128::from(self.credit)),
            ("net", self.net()),
        ] {
            MoneyField::from_minor(key, minor, self.currency).write_to(&mut map)?;
        }
        map.end()
    }
}

/// What the batch recorded for one matched line.
#[derive(Debug, Clone, Serialize)]
struct LineResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    posting_id: Option<TransactionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_id: Option<ReceiptId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<LinkStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attribution: Option<AttributionStatus>,
    skipped: bool,
    /// Receipts of a fired rule's counterparty and project actions.
    #[serde(flatten)]
    effects: RuleEffects,
}

impl LineResult {
    fn from_receipt(receipt_id: Option<ReceiptId>) -> Self {
        Self {
            posting_id: None,
            receipt_id,
            link: None,
            attribution: None,
            skipped: receipt_id.is_none(),
            effects: RuleEffects::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct OutcomeLine {
    #[serde(flatten)]
    line: MatchedLine,
    #[serde(flatten)]
    amount: MoneyField,
    #[serde(flatten)]
    result: Option<LineResult>,
}

/// Whether an outcome reports a batch recorded by an earlier call.
///
/// Serializes as `skipped`. A recorded batch also reports
/// `members_in_effect` and `members_reversed`, and `batch_undone: true`
/// once no move is still in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recorded {
    No,
    Yes {
        /// Moves in the batch.
        total: usize,
        /// Moves not yet reversed by an undo or another reversal.
        in_effect: usize,
    },
}

impl Recorded {
    const fn skipped(self) -> bool {
        matches!(self, Self::Yes { .. })
    }

    const fn undone(self) -> bool {
        matches!(self, Self::Yes { in_effect: 0, .. })
    }

    /// Moves still in effect and moves reversed, for a partly undone batch.
    const fn partly_undone(self) -> Option<(usize, usize)> {
        match self {
            Self::Yes { total, in_effect } if in_effect > 0 && in_effect < total => {
                Some((in_effect, total))
            }
            _ => None,
        }
    }
}

impl Serialize for Recorded {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("skipped", &self.skipped())?;
        if let Self::Yes { total, in_effect } = *self {
            map.serialize_entry("members_in_effect", &in_effect)?;
            map.serialize_entry("members_reversed", &(total - in_effect))?;
        }
        if self.undone() {
            map.serialize_entry("batch_undone", &true)?;
        }
        map.end()
    }
}

/// What `rule apply` left out and passed over, beside the lines it changes.
#[derive(Debug, Clone, Serialize)]
struct RuleReport {
    /// Lines that move to a rule's account.
    moves: usize,
    /// Moves dated on the line's last undo, which is later than the line's
    /// date; each such line reports `move_date` in its effect.
    #[serde(skip_serializing_if = "Option::is_none")]
    moves_dated_after_undo: Option<usize>,
    /// Lines already on the rule's account that get missing actions only.
    actions_only: usize,
    /// Lines no active rule fires for.
    not_matched: usize,
    /// Lines already on the rule's account with nothing missing.
    unchanged: usize,
    /// Lines a guard refuses, left out of the batch.
    blocked: BlockedLines,
    /// Inactive rules that would have fired first for some lines.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inactive_rules: Vec<InactiveRuleNotice>,
}

/// Why a `rule apply` that changed lines returned no batch receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoBatchReceipt {
    /// No line was moved: every changed line got only rule actions, and each
    /// link or attribution has its own receipt on its line.
    ActionsOnly,
}

impl RuleReport {
    /// Append the rule counts, redated moves, refusals and notices.
    fn describe(&self, text: &mut String) {
        let _ = write!(
            text,
            " Rules: {} moved, {} actions only, {} matched no rule, {} already categorized.",
            self.moves, self.actions_only, self.not_matched, self.unchanged
        );
        if let Some(count) = self.moves_dated_after_undo {
            let _ = write!(
                text,
                " {count} move{} {} dated on the day the line's earlier move was undone, which is later than the line's own date (move_date).",
                if count == 1 { "" } else { "s" },
                if count == 1 { "is" } else { "are" }
            );
        }
        if !self.blocked.is_empty() {
            let _ = write!(
                text,
                " Left out {} line{} a guard refuses: {}.",
                self.blocked.count,
                if self.blocked.count == 1 { "" } else { "s" },
                self.blocked.describe()
            );
        }
        for notice in &self.inactive_rules {
            let _ = write!(text, " {}", notice.message);
        }
    }
}

/// The matched lines of a bulk correction and what it recorded for each.
#[derive(Debug, Clone, Serialize)]
pub struct BulkOutcome {
    action: BulkKind,
    dry_run: bool,
    matched: usize,
    changed: usize,
    totals: Vec<CurrencyTotal>,
    selection_token: SelectionToken,
    excluded: Vec<Excluded>,
    #[serde(skip_serializing_if = "Option::is_none")]
    association: Option<Box<AssociationCounts>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attribution: Option<Box<AttributionCounts>>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    rules: Option<Box<RuleReport>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_id: Option<ReceiptId>,
    /// Why a `rule apply` that changed lines has no batch receipt.
    #[serde(skip_serializing_if = "Option::is_none")]
    no_batch_receipt: Option<NoBatchReceipt>,
    #[serde(flatten)]
    recorded: Recorded,
    lines: Vec<OutcomeLine>,
    lines_truncated: bool,
    summary: String,
    #[serde(skip)]
    keys: Vec<LineKey>,
}

impl BulkOutcome {
    fn new(
        kind: BulkKind,
        selection: Selection,
        results: Vec<LineResult>,
        recorded: Recorded,
        report: PlanReport,
    ) -> Result<Self, CliError> {
        let Selection { lines, excluded } = selection;
        let rules = report.rules.then(|| {
            let moves = lines
                .iter()
                .filter(|line| line.change == Some(RuleChange::Move))
                .count();
            let moves_dated_after_undo = lines
                .iter()
                .filter(|line| {
                    matches!(&line.effect, Some(LineEffect::Rule(planned)) if planned.move_date.is_some())
                })
                .count();
            Box::new(RuleReport {
                moves,
                moves_dated_after_undo: (moves_dated_after_undo > 0)
                    .then_some(moves_dated_after_undo),
                actions_only: lines.len() - moves,
                not_matched: report.not_matched,
                unchanged: report.unchanged,
                blocked: report.blocked,
                inactive_rules: report.inactive_rules,
            })
        });
        let keys: Vec<LineKey> = lines.iter().map(LineKey::from).collect();
        let changed = results.iter().filter(|result| !result.skipped).count();
        // Only moved lines share one receipt that undoes the batch: the
        // receipt of the first move. Lines given only rule actions have none.
        let receipt_id = kind
            .posts()
            .then(|| results.iter().find_map(|result| result.receipt_id))
            .flatten();
        let no_batch_receipt = (kind == BulkKind::ApplyRules
            && recorded == Recorded::No
            && receipt_id.is_none()
            && changed > 0)
            .then_some(NoBatchReceipt::ActionsOnly);
        let association = (kind == BulkKind::Associate)
            .then(|| Box::new(results.iter().filter_map(|result| result.link).collect()));
        let attribution = (kind == BulkKind::Attribute).then(|| {
            Box::new(
                results
                    .iter()
                    .filter_map(|result| result.attribution)
                    .collect(),
            )
        });
        let totals = CurrencyTotal::of(&lines)?;
        let lines: Vec<_> = lines
            .into_iter()
            .zip(results.into_iter().map(Some).chain(std::iter::repeat(None)))
            .map(|(line, result)| OutcomeLine {
                amount: MoneyField::new("amount", line.money()),
                line,
                result,
            })
            .collect();
        let mut outcome = Self {
            action: kind,
            dry_run: false,
            matched: lines.len(),
            changed: if recorded == Recorded::No { changed } else { 0 },
            totals,
            selection_token: SelectionToken::of(&keys),
            excluded,
            association,
            attribution,
            rules,
            receipt_id,
            no_batch_receipt,
            recorded,
            lines,
            lines_truncated: false,
            summary: String::new(),
            keys,
        };
        outcome.summary = outcome.describe();
        Ok(outcome)
    }

    pub(in crate::db) fn into_dry_run(mut self) -> Self {
        self.dry_run = true;
        if !self.recorded.skipped() {
            self.receipt_id = None;
        }
        self.no_batch_receipt = None;
        self.lines_truncated = self.lines.len() > SAMPLE_LINES;
        self.lines.truncate(SAMPLE_LINES);
        for line in &mut self.lines {
            line.result = None;
        }
        self.summary = self.describe();
        self
    }

    fn describe(&self) -> String {
        let noun = self.action.noun();
        let plural = if self.matched == 1 { "" } else { "s" };
        let totals = self
            .totals
            .iter()
            .map(CurrencyTotal::describe)
            .collect::<Vec<_>>()
            .join("; ");
        let totals = if totals.is_empty() {
            String::new()
        } else {
            format!(" ({totals})")
        };
        let verb = self.action.verb();
        let mut text = if self.recorded.skipped() {
            let mut text = format!(
                "Already recorded: {} {noun}{plural}{totals} under receipt #{}.",
                self.matched,
                self.receipt_id
                    .map_or_else(String::new, |id| id.to_string())
            );
            if self.recorded.undone() {
                text.push_str(
                    " That batch was undone. Use a new posting_reference to apply the change again.",
                );
            } else if let Some((in_effect, total)) = self.recorded.partly_undone() {
                let _ = write!(
                    text,
                    " Part of that batch was undone: {in_effect} of {total} moves are still in effect."
                );
            }
            text
        } else if self.dry_run {
            format!(
                "Dry run: would {verb} {} matched {noun}{plural}{totals}. Nothing was changed. Pass selection_token {} to apply exactly these {noun}s.",
                self.matched, self.selection_token
            )
        } else if let Some(receipt) = self.receipt_id {
            let mut text = format!(
                "Changed {} {noun}{plural}{totals}. Undo receipt #{receipt} to reverse the whole batch.",
                self.changed
            );
            if self.rules.is_some() && self.recorded_actions() {
                text.push_str(
                    " That undo reverses the moves and nets out their project attributions. Counterparty links the rules made stay in place; the undo lists those on moved lines. Links and attributions on lines given actions only are not part of the batch.",
                );
            }
            text
        } else if self.no_batch_receipt.is_some() {
            format!(
                "Changed {} of {} matched {noun}{plural}{totals}. There is no batch receipt because no line was moved: each link or attribution has its own receipt on its line (counterparty_receipt_id, project_receipt_id). Undo does not remove links or attributions; change a link with counterparty_associate and an attribution with project_split.",
                self.changed, self.matched
            )
        } else {
            format!(
                "Changed {} of {} matched {noun}{plural}{totals}.",
                self.changed, self.matched
            )
        };
        if let Some(counts) = &self.association {
            let _ = write!(
                text,
                " Links: {} new, {} already linked, {} replaced, {} linked to another customer or vendor and kept.",
                counts.newly_linked,
                counts.already_linked,
                counts.replaced,
                counts.skipped_linked_elsewhere
            );
        }
        if let Some(counts) = &self.attribution {
            let _ = write!(
                text,
                " Attributions: {} new, {} already attributed to this project, {} replaced, {} attributed to another project and kept.",
                counts.newly_attributed,
                counts.already_attributed,
                counts.replaced,
                counts.skipped_attributed_elsewhere
            );
        }
        if let Some(rules) = &self.rules {
            rules.describe(&mut text);
        }
        for excluded in &self.excluded {
            let _ = write!(
                text,
                " Left out {} listed {noun}{}: {}.",
                excluded.count,
                if excluded.count == 1 { "" } else { "s" },
                excluded.reason.message()
            );
        }
        text
    }

    /// The receipt that undoes a recategorization batch as a unit.
    #[must_use]
    pub const fn receipt(&self) -> Option<ReceiptId> {
        self.receipt_id
    }

    /// Whether a rule action recorded a link or attribution on any line.
    fn recorded_actions(&self) -> bool {
        self.lines
            .iter()
            .filter_map(|line| line.result.as_ref())
            .any(|result| {
                result.effects.counterparty_receipt_id.is_some()
                    || result.effects.project_receipt_id.is_some()
            })
    }

    /// Number of matched lines or transactions.
    #[must_use]
    pub const fn matched(&self) -> usize {
        self.matched
    }

    /// The token that identifies the matched lines.
    #[must_use]
    pub const fn selection_token(&self) -> SelectionToken {
        self.selection_token
    }

    /// Whether this outcome reports a batch recorded by an earlier call.
    #[must_use]
    pub const fn skipped(&self) -> bool {
        self.recorded.skipped()
    }

    /// One plain sentence describing the result.
    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }
}

/// The exact lines a proposal approves, with the count and totals shown to the approver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenSelection {
    matched: usize,
    totals: Vec<CurrencyTotal>,
    selection_token: SelectionToken,
    summary: String,
    lines: Vec<LineKey>,
}

impl FrozenSelection {
    /// Freeze the lines a dry run matched.
    pub(in crate::db) fn of(outcome: &BulkOutcome) -> Self {
        let noun = outcome.action.noun();
        let plural = if outcome.matched == 1 { "" } else { "s" };
        let totals = outcome
            .totals
            .iter()
            .map(CurrencyTotal::describe)
            .collect::<Vec<_>>()
            .join("; ");
        let mut summary = format!(
            "Approving applies {} to exactly these {} {noun}{plural} ({totals}) and nothing else.",
            outcome.action.verb(),
            outcome.matched
        );
        if let Some(counts) = &outcome.association {
            let _ = write!(
                summary,
                " Links: {} new, {} already linked, {} replaced, {} linked to another customer or vendor and kept.",
                counts.newly_linked,
                counts.already_linked,
                counts.replaced,
                counts.skipped_linked_elsewhere
            );
        }
        if let Some(counts) = &outcome.attribution {
            let _ = write!(
                summary,
                " Attributions: {} new, {} already attributed to this project, {} replaced, {} already attributed to another project and kept.",
                counts.newly_attributed,
                counts.already_attributed,
                counts.replaced,
                counts.skipped_attributed_elsewhere
            );
        }
        if let Some(rules) = &outcome.rules {
            let _ = write!(
                summary,
                " Rules: {} moved and {} actions only, each with the rule version, account and actions shown.",
                rules.moves, rules.actions_only
            );
        }
        Self {
            matched: outcome.matched,
            totals: outcome.totals.clone(),
            selection_token: outcome.selection_token,
            summary,
            lines: outcome.keys.clone(),
        }
    }

    /// The approver-facing sentence, with the counts the dry run reported.
    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    /// The rule version frozen for a line, for `rule apply`.
    fn rule_for(&self, line: &MatchedLine) -> Option<&RuleId> {
        let key = LineKey::from(line);
        self.lines
            .iter()
            .find(|frozen| frozen.same_line(&key))
            .and_then(|frozen| match &frozen.effect {
                Some(LineEffect::Rule(planned)) => Some(&planned.rule),
                _ => None,
            })
    }

    /// The frozen lines in order.
    #[must_use]
    pub fn lines(&self) -> &[LineKey] {
        &self.lines
    }

    /// The token of the frozen lines.
    #[must_use]
    pub const fn token(&self) -> SelectionToken {
        self.selection_token
    }

    /// Order the current lines and their plans as frozen, or name the frozen
    /// lines that are gone or whose previewed effect changed.
    fn resolve(
        &self,
        current: Vec<MatchedLine>,
        work: Vec<LineWork>,
    ) -> Result<(Vec<MatchedLine>, Vec<LineWork>), SelectionChanged> {
        let mut current: Vec<Option<(MatchedLine, LineWork)>> =
            current.into_iter().zip(work).map(Some).collect();
        let mut lines = Vec::with_capacity(self.lines.len());
        let mut planned = Vec::with_capacity(self.lines.len());
        let mut ineligible = Vec::new();
        for key in &self.lines {
            let found = current
                .iter_mut()
                .find(|line| {
                    line.as_ref()
                        .is_some_and(|(line, _)| LineKey::from(line) == *key)
                })
                .and_then(Option::take);
            match found {
                Some((line, work)) => {
                    lines.push(line);
                    planned.push(work);
                }
                None => ineligible.push(key.clone()),
            }
        }
        if ineligible.is_empty() {
            Ok((lines, planned))
        } else {
            Err(SelectionChanged::Frozen {
                previewed: self.lines.len(),
                current: lines.len(),
                ineligible,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(raw: &str) -> Result<AccountCode, CliError> {
        raw.parse()
            .map_err(|_| CliError::Validation(format!("account {raw}")))
    }

    fn selector(account: Option<&str>) -> Result<LineSelector, CliError> {
        Ok(LineSelector {
            account: account.map(code).transpose()?,
            description: Some("AWS".into()),
            ..LineSelector::default()
        })
    }

    fn recategorize() -> Result<BulkChange, CliError> {
        Ok(BulkChange::Recategorize {
            to_account: code("6100")?,
            date: None,
            tax_category: None,
            description: None,
        })
    }

    fn associate_change() -> Result<BulkChange, CliError> {
        Ok(BulkChange::Associate {
            counterparty: "party".create_type_id::<V7>().to_string().parse()?,
            replace_existing: false,
        })
    }

    fn sided(
        transaction: i64,
        amount: i64,
        direction: DebitOrCredit,
        currency: Currency,
    ) -> Result<MatchedLine, CliError> {
        let amount: PositiveMinorUnits = amount.try_into()?;
        Ok(MatchedLine {
            transaction_id: transaction.try_into()?,
            date: "2026-03-01"
                .parse()
                .map_err(|_| CliError::Validation("date".into()))?,
            description: "AWS".into(),
            entry: Some(EntryLine {
                entry_id: (transaction * 10).try_into()?,
                account: code("6000")?,
                direction,
            }),
            amount,
            currency,
            linked: None,
            rule: None,
            change: None,
            effect: None,
            sides: Sides::of(direction, amount),
        })
    }

    fn line(transaction: i64, amount: i64) -> Result<MatchedLine, CliError> {
        sided(
            transaction,
            amount,
            DebitOrCredit::Debit,
            Currency::default(),
        )
    }

    fn selection(lines: Vec<MatchedLine>) -> Selection {
        Selection {
            lines,
            excluded: Vec::new(),
        }
    }

    fn receipt(id: i64) -> Result<ReceiptId, CliError> {
        id.try_into()
    }

    fn json(value: &impl Serialize) -> Result<serde_json::Value, CliError> {
        serde_json::to_value(value).map_err(|error| CliError::General(error.to_string()))
    }

    #[test]
    fn line_changes_require_a_source_account() -> Result<(), CliError> {
        let missing = BulkRequest::new(selector(None)?, recategorize()?, None, None);
        assert!(matches!(missing, Err(CliError::Validation(_))));
        let attribute = BulkChange::Attribute {
            project: "project".create_type_id::<V7>().to_string().parse()?,
            date: None,
            billable: BillableState::Internal,
            replace_existing: false,
        };
        assert!(BulkRequest::new(selector(None)?, attribute, None, None).is_err());
        Ok(())
    }

    #[test]
    fn every_bulk_selector_needs_a_narrowing_filter() -> Result<(), CliError> {
        let empty = BulkRequest::new(LineSelector::default(), associate_change()?, None, None);
        assert!(
            matches!(&empty, Err(CliError::Validation(message)) if message.contains("narrowing")),
            "{empty:?}"
        );
        let direction_only = LineSelector {
            direction: Some(DebitOrCredit::Debit),
            ..LineSelector::default()
        };
        assert!(BulkRequest::new(direction_only, associate_change()?, None, None).is_err());
        let dated = LineSelector {
            from: Some(
                "2026-03-01"
                    .parse()
                    .map_err(|_| CliError::Validation("date".into()))?,
            ),
            ..LineSelector::default()
        };
        assert!(BulkRequest::new(dated, associate_change()?, None, None).is_ok());
        Ok(())
    }

    #[test]
    fn bulk_selectors_refuse_empty_text_filters() -> Result<(), CliError> {
        for blank in ["", "   "] {
            let description = LineSelector {
                account: Some(code("6000")?),
                description: Some(blank.into()),
                ..LineSelector::default()
            };
            assert!(BulkRequest::new(description, recategorize()?, None, None).is_err());
            let metadata = LineSelector {
                account: Some(code("6000")?),
                metadata: Some(blank.into()),
                ..LineSelector::default()
            };
            assert!(BulkRequest::new(metadata, recategorize()?, None, None).is_err());
            let tax = LineSelector {
                account: Some(code("6000")?),
                tax_category: Some(blank.into()),
                ..LineSelector::default()
            };
            assert!(BulkRequest::new(tax, recategorize()?, None, None).is_err());
        }
        Ok(())
    }

    #[test]
    fn only_recategorization_takes_a_batch_reference() -> Result<(), CliError> {
        let reference = Some("FIX-1".parse()?);
        let rejected = BulkRequest::new(selector(None)?, associate_change()?, reference, None);
        assert!(matches!(rejected, Err(CliError::Validation(_))));
        let request = BulkRequest::new(selector(None)?, associate_change()?, None, None)?;
        assert_eq!(request.kind(), BulkKind::Associate);
        assert!(!request.posts());
        Ok(())
    }

    #[test]
    fn retry_strategy_and_expected_token_do_not_change_the_intent() -> Result<(), CliError> {
        let reference = || "FIX-1".parse().map(Some);
        let error = BulkRequest::new(selector(Some("6000"))?, recategorize()?, reference()?, None)?;
        let skip = BulkRequest::new(
            selector(Some("6000"))?,
            recategorize()?,
            reference()?,
            Some(ConflictStrategy::Skip),
        )?
        .expect_selection(Some(SelectionToken::of(&Vec::<LineKey>::new())));
        assert!(error.same_intent(&skip));
        assert_ne!(error, skip);
        let other = BulkRequest::new(selector(Some("6200"))?, recategorize()?, reference()?, None)?;
        assert!(!error.same_intent(&other));
        // The expected token is never stored with a proposal.
        assert!(json(&skip)?.get("expected").is_none());
        Ok(())
    }

    #[test]
    fn batch_limit_names_the_limit_and_the_match_count() {
        let limit = BatchLimit {
            limit: MAX_BULK_LINES,
            matched: 812,
        };
        assert_eq!(MAX_BULK_LINES, 500);
        assert!(limit.to_string().contains("812 lines"));
        assert!(limit.to_string().contains("limit of 500"));
        assert_eq!(
            limit.details(),
            serde_json::json!({"limit":500,"matched":812})
        );
        assert_eq!(CliError::from(limit).error_code(), "BATCH_LIMIT_EXCEEDED");
    }

    #[test]
    fn dry_runs_total_every_line_but_sample_a_few() -> Result<(), CliError> {
        let lines = (1..=12)
            .map(|id| line(id, 250))
            .collect::<Result<Vec<_>, _>>()?;
        let results = lines
            .iter()
            .map(|line| {
                Ok(LineResult {
                    posting_id: Some(line.transaction_id),
                    receipt_id: Some(receipt(7)?),
                    link: None,
                    attribution: None,
                    skipped: false,
                    effects: RuleEffects::default(),
                })
            })
            .collect::<Result<Vec<_>, CliError>>()?;
        let applied = BulkOutcome::new(
            BulkKind::Recategorize,
            selection(lines),
            results,
            Recorded::No,
            PlanReport::default(),
        )?;
        assert_eq!(applied.receipt(), Some(receipt(7)?));
        assert_eq!(applied.changed, 12);
        let token = applied.selection_token();
        let preview = applied.into_dry_run();
        assert_eq!(preview.matched(), 12);
        assert_eq!(preview.receipt(), None);
        assert_eq!(preview.lines.len(), SAMPLE_LINES);
        assert_eq!(preview.keys.len(), 12);
        assert_eq!(preview.selection_token(), token);
        assert!(preview.lines_truncated);
        assert!(preview.lines.iter().all(|line| line.result.is_none()));
        let json = json(&preview)?;
        assert_eq!(json["totals"][0]["amount"], 3000);
        assert_eq!(json["totals"][0]["amount_display"], "30.00");
        assert_eq!(json["selection_token"], token.to_string());
        assert_eq!(json["excluded"], serde_json::json!([]));
        assert!(
            preview
                .summary()
                .starts_with("Dry run: would recategorize 12 matched lines")
        );
        Ok(())
    }

    #[test]
    fn totals_report_debits_credits_and_net_per_currency() -> Result<(), CliError> {
        let lines = vec![
            sided(1, 10_000, DebitOrCredit::Debit, Currency::USD)?,
            sided(2, 10_000, DebitOrCredit::Credit, Currency::USD)?,
            sided(3, 5_000, DebitOrCredit::Credit, Currency::JPY)?,
        ];
        let totals = CurrencyTotal::of(&lines)?;
        let value = json(&totals)?;
        assert_eq!(
            value,
            serde_json::json!([
                {
                    "currency":"USD","amount":20000,"amount_display":"200.00",
                    "debit":10000,"debit_display":"100.00","credit":10000,"credit_display":"100.00",
                    "net":0,"net_display":"0.00"
                },
                {
                    "currency":"JPY","amount":5000,"amount_display":"5000",
                    "debit":0,"debit_display":"0","credit":5000,"credit_display":"5000",
                    "net":-5000,"net_display":"-5000"
                }
            ])
        );
        let decoded: Vec<CurrencyTotal> =
            serde_json::from_value(value).map_err(|error| CliError::General(error.to_string()))?;
        assert_eq!(decoded, totals);
        Ok(())
    }

    #[test]
    fn selection_tokens_identify_the_ordered_lines() -> Result<(), CliError> {
        let keys: Vec<LineKey> = [line(1, 250)?, line(2, 300)?]
            .iter()
            .map(LineKey::from)
            .collect();
        let token = SelectionToken::of(&keys);
        assert_eq!(token.count(), 2);
        assert_eq!(token.to_string().parse::<SelectionToken>()?, token);
        assert!(token.to_string().starts_with("2-"));
        let reversed: Vec<_> = keys.iter().rev().cloned().collect();
        assert_ne!(SelectionToken::of(&reversed), token);
        let mut changed = keys.clone();
        changed[1].amount = 301_i64.try_into()?;
        assert_ne!(SelectionToken::of(&changed), token);
        for invalid in ["", "2", "x-00", &token.to_string().to_uppercase(), "2-abc"] {
            assert!(invalid.parse::<SelectionToken>().is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn frozen_selections_apply_only_their_lines_or_name_the_missing_ones() -> Result<(), CliError> {
        let lines = vec![line(1, 250)?, line(2, 300)?];
        let outcome = BulkOutcome::new(
            BulkKind::Recategorize,
            selection(lines.clone()),
            Vec::new(),
            Recorded::No,
            PlanReport::default(),
        )?
        .into_dry_run();
        let frozen = FrozenSelection::of(&outcome);
        assert_eq!(frozen.lines().len(), 2);
        assert!(frozen.summary.contains("exactly these 2 lines"));
        // New matching lines are ignored and the frozen order is kept.
        let current = vec![line(3, 999)?, lines[1].clone(), lines[0].clone()];
        let work = vec![LineWork::Move, LineWork::Move, LineWork::Move];
        let (resolved, _) = frozen.resolve(current, work)?;
        let ids: Vec<_> = resolved.iter().map(|line| line.transaction_id).collect();
        assert_eq!(ids, vec![lines[0].transaction_id, lines[1].transaction_id]);
        let missing = frozen.resolve(vec![lines[1].clone()], vec![LineWork::Move]);
        let Err(changed) = missing else {
            return Err(CliError::General("a missing line was accepted".into()));
        };
        assert_eq!(
            changed.details()["ineligible"][0]["transaction_id"],
            serde_json::json!(1)
        );
        assert_eq!(changed.details()["current"], 1);
        assert_eq!(CliError::from(changed).error_code(), "SELECTION_CHANGED");
        Ok(())
    }

    #[test]
    fn link_statuses_skip_other_counterparties_unless_replacing() -> Result<(), CliError> {
        let target: CounterpartyId = "party".create_type_id::<V7>().to_string().parse()?;
        let other: CounterpartyId = "party".create_type_id::<V7>().to_string().parse()?;
        assert_eq!(LinkStatus::of(None, &target, false), LinkStatus::Linked);
        assert_eq!(
            LinkStatus::of(Some(&target), &target, true),
            LinkStatus::AlreadyLinked
        );
        assert_eq!(
            LinkStatus::of(Some(&other), &target, false),
            LinkStatus::SkippedLinkedElsewhere
        );
        assert_eq!(
            LinkStatus::of(Some(&other), &target, true),
            LinkStatus::Replaced
        );
        let counts: AssociationCounts = [
            LinkStatus::Linked,
            LinkStatus::Linked,
            LinkStatus::AlreadyLinked,
            LinkStatus::SkippedLinkedElsewhere,
        ]
        .into_iter()
        .collect();
        assert_eq!(
            counts,
            AssociationCounts {
                newly_linked: 2,
                already_linked: 1,
                replaced: 0,
                skipped_linked_elsewhere: 1,
            }
        );
        Ok(())
    }

    #[test]
    fn recorded_batches_stay_skipped_in_a_dry_run() -> Result<(), CliError> {
        let lines = vec![line(1, 250)?];
        let results = vec![LineResult {
            posting_id: Some(5.try_into()?),
            receipt_id: Some(receipt(9)?),
            link: None,
            attribution: None,
            skipped: true,
            effects: RuleEffects::default(),
        }];
        let recorded = BulkOutcome::new(
            BulkKind::Recategorize,
            selection(lines),
            results,
            Recorded::Yes {
                total: 1,
                in_effect: 0,
            },
            PlanReport::default(),
        )?
        .into_dry_run();
        assert!(recorded.skipped());
        assert_eq!(recorded.changed, 0);
        assert_eq!(recorded.receipt(), Some(receipt(9)?));
        assert!(
            recorded.summary().starts_with("Already recorded"),
            "{}",
            recorded.summary
        );
        assert!(recorded.summary().contains("was undone"));
        assert_eq!(json(&recorded)?["batch_undone"], true);
        Ok(())
    }

    #[test]
    fn associate_and_attribute_results_have_no_batch_receipt() -> Result<(), CliError> {
        let lines = vec![line(1, 100)?];
        let results = vec![LineResult::from_receipt(Some(receipt(3)?))];
        let outcome = BulkOutcome::new(
            BulkKind::Attribute,
            selection(lines.clone()),
            results,
            Recorded::No,
            PlanReport::default(),
        )?;
        assert_eq!(outcome.receipt(), None);
        assert_eq!(outcome.changed, 1);
        let skipped = BulkOutcome::new(
            BulkKind::Associate,
            selection(lines),
            vec![LineResult {
                posting_id: None,
                receipt_id: None,
                link: Some(LinkStatus::AlreadyLinked),
                attribution: None,
                skipped: true,
                effects: RuleEffects::default(),
            }],
            Recorded::No,
            PlanReport::default(),
        )?;
        assert_eq!(skipped.changed, 0);
        assert_eq!(
            skipped.association.map(|counts| counts.already_linked),
            Some(1)
        );
        Ok(())
    }
}
