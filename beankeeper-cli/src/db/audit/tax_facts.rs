//! Storage and audit history of a setup and its yearly tax facts.

use rusqlite::{OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};

use super::{
    Actor, AuditAction, AuditChange, AuditEntity, AuditLinks, append_with_links,
    savepoint::AuditedTx,
};
use crate::{
    db::{companies::Company, connection::ReadConn, ids::ReceiptId, tax_facts::FactYear},
    error::CliError,
};

/// Where one feature keeps its setups and yearly facts.
///
/// Both tables hold the current JSON document with the receipt of the audit
/// entry that recorded it.
pub(in crate::db) struct FactStore {
    name: &'static str,
    setups: &'static str,
    years: &'static str,
    setup: AuditEntity,
    year: AuditEntity,
    action: AuditAction,
}

pub(in crate::db) const OWNER_BASIS: FactStore = FactStore {
    name: "owner basis",
    setups: "owner_basis_setups",
    years: "owner_basis_years",
    setup: AuditEntity::OwnerBasisSetup,
    year: AuditEntity::OwnerBasisYear,
    action: AuditAction::OwnerBasisRecorded,
};

pub(in crate::db) const PASSIVE_LOSS: FactStore = FactStore {
    name: "passive loss",
    setups: "passive_loss_setups",
    years: "passive_loss_years",
    setup: AuditEntity::PassiveLossSetup,
    year: AuditEntity::PassiveLossYear,
    action: AuditAction::PassiveLossRecorded,
};

/// The document a new one replaces, if any.
pub(super) type Replaced<'a, T> = Option<(ReceiptId, &'a T)>;

impl FactStore {
    fn decode<T: DeserializeOwned>(&self, payload: &str) -> Result<T, CliError> {
        serde_json::from_str(payload)
            .map_err(|_| CliError::Database(format!("invalid stored {} data", self.name)))
    }

    fn encode(&self, value: &impl Serialize) -> Result<String, CliError> {
        serde_json::to_string(value)
            .map_err(|_| CliError::Database(format!("cannot encode {} data", self.name)))
    }

    /// The company's current setup.
    pub(in crate::db) fn setup<T: DeserializeOwned>(
        &self,
        company: &Company<'_>,
    ) -> Result<Option<(ReceiptId, T)>, CliError> {
        company
            .read()
            .query_row(
                &format!(
                    "SELECT receipt,payload FROM {} WHERE company_slug=?1",
                    self.setups
                ),
                [company.slug()],
                |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?
            .map(|(receipt, payload)| Ok((receipt, self.decode(&payload)?)))
            .transpose()
    }

    /// Every year's current facts, oldest first.
    pub(in crate::db) fn years<T: DeserializeOwned>(
        &self,
        company: &Company<'_>,
    ) -> Result<Vec<(ReceiptId, T)>, CliError> {
        let mut query = company.read().prepare(&format!(
            "SELECT receipt,payload FROM {} WHERE company_slug=?1 ORDER BY year",
            self.years
        ))?;
        let rows = query.query_map([company.slug()], |row| {
            Ok((row.get(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (receipt, payload) = row?;
            Ok((receipt, self.decode(&payload)?))
        })
        .collect()
    }

    /// Refuse to replace a document the caller has not read.
    pub(super) fn require_current(
        &self,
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
                    "{} facts already recorded; read them, then supply expected receipt \
                     {receipt} to replace them",
                    self.name
                )
            },
        )))
    }

    /// Store a validated setup.
    pub(super) fn record_setup<T: Serialize>(
        &self,
        (tx, actor): (&AuditedTx<'_>, &Actor),
        company: &Company<'_>,
        (before, after): (Replaced<'_, T>, &T),
    ) -> Result<ReceiptId, CliError> {
        let id = company.slug().as_str();
        let (receipt, payload) =
            self.track((tx, actor), company, (self.setup, id), (before, after))?;
        tx.connection().execute(
            &format!(
                "INSERT INTO {}(company_slug,payload,receipt) VALUES(?1,?2,?3)
                 ON CONFLICT(company_slug) DO UPDATE
                 SET payload=excluded.payload,receipt=excluded.receipt",
                self.setups
            ),
            params![company.slug(), payload, receipt],
        )?;
        Ok(receipt)
    }

    /// Store one year's validated facts.
    pub(super) fn record_year<T: Serialize>(
        &self,
        (tx, actor): (&AuditedTx<'_>, &Actor),
        (company, year): (&Company<'_>, FactYear),
        (before, after): (Replaced<'_, T>, &T),
    ) -> Result<ReceiptId, CliError> {
        let id = year.to_string();
        let (receipt, payload) =
            self.track((tx, actor), company, (self.year, &id), (before, after))?;
        tx.connection().execute(
            &format!(
                "INSERT INTO {}(company_slug,year,payload,receipt) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(company_slug,year) DO UPDATE
                 SET payload=excluded.payload,receipt=excluded.receipt",
                self.years
            ),
            params![company.slug(), u16::from(year), payload, receipt],
        )?;
        Ok(receipt)
    }

    fn track<T: Serialize>(
        &self,
        (tx, actor): (&AuditedTx<'_>, &Actor),
        company: &Company<'_>,
        (entity, id): (AuditEntity, &str),
        (before, after): (Replaced<'_, T>, &T),
    ) -> Result<(ReceiptId, String), CliError> {
        let before = before.map(|(_, value)| self.encode(value)).transpose()?;
        let payload = self.encode(after)?;
        let receipt = append_with_links(
            tx.connection(),
            actor,
            AuditChange {
                company_slug: Some(company.slug()),
                entity,
                action: self.action,
                entity_id: id,
                snapshots: (before.as_deref(), Some(&payload)),
            },
            AuditLinks::None,
        )?;
        Ok((receipt, payload))
    }

    /// Match every stored document to its latest audit snapshot.
    pub(in crate::db) fn verify(&self, reader: ReadConn<'_>) -> Result<(), CliError> {
        let Self {
            setups,
            years,
            setup,
            year,
            action,
            ..
        } = self;
        let broken: bool = reader.query_row(
            &format!(
                "WITH records(entity,company_slug,entity_id,payload,receipt) AS (
                     SELECT '{setup}',company_slug,company_slug,payload,receipt FROM {setups}
                     UNION ALL
                     SELECT '{year}',company_slug,CAST(year AS TEXT),payload,receipt FROM {years}
                     WHERE year IS json_extract(payload,'$.year')
                 )
                 SELECT EXISTS(
                     SELECT 1 FROM records r LEFT JOIN bookkeeping_audit a ON a.id=r.receipt
                     WHERE a.entity IS NOT r.entity OR a.action IS NOT '{action}'
                        OR a.company_slug IS NOT r.company_slug OR a.entity_id IS NOT r.entity_id
                        OR a.after IS NOT r.payload
                     UNION ALL
                     SELECT 1 FROM {years} WHERE year IS NOT json_extract(payload,'$.year')
                     UNION ALL
                     SELECT 1 FROM bookkeeping_audit a
                     WHERE a.entity IN ('{setup}','{year}') AND NOT EXISTS(
                         SELECT 1 FROM records r
                         WHERE r.entity=a.entity AND r.company_slug=a.company_slug
                           AND r.entity_id=a.entity_id AND r.receipt>=a.id)
                 )"
            ),
            [],
            |row| row.get(0),
        )?;
        if broken {
            return Err(CliError::Database(format!(
                "{} records differ from audit evidence",
                self.name
            )));
        }
        Ok(())
    }
}
