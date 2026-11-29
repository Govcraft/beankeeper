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
    rule_actions::{self, CategorizedLine, RuleEffects},
    savepoint::AuditedTx,
};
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
        rules::{self, Flow, LineFacts, Rule, RuleId},
        transactions::{self, ConflictStrategy, ListTransactionParams, TransactionValueFilter},
    },
    error::CliError,
    output::amounts::MoneyField,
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
    /// Each line is changed exactly as the single form would change it. Any
    /// failure returns an error, and the caller's savepoint discards the batch.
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
        if let Some(expected) = &self.expected {
            let current = selection.token();
            if current != *expected {
                return Err(SelectionChanged::Token {
                    previewed: expected.count(),
                    current: current.count(),
                }
                .into());
            }
        }
        self.apply_selection(tx, actor, company, selection)
    }

    /// Apply the change to exactly the lines frozen in a proposal.
    ///
    /// New lines that match the selector are never picked up. If any frozen
    /// line is no longer eligible, nothing is written.
    ///
    /// # Errors
    /// Returns [`SelectionChanged::Frozen`] for ineligible lines, or the same
    /// errors as [`Self::apply`].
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
        let lines = frozen.resolve(current.lines)?;
        self.apply_selection(
            tx,
            actor,
            company,
            Selection {
                lines,
                excluded: Vec::new(),
            },
        )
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

    fn apply_selection(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        mut selection: Selection,
    ) -> Result<BulkOutcome, CliError> {
        let lines = &selection.lines;
        let results = match &self.change {
            BulkChange::Recategorize {
                to_account,
                date,
                tax_category,
                description,
            } => {
                let references = lines
                    .iter()
                    .enumerate()
                    .map(|(position, line)| self.member_reference(position, line))
                    .collect::<Result<Vec<_>, CliError>>()?;
                check_member_references(company, &references)?;
                let moves = references
                    .into_iter()
                    .map(|reference| LineMove {
                        to_account: to_account.clone(),
                        date: *date,
                        tax_category: tax_category.clone(),
                        description: description.clone(),
                        reference,
                    })
                    .collect();
                self.recategorize(tx, actor, company, lines, moves)?
            }
            BulkChange::Associate {
                counterparty,
                replace_existing,
            } => lines
                .iter()
                .map(|line| associate(tx, actor, company, line, counterparty, *replace_existing))
                .collect::<Result<_, CliError>>()?,
            BulkChange::Attribute {
                project,
                date,
                billable,
            } => lines
                .iter()
                .map(|line| {
                    let target = ProjectTarget {
                        project,
                        date: *date,
                        billable: *billable,
                    };
                    attribute(tx, actor, company, line, &target)
                })
                .collect::<Result<_, CliError>>()?,
            BulkChange::ApplyRules { rule } => {
                let active = match rule {
                    Some(id) => vec![rules::get_active_rule(company, id)?],
                    None => rules::list_active_rules(company)?,
                };
                let (fired, results) = self.apply_rules(tx, actor, company, lines, &active)?;
                selection.lines = fired;
                results
            }
        };
        BulkOutcome::new(self.kind(), selection, results, Recorded::No)
    }

    /// Categorize each line with the first rule that fires for it.
    ///
    /// Lines no rule fires for, and lines already on the rule's account, are
    /// left out. Every moved line shares one batch receipt.
    fn apply_rules(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        lines: &[MatchedLine],
        active: &[Rule],
    ) -> Result<(Vec<MatchedLine>, Vec<LineResult>), CliError> {
        let mut fired = Vec::new();
        let mut chosen = Vec::new();
        for line in lines {
            if let Some(rule) = firing_rule(company, line, active)? {
                let mut line = line.clone();
                line.rule = Some(rule.id().clone());
                fired.push(line);
                chosen.push(rule);
            }
        }
        let references = fired
            .iter()
            .enumerate()
            .map(|(position, line)| self.member_reference(position, line))
            .collect::<Result<Vec<_>, CliError>>()?;
        check_member_references(company, &references)?;
        let moves = references
            .into_iter()
            .zip(&chosen)
            .map(|(reference, rule)| LineMove {
                to_account: rule.account_code().clone(),
                date: None,
                tax_category: None,
                description: None,
                reference,
            })
            .collect();
        let mut results = self.recategorize(tx, actor, company, &fired, moves)?;
        for ((line, rule), result) in fired.iter().zip(&chosen).zip(&mut results) {
            let (Some(posting), Some(entry)) = (result.posting_id, line.entry.as_ref()) else {
                return Err(CliError::Database(
                    "a categorized line was moved without its posting".into(),
                ));
            };
            let categorized = CategorizedLine {
                transaction: line.transaction_id,
                posting,
                direction: entry.direction,
            };
            result.effects = rule_actions::apply(tx, actor, company, &categorized, rule)?;
        }
        Ok((fired, results))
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

    fn recategorize(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        lines: &[MatchedLine],
        moves: Vec<LineMove>,
    ) -> Result<Vec<LineResult>, CliError> {
        let Some(from_account) = &self.selector.account else {
            return Err(CliError::Validation(
                "a source account is required for bulk recategorization".into(),
            ));
        };
        let key = "bulk".create_type_id::<V7>().to_string();
        let intent = serde_json::to_string(&BatchIntent::from(self))
            .map_err(|error| CliError::General(format!("bulk request: {error}")))?;
        lines
            .iter()
            .zip(moves)
            .enumerate()
            .map(|(position, (line, change))| {
                let entry = line.entry_id()?;
                let request = Recategorization::line(
                    line.transaction_id,
                    entry,
                    from_account.clone(),
                    change,
                );
                let tag = BatchTag {
                    key: key.clone(),
                    position,
                    size: lines.len(),
                    intent: (position == 0).then(|| intent.clone()),
                };
                let applied = request.apply_in_batch(tx, actor, company, tag)?;
                Ok(LineResult {
                    posting_id: Some(applied.posting()),
                    receipt_id: Some(applied.receipt()),
                    link: None,
                    skipped: false,
                    effects: RuleEffects::default(),
                })
            })
            .collect()
    }

    /// The recorded batch for an exact retry by reference, if one exists.
    ///
    /// A recorded batch is returned as skipped in every mode, including a dry
    /// run and a propose-only request, even after it was undone or when the
    /// selector would now match other lines.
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
        let undone = posting_reversed(company, posting)?;
        let members = recategorize::batch_members(company, &lead.tag.key)?;
        let mut lines = Vec::with_capacity(members.len());
        let mut results = Vec::with_capacity(members.len());
        for member in members {
            let applied = member.applied.into_retry();
            lines.push(MatchedLine::moved(company, &applied)?);
            results.push(LineResult {
                posting_id: Some(applied.posting()),
                receipt_id: Some(applied.receipt()),
                link: None,
                skipped: true,
                effects: RuleEffects::default(),
            });
        }
        BulkOutcome::new(
            self.kind(),
            Selection {
                lines,
                excluded: Vec::new(),
            },
            results,
            Recorded::Yes { undone },
        )
        .map(Some)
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

fn posting_reversed(company: &Company<'_>, posting: TransactionId) -> Result<bool, CliError> {
    Ok(company.read().query_row(
        "SELECT EXISTS(SELECT 1 FROM posting_reversals
         WHERE company_slug = ?1 AND original_id = CAST(?2 AS TEXT))",
        params![company.slug(), posting],
        |row| row.get(0),
    )?)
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
    replace: bool,
) -> Result<LineResult, CliError> {
    let status = LinkStatus::of(line.linked.as_ref(), counterparty, replace);
    if !status.writes() {
        return Ok(LineResult {
            posting_id: None,
            receipt_id: None,
            link: Some(status),
            skipped: true,
            effects: RuleEffects::default(),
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
        posting_id: None,
        skipped: receipt_id.is_none(),
        receipt_id,
        link: Some(status),
        effects: RuleEffects::default(),
    })
}

/// The first rule that fires for a posted line and would change its account.
///
/// The line's direction is read from the categorized side, so a credit to
/// suspense is an inflow. A transaction linked to a counterparty uses that link.
///
/// # Errors
/// Rejects a rule whose account is already on another line of the
/// transaction, which would post the transaction against itself.
fn firing_rule<'a>(
    company: &Company<'_>,
    line: &MatchedLine,
    active: &'a [Rule],
) -> Result<Option<&'a Rule>, CliError> {
    let Some(entry) = &line.entry else {
        return Ok(None);
    };
    let linked = rule_actions::linked_counterparty(company, line.transaction_id)?;
    let facts = LineFacts {
        description: &line.description,
        direction: Some(Flow::of_contra(entry.direction)),
        amount: Some(line.money()),
        counterparty: linked.as_ref(),
    };
    let Some(rule) = rules::matching_rule(active, &facts) else {
        return Ok(None);
    };
    if rule.account_code() == &entry.account {
        return Ok(None);
    }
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
        return Err(CliError::Validation(format!(
            "rule {} selects account '{}', which is already on transaction {}; select a different contra account",
            rule.id(),
            rule.account_code(),
            line.transaction_id
        )));
    }
    Ok(Some(rule))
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
) -> Result<LineResult, CliError> {
    let ProjectTarget {
        project,
        date,
        billable,
    } = *target;
    let entry = line.entry_id()?;
    let split = SplitInput {
        project: project.clone(),
        amount_minor: line.amount,
        billable,
    };
    if attributed_in_full(company, entry, &split)? {
        return Ok(LineResult::from_receipt(None));
    }
    let change = projects::set_splits(
        tx,
        actor,
        company,
        entry,
        date.unwrap_or(line.date),
        vec![split],
    )?;
    let projects::ProjectChange::Split { receipt_id, .. } = change else {
        return Err(CliError::Database(
            "project attribution returned another change".into(),
        ));
    };
    Ok(LineResult::from_receipt(Some(receipt_id)))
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
}

impl LineKey {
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
            hash.update(
                format!(
                    "{}:{entry}:{}:{}\n",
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
#[derive(Debug, Clone, Copy, Serialize)]
struct LineResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    posting_id: Option<TransactionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_id: Option<ReceiptId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    link: Option<LinkStatus>,
    skipped: bool,
    /// Receipts of a fired rule's counterparty and project actions.
    #[serde(flatten)]
    effects: RuleEffects,
}

impl LineResult {
    const fn from_receipt(receipt_id: Option<ReceiptId>) -> Self {
        Self {
            posting_id: None,
            receipt_id,
            link: None,
            skipped: receipt_id.is_none(),
            effects: RuleEffects {
                counterparty_receipt_id: None,
                project_receipt_id: None,
            },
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
/// Serializes as `skipped`, plus `batch_undone: true` for an undone batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recorded {
    No,
    Yes { undone: bool },
}

impl Recorded {
    const fn skipped(self) -> bool {
        matches!(self, Self::Yes { .. })
    }

    const fn undone(self) -> bool {
        matches!(self, Self::Yes { undone: true })
    }
}

impl Serialize for Recorded {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("skipped", &self.skipped())?;
        if self.undone() {
            map.serialize_entry("batch_undone", &true)?;
        }
        map.end()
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
    association: Option<AssociationCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_id: Option<ReceiptId>,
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
    ) -> Result<Self, CliError> {
        let Selection { lines, excluded } = selection;
        let keys: Vec<LineKey> = lines.iter().map(LineKey::from).collect();
        let changed = results.iter().filter(|result| !result.skipped).count();
        // Only recategorized lines share one receipt that undoes the batch.
        let receipt_id = kind
            .posts()
            .then(|| results.first().and_then(|result| result.receipt_id))
            .flatten();
        let association = (kind == BulkKind::Associate)
            .then(|| results.iter().filter_map(|result| result.link).collect());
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
            receipt_id,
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
            }
            text
        } else if self.dry_run {
            format!(
                "Dry run: would {verb} {} matched {noun}{plural}{totals}. Nothing was changed. Pass selection_token {} to apply exactly these {noun}s.",
                self.matched, self.selection_token
            )
        } else if let Some(receipt) = self.receipt_id {
            format!(
                "Changed {} {noun}{plural}{totals}. Undo receipt #{receipt} to reverse the whole batch.",
                self.changed
            )
        } else {
            format!(
                "Changed {} of {} matched {noun}{plural}{totals}.",
                self.changed, self.matched
            )
        };
        if let Some(counts) = self.association {
            let _ = write!(
                text,
                " Links: {} new, {} already linked, {} replaced, {} linked to another customer or vendor and kept.",
                counts.newly_linked,
                counts.already_linked,
                counts.replaced,
                counts.skipped_linked_elsewhere
            );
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
        Self {
            matched: outcome.matched,
            totals: outcome.totals.clone(),
            selection_token: outcome.selection_token,
            summary: format!(
                "Approving applies {} to exactly these {} {noun}{plural} ({totals}) and nothing else.",
                outcome.action.verb(),
                outcome.matched
            ),
            lines: outcome.keys.clone(),
        }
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

    /// Order the current lines as frozen, or name the frozen lines that are gone.
    fn resolve(&self, current: Vec<MatchedLine>) -> Result<Vec<MatchedLine>, SelectionChanged> {
        let mut current: Vec<Option<MatchedLine>> = current.into_iter().map(Some).collect();
        let mut lines = Vec::with_capacity(self.lines.len());
        let mut ineligible = Vec::new();
        for key in &self.lines {
            let found = current
                .iter_mut()
                .find(|line| {
                    line.as_ref()
                        .is_some_and(|line| LineKey::from(line) == *key)
                })
                .and_then(Option::take);
            match found {
                Some(line) => lines.push(line),
                None => ineligible.push(key.clone()),
            }
        }
        if ineligible.is_empty() {
            Ok(lines)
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
        )?
        .into_dry_run();
        let frozen = FrozenSelection::of(&outcome);
        assert_eq!(frozen.lines().len(), 2);
        assert!(frozen.summary.contains("exactly these 2 lines"));
        // New matching lines are ignored and the frozen order is kept.
        let current = vec![line(3, 999)?, lines[1].clone(), lines[0].clone()];
        let resolved = frozen.resolve(current)?;
        let ids: Vec<_> = resolved.iter().map(|line| line.transaction_id).collect();
        assert_eq!(ids, vec![lines[0].transaction_id, lines[1].transaction_id]);
        let missing = frozen.resolve(vec![lines[1].clone()]);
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
            skipped: true,
            effects: RuleEffects::default(),
        }];
        let recorded = BulkOutcome::new(
            BulkKind::Recategorize,
            selection(lines),
            results,
            Recorded::Yes { undone: true },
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
                skipped: true,
                effects: RuleEffects::default(),
            }],
            Recorded::No,
        )?;
        assert_eq!(skipped.changed, 0);
        assert_eq!(
            skipped.association.map(|counts| counts.already_linked),
            Some(1)
        );
        Ok(())
    }
}
