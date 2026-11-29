//! Corrections use the same review commands as posting and rename proposals.

pub(crate) mod bookkeeping;
pub(crate) mod reconciliation;

use reconciliation::ReconciliationChange;

use bookkeeping::Bookkeeping;
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{
    Actor, AuditAction, AuditChange, AuditEntity, Company, ReadConn, ReversalSource,
    ReverseTransactionParams,
    bulk::{BulkKind, BulkOutcome, BulkRequest, FrozenSelection},
    grant::{
        AgentUndo, Approve, CorrectionApprove, CorrectionPropose, Granted, OwnerUndo, PostingGrant,
        ResolveProposal, Reverse,
    },
    recategorize::{self, Recategorization},
    receipts::{self, AgentReceiptUndo, ReceiptId, ReceiptUndoOutcome},
    record, reverse_in_scope, reverse_transaction,
    savepoint::AuditedTx,
    snapshot,
};
use crate::{
    commands::reference::TransactionReference,
    db::{
        Db,
        companies::CompanySlug,
        ids::TransactionId,
        proposals::{self, ProposalId},
        transactions::PostResult,
    },
    error::CliError,
    identity::{VerifiedAgent, WriteMode},
    request::LocalDate,
};

/// Validated inputs to reverse an existing transaction.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reversal {
    id: TransactionId,
    date: Option<NaiveDate>,
    description: Option<String>,
    reference: Option<TransactionReference>,
}

impl
    From<(
        TransactionId,
        Option<NaiveDate>,
        Option<String>,
        Option<TransactionReference>,
    )> for Reversal
{
    fn from(
        (id, date, description, reference): (
            TransactionId,
            Option<NaiveDate>,
            Option<String>,
            Option<TransactionReference>,
        ),
    ) -> Self {
        Self {
            id,
            date,
            description,
            reference,
        }
    }
}

impl Reversal {
    pub(crate) const fn id(&self) -> TransactionId {
        self.id
    }

    fn params<'a>(
        &'a self,
        company: &'a CompanySlug,
        requested_on: NaiveDate,
    ) -> ReverseTransactionParams<'a> {
        ReverseTransactionParams {
            company_slug: company,
            id: self.id,
            date: self.date.unwrap_or(requested_on),
            description: self.description.as_deref(),
            reference: self.reference.as_ref().map(TransactionReference::as_str),
        }
    }
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Correction {
    Reverse(Reversal),
    Recategorize(Recategorization),
    Undo {
        receipt: ReceiptId,
    },
    Bookkeeping {
        change: Bookkeeping,
    },
    Reconciliation {
        change: Box<ReconciliationChange>,
    },
    Bulk {
        request: Box<BulkRequest>,
        /// The exact lines, count and totals the approver approves. A stored
        /// proposal without one decodes as absent, and approval refuses it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection: Option<Box<FrozenSelection>>,
    },
}

/// The frozen lines a bulk proposal approves, or a refusal for a stored
/// proposal that has none.
fn frozen_lines(selection: Option<&FrozenSelection>) -> Result<&FrozenSelection, CliError> {
    selection.ok_or_else(|| {
        CliError::Validation(
            "this bulk proposal has no frozen selection of lines, so it cannot be approved safely. Ask the proposer to withdraw it with txn_reject and propose the correction again".into(),
        )
    })
}

impl Correction {
    fn same_intent(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Recategorize(left), Self::Recategorize(right)) => left.same_intent(right),
            (
                Self::Bulk {
                    request: left,
                    selection: left_lines,
                },
                Self::Bulk {
                    request: right,
                    selection: right_lines,
                },
            ) => {
                left.same_intent(right)
                    && left_lines.as_deref().map(FrozenSelection::lines)
                        == right_lines.as_deref().map(FrozenSelection::lines)
            }
            _ => self == other,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Request {
    correction: Correction,
    requested_on: NaiveDate,
}

impl From<Correction> for Request {
    fn from(correction: Correction) -> Self {
        Self {
            correction,
            requested_on: LocalDate::default().into(),
        }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct PendingCorrection {
    proposal_id: ProposalId,
    status: Pending,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Pending {
    Pending,
}

impl From<ProposalId> for PendingCorrection {
    fn from(proposal_id: ProposalId) -> Self {
        Self {
            proposal_id,
            status: Pending::Pending,
        }
    }
}

impl PendingCorrection {
    pub(crate) const fn id(&self) -> &ProposalId {
        &self.proposal_id
    }
}

pub(crate) enum ReverseSubmission {
    Applied(AppliedReversal),
    Proposed(PendingCorrection),
}

pub(crate) struct AppliedReversal {
    result: PostResult,
    receipt: ReceiptId,
}

impl AppliedReversal {
    fn load(
        reader: ReadConn<'_>,
        company: &CompanySlug,
        result: PostResult,
    ) -> Result<Self, CliError> {
        let (PostResult::Created(id) | PostResult::Skipped(id)) = result;
        let receipt = reader.query_row(
            &format!("SELECT id FROM {audit} WHERE company_slug = ?1 AND related_posting = ?2 AND action = 'reverse'", audit = reader.bookkeeping_audit()),
            params![company, id],
            |row| row.get(0),
        )?;
        Ok(Self { result, receipt })
    }

    pub(crate) const fn result(&self) -> PostResult {
        self.result
    }

    pub(crate) const fn receipt(&self) -> ReceiptId {
        self.receipt
    }

    const fn reversal_id(&self) -> TransactionId {
        match self.result {
            PostResult::Created(id) | PostResult::Skipped(id) => id,
        }
    }
}

pub(crate) enum RecategorizeSubmission {
    Applied(recategorize::Applied),
    Proposed(PendingCorrection),
}

pub(crate) fn recategorize(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    request: Recategorization,
) -> Result<RecategorizeSubmission, CliError> {
    PostingGrant::with_db(db, actor, |grant| match grant {
        PostingGrant::Direct(grant) => grant.mutate("sp_recategorize", |tx, actor| {
            let scope = Company::bind(tx.read(), company.clone())?;
            request
                .apply(tx, actor, &scope)
                .map(RecategorizeSubmission::Applied)
        }),
        PostingGrant::Proposal(grant) => {
            grant.mutate("sp_propose_recategorization", |tx, actor| {
                let scope = Company::bind(tx.read(), company.clone())?;
                if let Some(applied) = request.preview(tx, &scope)? {
                    return Ok(RecategorizeSubmission::Applied(applied));
                }
                reserve(tx, actor, &scope, &Correction::Recategorize(request).into())
                    .map(RecategorizeSubmission::Proposed)
            })
        }
    })
}

pub(crate) enum BulkSubmission {
    Applied(BulkOutcome),
    Proposed(PendingCorrection),
}

/// Submit a bulk correction under the actor's posting policy.
///
/// A dry run validates the whole batch in a discarded savepoint. Under
/// propose-only access the batch is validated the same way and stored as one
/// pending proposal that freezes the exact matched lines, unless nothing
/// matches. A retry whose reference is already recorded reports the recorded
/// batch as skipped in every mode and files no proposal.
pub(crate) fn bulk(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    request: &BulkRequest,
    dry_run: bool,
) -> Result<BulkSubmission, CliError> {
    let direct = |tx: &AuditedTx<'_>, actor: &Actor| {
        let scope = Company::bind(tx.read(), company.clone())?;
        if dry_run {
            request.preview(tx, actor, &scope)
        } else {
            request.apply(tx, actor, &scope)
        }
        .map(BulkSubmission::Applied)
    };
    let propose = |tx: &AuditedTx<'_>, actor: &Actor| {
        let scope = Company::bind(tx.read(), company.clone())?;
        if let Some(recorded) = request.recorded(&scope)? {
            let recorded = if dry_run {
                recorded.into_dry_run()
            } else {
                recorded
            };
            return Ok(BulkSubmission::Applied(recorded));
        }
        let preview = request.preview(tx, actor, &scope)?;
        if dry_run || preview.matched() == 0 {
            return Ok(BulkSubmission::Applied(preview));
        }
        let correction = Correction::Bulk {
            request: Box::new(request.clone()),
            selection: Some(Box::new(FrozenSelection::of(&preview))),
        };
        reserve(tx, actor, &scope, &correction.into()).map(BulkSubmission::Proposed)
    };
    if request.posts() {
        return PostingGrant::with_db(db, actor, |grant| match grant {
            PostingGrant::Direct(grant) => grant.mutate("sp_bulk_correction", direct),
            PostingGrant::Proposal(grant) => grant.mutate("sp_propose_bulk_correction", propose),
        });
    }
    if actor.identity().map(VerifiedAgent::write_mode) == Some(WriteMode::ProposeOnly) {
        return Granted::<CorrectionPropose>::with_db(db, actor, |grant| {
            grant.mutate("sp_propose_bulk_correction", propose)
        });
    }
    Granted::<super::grant::Bookkeeping>::with_db(db, actor, |grant| {
        grant.mutate("sp_bulk_correction", direct)
    })
}

pub(crate) enum UndoSubmission {
    Applied(ReceiptUndoOutcome),
    Proposed(PendingCorrection),
}

pub(crate) fn reverse(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    reversal: Reversal,
) -> Result<ReverseSubmission, CliError> {
    if actor.identity().map(VerifiedAgent::write_mode) == Some(WriteMode::ProposeOnly) {
        return Granted::<CorrectionPropose>::with_db(db, actor, |grant| {
            grant.mutate("sp_propose_reversal", |tx, actor| {
                let scope = Company::bind(tx.read(), company.clone())?;
                reserve(tx, actor, &scope, &Correction::Reverse(reversal).into())
                    .map(ReverseSubmission::Proposed)
            })
        });
    }
    Granted::<Reverse>::with_db(db, actor, |grant| {
        let result = reverse_transaction(
            grant,
            &reversal.params(company, LocalDate::default().into()),
        )?;
        AppliedReversal::load(db.read(), company, result).map(ReverseSubmission::Applied)
    })
}

pub(crate) fn undo(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    receipt: ReceiptId,
) -> Result<UndoSubmission, CliError> {
    if let Some(identity) = actor.identity() {
        if super::grant::permits::<OwnerUndo>(identity)? {
            return Granted::<OwnerUndo>::with_db(db, actor, |grant| {
                receipts::undo_change(grant, company, receipt).map(UndoSubmission::Applied)
            });
        }
        if identity.write_mode() == WriteMode::ProposeOnly {
            if super::statement::is_statement_receipt(db.read(), company, receipt)? {
                return Err(CliError::Forbidden(
                    "statement undo requires direct receipt undo authority".into(),
                ));
            }
            return Granted::<CorrectionPropose>::with_db(db, actor, |grant| {
                grant.mutate("sp_propose_undo", |tx, actor| {
                    let scope = Company::bind_retained(tx.read(), company.clone())?;
                    let target = AgentReceiptUndo::load(&scope, receipt)?;
                    if let Some(outcome) = target.recorded(&scope)? {
                        return Ok(UndoSubmission::Applied(ReceiptUndoOutcome::Single(outcome)));
                    }
                    reserve(tx, actor, &scope, &Correction::Undo { receipt }.into())
                        .map(UndoSubmission::Proposed)
                })
            });
        }
    }
    Granted::<AgentUndo>::with_db(db, actor, |grant| {
        receipts::undo_as_agent(grant, company, receipt)
            .map(ReceiptUndoOutcome::Single)
            .map(UndoSubmission::Applied)
    })
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
enum Applied {
    Bookkeeping {
        receipt_id: Option<ReceiptId>,
        result: serde_json::Value,
    },
    Reconciliation {
        receipt_id: Option<ReceiptId>,
        result: serde_json::Value,
    },
    Recategorized(Box<recategorize::Applied>),
    Bulk {
        receipt_id: Option<ReceiptId>,
        result: serde_json::Value,
    },
    Reversed {
        transaction: TransactionId,
        reversal: TransactionId,
        receipt: ReceiptId,
    },
    Undone {
        undo_of: ReceiptId,
        undo_receipt: ReceiptId,
    },
}

impl Applied {
    fn desktop_path(&self, company: &CompanySlug) -> Option<String> {
        let receipt = match *self {
            Self::Recategorized(ref applied) => return Some(applied.desktop_path(company)),
            Self::Bookkeeping { receipt_id, .. }
            | Self::Reconciliation { receipt_id, .. }
            | Self::Bulk { receipt_id, .. } => receipt_id?,
            Self::Undone { undo_receipt, .. } => undo_receipt,
            Self::Reversed { receipt, .. } => receipt,
        };
        Some(receipts::desktop_receipt_path(company, receipt))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Resolution {
    Approved {
        #[serde(flatten)]
        applied: Applied,
    },
    Rejected {
        reason: Option<String>,
    },
    Withdrawn {
        reason: Option<String>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
enum ReviewState {
    Pending {
        status: Pending,
    },
    Resolved {
        #[serde(flatten)]
        resolution: Resolution,
        desktop_path: Option<String>,
    },
}

/// An auditable correction or bookkeeping request for human review.
#[derive(Serialize)]
pub struct CorrectionProposal {
    id: ProposalId,
    kind: ProposalKind,
    company_slug: CompanySlug,
    proposer_uri: String,
    created_at: String,
    payload: Request,
    #[serde(flatten)]
    state: ReviewState,
}

impl CorrectionProposal {
    /// The company-scoped proposal identifier.
    #[must_use]
    pub const fn id(&self) -> &ProposalId {
        &self.id
    }

    /// The verified identity that submitted this request.
    #[must_use]
    pub fn proposer_uri(&self) -> &str {
        &self.proposer_uri
    }

    /// The ledger timestamp when the request was submitted.
    #[must_use]
    pub fn created_at(&self) -> &str {
        &self.created_at
    }

    /// A short description of the requested change.
    #[must_use]
    pub const fn title(&self) -> &'static str {
        use bookkeeping::{Party, Project, StripeCollection};
        match &self.payload.correction {
            Correction::Reverse(_) => "Reverse a transaction",
            Correction::Recategorize(_) => "Recategorize a transaction",
            Correction::Undo { .. } => "Undo a recorded change",
            Correction::Reconciliation { change } => change.title(),
            Correction::Bulk { request, .. } => match request.kind() {
                BulkKind::Recategorize => "Recategorize matched lines",
                BulkKind::Associate => "Link a customer or vendor to matched transactions",
                BulkKind::Attribute => "Allocate matched entries to a project",
                BulkKind::ApplyRules => "Apply categorization rules to posted lines",
            },
            Correction::Bookkeeping { change } => match change {
                Bookkeeping::StripeCollection(StripeCollection::ReportEvidence { .. }) => {
                    "Record reported Stripe evidence"
                }
                Bookkeeping::StripeCollection(StripeCollection::ReconcilePayout { .. }) => {
                    "Reconcile a Stripe payout"
                }
                Bookkeeping::StripeCollection(StripeCollection::ReconcileRefund { .. }) => {
                    "Reconcile a Stripe refund"
                }
                Bookkeeping::Counterparty(Party::Create { .. }) => "Create a customer or vendor",
                Bookkeeping::Counterparty(Party::Associate { .. }) => {
                    "Link a customer or vendor to a transaction"
                }
                Bookkeeping::Counterparty(Party::Amend { .. }) => "Update a customer or vendor",
                Bookkeeping::Counterparty(Party::Archive { .. }) => "Archive a customer or vendor",
                Bookkeeping::Project(Project::Create { .. }) => "Create a project",
                Bookkeeping::Project(Project::Archive { .. }) => "Archive a project",
                Bookkeeping::Project(Project::Budget { .. }) => "Set a project budget",
                Bookkeeping::Classify(_) => "Classify an account for cash reporting",
                Bookkeeping::Project(Project::Split { .. }) => {
                    "Allocate a posted entry to projects"
                }
            },
        }
    }

    /// Whether the request is awaiting a decision.
    #[must_use]
    pub const fn is_pending(&self) -> bool {
        matches!(&self.state, ReviewState::Pending { .. })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ProposalKind {
    Correction,
}

struct StoredProposal {
    id: ProposalId,
    proposer_uri: String,
    created_at: String,
    request: Request,
    resolution: Option<Resolution>,
}

type ProposalRow = (ProposalId, String, String, String, Option<String>);

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProposalRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

impl TryFrom<ProposalRow> for StoredProposal {
    type Error = CliError;

    fn try_from(
        (id, proposer_uri, created_at, requested, resolved): ProposalRow,
    ) -> Result<Self, CliError> {
        fn decode<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, CliError> {
            serde_json::from_str(raw).map_err(|error| {
                CliError::Database(format!("invalid stored correction proposal: {error}"))
            })
        }
        Ok(Self {
            id,
            proposer_uri,
            created_at,
            request: decode(&requested)?,
            resolution: resolved.as_deref().map(decode).transpose()?,
        })
    }
}

impl StoredProposal {
    fn review(self, company: &CompanySlug) -> CorrectionProposal {
        let state = if let Some(resolution) = self.resolution {
            let desktop_path = match &resolution {
                Resolution::Approved { applied } => applied.desktop_path(company),
                _ => None,
            };
            ReviewState::Resolved {
                resolution,
                desktop_path,
            }
        } else {
            ReviewState::Pending {
                status: Pending::Pending,
            }
        };
        CorrectionProposal {
            id: self.id,
            kind: ProposalKind::Correction,
            company_slug: company.clone(),
            proposer_uri: self.proposer_uri,
            created_at: self.created_at,
            payload: self.request,
            state,
        }
    }
}

fn select_proposals(reader: ReadConn<'_>, filter: &str) -> String {
    let audit = reader.bookkeeping_audit();
    format!(
        "SELECT proposed.entity_id, proposed.agent_uri, proposed.changed_at,
       proposed.after, resolved.after
     FROM {audit} proposed
     LEFT JOIN {audit} resolved ON resolved.company_slug = proposed.company_slug
       AND resolved.entity = proposed.entity AND resolved.entity_id = proposed.entity_id
       AND resolved.action = 'correction_resolve'
     WHERE proposed.company_slug = ?1 AND proposed.action = 'correction_propose'
       {filter}"
    )
}

fn reserve(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    scope: &Company<'_>,
    request: &Request,
) -> Result<PendingCorrection, CliError> {
    let reader = tx.read();
    let mut statement = reader.prepare(&select_proposals(
        reader,
        "AND resolved.id IS NULL AND proposed.agent_uri = ?2 ORDER BY proposed.id",
    ))?;
    for row in statement.query_map(params![scope.slug(), actor.agent_uri()], read_row)? {
        let proposal = StoredProposal::try_from(row?)?;
        if proposal.request.correction.same_intent(&request.correction) {
            return Ok(proposal.id.into());
        }
    }
    let id = ProposalId::new();
    record(
        tx.connection(),
        actor,
        AuditChange {
            company_slug: Some(scope.slug()),
            entity: AuditEntity::CorrectionProposal,
            entity_id: id.as_str(),
            action: AuditAction::CorrectionPropose,
            snapshots: (None, Some(&snapshot(request))),
        },
    )?;
    Ok(id.into())
}

/// List corrections visible to the reviewer in the selected company.
///
/// # Errors
/// Returns credential, policy integrity, or ledger errors.
pub fn list(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    actor: &Actor,
    include_resolved: bool,
) -> Result<Vec<CorrectionProposal>, CliError> {
    let all = proposals::can_review_all(reader, actor)?;
    let mut statement = reader.prepare(&select_proposals(
        reader,
        "AND (?2 OR resolved.id IS NULL) AND (?3 OR proposed.agent_uri = ?4)
         ORDER BY proposed.id",
    ))?;
    statement
        .query_map(
            params![company, include_resolved, all, actor.agent_uri()],
            read_row,
        )?
        .map(|row| Ok(StoredProposal::try_from(row?)?.review(company)))
        .collect()
}

/// Read an individual correction visible to the reviewer.
///
/// # Errors
/// Returns credential, policy integrity, or ledger errors.
pub fn get(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    actor: &Actor,
    id: &ProposalId,
) -> Result<Option<CorrectionProposal>, CliError> {
    let all = proposals::can_review_all(reader, actor)?;
    reader
        .query_row(
            &select_proposals(
                reader,
                "AND proposed.entity_id = ?2 AND (?3 OR proposed.agent_uri = ?4)",
            ),
            params![company, id, all, actor.agent_uri()],
            read_row,
        )
        .optional()?
        .map(|row| Ok(StoredProposal::try_from(row)?.review(company)))
        .transpose()
}

fn find(
    tx: &AuditedTx<'_>,
    company: &CompanySlug,
    id: &ProposalId,
) -> Result<Option<StoredProposal>, CliError> {
    let reader = tx.read();
    reader
        .query_row(
            &select_proposals(reader, "AND proposed.entity_id = ?2"),
            params![company, id],
            read_row,
        )
        .optional()?
        .map(StoredProposal::try_from)
        .transpose()
}

/// Apply a pending correction using a signed approval credential.
///
/// # Errors
/// Returns approval, input validation, integrity, or ledger errors.
pub fn approve(
    grant: &Granted<'_, Approve>,
    company: &CompanySlug,
    id: &ProposalId,
) -> Result<Option<CorrectionProposal>, CliError> {
    grant.mutate_in_scope("sp_approve_correction", |tx, actor| {
        let Some(proposal) = find(tx, company, id)? else {
            return Ok(None);
        };
        let approver = Granted::<CorrectionApprove>::check(tx, actor)?;
        approver.mutate_in_scope("sp_apply_correction", |tx, actor| {
            match proposal.resolution {
                Some(Resolution::Approved { .. }) => return Ok(Some(proposal.review(company))),
                Some(_) => return Err(already_resolved(id)),
                None => {}
            }
            let scope = Company::bind_retained(tx.read(), company.clone())?;
            let applied = match &proposal.request.correction {
                Correction::Reverse(reversal) => {
                    let result = reverse_in_scope(
                        tx,
                        actor,
                        &reversal.params(company, proposal.request.requested_on),
                        ReversalSource::Standalone,
                    )?;
                    let applied = AppliedReversal::load(tx.read(), company, result)?;
                    Applied::Reversed {
                        transaction: reversal.id(),
                        reversal: applied.reversal_id(),
                        receipt: applied.receipt,
                    }
                }
                Correction::Recategorize(request) => {
                    Applied::Recategorized(Box::new(request.apply(tx, actor, &scope)?))
                }
                Correction::Bulk { request, selection } => {
                    // A batch is approved independently, whatever its kind.
                    if actor.agent_uri() == Some(proposal.proposer_uri.as_str()) {
                        return Err(CliError::Forbidden(
                            "a proposer cannot approve their own bulk correction".into(),
                        ));
                    }
                    let selection = frozen_lines(selection.as_deref())?;
                    let active = Company::bind(tx.read(), company.clone())?;
                    let outcome = request.apply_frozen(tx, actor, &active, selection)?;
                    Applied::Bulk {
                        receipt_id: outcome.receipt(),
                        result: serde_json::to_value(&outcome).map_err(|error| {
                            CliError::General(format!("bulk correction result: {error}"))
                        })?,
                    }
                }
                Correction::Bookkeeping { change } => {
                    if actor.agent_uri() == Some(proposal.proposer_uri.as_str()) {
                        return Err(CliError::Forbidden(
                            "a proposer cannot approve their bookkeeping request".into(),
                        ));
                    }
                    let active = Company::bind(tx.read(), company.clone())?;
                    change.clone().apply(tx, actor, &active)?
                }
                Correction::Reconciliation { change } => {
                    if actor.agent_uri() == Some(proposal.proposer_uri.as_str()) {
                        return Err(CliError::Forbidden(
                            "a proposer cannot approve their reconciliation request".into(),
                        ));
                    }
                    change.apply(tx, actor, scope.slug())?
                }
                Correction::Undo { receipt } => {
                    let outcome = AgentReceiptUndo::load(&scope, *receipt)?.apply(
                        tx,
                        actor,
                        &scope,
                        proposal.request.requested_on,
                    )?;
                    Applied::Undone {
                        undo_of: *receipt,
                        undo_receipt: outcome.receipt(),
                    }
                }
            };
            resolve(
                tx,
                actor,
                company,
                proposal,
                Resolution::Approved { applied },
            )
            .map(Some)
        })
    })
}

/// Reject a pending correction, or withdraw it as its proposer.
///
/// # Errors
/// Returns approval, resolution, integrity, or ledger errors.
pub fn reject(
    grant: &Granted<'_, ResolveProposal>,
    company: &CompanySlug,
    id: &ProposalId,
    reason: Option<&str>,
) -> Result<Option<CorrectionProposal>, CliError> {
    grant.mutate_in_scope("sp_reject_correction", |tx, actor| {
        let Some(proposal) = find(tx, company, id)? else {
            return Ok(None);
        };
        if proposal.resolution.is_some() {
            return Err(already_resolved(id));
        }
        let reason = reason.map(str::to_owned);
        if actor.agent_uri() == Some(proposal.proposer_uri.as_str()) {
            resolve(
                tx,
                actor,
                company,
                proposal,
                Resolution::Withdrawn { reason },
            )
            .map(Some)
        } else {
            Granted::<CorrectionApprove>::check(tx, actor)?.mutate_in_scope(
                "sp_reject_proposed_correction",
                |tx, actor| {
                    resolve(
                        tx,
                        actor,
                        company,
                        proposal,
                        Resolution::Rejected { reason },
                    )
                    .map(Some)
                },
            )
        }
    })
}

fn resolve(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &CompanySlug,
    mut proposal: StoredProposal,
    resolution: Resolution,
) -> Result<CorrectionProposal, CliError> {
    record(
        tx.connection(),
        actor,
        AuditChange {
            company_slug: Some(company),
            entity: AuditEntity::CorrectionProposal,
            entity_id: proposal.id.as_str(),
            action: AuditAction::CorrectionResolve,
            snapshots: (
                Some(&snapshot(&proposal.request)),
                Some(&snapshot(&resolution)),
            ),
        },
    )?;
    proposal.resolution = Some(resolution);
    Ok(proposal.review(company))
}

fn already_resolved(id: &ProposalId) -> CliError {
    CliError::Validation(format!("proposal '{id}' is already resolved"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_bulk_proposal_without_a_selection_decodes_and_is_refused() -> Result<(), CliError> {
        let stored = serde_json::json!({
            "kind": "bulk",
            "request": {
                "selector": {"account": "9000", "from": "2026-03-01"},
                "change": {"action": "apply_rules"}
            }
        });
        let decoded: Correction = serde_json::from_value(stored)
            .map_err(|error| CliError::General(format!("decode: {error}")))?;
        let Correction::Bulk { selection, .. } = decoded else {
            return Err(CliError::General("decoded another correction".into()));
        };
        assert!(selection.is_none());
        let Err(refused) = frozen_lines(selection.as_deref()) else {
            return Err(CliError::General("an absent selection was approved".into()));
        };
        assert_eq!(refused.error_code(), "VALIDATION");
        assert!(refused.to_string().contains("withdraw it with txn_reject"));
        Ok(())
    }
}
