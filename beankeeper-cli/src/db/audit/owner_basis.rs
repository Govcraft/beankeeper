//! Audited owner basis setup and yearly tax facts.

use super::{Actor, tax_facts::OWNER_BASIS};
use crate::{
    db::{
        Db,
        companies::{Company, CompanySlug},
        ids::ReceiptId,
        owner_basis::{
            BasisSetup, BasisYearFacts, SetupRecord, YearRecord, records, require_setup,
            validate_facts, validate_setup,
        },
    },
    error::CliError,
    operation::Operation,
};

/// Record or replace the owners, opening figures and account treatments.
pub(crate) fn record_setup(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    setup: BasisSetup,
    expected: Option<ReceiptId>,
) -> Result<SetupRecord, CliError> {
    db.with_audited_tx_for(
        Operation::OwnerBasisSetup.into(),
        "owner_basis_setup",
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
            OWNER_BASIS.require_current(before.map(|(receipt, _)| receipt), expected)?;
            validate_setup(&company, &setup, &current.years)?;
            let receipt = OWNER_BASIS.record_setup((tx, actor), &company, (before, &setup))?;
            Ok(SetupRecord { receipt, setup })
        },
    )
}

/// Record or replace one year's tax facts.
pub(crate) fn record_year(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    facts: BasisYearFacts,
    expected: Option<ReceiptId>,
) -> Result<YearRecord, CliError> {
    db.with_audited_tx_for(Operation::OwnerBasisYear.into(), "owner_basis_year", |tx| {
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
        OWNER_BASIS.require_current(before.map(|(receipt, _)| receipt), expected)?;
        validate_facts(&company, &setup, &facts)?;
        let receipt =
            OWNER_BASIS.record_year((tx, actor), (&company, facts.year), (before, &facts))?;
        Ok(YearRecord { receipt, facts })
    })
}
