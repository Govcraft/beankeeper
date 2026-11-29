//! Correct many posted lines with one filter, one atomic write and one receipt.
//!
//! The reusable flow is selector, then matched lines, then one audited batch:
//!
//! 1. A [`LineSelector`] holds the filters `txn_list` accepts.
//! 2. [`BulkRequest::select`] resolves it to the matched lines, at most
//!    [`MAX_BULK_LINES`], or returns [`BatchLimit`].
//! 3. [`BulkRequest::apply`] runs inside an open audited write scope and posts
//!    one correction per line exactly as the single form does. Recategorized
//!    lines share one batch receipt that `audit_undo` reverses as a unit.
//!
//! Callers outside a write scope use `corrections::bulk`, which applies the
//! posting policy (direct, propose-only and dry run) around these steps.

use std::fmt::{self, Write as _};

use beankeeper::types::{AccountCode, Currency, DebitOrCredit, Money};
use chrono::NaiveDate;
use mti::prelude::{MagicTypeIdExt, V7};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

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
    /// Case-insensitive substring of the transaction description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Currency with optional entry amount bounds in that currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<TransactionValueFilter>,
    /// Exact transaction reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<TransactionReference>,
    /// Case-insensitive substring of the transaction metadata.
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

impl BulkChange {
    const fn kind(&self) -> BulkKind {
        match self {
            Self::Recategorize { .. } => BulkKind::Recategorize,
            Self::Associate { .. } => BulkKind::Associate,
            Self::Attribute { .. } => BulkKind::Attribute,
            Self::ApplyRules { .. } => BulkKind::ApplyRules,
        }
    }

    /// Whether this change posts journal entries under one batch receipt.
    const fn posts(&self) -> bool {
        matches!(self, Self::Recategorize { .. } | Self::ApplyRules { .. })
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
}

impl BulkRequest {
    /// Validate a bulk correction.
    ///
    /// Recategorize and attribute need a selector account so the changed line
    /// is unambiguous in each matched transaction. A batch reference and
    /// conflict strategy apply only to recategorization postings.
    ///
    /// # Errors
    /// Returns [`CliError::Validation`] when a required field is missing.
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
        if !change.posts() && (reference.is_some() || conflict.is_some()) {
            return Err(CliError::Validation(
                "reference and on_conflict apply only to bulk recategorization".into(),
            ));
        }
        Ok(Self {
            selector,
            change,
            reference,
            conflict: conflict.unwrap_or_default(),
        })
    }

    /// The kind of correction this request applies.
    #[must_use]
    pub const fn kind(&self) -> BulkKind {
        self.change.kind()
    }

    /// Whether this request posts journal entries and uses the posting policy.
    pub(crate) const fn posts(&self) -> bool {
        self.change.posts()
    }

    /// Whether two requests ask for the same change, ignoring the retry strategy.
    pub(crate) fn same_intent(&self, other: &Self) -> bool {
        self.selector == other.selector
            && self.change == other.change
            && self.reference == other.reference
    }

    /// Resolve the selector to matched lines in date order.
    ///
    /// Reversed pairs, pending holds and recategorization postings never match.
    /// For line changes, lines already moved by an active recategorization are
    /// skipped too, so a selector describes where lines are now.
    ///
    /// # Errors
    /// Returns [`BatchLimit`] when more than [`MAX_BULK_LINES`] match.
    pub fn select(&self, company: &Company<'_>) -> Result<Vec<MatchedLine>, CliError> {
        let entries = self.kind() != BulkKind::Associate;
        let params = self.selector.params();
        let (from, values, _) = transactions::build_list_query(company, &params);
        let audit = company.read().bookkeeping_audit();
        let mut sql = if entries {
            format!(
                "SELECT t.id, t.date, t.description, t.currency, e.amount,
                        e.id, e.account_code, e.direction {from}"
            )
        } else {
            format!(
                "SELECT t.id, t.date, t.description, t.currency,
                        (SELECT SUM(x.amount) FROM entries x WHERE x.company_slug = t.company_slug
                           AND x.transaction_id = t.id AND x.direction = 'debit'),
                        NULL, NULL, NULL {from}"
            )
        };
        let _ = write!(
            sql,
            " AND t.posting_status = 'posted' AND NOT EXISTS (
                SELECT 1 FROM {audit} fix WHERE fix.company_slug = ?1
                  AND fix.action = 'recategorize' AND fix.related_posting = t.id)"
        );
        if entries {
            let _ = write!(
                sql,
                " AND NOT EXISTS (
                    SELECT 1 FROM {audit} moved WHERE moved.company_slug = ?1
                      AND moved.action = 'recategorize' AND moved.entity_id = CAST(t.id AS TEXT)
                      AND json_extract(moved.after, '$.movement.entry_id') = e.id
                      AND NOT EXISTS (SELECT 1 FROM posting_reversals r WHERE r.company_slug = ?1
                        AND r.original_id = CAST(moved.related_posting AS TEXT)))
                 ORDER BY t.date, t.id, e.id"
            );
        } else {
            sql.push_str(" GROUP BY t.id ORDER BY t.date, t.id");
        }
        let refs: Vec<&dyn rusqlite::types::ToSql> = values.iter().map(AsRef::as_ref).collect();
        let reader = company.read();
        let mut statement = reader.prepare(&format!("{sql} LIMIT {}", MAX_BULK_LINES + 1))?;
        let lines = statement
            .query_map(refs.as_slice(), MatchedLine::read)?
            .collect::<Result<Vec<_>, _>>()?;
        if lines.len() > MAX_BULK_LINES {
            let matched = reader.query_row(
                &format!("SELECT COUNT(*) FROM ({sql})"),
                refs.as_slice(),
                |row| row.get(0),
            )?;
            return Err(BatchLimit {
                limit: MAX_BULK_LINES,
                matched,
            }
            .into());
        }
        Ok(lines)
    }

    /// Apply the change to every matched line inside the caller's write scope.
    ///
    /// Each line is changed exactly as the single form would change it. Any
    /// failure returns an error, and the caller's savepoint discards the batch.
    ///
    /// # Errors
    /// Returns selection, validation, period or storage errors.
    pub(in crate::db) fn apply(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
    ) -> Result<BulkOutcome, CliError> {
        if let Some(recorded) = self.existing(company)? {
            return Ok(recorded);
        }
        let mut lines = self.select(company)?;
        let results = match &self.change {
            BulkChange::Recategorize {
                to_account,
                date,
                tax_category,
                description,
            } => {
                let change = |position: usize, line: &MatchedLine| LineMove {
                    to_account: to_account.clone(),
                    date: *date,
                    tax_category: tax_category.clone(),
                    description: description.clone(),
                    reference: self.member_reference(position, line),
                };
                self.recategorize(tx, actor, company, &lines, change)?
            }
            BulkChange::Associate { counterparty } => lines
                .iter()
                .map(|line| {
                    let result = counterparties::associate(
                        tx.connection(),
                        actor,
                        company,
                        counterparty.clone(),
                        line.transaction_id,
                    )?;
                    let counterparties::PartyMutationResult::Association { receipt_id, .. } =
                        result
                    else {
                        return Err(CliError::Database(
                            "counterparty association returned another change".into(),
                        ));
                    };
                    Ok(LineResult::from_receipt(receipt_id))
                })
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
                let (fired, results) = self.apply_rules(tx, actor, company, &lines, &active)?;
                lines = fired;
                results
            }
        };
        Ok(BulkOutcome::new(self.kind(), &lines, results, false))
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
        let change = |position: usize, line: &MatchedLine| LineMove {
            to_account: chosen[position].account_code().clone(),
            date: None,
            tax_category: None,
            description: None,
            reference: self.member_reference(position, line),
        };
        let mut results = self.recategorize(tx, actor, company, &fired, change)?;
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

    fn member_reference(
        &self,
        position: usize,
        line: &MatchedLine,
    ) -> Option<TransactionReference> {
        let reference = self.reference.as_ref()?;
        if position == 0 {
            return Some(reference.clone());
        }
        let entry = line.entry_id().ok()?;
        format!("{reference}:{entry}").parse().ok()
    }

    fn recategorize(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        lines: &[MatchedLine],
        change: impl Fn(usize, &MatchedLine) -> LineMove,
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
            .enumerate()
            .map(|(position, line)| {
                let entry = line.entry_id()?;
                let request = Recategorization::line(
                    line.transaction_id,
                    entry,
                    from_account.clone(),
                    change(position, line),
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
                    skipped: false,
                    effects: RuleEffects::default(),
                })
            })
            .collect()
    }

    /// A recorded batch for an exact retry by reference, if one exists.
    fn existing(&self, company: &Company<'_>) -> Result<Option<BulkOutcome>, CliError> {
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
        let mut lines = Vec::with_capacity(members.len());
        let mut results = Vec::with_capacity(members.len());
        for member in members {
            let applied = member.applied.into_retry();
            lines.push(MatchedLine::moved(company, &applied)?);
            results.push(LineResult {
                posting_id: Some(applied.posting()),
                receipt_id: Some(applied.receipt()),
                skipped: true,
                effects: RuleEffects::default(),
            });
        }
        Ok(Some(BulkOutcome::new(self.kind(), &lines, results, true)))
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
    /// The categorization rule that fired for this line, when rules were applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule: Option<RuleId>,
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
            rule: None,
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

/// What the batch recorded for one matched line.
#[derive(Debug, Clone, Copy, Serialize)]
struct LineResult {
    #[serde(skip_serializing_if = "Option::is_none")]
    posting_id: Option<TransactionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_id: Option<ReceiptId>,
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

#[derive(Debug, Clone, Serialize)]
struct Total {
    currency: Currency,
    #[serde(flatten)]
    amount: MoneyField,
}

/// The matched lines of a bulk correction and what it recorded for each.
#[derive(Debug, Clone, Serialize)]
pub struct BulkOutcome {
    action: BulkKind,
    dry_run: bool,
    matched: usize,
    changed: usize,
    totals: Vec<Total>,
    #[serde(skip_serializing_if = "Option::is_none")]
    receipt_id: Option<ReceiptId>,
    skipped: bool,
    lines: Vec<OutcomeLine>,
    lines_truncated: bool,
    summary: String,
}

impl BulkOutcome {
    fn new(kind: BulkKind, lines: &[MatchedLine], results: Vec<LineResult>, retry: bool) -> Self {
        let mut totals: Vec<(Currency, i128)> = Vec::new();
        for line in lines {
            let amount = i128::from(line.amount.minor_units());
            match totals
                .iter_mut()
                .find(|(currency, _)| *currency == line.currency)
            {
                Some((_, total)) => *total += amount,
                None => totals.push((line.currency, amount)),
            }
        }
        let changed = results.iter().filter(|result| !result.skipped).count();
        // Only recategorized lines share one receipt that undoes the batch.
        let receipt_id = matches!(kind, BulkKind::Recategorize | BulkKind::ApplyRules)
            .then(|| results.first().and_then(|result| result.receipt_id))
            .flatten();
        let lines: Vec<_> = lines
            .iter()
            .zip(results.into_iter().map(Some).chain(std::iter::repeat(None)))
            .map(|(line, result)| OutcomeLine {
                amount: MoneyField::new("amount", line.money()),
                line: line.clone(),
                result,
            })
            .collect();
        let mut outcome = Self {
            action: kind,
            dry_run: false,
            matched: lines.len(),
            changed: if retry { 0 } else { changed },
            totals: totals
                .into_iter()
                .map(|(currency, amount)| Total {
                    currency,
                    amount: MoneyField::from_minor("amount", amount, currency),
                })
                .collect(),
            receipt_id,
            skipped: retry,
            lines,
            lines_truncated: false,
            summary: String::new(),
        };
        outcome.summary = outcome.describe();
        outcome
    }

    fn into_dry_run(mut self) -> Self {
        self.dry_run = true;
        self.receipt_id = None;
        self.lines_truncated = self.lines.len() > SAMPLE_LINES;
        self.lines.truncate(SAMPLE_LINES);
        for line in &mut self.lines {
            line.result = None;
        }
        self.summary = self.describe();
        self
    }

    fn describe(&self) -> String {
        let noun = match self.action {
            BulkKind::Associate => "transaction",
            BulkKind::Recategorize | BulkKind::Attribute | BulkKind::ApplyRules => "line",
        };
        let plural = if self.matched == 1 { "" } else { "s" };
        let totals = self
            .totals
            .iter()
            .map(|total| total.amount.money().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let totals = if totals.is_empty() {
            String::new()
        } else {
            format!(" totaling {totals}")
        };
        let verb = match self.action {
            BulkKind::Recategorize => "recategorize",
            BulkKind::Associate => "link",
            BulkKind::Attribute => "attribute",
            BulkKind::ApplyRules => "categorize",
        };
        if self.dry_run {
            format!(
                "Dry run: would {verb} {} matched {noun}{plural}{totals}. Nothing was changed.",
                self.matched
            )
        } else if self.skipped {
            format!(
                "Already recorded: {} {noun}{plural}{totals} under receipt #{}.",
                self.matched,
                self.receipt_id
                    .map_or_else(String::new, |id| id.to_string())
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
        }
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

    /// One plain sentence describing the result.
    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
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

    fn line(transaction: i64, amount: i64) -> Result<MatchedLine, CliError> {
        Ok(MatchedLine {
            transaction_id: transaction.try_into()?,
            date: "2026-03-01"
                .parse()
                .map_err(|_| CliError::Validation("date".into()))?,
            description: "AWS".into(),
            entry: Some(EntryLine {
                entry_id: (transaction * 10).try_into()?,
                account: code("6000")?,
                direction: DebitOrCredit::Debit,
            }),
            amount: amount.try_into()?,
            currency: Currency::default(),
            rule: None,
        })
    }

    fn receipt(id: i64) -> Result<ReceiptId, CliError> {
        id.try_into()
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
    fn only_recategorization_takes_a_batch_reference() -> Result<(), CliError> {
        let associate = BulkChange::Associate {
            counterparty: "party".create_type_id::<V7>().to_string().parse()?,
        };
        let reference = Some("FIX-1".parse()?);
        let rejected = BulkRequest::new(selector(None)?, associate.clone(), reference, None);
        assert!(matches!(rejected, Err(CliError::Validation(_))));
        let request = BulkRequest::new(selector(None)?, associate, None, None)?;
        assert_eq!(request.kind(), BulkKind::Associate);
        assert!(!request.posts());
        Ok(())
    }

    #[test]
    fn retry_strategy_does_not_change_the_intent() -> Result<(), CliError> {
        let reference = || "FIX-1".parse().map(Some);
        let error = BulkRequest::new(selector(Some("6000"))?, recategorize()?, reference()?, None)?;
        let skip = BulkRequest::new(
            selector(Some("6000"))?,
            recategorize()?,
            reference()?,
            Some(ConflictStrategy::Skip),
        )?;
        assert!(error.same_intent(&skip));
        assert_ne!(error, skip);
        let other = BulkRequest::new(selector(Some("6200"))?, recategorize()?, reference()?, None)?;
        assert!(!error.same_intent(&other));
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
                    skipped: false,
                    effects: RuleEffects::default(),
                })
            })
            .collect::<Result<Vec<_>, CliError>>()?;
        let applied = BulkOutcome::new(BulkKind::Recategorize, &lines, results, false);
        assert_eq!(applied.receipt(), Some(receipt(7)?));
        assert_eq!(applied.changed, 12);
        let preview = applied.into_dry_run();
        assert_eq!(preview.matched(), 12);
        assert_eq!(preview.receipt(), None);
        assert_eq!(preview.lines.len(), SAMPLE_LINES);
        assert!(preview.lines_truncated);
        assert!(preview.lines.iter().all(|line| line.result.is_none()));
        let json =
            serde_json::to_value(&preview).map_err(|error| CliError::General(error.to_string()))?;
        assert_eq!(json["totals"][0]["amount"], 3000);
        assert_eq!(json["totals"][0]["amount_display"], "30.00");
        assert!(
            preview
                .summary()
                .starts_with("Dry run: would recategorize 12 matched lines")
        );
        Ok(())
    }

    #[test]
    fn associate_and_attribute_results_have_no_batch_receipt() -> Result<(), CliError> {
        let lines = vec![line(1, 100)?];
        let results = vec![LineResult::from_receipt(Some(receipt(3)?))];
        let outcome = BulkOutcome::new(BulkKind::Attribute, &lines, results, false);
        assert_eq!(outcome.receipt(), None);
        assert_eq!(outcome.changed, 1);
        let skipped = BulkOutcome::new(
            BulkKind::Associate,
            &lines,
            vec![LineResult::from_receipt(None)],
            false,
        );
        assert_eq!(skipped.changed, 0);
        Ok(())
    }
}
