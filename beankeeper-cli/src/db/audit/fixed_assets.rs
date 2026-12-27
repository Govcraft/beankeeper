//! Append fixed asset evidence within an authorized posting scope.

use rusqlite::params;

use super::{Actor, Creation, record_insert, savepoint::AuditedTx};
use crate::{
    db::{
        companies::CompanySlug,
        fixed_assets::{
            Asset, Movement,
            tax::{TaxCharge, TaxRecord},
        },
    },
    error::CliError,
};

pub(in crate::db) fn store_asset(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &CompanySlug,
    asset: &Asset,
) -> Result<(), CliError> {
    let details = serde_json::to_string(&asset.terms)
        .map_err(|error| CliError::Database(format!("fixed asset details: {error}")))?;
    let conn = tx.connection();
    conn.execute(
        "INSERT INTO fixed_assets(id,company_slug,acquisition_id,acquired_on,cost_account,accumulated_account,expense_account,details) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![asset.id.to_string(),company,asset.acquisition_id,asset.terms.acquired_on,asset.terms.accounts.cost.as_str(),asset.terms.accounts.accumulated.as_str(),asset.terms.accounts.expense.as_str(),details],
    )?;
    record_insert(
        conn,
        actor,
        company,
        Creation::FixedAsset,
        &asset.id.to_string(),
        &serde_json::json!(asset),
    )
}

pub(in crate::db) fn store_movement(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &CompanySlug,
    movement: &Movement,
) -> Result<(), CliError> {
    let conn = tx.connection();
    conn.execute(
        "INSERT INTO fixed_asset_movements(transaction_id,company_slug,asset_id,kind,date,amount)
         VALUES (?1,?2,?3,?4,?5,?6)",
        params![
            movement.transaction_id,
            company,
            movement.asset_id.to_string(),
            movement.kind.key(),
            movement.date,
            movement.amount
        ],
    )?;
    record_insert(
        conn,
        actor,
        company,
        Creation::FixedAssetMovement,
        &movement.transaction_id.to_string(),
        &serde_json::json!(movement),
    )
}

pub(in crate::db) fn store_tax_record(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &CompanySlug,
    record: &TaxRecord,
) -> Result<(), CliError> {
    let details = serde_json::to_string(&record.facts)
        .map_err(|error| CliError::Database(format!("fixed asset tax facts: {error}")))?;
    let conn = tx.connection();
    conn.execute(
        "INSERT INTO fixed_asset_tax_records(company_slug,asset_id,revision,details)
         VALUES (?1,?2,?3,?4)",
        params![
            company,
            record.asset_id.to_string(),
            record.revision,
            details
        ],
    )?;
    record_insert(
        conn,
        actor,
        company,
        Creation::FixedAssetTaxRecord,
        &record.audit_id(),
        &serde_json::json!(record),
    )
}

pub(in crate::db) fn store_tax_charge(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &CompanySlug,
    charge: &TaxCharge,
) -> Result<(), CliError> {
    let conn = tx.connection();
    conn.execute(
        "INSERT INTO fixed_asset_tax_charges(transaction_id,company_slug,asset_id,tax_year,date,amount,section_179,section_179_account)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![
            charge.transaction_id,
            company,
            charge.asset_id.to_string(),
            charge.tax_year,
            charge.date,
            charge.amount,
            charge.section_179,
            charge.section_179_account.as_ref().map(ToString::to_string)
        ],
    )?;
    record_insert(
        conn,
        actor,
        company,
        Creation::FixedAssetTaxCharge,
        &charge.transaction_id.to_string(),
        &serde_json::json!(charge),
    )
}
