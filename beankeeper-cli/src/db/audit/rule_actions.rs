//! Carry out what a fired categorization rule asks for, inside one audited write.
//!
//! The rule's account is applied by the caller: an import posts the line to it,
//! and a retroactive apply moves the line with the audited recategorize path.
//! This module then links the rule's counterparty to the transaction and
//! attributes the categorized entry to the rule's project.
//!
//! An action that cannot apply never fails the line. It is skipped and
//! reported with a [`SkippedAction`]: a project in another currency, an actor
//! without the bookkeeping capability the direct tools require, a transaction
//! linked to another counterparty, an entry attributed to another project, a
//! posting that is only proposed, or a row of a reviewed statement batch.

use std::fmt;

use beankeeper::types::{Currency, DebitOrCredit};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{
    Actor, counterparties,
    grant::{Bookkeeping, CorrectionPropose, Granted},
    projects,
    receipts::ReceiptId,
    savepoint::AuditedTx,
};
use crate::{
    db::{
        companies::Company,
        counterparties::CounterpartyId,
        ids::{EntryId, TransactionId},
        projects::{BillableState, ProjectId, SplitInput, current_distribution, find_project},
        rules::{Rule, RuleId},
        transactions::{self, PostResult, PostTransactionParams, PostingSource},
    },
    error::CliError,
    identity::{Post, VerifiedAgent, WriteMode},
};

/// One action a rule can take besides choosing the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    /// Link the transaction to the rule's counterparty.
    SetCounterparty,
    /// Attribute the categorized line to the rule's project.
    SetProject,
}

/// Why a rule action was not applied to a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionSkip {
    /// The project's currency differs from the line's currency.
    Currency,
    /// The actor lacks the capability that `counterparty_associate` or
    /// `project_split` requires.
    Permission,
    /// The transaction is already linked to another counterparty.
    LinkedElsewhere,
    /// The entry is already attributed to another project.
    AttributedElsewhere,
    /// The posting is only proposed; apply the rule after it is approved.
    Proposed,
    /// A reviewed statement batch (`ledger_setup_statement_preview` and
    /// `ledger_setup_statement_commit`) posts exactly the previewed journals;
    /// apply the rule after the commit.
    StatementBatch,
}

impl ActionSkip {
    fn message(self, action: RuleAction) -> &'static str {
        match (self, action) {
            (Self::Currency, _) => {
                "the project uses another currency than this line, so the line was categorized without the project"
            }
            (Self::Permission, RuleAction::SetCounterparty) => {
                "this credential cannot link counterparties (counterparty_associate), so the line was categorized without the link"
            }
            (Self::Permission, RuleAction::SetProject) => {
                "this credential cannot attribute projects (project_split), so the line was categorized without the project"
            }
            (Self::LinkedElsewhere, _) => {
                "the transaction is already linked to another counterparty, which the rule keeps"
            }
            (Self::AttributedElsewhere, _) => {
                "the line is already attributed to another project, which the rule keeps"
            }
            (Self::Proposed, _) => {
                "the posting is only proposed; apply the rule with rule_apply after it is approved"
            }
            (Self::StatementBatch, _) => {
                "a reviewed statement batch posts exactly the previewed journals; after the commit, run rule_apply with account set to the rule's account to add the link or project"
            }
        }
    }
}

/// A rule action that was not applied, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedAction {
    /// The action that was skipped.
    pub action: RuleAction,
    /// Why it was skipped.
    pub reason: ActionSkip,
    /// One plain sentence for the owner.
    pub message: String,
}

impl SkippedAction {
    fn new(action: RuleAction, reason: ActionSkip) -> Self {
        Self {
            action,
            reason,
            message: reason.message(action).to_owned(),
        }
    }
}

/// The receipts a fired rule's actions recorded, and the actions it skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleEffects {
    /// Counterparty the rule linked, or would link in a dry run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_counterparty: Option<CounterpartyId>,
    /// Project the rule attributed the line to, or would in a dry run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_project: Option<ProjectId>,
    /// Receipt of the counterparty link, when the rule linked one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counterparty_receipt_id: Option<ReceiptId>,
    /// Receipt of the project attribution, when the rule attributed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_receipt_id: Option<ReceiptId>,
    /// Actions the rule has that were not applied to this line.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_actions: Vec<SkippedAction>,
}

impl RuleEffects {
    /// Every action of the rule, skipped for one reason.
    #[must_use]
    pub fn skipped(rule: &Rule, reason: ActionSkip) -> Self {
        Self {
            skipped_actions: rule_actions(rule)
                .map(|action| SkippedAction::new(action, reason))
                .collect(),
            ..Self::default()
        }
    }

    /// Whether anything was recorded or skipped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.set_counterparty.is_none()
            && self.set_project.is_none()
            && self.skipped_actions.is_empty()
    }

    /// The effects in plain words for table output, such as `counterparty
    /// X; skipped set_project: ...`. Empty when nothing was recorded or
    /// skipped.
    #[must_use]
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(party) = &self.set_counterparty {
            parts.push(format!("counterparty {party}"));
        }
        if let Some(project) = &self.set_project {
            parts.push(format!("project {project}"));
        }
        for skipped in &self.skipped_actions {
            let action = match skipped.action {
                RuleAction::SetCounterparty => "set_counterparty",
                RuleAction::SetProject => "set_project",
            };
            parts.push(format!(
                "skipped {action} ({}): {}",
                skipped.reason, skipped.message
            ));
        }
        parts.join("; ")
    }

    /// The effects as a dry run reports them: what would be linked and
    /// attributed, without the receipts of rolled-back writes.
    #[must_use]
    pub fn into_preview(self) -> Self {
        Self {
            counterparty_receipt_id: None,
            project_receipt_id: None,
            ..self
        }
    }
}

fn rule_actions(rule: &Rule) -> impl Iterator<Item = RuleAction> {
    [
        rule.set_counterparty().map(|_| RuleAction::SetCounterparty),
        rule.set_project().map(|_| RuleAction::SetProject),
    ]
    .into_iter()
    .flatten()
}

/// The rule that categorized one move of a `rule apply` batch and the actions
/// it planned, recorded with the move so a retry reports the same result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedRule {
    /// The rule version that fired.
    pub rule: RuleId,
    /// Counterparty the rule was to link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_counterparty: Option<CounterpartyId>,
    /// Project the rule was to attribute.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_project: Option<ProjectId>,
    /// Actions the rule skipped.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped_actions: Vec<SkippedAction>,
}

impl RecordedRule {
    /// Record a rule and its planned actions.
    #[must_use]
    pub fn of(rule: &Rule, planned: &ActionPlan) -> Self {
        Self {
            rule: rule.id().clone(),
            set_counterparty: planned.link.clone(),
            set_project: planned.project.clone(),
            skipped_actions: planned.skipped.clone(),
        }
    }

    /// The recorded effects with the receipts the actions wrote.
    ///
    /// # Errors
    /// Returns storage errors.
    pub(in crate::db::audit) fn effects(
        &self,
        company: &Company<'_>,
        line: CategorizedLine,
        after: ReceiptId,
    ) -> Result<RuleEffects, CliError> {
        let reader = company.read();
        let receipt = |action: &str, entity_id: String| -> Result<Option<ReceiptId>, CliError> {
            Ok(reader
                .query_row(
                    &format!(
                        "SELECT id FROM {audit} WHERE company_slug = ?1 AND action = ?2
                           AND entity_id = ?3 AND id > ?4 ORDER BY id LIMIT 1",
                        audit = reader.bookkeeping_audit()
                    ),
                    params![company.slug(), action, entity_id, after],
                    |row| row.get(0),
                )
                .optional()?)
        };
        let date: chrono::NaiveDate = reader.query_row(
            "SELECT t.date FROM entries e JOIN transactions t
               ON t.company_slug = e.company_slug AND t.id = e.transaction_id
             WHERE e.company_slug = ?1 AND e.id = ?2",
            params![company.slug(), line.entry],
            |row| row.get(0),
        )?;
        Ok(RuleEffects {
            counterparty_receipt_id: self
                .set_counterparty
                .as_ref()
                .map(|_| receipt("counterparty_associate", line.transaction.to_string()))
                .transpose()?
                .flatten(),
            project_receipt_id: self
                .set_project
                .as_ref()
                .map(|_| receipt("project_allocate", format!("{}/{date}", line.entry)))
                .transpose()?
                .flatten(),
            set_counterparty: self.set_counterparty.clone(),
            set_project: self.set_project.clone(),
            skipped_actions: self.skipped_actions.clone(),
        })
    }
}

/// Whether rule actions may write for this actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionAuthority {
    /// The actor holds the capability the direct tools require, or an
    /// approver is applying a reviewed proposal.
    Allowed,
    /// The actor may post but not link counterparties or attribute projects.
    Denied,
}

impl ActionAuthority {
    /// Check the actor against the capability that `counterparty_associate`
    /// and `project_split` require: bookkeeping for direct writers, and
    /// correction proposals for propose-only writers.
    ///
    /// # Errors
    /// Returns storage errors; a missing capability is [`Self::Denied`].
    pub(in crate::db) fn of(tx: &AuditedTx<'_>, actor: &Actor) -> Result<Self, CliError> {
        let mode = actor
            .identity()
            .map_or_else(WriteMode::default, VerifiedAgent::write_mode);
        let checked = match mode {
            WriteMode::Direct => Granted::<Bookkeeping>::check(tx, actor).map(drop),
            WriteMode::ProposeOnly => Granted::<CorrectionPropose>::check(tx, actor).map(drop),
        };
        match checked {
            Ok(()) => Ok(Self::Allowed),
            Err(CliError::Forbidden(_) | CliError::Unauthorized(_)) => Ok(Self::Denied),
            Err(error) => Err(error),
        }
    }
}

/// Refuse to create or amend a rule with actions for an actor that could not
/// take those actions directly.
///
/// A rule's actions later run under the authority of whoever applies it, so
/// writing `set_counterparty` or `set_project` into a rule needs the same
/// capability `counterparty_associate` and `project_split` need.
///
/// # Errors
/// Returns [`CliError::Forbidden`] without that capability, or storage errors.
pub(in crate::db) fn require_for_rule(tx: &AuditedTx<'_>, actor: &Actor) -> Result<(), CliError> {
    match ActionAuthority::of(tx, actor)? {
        ActionAuthority::Allowed => Ok(()),
        ActionAuthority::Denied => Err(CliError::Forbidden(
            "a rule with set_counterparty or set_project needs the capability counterparty_associate and project_split require: bookkeeping access for a direct credential, or correction proposals for a propose-only credential. Use such a credential, or write the rule without actions".into(),
        )),
    }
}

/// How the categorized entry is attributed to projects now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attribution {
    /// No project split, or none that assigns any amount.
    None,
    /// Attributed in full to this project.
    Only(ProjectId),
    /// Some or all of the entry belongs to other projects.
    Other,
}

/// What the action plan needs to know about one categorized line.
#[derive(Debug, Clone)]
pub struct ActionFacts {
    /// The counterparty the transaction is linked to now.
    pub linked: Option<CounterpartyId>,
    /// The line's currency.
    pub line_currency: Currency,
    /// The currency of the rule's project, when it has one.
    pub project_currency: Option<Currency>,
    /// The entry's current project attribution.
    pub attribution: Attribution,
    /// Whether the actor may apply the actions.
    pub authority: ActionAuthority,
}

/// The actions to write for one line, and those skipped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionPlan {
    /// Counterparty to link.
    pub link: Option<CounterpartyId>,
    /// Project to attribute the full entry to.
    pub project: Option<ProjectId>,
    /// Actions that will not be applied.
    pub skipped: Vec<SkippedAction>,
}

impl ActionPlan {
    /// Whether the plan writes anything.
    #[must_use]
    pub const fn writes(&self) -> bool {
        self.link.is_some() || self.project.is_some()
    }
}

/// Decide which of a rule's actions apply to one line.
///
/// A counterparty already linked to the transaction, or a project already
/// holding the whole entry, needs nothing and is not reported.
#[must_use]
pub fn plan(rule: &Rule, facts: &ActionFacts) -> ActionPlan {
    let mut planned = ActionPlan::default();
    if let Some(party) = rule.set_counterparty() {
        match &facts.linked {
            Some(linked) if linked == party => {}
            Some(_) => planned.skipped.push(SkippedAction::new(
                RuleAction::SetCounterparty,
                ActionSkip::LinkedElsewhere,
            )),
            None if facts.authority == ActionAuthority::Denied => planned.skipped.push(
                SkippedAction::new(RuleAction::SetCounterparty, ActionSkip::Permission),
            ),
            None => planned.link = Some(party.clone()),
        }
    }
    if let Some(project) = rule.set_project() {
        let skip = if facts.project_currency == Some(facts.line_currency) {
            match &facts.attribution {
                Attribution::Only(current) if current == project => None,
                Attribution::Only(_) | Attribution::Other => Some(ActionSkip::AttributedElsewhere),
                Attribution::None if facts.authority == ActionAuthority::Denied => {
                    Some(ActionSkip::Permission)
                }
                Attribution::None => {
                    planned.project = Some(project.clone());
                    None
                }
            }
        } else {
            Some(ActionSkip::Currency)
        };
        if let Some(reason) = skip {
            planned
                .skipped
                .push(SkippedAction::new(RuleAction::SetProject, reason));
        }
    }
    planned
}

/// The categorized entry on the rule's account and its transaction.
#[derive(Debug, Clone, Copy)]
pub struct CategorizedLine {
    /// The transaction a counterparty is linked to.
    pub transaction: TransactionId,
    /// The entry on the rule's account that a project action attributes.
    pub entry: EntryId,
}

impl CategorizedLine {
    /// Find the line a posting holds on the rule's account on one side.
    ///
    /// # Errors
    /// Returns a database error when the posting has no such line.
    pub(in crate::db::audit) fn find(
        company: &Company<'_>,
        transaction: TransactionId,
        posting: TransactionId,
        rule: &Rule,
        direction: DebitOrCredit,
    ) -> Result<Self, CliError> {
        let entry = company
            .read()
            .query_row(
                "SELECT id FROM entries WHERE company_slug = ?1 AND transaction_id = ?2
                   AND account_code = ?3 AND direction = ?4 ORDER BY id LIMIT 1",
                params![
                    company.slug(),
                    posting,
                    rule.account_code().as_str(),
                    direction
                ],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                CliError::Database(format!(
                    "posting {posting} has no line on rule account {}",
                    rule.account_code()
                ))
            })?;
        Ok(Self { transaction, entry })
    }
}

/// Read what the action plan needs to know about a categorized line.
///
/// # Errors
/// Returns storage errors.
pub(in crate::db::audit) fn facts(
    company: &Company<'_>,
    line: CategorizedLine,
    rule: &Rule,
    authority: ActionAuthority,
) -> Result<ActionFacts, CliError> {
    let line_currency: Currency = company.read().query_row(
        "SELECT t.currency FROM entries e JOIN transactions t
           ON t.company_slug = e.company_slug AND t.id = e.transaction_id
         WHERE e.company_slug = ?1 AND e.id = ?2",
        params![company.slug(), line.entry],
        |row| row.get(0),
    )?;
    let project_currency = rule
        .set_project()
        .map(|project| find_project(company, project).map(|found| found.terms.currency))
        .transpose()?;
    Ok(ActionFacts {
        linked: linked_counterparty(company, line.transaction)?,
        line_currency,
        project_currency,
        attribution: attribution(company, line.entry)?,
        authority,
    })
}

/// How an entry is attributed to projects now.
///
/// # Errors
/// Returns storage errors.
pub(in crate::db::audit) fn attribution(
    company: &Company<'_>,
    entry: EntryId,
) -> Result<Attribution, CliError> {
    Ok(match current_distribution(company, entry)? {
        None => Attribution::None,
        Some(current) => match current.splits.as_slice() {
            [] => Attribution::None,
            [only] if current.unallocated_minor == 0 => {
                Attribution::Only(only.assignment.project.clone())
            }
            _ => Attribution::Other,
        },
    })
}

/// Apply the planned actions to a categorized line.
///
/// # Errors
/// Returns counterparty, project, period or storage errors.
pub(in crate::db::audit) fn apply(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &Company<'_>,
    line: CategorizedLine,
    planned: ActionPlan,
) -> Result<RuleEffects, CliError> {
    let mut effects = RuleEffects {
        skipped_actions: planned.skipped,
        ..RuleEffects::default()
    };
    if let Some(party) = planned.link {
        effects.set_counterparty = Some(party.clone());
        let result =
            counterparties::associate(tx.connection(), actor, company, party, line.transaction)?;
        if let counterparties::PartyMutationResult::Association { receipt_id, .. } = result {
            effects.counterparty_receipt_id = receipt_id;
        }
    }
    if let Some(project) = planned.project {
        effects.set_project = Some(project.clone());
        let (amount, date) = company.read().query_row(
            "SELECT e.amount, t.date FROM entries e JOIN transactions t
               ON t.company_slug = e.company_slug AND t.id = e.transaction_id
             WHERE e.company_slug = ?1 AND e.id = ?2",
            params![company.slug(), line.entry],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let split = SplitInput {
            project,
            amount_minor: amount,
            billable: BillableState::Internal,
        };
        if let projects::ProjectChange::Split { receipt_id, .. } =
            projects::set_splits(tx, actor, company, line.entry, date, vec![split])?
        {
            effects.project_receipt_id = Some(receipt_id);
        }
    }
    Ok(effects)
}

/// Plan and apply a fired rule's actions to a categorized line.
///
/// # Errors
/// Returns counterparty, project, period or storage errors.
pub(in crate::db::audit) fn fire(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &Company<'_>,
    line: CategorizedLine,
    rule: &Rule,
    authority: ActionAuthority,
) -> Result<RuleEffects, CliError> {
    let planned = plan(rule, &facts(company, line, rule, authority)?);
    apply(tx, actor, company, line, planned)
}

/// A new posting and what its categorizing rule's actions did.
#[derive(Debug, Clone)]
pub struct CategorizedPost {
    /// The posting result.
    pub result: PostResult,
    /// The rule's action receipts and skipped actions, for a created posting.
    pub effects: RuleEffects,
}

/// Post an imported bank line, then apply the actions of the rule that categorized it.
///
/// A skipped duplicate applies nothing.
///
/// # Errors
/// Returns posting, authorization, counterparty or project errors. Any error
/// discards the posting too.
pub(crate) fn post_categorized(
    grant: Granted<'_, Post>,
    params: &PostTransactionParams<'_>,
    source: PostingSource,
    rule: Option<&Rule>,
) -> Result<CategorizedPost, CliError> {
    grant.mutate("sp_authorized_post", |tx, actor| {
        let params = PostTransactionParams { actor, ..*params };
        let result = transactions::post_direct(tx, &params, source)?;
        let effects = match (&result, rule) {
            (PostResult::Created(posting), Some(rule)) => {
                let company = Company::bind(tx.read(), params.company_slug.clone())?;
                categorize_posting(tx, actor, &company, *posting, &params, rule)?
            }
            _ => RuleEffects::default(),
        };
        Ok(CategorizedPost { result, effects })
    })
}

/// Apply a rule's actions to the line a new posting holds on the rule's account.
///
/// # Errors
/// Returns counterparty, project, period or storage errors.
pub(in crate::db::audit) fn categorize_posting(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &Company<'_>,
    posting: TransactionId,
    params: &PostTransactionParams<'_>,
    rule: &Rule,
) -> Result<RuleEffects, CliError> {
    if rule_actions(rule).next().is_none() {
        return Ok(RuleEffects::default());
    }
    let direction = params
        .entries
        .iter()
        .find(|entry| entry.account_code == rule.account_code().as_str())
        .map(|entry| entry.direction)
        .ok_or_else(|| {
            CliError::Database("a categorized posting has no line on the rule account".into())
        })?;
    let line = CategorizedLine::find(company, posting, posting, rule, direction)?;
    let authority = ActionAuthority::of(tx, actor)?;
    fire(tx, actor, company, line, rule, authority)
}

/// The counterparty already linked to a transaction, if any.
pub(in crate::db) fn linked_counterparty(
    company: &Company<'_>,
    transaction: TransactionId,
) -> Result<Option<CounterpartyId>, CliError> {
    Ok(company
        .read()
        .query_row(
            "SELECT counterparty_id FROM transaction_counterparties
             WHERE company_slug = ?1 AND transaction_id = ?2",
            params![company.slug(), transaction],
            |row| row.get(0),
        )
        .optional()?)
}

impl fmt::Display for ActionSkip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Currency => "currency",
            Self::Permission => "permission",
            Self::LinkedElsewhere => "linked_elsewhere",
            Self::AttributedElsewhere => "attributed_elsewhere",
            Self::Proposed => "proposed",
            Self::StatementBatch => "statement_batch",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::rules::{RuleActions, RuleConditions, RuleTerms};
    use mti::prelude::{MagicTypeIdExt, V7};

    fn party() -> Result<CounterpartyId, CliError> {
        Ok("party".create_type_id::<V7>().to_string().parse()?)
    }

    fn project() -> Result<ProjectId, CliError> {
        Ok("project".create_type_id::<V7>().to_string().parse()?)
    }

    fn rule(party: &CounterpartyId, project: &ProjectId) -> Result<Rule, CliError> {
        Rule::fixture(RuleTerms::new(
            RuleConditions::new(Some("acme".parse()?), None, None, None)?,
            RuleActions::new(
                "5000"
                    .parse()
                    .map_err(|_| CliError::Validation("account".into()))?,
                Some(party.clone()),
                Some(project.clone()),
            ),
            None,
        ))
    }

    fn facts() -> ActionFacts {
        ActionFacts {
            linked: None,
            line_currency: Currency::USD,
            project_currency: Some(Currency::USD),
            attribution: Attribution::None,
            authority: ActionAuthority::Allowed,
        }
    }

    fn reasons(planned: &ActionPlan) -> Vec<(RuleAction, ActionSkip)> {
        planned
            .skipped
            .iter()
            .map(|skip| (skip.action, skip.reason))
            .collect()
    }

    #[test]
    fn a_clean_line_gets_both_actions() -> Result<(), CliError> {
        let (party, project) = (party()?, project()?);
        let planned = plan(&rule(&party, &project)?, &facts());
        assert_eq!(planned.link, Some(party));
        assert_eq!(planned.project, Some(project));
        assert_eq!(planned.skipped, []);
        Ok(())
    }

    #[test]
    fn another_currency_skips_only_the_project() -> Result<(), CliError> {
        let (party, project) = (party()?, project()?);
        let planned = plan(
            &rule(&party, &project)?,
            &ActionFacts {
                line_currency: Currency::MXN,
                ..facts()
            },
        );
        assert_eq!(planned.link, Some(party));
        assert_eq!(planned.project, None);
        assert_eq!(
            reasons(&planned),
            [(RuleAction::SetProject, ActionSkip::Currency)]
        );
        Ok(())
    }

    #[test]
    fn missing_capability_skips_every_write() -> Result<(), CliError> {
        let (party, project) = (party()?, project()?);
        let planned = plan(
            &rule(&party, &project)?,
            &ActionFacts {
                authority: ActionAuthority::Denied,
                ..facts()
            },
        );
        assert!(!planned.writes());
        assert_eq!(
            reasons(&planned),
            [
                (RuleAction::SetCounterparty, ActionSkip::Permission),
                (RuleAction::SetProject, ActionSkip::Permission)
            ]
        );
        Ok(())
    }

    #[test]
    fn existing_links_and_attributions_are_kept_and_reported() -> Result<(), CliError> {
        let (party, project) = (party()?, project()?);
        let rule = rule(&party, &project)?;
        let done = plan(
            &rule,
            &ActionFacts {
                linked: Some(party.clone()),
                attribution: Attribution::Only(project.clone()),
                ..facts()
            },
        );
        assert_eq!(done, ActionPlan::default());
        let elsewhere = plan(
            &rule,
            &ActionFacts {
                linked: Some(self::party()?),
                attribution: Attribution::Other,
                ..facts()
            },
        );
        assert!(!elsewhere.writes());
        assert_eq!(
            reasons(&elsewhere),
            [
                (RuleAction::SetCounterparty, ActionSkip::LinkedElsewhere),
                (RuleAction::SetProject, ActionSkip::AttributedElsewhere)
            ]
        );
        Ok(())
    }
}
