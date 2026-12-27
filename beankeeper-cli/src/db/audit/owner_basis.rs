//! Audited owner basis setup and yearly tax facts.

use rusqlite::params;
use serde::Serialize;

use super::{
    Actor, AuditAction, AuditChange, AuditEntity, AuditLinks, append_with_links,
    savepoint::AuditedTx,
};
use crate::{
    db::{
        Db,
        companies::{Company, CompanySlug},
        connection::ReadConn,
        ids::ReceiptId,
        owner_basis::{
            BasisSetup, BasisYearFacts, SetupRecord, YearRecord, records, require_setup,
            validate_facts, validate_setup,
        },
    },
    error::CliError,
    operation::Operation,
};

fn encode(value: &impl Serialize) -> Result<String, CliError> {
    serde_json::to_string(value)
        .map_err(|_| CliError::Database("cannot encode owner basis data".into()))
}

fn track(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &CompanySlug,
    (entity, id): (AuditEntity, &str),
    (before, after): (Option<&str>, &str),
) -> Result<ReceiptId, CliError> {
    append_with_links(
        tx.connection(),
        actor,
        AuditChange {
            company_slug: Some(company),
            entity,
            action: AuditAction::OwnerBasisRecorded,
            entity_id: id,
            snapshots: (before, Some(after)),
        },
        AuditLinks::None,
    )
}

fn require_current(
    current: Option<ReceiptId>,
    expected: Option<ReceiptId>,
) -> Result<(), CliError> {
    if current == expected {
        return Ok(());
    }
    Err(CliError::Validation(current.map_or_else(
        || "nothing is recorded yet; omit the expected receipt".into(),
        |receipt| {
            format!(
                "owner basis facts already recorded; read them, then supply expected receipt \
                 {receipt} to replace them"
            )
        },
    )))
}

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
            require_current(
                current.setup.as_ref().map(|record| record.receipt),
                expected,
            )?;
            validate_setup(&company, &setup, &current.years)?;
            let before = current
                .setup
                .map(|record| encode(&record.setup))
                .transpose()?;
            let payload = encode(&setup)?;
            let receipt = track(
                tx,
                actor,
                company.slug(),
                (AuditEntity::OwnerBasisSetup, company.slug().as_str()),
                (before.as_deref(), &payload),
            )?;
            tx.connection().execute(
                "INSERT INTO owner_basis_setups(company_slug,payload,receipt) VALUES(?1,?2,?3)
             ON CONFLICT(company_slug) DO UPDATE
              SET payload=excluded.payload,receipt=excluded.receipt",
                params![company.slug(), payload, receipt],
            )?;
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
        require_current(previous.as_ref().map(|record| record.receipt), expected)?;
        validate_facts(&company, &setup, &facts)?;
        let before = previous.map(|record| encode(&record.facts)).transpose()?;
        let payload = encode(&facts)?;
        let receipt = track(
            tx,
            actor,
            company.slug(),
            (AuditEntity::OwnerBasisYear, &facts.year.to_string()),
            (before.as_deref(), &payload),
        )?;
        tx.connection().execute(
            "INSERT INTO owner_basis_years(company_slug,year,payload,receipt) VALUES(?1,?2,?3,?4)
             ON CONFLICT(company_slug,year) DO UPDATE
              SET payload=excluded.payload,receipt=excluded.receipt",
            params![company.slug(), u16::from(facts.year), payload, receipt],
        )?;
        Ok(YearRecord { receipt, facts })
    })
}

/// Match every stored record to its latest audit snapshot.
pub(crate) fn verify(reader: ReadConn<'_>) -> Result<(), CliError> {
    let broken: bool = reader.query_row(
        "WITH records(entity,company_slug,entity_id,payload,receipt) AS (
             SELECT 'owner_basis_setup',company_slug,company_slug,payload,receipt
             FROM owner_basis_setups
             UNION ALL
             SELECT 'owner_basis_year',company_slug,CAST(year AS TEXT),payload,receipt
             FROM owner_basis_years
             WHERE year IS json_extract(payload,'$.year')
         )
         SELECT EXISTS(
             SELECT 1 FROM records r LEFT JOIN bookkeeping_audit a ON a.id=r.receipt
             WHERE a.entity IS NOT r.entity OR a.action IS NOT 'owner_basis_recorded'
                OR a.company_slug IS NOT r.company_slug OR a.entity_id IS NOT r.entity_id
                OR a.after IS NOT r.payload
             UNION ALL
             SELECT 1 FROM owner_basis_years WHERE year IS NOT json_extract(payload,'$.year')
             UNION ALL
             SELECT 1 FROM bookkeeping_audit a
             WHERE a.entity IN ('owner_basis_setup','owner_basis_year') AND NOT EXISTS(
                 SELECT 1 FROM records r WHERE r.entity=a.entity AND r.company_slug=a.company_slug
                   AND r.entity_id=a.entity_id AND r.receipt>=a.id)
         )",
        [],
        |row| row.get(0),
    )?;
    if broken {
        return Err(CliError::Database(
            "owner basis records differ from audit evidence".into(),
        ));
    }
    Ok(())
}
