//! Audited relationships between two transactions in one book.

use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use super::{
    AuditAction, AuditChange, AuditEntity, AuditLinks, append_with_links, record_with_links,
    savepoint::AuditedTx,
};
use crate::db::{
    Actor,
    companies::{Company, CompanySlug},
    connection::ReadConn,
    ids::{ReceiptId, TransactionId},
    transactions::ReversalVisibility,
};
pub use crate::db::{txn_link_id::TxnLinkId, txn_link_kind::TxnLinkKind};
use crate::error::CliError;
use crate::identity::{Granted, Post};

/// A typed relationship between two distinct transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawLink")]
pub struct LinkSpec {
    source_id: TransactionId,
    target_id: TransactionId,
    kind: TxnLinkKind,
}

#[derive(Deserialize)]
struct RawLink {
    source_id: TransactionId,
    target_id: TransactionId,
    kind: TxnLinkKind,
}

impl TryFrom<RawLink> for LinkSpec {
    type Error = CliError;

    fn try_from(raw: RawLink) -> Result<Self, Self::Error> {
        (raw.source_id, raw.target_id, raw.kind).try_into()
    }
}

impl TryFrom<(TransactionId, TransactionId, TxnLinkKind)> for LinkSpec {
    type Error = CliError;

    fn try_from(
        (source_id, target_id, kind): (TransactionId, TransactionId, TxnLinkKind),
    ) -> Result<Self, Self::Error> {
        if source_id == target_id {
            return Err(CliError::Validation(
                "a transaction cannot link to itself".into(),
            ));
        }
        Ok(Self {
            source_id,
            target_id,
            kind,
        })
    }
}

impl LinkSpec {
    pub(crate) const fn endpoints(self) -> [TransactionId; 2] {
        [self.source_id, self.target_id]
    }
}

impl std::fmt::Display for LinkSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} link from transaction #{} to #{}",
            self.kind, self.source_id, self.target_id
        )
    }
}

// Both endpoints were resolved using the write scope that will record the link.
struct CompanyLink<'a> {
    tx: &'a AuditedTx<'a>,
    scope: Company<'a>,
    spec: LinkSpec,
}

impl<'a> TryFrom<(&'a AuditedTx<'a>, CompanySlug, LinkSpec)> for CompanyLink<'a> {
    type Error = CliError;

    fn try_from(
        (tx, company, spec): (&'a AuditedTx<'a>, CompanySlug, LinkSpec),
    ) -> Result<Self, Self::Error> {
        let scope = Company::bind(tx.read(), company)?;
        for id in spec.endpoints() {
            let found = scope.read().query_row(
                "SELECT EXISTS (SELECT 1 FROM transactions WHERE company_slug = ?1 AND id = ?2)",
                params![scope.slug(), id],
                |row| row.get::<_, bool>(0),
            )?;
            if !found {
                return Err(CliError::NotFound(format!(
                    "transaction {id} not found in company '{}'",
                    scope.slug()
                )));
            }
        }
        Ok(Self { tx, scope, spec })
    }
}

/// An active link and the audit receipt that created it.
#[derive(Debug, Clone, Serialize)]
pub struct TxnLink {
    id: TxnLinkId,
    #[serde(flatten)]
    spec: LinkSpec,
    receipt: ReceiptId,
    /// Plain-words cautions about a link just recorded (omitted when none).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

impl TxnLink {
    pub(crate) const fn spec(&self) -> LinkSpec {
        self.spec
    }

    pub(crate) const fn receipt(&self) -> ReceiptId {
        self.receipt
    }

    /// Cautions about the link just recorded.
    pub(crate) fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// A transaction's net debit (credits negative) on one receivable or payable
/// account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlMovement {
    pub account: String,
    /// A liability (payable) account, where credits are charges.
    pub liability: bool,
    pub net_debit: i64,
}

impl ControlMovement {
    /// Positive for a charge, negative for a settlement.
    const fn charge_amount(&self) -> i64 {
        if self.liability {
            -self.net_debit
        } else {
            self.net_debit
        }
    }
}

/// Which way a payment link's two transactions move the receivable and
/// payable accounts they share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaymentDirection {
    /// On every shared account they move in opposite directions, the source
    /// settles and the target is charged.
    Settles,
    /// On no shared account does the source settle the target, and on
    /// `account` the source is the charge and the target the settlement.
    Reversed { account: String },
    /// The source settles the target on `settles` and is the charge on
    /// `reversed`: two transactions that mirror each other, such as a
    /// payment and its refund, where the accounts alone cannot say which
    /// account the link is about.
    Mixed { settles: String, reversed: String },
    /// Neither can be told (no shared account they move in opposite
    /// directions).
    Unknown,
}

/// Classify a `payment` link from `source` to `target` by their movements on
/// receivable and payable accounts. A correct direction on one shared
/// account and a reversed one on another is [`PaymentDirection::Mixed`],
/// which is recorded with a warning and never refused.
#[must_use]
pub fn payment_direction(
    source: &[ControlMovement],
    target: &[ControlMovement],
) -> PaymentDirection {
    let (mut settles, mut reversed) = (None, None);
    for s in source {
        let Some(t) = target.iter().find(|t| t.account == s.account) else {
            continue;
        };
        match (s.charge_amount().signum(), t.charge_amount().signum()) {
            (-1, 1) if settles.is_none() => settles = Some(s.account.clone()),
            (1, -1) if reversed.is_none() => reversed = Some(s.account.clone()),
            _ => {}
        }
    }
    match (settles, reversed) {
        (Some(_), None) => PaymentDirection::Settles,
        (None, Some(account)) => PaymentDirection::Reversed { account },
        (Some(settles), Some(reversed)) => PaymentDirection::Mixed { settles, reversed },
        (None, None) => PaymentDirection::Unknown,
    }
}

/// The refusal for a reversed payment link.
fn reversed_link_error(spec: LinkSpec, account: &str) -> CliError {
    CliError::Validation(format!(
        "payment link is reversed: transaction #{source} is the charge and #{target} the \
         payment on account {account}; record it as `txn link {target} {source} --kind payment` \
         (source = the payment, target = the charge it paid)",
        source = spec.source_id,
        target = spec.target_id,
    ))
}

/// The caution for a payment link whose direction cannot be told.
fn unknown_direction_warning(spec: LinkSpec) -> String {
    format!(
        "could not tell which transaction is the payment: #{} and #{} do not move a shared \
         receivable or payable account in opposite directions; aging and settlement \
         reconciliation apply a payment link only when its source settles and its target \
         is charged on the same account",
        spec.source_id, spec.target_id
    )
}

/// The caution for a payment link that settles on one account and is
/// reversed on another.
fn mixed_direction_warning(spec: LinkSpec, settles: &str, reversed: &str) -> String {
    format!(
        "payment link direction differs by account: #{source} settles #{target} on account \
         {settles} but is the charge on account {reversed}; aging on {reversed} reports this \
         link as reversed_direction and matches #{target} oldest-first there",
        source = spec.source_id,
        target = spec.target_id,
    )
}

/// Record a link and its undo receipt in a single write.
///
/// A `payment` link must run from the payment (or credit) to the charge it
/// paid: one whose source is clearly the charge and target the settlement on
/// a shared receivable or payable account is refused, and one whose
/// direction cannot be told is recorded with a warning.
///
/// # Errors
/// Returns a named error for an unavailable endpoint, duplicate or cycle, a
/// reversed payment link, or a storage error.
pub fn create(
    grant: Granted<'_, Post>,
    company: CompanySlug,
    spec: LinkSpec,
) -> Result<TxnLink, CliError> {
    grant.mutate("sp_txn_link", |tx, actor| {
        let link = CompanyLink::try_from((tx, company, spec))?;
        let warnings = link.check_direction()?;
        let mut recorded = link.record(actor)?;
        recorded.warnings = warnings;
        Ok(recorded)
    })
}

impl CompanyLink<'_> {
    fn control_movements(&self, id: TransactionId) -> Result<Vec<ControlMovement>, CliError> {
        let mut statement = self.scope.read().prepare_cached(
            "SELECT e.account_code, a.type = 'liability', \
                    SUM(CASE WHEN e.direction = 'debit' THEN e.amount ELSE -e.amount END) \
             FROM entries e \
             JOIN accounts a ON a.company_slug = e.company_slug AND a.code = e.account_code \
             WHERE e.company_slug = ?1 AND e.transaction_id = ?2 \
               AND a.type IN ('asset', 'liability') \
             GROUP BY e.account_code ORDER BY e.account_code",
        )?;
        let rows = statement.query_map(params![self.scope.slug(), id], |row| {
            Ok(ControlMovement {
                account: row.get(0)?,
                liability: row.get(1)?,
                net_debit: row.get(2)?,
            })
        })?;
        rows.collect::<Result<_, _>>().map_err(CliError::from)
    }

    /// Refuse a reversed payment link; warn when its direction is unknown.
    fn check_direction(&self) -> Result<Vec<String>, CliError> {
        if self.spec.kind != TxnLinkKind::Payment {
            return Ok(Vec::new());
        }
        let source = self.control_movements(self.spec.source_id)?;
        let target = self.control_movements(self.spec.target_id)?;
        match payment_direction(&source, &target) {
            PaymentDirection::Settles => Ok(Vec::new()),
            PaymentDirection::Reversed { account } => Err(reversed_link_error(self.spec, &account)),
            PaymentDirection::Mixed { settles, reversed } => Ok(vec![mixed_direction_warning(
                self.spec, &settles, &reversed,
            )]),
            PaymentDirection::Unknown => Ok(vec![unknown_direction_warning(self.spec)]),
        }
    }

    fn record(self, actor: &Actor) -> Result<TxnLink, CliError> {
        let company = self.scope.slug();
        let conn = self.tx.connection();
        let id = TxnLinkId::generate();
        let key = id.to_string();
        let after = super::snapshot(&self.spec);
        let receipt = append_with_links(
            conn,
            actor,
            AuditChange {
                company_slug: Some(company),
                entity: AuditEntity::TransactionLink,
                entity_id: &key,
                action: AuditAction::LinkCreate,
                snapshots: (None, Some(&after)),
            },
            AuditLinks::None,
        )?;
        conn.execute(
            "INSERT INTO transaction_links (id, company_slug, source_id, target_id, link_kind, receipt)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![key, company, self.spec.source_id, self.spec.target_id, self.spec.kind.as_str(), receipt],
        )
        .map_err(|error| match &error {
            rusqlite::Error::SqliteFailure(_, Some(message))
                if matches!(message.as_str(), "transaction link already exists" | "transaction link would create a cycle") =>
            {
                CliError::Validation(message.clone())
            }
            _ => error.into(),
        })?;
        Ok(TxnLink {
            id,
            spec: self.spec,
            receipt,
            warnings: Vec::new(),
        })
    }
}

pub(super) fn undo(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &CompanySlug,
    receipt: ReceiptId,
    id: &TxnLinkId,
) -> Result<(), CliError> {
    // Copy the original snapshot bytes so the reversal is tied to that exact audit record.
    let key = id.to_string();
    let before: String = tx.read().query_row(
        "SELECT after FROM audit_log WHERE id = ?1 AND company_slug = ?2",
        params![receipt, company],
        |row| row.get(0),
    )?;
    record_with_links(
        tx.connection(),
        actor,
        AuditChange {
            company_slug: Some(company),
            entity: AuditEntity::TransactionLink,
            entity_id: &key,
            action: AuditAction::LinkUndo,
            snapshots: (Some(&before), None),
        },
        AuditLinks::Undo(receipt),
    )?;
    Ok(())
}

pub(crate) fn for_transaction(
    scope: &Company<'_>,
    id: TransactionId,
    visibility: ReversalVisibility,
) -> Result<Vec<TxnLink>, CliError> {
    let mut sql = String::from(
        "SELECT id, source_id, target_id, link_kind, receipt FROM active_transaction_links
         WHERE company_slug = ?1 AND (source_id = ?2 OR target_id = ?2)",
    );
    visibility.exclude_reversed(&mut sql, "source_id");
    visibility.exclude_reversed(&mut sql, "target_id");
    sql.push_str(" ORDER BY receipt");
    let mut statement = scope.read().prepare_cached(&sql)?;
    let mut rows = statement.query(params![scope.slug(), id])?;
    let mut links = Vec::new();
    while let Some(row) = rows.next()? {
        links.push(decode(row)?);
    }
    Ok(links)
}

fn decode(row: &Row<'_>) -> Result<TxnLink, CliError> {
    Ok(TxnLink {
        id: row.get(0)?,
        spec: (
            row.get::<_, TransactionId>(1)?,
            row.get::<_, TransactionId>(2)?,
            row.get::<_, TxnLinkKind>(3)?,
        )
            .try_into()?,
        receipt: row.get(4)?,
        warnings: Vec::new(),
    })
}

pub(in crate::db) fn verify(reader: ReadConn<'_>) -> Result<(), CliError> {
    let mismatch: Option<ReceiptId> = reader
        .query_row(
            "SELECT receipt FROM transaction_links
             WHERE NOT EXISTS (SELECT 1 FROM transaction_link_creations creation
                 WHERE creation.receipt = transaction_links.receipt
                   AND creation.id = transaction_links.id
                   AND creation.company_slug = transaction_links.company_slug
                   AND creation.source_id IS transaction_links.source_id
                   AND creation.target_id IS transaction_links.target_id
                   AND creation.link_kind IS transaction_links.link_kind)
             UNION ALL
             SELECT receipt FROM transaction_link_creations creation
             WHERE NOT EXISTS (SELECT 1 FROM transaction_links link WHERE link.receipt = creation.receipt)
             LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(receipt) = mismatch {
        return Err(CliError::Database(format!(
            "transaction link does not match creation receipt #{receipt}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(account: &str, liability: bool, net_debit: i64) -> ControlMovement {
        ControlMovement {
            account: account.into(),
            liability,
            net_debit,
        }
    }

    #[test]
    fn a_payment_to_its_invoice_settles() {
        // Payment: Dr cash, Cr AR. Invoice: Dr AR, Cr revenue.
        let payment = [on("1000", false, 100), on("1100", false, -100)];
        let invoice = [on("1100", false, 100)];
        assert_eq!(
            payment_direction(&payment, &invoice),
            PaymentDirection::Settles
        );
        // A bill payment: Dr AP, Cr cash. The bill: Cr AP.
        let bill_payment = [on("1000", false, -50), on("2000", true, 50)];
        let bill = [on("2000", true, -50)];
        assert_eq!(
            payment_direction(&bill_payment, &bill),
            PaymentDirection::Settles
        );
    }

    #[test]
    fn an_invoice_to_its_payment_is_reversed() {
        let payment = [on("1000", false, 100), on("1100", false, -100)];
        let invoice = [on("1100", false, 100)];
        assert_eq!(
            payment_direction(&invoice, &payment),
            PaymentDirection::Reversed {
                account: "1100".into()
            }
        );
        let bill_payment = [on("1000", false, -50), on("2000", true, 50)];
        let bill = [on("2000", true, -50)];
        assert_eq!(
            payment_direction(&bill, &bill_payment),
            PaymentDirection::Reversed {
                account: "2000".into()
            }
        );
    }

    #[test]
    fn opposite_directions_on_two_shared_accounts_are_mixed() {
        // A refund (Dr AR 1100, Cr cash 1200) linked to the payment it
        // returns (Dr cash 1200, Cr AR 1100): it settles on cash and is the
        // charge on receivables, so neither account can be trusted alone.
        let refund = [on("1100", false, 10), on("1200", false, -10)];
        let payment = [on("1100", false, -10), on("1200", false, 10)];
        assert_eq!(
            payment_direction(&refund, &payment),
            PaymentDirection::Mixed {
                settles: "1200".into(),
                reversed: "1100".into()
            }
        );
    }

    #[test]
    fn the_mixed_warning_names_both_accounts_and_the_aging_outcome() -> Result<(), CliError> {
        let spec = LinkSpec::try_from((
            TransactionId::try_from(7)?,
            TransactionId::try_from(3)?,
            TxnLinkKind::Payment,
        ))?;
        assert_eq!(
            mixed_direction_warning(spec, "1200", "1100"),
            "payment link direction differs by account: #7 settles #3 on account 1200 but is \
             the charge on account 1100; aging on 1100 reports this link as reversed_direction \
             and matches #3 oldest-first there"
        );
        Ok(())
    }

    #[test]
    fn no_opposite_movement_on_a_shared_account_is_unknown() {
        // Nothing shared, both charges, or a shared cash account only.
        let invoice = [on("1100", false, 100)];
        assert_eq!(
            payment_direction(&invoice, &[on("1200", false, 5)]),
            PaymentDirection::Unknown
        );
        assert_eq!(
            payment_direction(&invoice, &[on("1100", false, 5)]),
            PaymentDirection::Unknown
        );
        assert_eq!(payment_direction(&[], &invoice), PaymentDirection::Unknown);
    }
}
