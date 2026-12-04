//! Balance evidence committed by the hash of an audited period close.

use std::{cmp::Ordering, collections::BTreeMap};

use beankeeper::types::{AccountCode, Amount, Currency, DebitOrCredit, Sha256Hex};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use super::{GENESIS_HASH, savepoint::AuditedTx};
use crate::db::{
    amounts::PositiveMinorUnits, calendar_date, companies::CompanySlug, connection::ReadConn,
    periods::PeriodDate,
};
use crate::error::CliError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BalanceKey {
    account: AccountCode,
    currency: Currency,
}

impl Ord for BalanceKey {
    fn cmp(&self, other: &Self) -> Ordering {
        (&self.account, self.currency.code()).cmp(&(&other.account, other.currency.code()))
    }
}

impl PartialOrd for BalanceKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BalanceRow<K> {
    #[serde(flatten)]
    key: K,
    minor_units: i128,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StoredTrialTotal {
    currency: Currency,
    net_minor_units: i128,
}

/// Taken from rows visible in a single ledger snapshot, with zero net per currency.
#[derive(Serialize)]
struct BalancedCutoff {
    #[serde(serialize_with = "serialize_balances")]
    balances: BTreeMap<BalanceKey, Amount>,
    #[serde(serialize_with = "serialize_zero_totals")]
    trial_totals: Vec<Currency>,
}

fn serialize_balances<S: serde::Serializer>(
    balances: &BTreeMap<BalanceKey, Amount>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(balances.iter().map(|(key, amount)| BalanceRow {
        key,
        minor_units: amount.minor_units(),
    }))
}

fn serialize_zero_totals<S: serde::Serializer>(
    currencies: &[Currency],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(currencies.iter().map(|&currency| StoredTrialTotal {
        currency,
        net_minor_units: 0,
    }))
}

impl TryFrom<BTreeMap<BalanceKey, Amount>> for BalancedCutoff {
    type Error = CliError;

    fn try_from(balances: BTreeMap<BalanceKey, Amount>) -> Result<Self, CliError> {
        let mut totals = BTreeMap::new();
        for (key, amount) in &balances {
            let (_, net) = totals
                .entry(key.currency.code())
                .or_insert((key.currency, Amount::ZERO));
            *net = add(*net, *amount)?;
        }
        let mut trial_totals = Vec::with_capacity(totals.len());
        for (currency, net) in totals.into_values() {
            if !net.is_zero() {
                return Err(CliError::Database(format!(
                    "The {currency} trial balance is {}. A period can only close when debits and credits match in every currency.",
                    display(net, currency)
                )));
            }
            trial_totals.push(currency);
        }
        Ok(Self {
            balances,
            trial_totals,
        })
    }
}

fn add(left: Amount, right: Amount) -> Result<Amount, CliError> {
    left.checked_add(right).ok_or_else(amount_overflow)
}

fn amount_overflow() -> CliError {
    CliError::Database("A period balance exceeds the supported amount range.".into())
}

fn display(amount: Amount, currency: Currency) -> String {
    amount.format_decimal(currency.minor_units())
}

fn balances_at(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    cutoff: PeriodDate,
) -> Result<BTreeMap<BalanceKey, Amount>, CliError> {
    let mut stmt = reader.prepare_cached(
        "SELECT t.date, e.account_code, t.currency, e.direction, e.amount
         FROM posted_transactions t JOIN entries e ON e.transaction_id = t.id
         WHERE t.company_slug = ?1",
    )?;
    let mut rows = stmt.query([company])?;
    let mut balances = BTreeMap::new();
    while let Some(row) = rows.next()? {
        // Decode older stored dates using the same calendar rules as the register.
        if calendar_date::read(row, 0)? > cutoff.date() {
            continue;
        }
        let key = BalanceKey {
            account: row.get(1)?,
            currency: row.get(2)?,
        };
        let direction: DebitOrCredit = row.get(3)?;
        let amount = Amount::from(row.get::<_, PositiveMinorUnits>(4)?);
        let net = balances.entry(key).or_insert(Amount::ZERO);
        *net = match direction {
            DebitOrCredit::Debit => add(*net, amount)?,
            DebitOrCredit::Credit => net.checked_sub(amount).ok_or_else(amount_overflow)?,
        };
    }
    Ok(balances)
}

/// This evidence can only be produced on the audited close path.
#[derive(Serialize)]
pub(super) struct PeriodCertificate {
    cutoff: PeriodDate,
    audit_head: Sha256Hex,
    #[serde(flatten)]
    snapshot: BalancedCutoff,
}

impl PeriodCertificate {
    pub(super) fn capture(
        tx: &AuditedTx<'_>,
        company: &CompanySlug,
        cutoff: PeriodDate,
    ) -> Result<Self, CliError> {
        let reader = tx.read();
        let audit_head = reader.query_row(
            "SELECT COALESCE((SELECT row_hash FROM audit_log ORDER BY id DESC LIMIT 1), ?1)",
            [GENESIS_HASH],
            |row| row.get(0),
        )?;
        let snapshot = balances_at(reader, company, cutoff)?.try_into()?;
        Ok(Self {
            cutoff,
            audit_head,
            snapshot,
        })
    }

    pub(super) fn diff_after_reopen(
        &self,
        reader: ReadConn<'_>,
        company: &CompanySlug,
    ) -> Result<Option<CloseDiff>, CliError> {
        let Some(previous) = latest_close(reader, company)?
            .map(CloseEvent::certificate)
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        let refreshed;
        let current = if previous.cutoff == self.cutoff {
            &self.snapshot.balances
        } else {
            refreshed = balances_at(reader, company, previous.cutoff)?;
            &refreshed
        };
        let changes = changes_between(balance_map(previous.balances)?, current)?;
        Ok(Some(CloseDiff {
            through: previous.cutoff,
            changes,
        }))
    }
}

#[derive(Deserialize)]
struct StoredCertificate {
    #[serde(with = "crate::request::text")]
    cutoff: PeriodDate,
    audit_head: Sha256Hex,
    balances: Vec<BalanceRow<BalanceKey>>,
    trial_totals: Vec<StoredTrialTotal>,
}

struct CloseEvent {
    cutoff: String,
    certificate: Option<String>,
    predecessor: Sha256Hex,
}

impl CloseEvent {
    fn certificate(self) -> Result<Option<StoredCertificate>, CliError> {
        let Some(raw) = self.certificate else {
            return Ok(None);
        };
        let stored: StoredCertificate = serde_json::from_str(&raw).map_err(|error| {
            CliError::Database(format!("The period certificate is unreadable. {error}"))
        })?;
        if stored.cutoff != self.cutoff.parse()? || stored.audit_head != self.predecessor {
            return Err(CliError::Database(
                "The period certificate does not match its close in the audit history.".into(),
            ));
        }
        Ok(Some(stored))
    }
}

fn latest_close(
    reader: ReadConn<'_>,
    company: &CompanySlug,
) -> Result<Option<CloseEvent>, CliError> {
    Ok(reader.query_row(
        &format!(
            "SELECT json_extract(after, '$.closed_through'),
                    json_extract(after, '$.close_certificate'), prev_hash
             FROM {audit}
             WHERE company_slug = ?1 AND entity = 'period' AND entity_id = ?1 AND action = 'period_close'
             ORDER BY id DESC LIMIT 1",
            audit = reader.bookkeeping_audit(),
        ), [company],
        |row| Ok(CloseEvent { cutoff: row.get(0)?, certificate: row.get(1)?, predecessor: row.get(2)? })
    ).optional()?)
}

fn balance_map(
    balances: Vec<BalanceRow<BalanceKey>>,
) -> Result<BTreeMap<BalanceKey, Amount>, CliError> {
    use std::collections::btree_map::Entry;
    let mut map = BTreeMap::new();
    for BalanceRow { key, minor_units } in balances {
        match map.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(Amount::new(minor_units));
            }
            Entry::Occupied(entry) => {
                let key = entry.key();
                return Err(CliError::Database(format!(
                    "The period certificate lists account {} in {} more than once.",
                    key.account, key.currency
                )));
            }
        }
    }
    Ok(map)
}

fn changes_between(
    before: BTreeMap<BalanceKey, Amount>,
    after: &BTreeMap<BalanceKey, Amount>,
) -> Result<Vec<BalanceChange>, CliError> {
    let mut changes = BTreeMap::new();
    for (key, &current) in after {
        if !before.contains_key(key) && !current.is_zero() {
            changes.insert(key.clone(), (Amount::ZERO, current));
        }
    }
    for (key, old) in before {
        let current = after.get(&key).copied().unwrap_or_default();
        if old != current {
            changes.insert(key, (old, current));
        }
    }
    changes
        .into_iter()
        .map(|(key, (before, after))| {
            let change = after.checked_sub(before).ok_or_else(amount_overflow)?;
            Ok(BalanceChange {
                key,
                before,
                after,
                change,
            })
        })
        .collect()
}

pub(crate) struct CloseDiff {
    through: PeriodDate,
    changes: Vec<BalanceChange>,
}

impl CloseDiff {
    pub(crate) const fn through(&self) -> PeriodDate {
        self.through
    }

    pub(crate) fn changes(&self) -> &[BalanceChange] {
        &self.changes
    }
}

pub(crate) struct BalanceChange {
    key: BalanceKey,
    before: Amount,
    after: Amount,
    change: Amount,
}

impl BalanceChange {
    pub(crate) fn account(&self) -> &AccountCode {
        &self.key.account
    }

    pub(crate) const fn currency(&self) -> Currency {
        self.key.currency
    }

    pub(crate) fn figures(&self) -> [i128; 3] {
        [self.before, self.after, self.change].map(Amount::minor_units)
    }

    pub(crate) fn displays(&self) -> [String; 3] {
        [self.before, self.after, self.change].map(|amount| display(amount, self.currency()))
    }
}

#[derive(Debug, Serialize)]
pub(in crate::db) struct LegacyClose {
    company: CompanySlug,
    cutoff: PeriodDate,
}

impl std::fmt::Display for LegacyClose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} was closed through {} before close certificates existed.",
            self.company, self.cutoff
        )
    }
}

pub(in crate::db) fn verify(reader: ReadConn<'_>) -> Result<Vec<LegacyClose>, CliError> {
    let epoch: i64 = reader.query_row(
        "SELECT last_legacy_event FROM period_certificate_epoch WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let missing: Option<CompanySlug> = reader
        .query_row(
            "SELECT company_slug FROM audit_log
         WHERE entity = 'period' AND action = 'period_close'
           AND id > ?1
           AND json_type(after, '$.close_certificate') IS NOT 'object'
         ORDER BY id LIMIT 1",
            [epoch],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(company) = missing {
        return Err(CliError::Database(format!(
            "A close for {company} is missing its period certificate."
        )));
    }
    let mut companies = reader.prepare(
        "SELECT company_slug, closed_through FROM period_locks
         WHERE closed_through IS NOT NULL ORDER BY company_slug",
    )?;
    let mut rows = companies.query([])?;
    let mut legacy = Vec::new();
    while let Some(row) = rows.next()? {
        let company: CompanySlug = row.get(0)?;
        let cutoff: PeriodDate = row.get::<_, String>(1)?.parse()?;
        let event = latest_close(reader, &company)?.ok_or_else(|| {
            CliError::Database(format!(
                "{company} has a posting cutoff but no close in the audit history."
            ))
        })?;
        if let Some(certificate) = event.certificate()? {
            verify_balances(reader, &company, certificate)?;
        } else {
            legacy.push(LegacyClose { company, cutoff });
        }
    }
    Ok(legacy)
}

fn verify_balances(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    certificate: StoredCertificate,
) -> Result<(), CliError> {
    let StoredCertificate {
        cutoff,
        balances,
        trial_totals,
        ..
    } = certificate;
    let actual = balances_at(reader, company, cutoff)?;
    let expected = balance_map(balances)?;
    if let Some(key) = expected
        .keys()
        .chain(actual.keys())
        .find(|key| expected.get(*key) != actual.get(*key))
    {
        let figure = |amount: Option<&Amount>| {
            amount.map_or_else(
                || "no postings".to_owned(),
                |amount| format!("{} {}", key.currency, display(*amount, key.currency)),
            )
        };
        return Err(CliError::Database(format!(
            "The books for {company} through {cutoff} show {} for account {} in {}, but the close recorded {}.",
            figure(actual.get(key)),
            key.account,
            key.currency,
            figure(expected.get(key)),
        )));
    }
    let balanced = BalancedCutoff::try_from(actual)?;
    let expected_totals = balanced
        .trial_totals
        .into_iter()
        .map(|currency| StoredTrialTotal {
            currency,
            net_minor_units: 0,
        })
        .collect::<Vec<_>>();
    if trial_totals != expected_totals {
        return Err(CliError::Database(format!(
            "The close for {company} through {cutoff} has incorrect trial totals. Debits and credits must match in every currency."
        )));
    }
    Ok(())
}
