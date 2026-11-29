//! Carry out what a fired categorization rule asks for, inside one audited write.
//!
//! The rule's account is applied by the caller: an import posts the line to it,
//! and a retroactive apply moves the line with the audited recategorize path.
//! This module then links the rule's counterparty to the transaction and
//! attributes the categorized entry to the rule's project.

use beankeeper::types::DebitOrCredit;
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use super::{Actor, counterparties, projects, receipts::ReceiptId, savepoint::AuditedTx};
use crate::{
    db::{
        amounts::PositiveMinorUnits,
        companies::Company,
        counterparties::CounterpartyId,
        ids::{EntryId, TransactionId},
        projects::{BillableState, SplitInput},
        rules::Rule,
        transactions::{self, PostResult, PostTransactionParams, PostingSource},
    },
    error::CliError,
    identity::{Granted, Post},
};

/// The receipts recorded for a fired rule's counterparty and project actions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RuleEffects {
    /// Receipt of the counterparty link, when the rule linked one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counterparty_receipt_id: Option<ReceiptId>,
    /// Receipt of the project attribution, when the rule attributed one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_receipt_id: Option<ReceiptId>,
}

/// The categorized line a project action attributes.
pub(in crate::db::audit) struct CategorizedLine {
    /// The transaction a counterparty is linked to.
    pub(in crate::db::audit) transaction: TransactionId,
    /// The posting that holds the line on the rule's account.
    pub(in crate::db::audit) posting: TransactionId,
    /// The side of the line on the rule's account.
    pub(in crate::db::audit) direction: DebitOrCredit,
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
) -> Result<PostResult, CliError> {
    grant.mutate("sp_authorized_post", |tx, actor| {
        let params = PostTransactionParams { actor, ..*params };
        let result = transactions::post_direct(tx, &params, source)?;
        if let (PostResult::Created(posting), Some(rule)) = (&result, rule) {
            let company = Company::bind(tx.read(), params.company_slug.clone())?;
            let direction = params
                .entries
                .iter()
                .find(|entry| entry.account_code == rule.account_code().as_str())
                .map(|entry| entry.direction)
                .ok_or_else(|| {
                    CliError::Database(
                        "a categorized import has no line on the rule account".into(),
                    )
                })?;
            let line = CategorizedLine {
                transaction: *posting,
                posting: *posting,
                direction,
            };
            apply(tx, actor, &company, &line, rule)?;
        }
        Ok(result)
    })
}

/// Link the rule's counterparty and attribute the categorized line to its project.
///
/// A transaction already linked to a counterparty keeps that link.
///
/// # Errors
/// Returns counterparty, project, period or storage errors.
pub(in crate::db::audit) fn apply(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &Company<'_>,
    line: &CategorizedLine,
    rule: &Rule,
) -> Result<RuleEffects, CliError> {
    let mut effects = RuleEffects::default();
    if let Some(party) = rule.set_counterparty()
        && linked_counterparty(company, line.transaction)?.is_none()
    {
        let result = counterparties::associate(
            tx.connection(),
            actor,
            company,
            party.clone(),
            line.transaction,
        )?;
        if let counterparties::PartyMutationResult::Association { receipt_id, .. } = result {
            effects.counterparty_receipt_id = receipt_id;
        }
    }
    if let Some(project) = rule.set_project() {
        let (entry, amount, date) = categorized_entry(company, line, rule)?;
        let split = SplitInput {
            project: project.clone(),
            amount_minor: amount,
            billable: BillableState::Internal,
        };
        if let projects::ProjectChange::Split { receipt_id, .. } =
            projects::set_splits(tx, actor, company, entry, date, vec![split])?
        {
            effects.project_receipt_id = Some(receipt_id);
        }
    }
    Ok(effects)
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

fn categorized_entry(
    company: &Company<'_>,
    line: &CategorizedLine,
    rule: &Rule,
) -> Result<(EntryId, PositiveMinorUnits, NaiveDate), CliError> {
    company
        .read()
        .query_row(
            "SELECT e.id, e.amount, t.date FROM entries e
             JOIN transactions t ON t.company_slug = e.company_slug AND t.id = e.transaction_id
             WHERE e.company_slug = ?1 AND e.transaction_id = ?2 AND e.account_code = ?3
               AND e.direction = ?4
             ORDER BY e.id LIMIT 1",
            params![
                company.slug(),
                line.posting,
                rule.account_code().as_str(),
                line.direction
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| {
            CliError::Database(format!(
                "posting {} has no line on rule account {}",
                line.posting,
                rule.account_code()
            ))
        })
}
