//! Audited passive activities and yearly facts.

use super::{Actor, tax_facts::PASSIVE_LOSS};
use crate::{
    db::{
        Db,
        companies::{Company, CompanySlug},
        ids::ReceiptId,
        passive_loss::{
            PassiveSetup, PassiveSetupRecord, PassiveYearFacts, PassiveYearRecord, records,
            require_setup, validate_facts, validate_setup,
        },
    },
    error::CliError,
    operation::Operation,
};

/// Record or replace the activities, their accounts and opening losses.
pub(crate) fn record_setup(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    setup: PassiveSetup,
    expected: Option<ReceiptId>,
) -> Result<PassiveSetupRecord, CliError> {
    db.with_audited_tx_for(
        Operation::PassiveLossSetup.into(),
        "passive_loss_setup",
        |tx| {
            let company = Company::bind(tx.read(), company.clone())?;
            let current = records(&company)?;
            if let Some(record) = &current.setup
                && record.setup == setup
            {
                return Ok(record.clone());
            }
            let before = current
                .setup
                .as_ref()
                .map(|record| (record.receipt, &record.setup));
            PASSIVE_LOSS.require_current(before.map(|(receipt, _)| receipt), expected)?;
            validate_setup(&company, &setup, &current.years)?;
            let receipt = PASSIVE_LOSS.record_setup((tx, actor), &company, (before, &setup))?;
            Ok(PassiveSetupRecord { receipt, setup })
        },
    )
}

/// Record or replace one year's facts.
pub(crate) fn record_year(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    facts: PassiveYearFacts,
    expected: Option<ReceiptId>,
) -> Result<PassiveYearRecord, CliError> {
    db.with_audited_tx_for(
        Operation::PassiveLossYear.into(),
        "passive_loss_year",
        |tx| {
            let company = Company::bind(tx.read(), company.clone())?;
            let current = records(&company)?;
            let setup = require_setup(current.setup)?.setup;
            let previous = current
                .years
                .into_iter()
                .find(|record| record.facts.year == facts.year);
            if let Some(record) = &previous
                && record.facts == facts
            {
                return Ok(record.clone());
            }
            let before = previous
                .as_ref()
                .map(|record| (record.receipt, &record.facts));
            PASSIVE_LOSS.require_current(before.map(|(receipt, _)| receipt), expected)?;
            validate_facts(&setup, &facts)?;
            let receipt =
                PASSIVE_LOSS.record_year((tx, actor), (&company, facts.year), (before, &facts))?;
            Ok(PassiveYearRecord { receipt, facts })
        },
    )
}
