use std::fmt::Write;

use beankeeper::core::{JournalEntry, Transaction, TransactionError};
use beankeeper::types::{Currency, DebitOrCredit, Entry, Money};
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, params};

use super::amounts::PositiveMinorUnits;
use super::audit::{self, Actor, savepoint::AuditedTx};
use super::companies::{AllCompanies, Company, CompanySlug};
use super::connection::ReadConn;
use super::fx;
use super::holds::{self, EntryStatus, HoldJournal, PostingPurpose, PostingState, ReadySettlement};
use super::metadata;
use super::metadata_filter;
pub use super::recategorized::RecategorizationVisibility;
use super::{
    EntryRow, TransactionRow,
    ids::{PartnerTransactionId, ReceiptId, TransactionId},
};
use crate::error::CliError;
use crate::identity::{Granted, Post};

mod fingerprint;
pub(crate) mod intercompany;

/// Check source identity before applying mutable import categorization rules.
pub(crate) fn reference_exists(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    reference: &str,
) -> Result<bool, CliError> {
    if find_reference(conn, company, reference)?.is_some() {
        return Ok(true);
    }
    crate::db::zero_cash::exists(conn, company, reference)
}

pub(crate) fn find_reference(
    conn: ReadConn<'_>,
    company: &CompanySlug,
    reference: &str,
) -> Result<Option<TransactionId>, CliError> {
    Ok(conn
        .query_row(
            "SELECT id FROM transactions WHERE company_slug = ?1 AND reference = ?2",
            params![company, reference],
            |row| row.get(0),
        )
        .optional()?)
}

/// A single entry to be posted as part of a transaction.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PostEntryParams {
    pub account_code: String,
    #[serde(deserialize_with = "deserialize_post_direction")]
    pub direction: DebitOrCredit,
    pub amount: PositiveMinorUnits,
    pub memo: Option<String>,
    pub tax_category: Option<String>,
}

// Historical proposals created through the Rust API may have mixed-case directions.
fn deserialize_post_direction<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<DebitOrCredit, D::Error> {
    let value = <String as serde::Deserialize>::deserialize(deserializer)?;
    DebitOrCredit::from_code(&value)
        .or_else(|_| DebitOrCredit::from_code(&value.to_ascii_lowercase()))
        .map_err(serde::de::Error::custom)
}

/// Conflict resolution strategy for duplicate references.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ConflictStrategy {
    /// Return an error on duplicate reference (default).
    #[default]
    Error,
    /// Skip an exact journal retry and refuse a reference with different posting details.
    Skip,
}

/// Parameters for posting a new transaction.
pub struct PostTransactionParams<'a> {
    pub company_slug: &'a CompanySlug,
    pub description: &'a str,
    pub metadata: Option<&'a str>,
    pub currency: Currency,
    pub date: NaiveDate,
    pub entries: &'a [PostEntryParams],
    /// If set, correlate with this existing transaction ID (intercompany linking).
    pub correlate: Option<PartnerTransactionId>,
    /// Idempotency reference -- rejects duplicate posts with the same reference per company.
    pub reference: Option<&'a str>,
    /// How to handle duplicate references.
    pub on_conflict: ConflictStrategy,
    /// The principal recorded on creation and any audited side effects.
    pub actor: &'a Actor,
}

/// An orphaned intercompany correlation found by reconcile.
#[derive(Debug, Clone)]
pub struct OrphanedCorrelation {
    /// The transaction that has a correlate reference.
    pub transaction_id: TransactionId,
    /// The company this transaction belongs to.
    pub company_slug: crate::db::companies::CompanySlug,
    /// Transaction description.
    pub description: String,
    /// Transaction date.
    pub date: NaiveDate,
    /// The partner transaction ID referenced in metadata.
    pub partner_id: i64,
}

/// Outcome of a transaction post operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostResult {
    /// A new transaction was successfully created.
    Created(TransactionId),
    /// A duplicate reference was found and the transaction was skipped.
    /// Contains the ID of the existing transaction.
    Skipped(TransactionId),
}

enum PostingOutcome {
    Created(TransactionId, ReceiptId),
    Skipped(TransactionId),
}

impl From<PostingOutcome> for PostResult {
    fn from(outcome: PostingOutcome) -> Self {
        match outcome {
            PostingOutcome::Created(id, _) => Self::Created(id),
            PostingOutcome::Skipped(id) => Self::Skipped(id),
        }
    }
}

/// Posts a new transaction with its entries inside a savepoint.
///
/// Each entry is a tuple of `(account_code, direction, amount)` where
/// direction is `"debit"` or `"credit"` and amount is in minor units.
///
/// Returns the [`PostResult`].
///
/// # Errors
///
/// Returns `CliError::Validation` for invalid dates, currency, accounts or
/// entries. Returns `CliError::Sqlite` for storage errors.
///
/// Posting requires authority for this operation and ledger.
/// ```compile_fail
/// use beankeeper_cli::db::transactions::{PostTransactionParams, post_transaction};
/// use beankeeper_cli::identity::{Granted, Reverse};
/// fn wrong_grant(grant: Granted<'_, Reverse>, params: &PostTransactionParams<'_>) {
///     let _ = post_transaction(grant, params);
/// }
/// ```
pub fn post_transaction(
    grant: Granted<'_, Post>,
    params: &PostTransactionParams<'_>,
) -> Result<PostResult, CliError> {
    post_from_source(grant, params, PostingSource::Storage)
}

#[cfg(test)]
pub(crate) fn post_fixture(
    db: &super::Db,
    params: &PostTransactionParams<'_>,
) -> Result<PostResult, CliError> {
    Granted::<Post>::with_db(db, params.actor, |grant| post_transaction(grant, params))
}

pub(super) fn post_approved_transaction(
    approval: super::proposals::ApprovedPosting<'_>,
) -> Result<PostResult, CliError> {
    post_with_source(
        approval.transaction(),
        &Posting::Approved(approval),
        PostingSource::Proposal,
    )
}

pub(in crate::db) fn post_approved_statement(
    approval: audit::setup::statement_batches::ApprovedStatementPosting<'_>,
) -> Result<PostResult, CliError> {
    post_with_source(
        approval.transaction(),
        &Posting::ApprovedStatement(approval),
        PostingSource::Proposal,
    )
}

/// The origin of the request determines its validation order and diagnostics.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PostingSource {
    Storage,
    Command,
    Import,
    Proposal,
}

#[derive(Clone, Copy)]
enum PostingAccounts {
    Active,
    Reversal,
}

pub(crate) fn post_from_source(
    grant: Granted<'_, Post>,
    params: &PostTransactionParams<'_>,
    source: PostingSource,
) -> Result<PostResult, CliError> {
    post_from_source_with_status(grant, params, source, EntryStatus::default())
}

pub(crate) fn post_from_source_with_status(
    grant: Granted<'_, Post>,
    params: &PostTransactionParams<'_>,
    source: PostingSource,
    status: EntryStatus,
) -> Result<PostResult, CliError> {
    grant.mutate("sp_authorized_post", |tx, actor| {
        let params = PostTransactionParams { actor, ..*params };
        post_direct_with_status(tx, &params, source, status)
    })
}

pub(super) fn post_direct(
    tx: &AuditedTx<'_>,
    params: &PostTransactionParams<'_>,
    source: PostingSource,
) -> Result<PostResult, CliError> {
    post_direct_with_status(tx, params, source, EntryStatus::default())
}

fn post_direct_with_status(
    tx: &AuditedTx<'_>,
    params: &PostTransactionParams<'_>,
    source: PostingSource,
    status: EntryStatus,
) -> Result<PostResult, CliError> {
    if source == PostingSource::Storage && params.entries.is_empty() {
        return Err(CliError::Validation(
            "transaction must have at least one entry".to_string(),
        ));
    }
    post_with_source(tx, &Posting::Direct(params, status), source)
}

// Onboarding has already resolved active accounts and sealed a balanced journal.
pub(super) fn post_onboarding(
    scope: &audit::setup::direct::OnboardingWrite<'_, audit::grant::OnboardingPost>,
    company: &CompanySlug,
    journal: &Transaction,
    reference: &str,
) -> Result<TransactionId, CliError> {
    let entries = journal
        .entries()
        .iter()
        .map(|entry| {
            Ok(PostEntryParams {
                account_code: entry.account().code().as_str().to_owned(),
                direction: entry.direction(),
                amount: entry.amount().amount().try_into()?,
                memo: None,
                tax_category: None,
            })
        })
        .collect::<Result<Vec<_>, CliError>>()?;
    let params = PostTransactionParams {
        company_slug: company,
        description: journal.description(),
        metadata: journal.metadata(),
        currency: journal.currency(),
        date: journal.date(),
        entries: &entries,
        correlate: None,
        reference: Some(reference),
        on_conflict: ConflictStrategy::Error,
        actor: scope.actor(),
    };
    let result = post_with_source(
        scope.tx(),
        &Posting::Prepared(&params, journal),
        PostingSource::Command,
    )?;
    match result {
        PostResult::Created(id) => Ok(id),
        PostResult::Skipped(_) => Err(CliError::Database(
            "onboarding posting unexpectedly skipped".into(),
        )),
    }
}

pub(super) fn post_recategorization(
    posting: &audit::recategorize::RecategorizationPosting<'_>,
) -> Result<PostResult, CliError> {
    let (tx, params, journal) = posting.parts();
    post_with_source(
        tx,
        &Posting::Recategorization(params, journal),
        PostingSource::Storage,
    )
}

pub(super) fn post_reversal(reversal: audit::ReversalPosting<'_>) -> Result<PostResult, CliError> {
    post_with_source(
        reversal.transaction(),
        &Posting::Reversal(reversal),
        PostingSource::Storage,
    )
}

pub(super) fn post_settlement(ready: ReadySettlement<'_>) -> Result<PostResult, CliError> {
    post_with_source(
        ready.transaction(),
        &Posting::Settlement(ready),
        PostingSource::Storage,
    )
}

pub(super) fn post_fx(
    tx: &AuditedTx<'_>,
    posting: &fx::Prepared<'_>,
) -> Result<(TransactionId, ReceiptId), CliError> {
    match post_with_receipt(tx, &Posting::Fx(posting), PostingSource::Storage)? {
        PostingOutcome::Created(id, receipt) => Ok((id, receipt)),
        PostingOutcome::Skipped(_) => Err(fx::stored_error("unexpected duplicate FX posting")),
    }
}

enum Posting<'a> {
    Fx(&'a fx::Prepared<'a>),
    Direct(&'a PostTransactionParams<'a>, EntryStatus),
    Settlement(ReadySettlement<'a>),
    Prepared(&'a PostTransactionParams<'a>, &'a Transaction),
    Approved(super::proposals::ApprovedPosting<'a>),
    ApprovedStatement(audit::setup::statement_batches::ApprovedStatementPosting<'a>),
    Reversal(audit::ReversalPosting<'a>),
    Recategorization(&'a PostTransactionParams<'a>, &'a Transaction),
}

fn post_with_source(
    tx: &AuditedTx<'_>,
    posting: &Posting<'_>,
    source: PostingSource,
) -> Result<PostResult, CliError> {
    post_with_receipt(tx, posting, source).map(Into::into)
}

fn post_with_receipt(
    tx: &AuditedTx<'_>,
    posting: &Posting<'_>,
    source: PostingSource,
) -> Result<PostingOutcome, CliError> {
    let reader = tx.read();
    let approved;
    let p = match posting {
        Posting::Direct(params, _)
        | Posting::Prepared(params, _)
        | Posting::Recategorization(params, _) => *params,
        Posting::Settlement(ready) => ready.params(),
        Posting::Fx(prepared) => prepared.params(),
        Posting::Reversal(reversal) => reversal.params(),
        Posting::Approved(approval) => {
            approved = approval.params();
            &approved
        }
        Posting::ApprovedStatement(approval) => {
            approved = approval.params();
            &approved
        }
    };
    // Command and import diagnostics precede idempotency. Raw API retries
    // look up the existing reference before validating entries.
    let prepared = match posting {
        Posting::Prepared(_, journal) | Posting::Recategorization(_, journal) => {
            Some((*journal).clone())
        }
        _ if source != PostingSource::Storage => Some(build_journal(reader, p, source)?),
        _ => None,
    };
    if let Some(id) = duplicate_reference(reader, p, posting.status())? {
        return Ok(PostingOutcome::Skipped(id));
    }

    if !matches!(posting, Posting::Approved(_))
        && let Some(reference) = p.reference
    {
        // Reviewed proposals and statements were validated when they were
        // staged; references stored before the prefix was reserved stay valid.
        if !matches!(posting, Posting::ApprovedStatement(_)) {
            crate::commands::reference::check_new(reference)?;
        }
        super::proposals::check_reference(reader, p.company_slug, reference)?;
    }
    let reversal_fx = match posting {
        Posting::Reversal(reversal) => {
            fx::evidence(reader, p.company_slug, reversal.original_id())?
        }
        _ => None,
    };
    let evidence = match posting {
        Posting::Fx(prepared) => Some(prepared.evidence()),
        _ => reversal_fx.as_ref(),
    };
    let owner_undo = matches!(posting, Posting::Reversal(reversal) if reversal.is_owner_undo());
    if !matches!(
        posting,
        Posting::Approved(_) | Posting::ApprovedStatement(_)
    ) && !owner_undo
        && !evidence.is_some_and(fx::Evidence::is_revaluation)
        && posting.status() == EntryStatus::Posted
    {
        super::spend_limits::check(reader, p)?;
    }

    let journal = if let Some(journal) = prepared {
        if journal.currency() != p.currency {
            return Err(CliError::Validation(
                "posting currency does not match the journal".into(),
            ));
        }
        journal
    } else {
        let accounts = match posting {
            // Only the sealed mirror of an existing posting can use archived accounts.
            Posting::Reversal(_) => PostingAccounts::Reversal,
            _ => PostingAccounts::Active,
        };
        build_journal_with_accounts(reader, p, source, accounts)?
    };
    let company = Company::bind(reader, p.company_slug.clone())?;
    fx::check_posting(
        &company,
        &journal,
        evidence,
        matches!(posting, Posting::Reversal(_)),
    )?;
    let period =
        super::periods::check_posting(tx, p.company_slug, journal.date()).map_err(|error| {
            if matches!(
                posting,
                Posting::Reversal(_) | Posting::Recategorization(..)
            ) {
                error
            } else {
                super::periods::ClosedPostingPeriod::public_error(error)
            }
        })?;
    let state = posting_state(tx, posting, p, &journal)?;
    let validated = ValidatedPosting {
        state,
        journal,
        period,
        request: p,
        fx: evidence,
    };
    let metadata = posting_metadata(posting, p)?;
    let (id, receipt) = audit::persist_posting(validated, metadata.as_deref())?;
    Ok(PostingOutcome::Created(id, receipt))
}

fn posting_metadata(
    posting: &Posting<'_>,
    p: &PostTransactionParams<'_>,
) -> Result<Option<String>, CliError> {
    let metadata = match posting {
        Posting::Direct(..)
        | Posting::Prepared(..)
        | Posting::Recategorization(..)
        | Posting::ApprovedStatement(_)
        | Posting::Settlement(..) => metadata::UserAnnotations::parse(p.metadata)?
            .map(metadata::UserAnnotations::into_normalized),
        Posting::Approved(_) => p.metadata.and_then(metadata::normalize),
        Posting::Fx(_) => None,
        Posting::Reversal(reversal) => Some(metadata::reversal_link(reversal.original_id())?),
    };
    let metadata = match p.actor.transaction_source() {
        Some(source) => Some(metadata::with_transaction_source(metadata, source)?),
        None => metadata,
    };
    match p.correlate {
        None => Ok(metadata.map(metadata::NormalizedMetadata::into_string)),
        Some(partner_id) => metadata::with_correlation(metadata, partner_id).map(Some),
    }
}

impl Posting<'_> {
    fn status(&self) -> EntryStatus {
        match self {
            Self::Direct(_, status) => *status,
            Self::Reversal(reversal) => reversal.status(),
            Self::Approved(approval) => approval.purpose().status(),
            _ => EntryStatus::Posted,
        }
    }
}

pub(super) fn duplicate_reference(
    reader: ReadConn<'_>,
    params: &PostTransactionParams<'_>,
    status: EntryStatus,
) -> Result<Option<TransactionId>, CliError> {
    let Some(reference) = params.reference else {
        return Ok(None);
    };
    let existing: Option<(TransactionId, EntryStatus)> = reader
        .query_row(
            "SELECT id, posting_status FROM transactions WHERE company_slug = ?1 AND reference = ?2",
            params![params.company_slug, reference],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    match existing {
        None => Ok(None),
        Some((id, existing_status)) if existing_status != status => {
            Err(CliError::Validation(format!(
                "reference '{reference}' identifies {existing_status} transaction #{id}; use a different reference or settle the original hold"
            )))
        }
        Some((id, _)) if params.on_conflict == ConflictStrategy::Skip => {
            fingerprint::check_retry(reader, params, reference, id)?;
            Ok(Some(id))
        }
        Some((id, _)) => Err(CliError::Validation(format!(
            "transaction with reference '{reference}' already exists (id: {id})"
        ))),
    }
}

fn posting_state(
    tx: &AuditedTx<'_>,
    posting: &Posting<'_>,
    params: &PostTransactionParams<'_>,
    journal: &Transaction,
) -> Result<PostingState, CliError> {
    match posting {
        Posting::Direct(_, EntryStatus::Pending) => {
            HoldJournal::try_from((journal, params.correlate)).map(Into::into)
        }
        Posting::Settlement(ready) => Ok(PostingState::Settlement(ready.link())),
        Posting::Reversal(reversal) => Ok(match reversal.status() {
            EntryStatus::Posted => PostingState::Posted,
            EntryStatus::Pending => PostingState::Pending,
        }),
        Posting::Approved(approval) => match approval.purpose() {
            PostingPurpose::Posted => Ok(PostingState::Posted),
            PostingPurpose::Pending => {
                HoldJournal::try_from((journal, params.correlate)).map(Into::into)
            }
            PostingPurpose::Settle(id) => {
                holds::approve(tx, params, journal, id).map(PostingState::Settlement)
            }
        },
        _ => Ok(PostingState::Posted),
    }
}

/// The only input to the posting insert. The validated journal and open
/// period both come from this request and connection.
pub(super) struct ValidatedPosting<'a> {
    state: PostingState,
    journal: Transaction,
    period: super::periods::OpenPeriod<'a>,
    request: &'a PostTransactionParams<'a>,
    fx: Option<&'a fx::Evidence>,
}

impl<'a> ValidatedPosting<'a> {
    pub(super) fn fx(&self) -> Option<&'a fx::Evidence> {
        self.fx
    }

    pub(super) fn into_parts(
        self,
    ) -> (
        PostingState,
        Transaction,
        super::periods::OpenPeriod<'a>,
        &'a PostTransactionParams<'a>,
    ) {
        (self.state, self.journal, self.period, self.request)
    }
}

/// Build a sealed journal for posting or for a preview without storage effects.
pub(crate) fn build_journal(
    conn: ReadConn<'_>,
    request: &PostTransactionParams<'_>,
    source: PostingSource,
) -> Result<Transaction, CliError> {
    build_journal_with_accounts(conn, request, source, PostingAccounts::Active)
}

fn build_journal_with_accounts(
    conn: ReadConn<'_>,
    request: &PostTransactionParams<'_>,
    source: PostingSource,
    accounts: PostingAccounts,
) -> Result<Transaction, CliError> {
    let currency = request.currency;
    let company = Company::bind(conn, request.company_slug.clone())?;
    let mut journal = JournalEntry::new(request.date, request.description, currency);
    for entry in request.entries {
        let account = match accounts {
            PostingAccounts::Active => {
                super::accounts::get_active_account(&company, &entry.account_code)
            }
            PostingAccounts::Reversal => {
                super::accounts::get_account(&company, &entry.account_code)
            }
        }
        .map_err(|error| match (source, error) {
            (PostingSource::Storage, CliError::NotFound(message)) => CliError::Validation(message),
            (_, error) => error,
        })?;
        let default_tax = if matches!(source, PostingSource::Command | PostingSource::Import) {
            account.default_tax_category.as_deref()
        } else {
            None
        };
        let tax = entry.tax_category.as_deref().or(default_tax);
        let line = posting_entry(
            entry,
            super::accounts::row_to_account(&account)?,
            currency,
            tax,
            source,
        )?;
        journal = journal
            .entry(line)
            .map_err(|error| entry_error(error, source))?;
    }
    journal.post().map_err(|error| match source {
        PostingSource::Storage => invalid(error),
        PostingSource::Command => command_posting_error(error, currency),
        PostingSource::Import | PostingSource::Proposal => error.into(),
    })
}

fn entry_error(error: beankeeper::types::EntryError, source: PostingSource) -> CliError {
    if source == PostingSource::Storage {
        invalid(error)
    } else {
        error.into()
    }
}

pub(crate) fn command_posting_error(error: TransactionError, currency: Currency) -> CliError {
    let TransactionError::Unbalanced {
        total_debits,
        total_credits,
    } = error
    else {
        return error.into();
    };
    let difference = Money::new(total_debits, currency)
        .checked_sub(Money::new(total_credits, currency))
        .and_then(Money::checked_abs);
    let difference = match difference {
        Ok(value) => value.amount().format_decimal(currency.minor_units()),
        Err(error) => return invalid(error),
    };
    let debits = total_debits.format_decimal(currency.minor_units());
    let credits = total_credits.format_decimal(currency.minor_units());
    CliError::Validation(format!(
        "transaction is unbalanced: debits={debits} {currency}, credits={credits} {currency} (difference {difference} {currency})"
    ))
}

fn invalid(error: impl std::fmt::Display) -> CliError {
    CliError::Validation(error.to_string())
}

fn posting_entry(
    raw: &PostEntryParams,
    account: beankeeper::types::Account,
    currency: Currency,
    tax: Option<&str>,
    source: PostingSource,
) -> Result<Entry, CliError> {
    let money = Money::from_minor(i128::from(raw.amount), currency);
    let entry = match &raw.memo {
        Some(memo) => Entry::with_memo(account, money, raw.direction, memo),
        None => Entry::new(account, money, raw.direction),
    }
    .map_err(|error| entry_error(error, source))?;
    Ok(match tax {
        Some(category) => entry.with_tax_category(category),
        None => entry,
    })
}

/// Currency and optional entry amount bounds for a transaction search.
///
/// The bounds share one currency by construction. Only the SQL binding
/// exposes their minor-unit integers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TransactionValueFilter {
    currency: Currency,
    gt: Option<i64>,
    lt: Option<i64>,
    eq: Option<i64>,
}

impl TransactionValueFilter {
    /// Filter transactions by currency alone.
    #[must_use]
    pub const fn by_currency(currency: Currency) -> Self {
        Self {
            currency,
            gt: None,
            lt: None,
            eq: None,
        }
    }

    /// Require entries to meet the supplied exclusive or equality bounds.
    ///
    /// Returns `None` when no bounds were supplied.
    ///
    /// # Errors
    /// Returns [`CliError::Validation`] if bounds use different currencies
    /// or cannot be represented by the ledger's signed `SQLite` integers.
    pub fn from_bounds(
        gt: Option<Money>,
        lt: Option<Money>,
        eq: Option<Money>,
    ) -> Result<Option<Self>, CliError> {
        let Some(first) = gt.or(lt).or(eq) else {
            return Ok(None);
        };
        let currency = first.currency();
        let to_minor = |value: Money| {
            if value.currency() != currency {
                return Err(CliError::Validation(
                    "transaction amount bounds must use the same currency".into(),
                ));
            }
            i64::try_from(value.amount().minor_units()).map_err(|_| {
                CliError::Validation("transaction amount bound is outside the ledger range".into())
            })
        };
        Ok(Some(Self {
            currency,
            gt: gt.map(to_minor).transpose()?,
            lt: lt.map(to_minor).transpose()?,
            eq: eq.map(to_minor).transpose()?,
        }))
    }

    pub(in crate::db) const fn has_bounds(&self) -> bool {
        self.gt.is_some() || self.lt.is_some() || self.eq.is_some()
    }

    /// The currency and the exclusive minimum, exclusive maximum and exact bounds.
    pub(crate) const fn parts(&self) -> (Currency, Option<i64>, Option<i64>, Option<i64>) {
        (self.currency, self.gt, self.lt, self.eq)
    }

    /// Rebuild stored bounds, or `None` when no bound was stored.
    pub(crate) const fn from_parts(
        currency: Currency,
        gt: Option<i64>,
        lt: Option<i64>,
        eq: Option<i64>,
    ) -> Option<Self> {
        if gt.is_none() && lt.is_none() && eq.is_none() {
            return None;
        }
        Some(Self {
            currency,
            gt,
            lt,
            eq,
        })
    }

    /// Whether an amount uses this currency and meets every bound.
    pub(crate) fn admits(&self, amount: Money) -> bool {
        let minor = amount.amount().minor_units();
        amount.currency() == self.currency
            && self.gt.is_none_or(|bound| minor > i128::from(bound))
            && self.lt.is_none_or(|bound| minor < i128::from(bound))
            && self.eq.is_none_or(|bound| minor == i128::from(bound))
    }
}

/// Whether transaction listings include both sides of an audited reversal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReversalVisibility {
    /// Hide the original and its reversal.
    #[default]
    Hide,
    /// Include the original and its reversal.
    Include,
}

impl From<bool> for ReversalVisibility {
    fn from(include_reversed: bool) -> Self {
        if include_reversed {
            Self::Include
        } else {
            Self::default()
        }
    }
}

impl ReversalVisibility {
    // The caller binds the company slug as ?1 and supplies a fixed SQL column name.
    pub(super) fn exclude_reversed(self, sql: &mut String, id_column: &str) {
        if self == Self::Hide {
            let _ = write!(
                sql,
                " AND CAST({id_column} AS TEXT) NOT IN (
                    SELECT original_id FROM posting_reversals WHERE company_slug = ?1
                  ) AND {id_column} NOT IN (
                    SELECT reversal_id FROM posting_reversals
                    WHERE company_slug = ?1 AND reversal_id IS NOT NULL
                  )",
            );
        }
    }
}

/// Parameters for listing/searching transactions.
pub struct ListTransactionParams<'a> {
    /// Optional account code filter (matches entries).
    pub account_filter: Option<&'a str>,
    /// Optional start date (inclusive).
    pub from_date: Option<NaiveDate>,
    /// Optional end date (inclusive).
    pub to_date: Option<NaiveDate>,
    /// Maximum number of rows to return.
    pub limit: i64,
    /// Number of rows to skip.
    pub offset: i64,
    /// Substring search on transaction description (case-insensitive).
    pub description_like: Option<&'a str>,
    /// Match a currency, with optional entry amount bounds in that currency.
    pub value_filter: Option<TransactionValueFilter>,
    /// Exact match on transaction reference (idempotency key).
    pub reference_filter: Option<&'a str>,
    /// Substring search on transaction metadata (case-insensitive).
    pub metadata_like: Option<&'a str>,
    /// Exact-match filters on top-level metadata keys, AND-ed together
    /// (the shared rule in [`metadata_filter`]).
    pub meta_eq: &'a [metadata_filter::MetadataFilter],
    /// Exact match on entry tax category.
    pub tax_category_filter: Option<&'a str>,
    /// Filter entries by direction ("debit" or "credit").
    pub direction_filter: Option<DebitOrCredit>,
    /// Whether to include both sides of a reversal in matching transactions.
    pub include_reversed: ReversalVisibility,
    /// Whether entry filters match lines superseded by an active recategorization.
    pub include_recategorized: RecategorizationVisibility,
}

impl Default for ListTransactionParams<'_> {
    fn default() -> Self {
        Self {
            account_filter: None,
            from_date: None,
            to_date: None,
            limit: 50,
            offset: 0,
            description_like: None,
            value_filter: None,
            reference_filter: None,
            metadata_like: None,
            meta_eq: &[],
            tax_category_filter: None,
            direction_filter: None,
            include_reversed: ReversalVisibility::default(),
            include_recategorized: RecategorizationVisibility::default(),
        }
    }
}

impl ListTransactionParams<'_> {
    /// Returns `true` if any filter requires joining the entries table.
    pub(in crate::db) fn needs_entries_join(&self) -> bool {
        self.account_filter.is_some()
            || self
                .value_filter
                .as_ref()
                .is_some_and(TransactionValueFilter::has_bounds)
            || self.tax_category_filter.is_some()
            || self.direction_filter.is_some()
    }
}

/// Builds the shared FROM/JOIN/WHERE clause for transaction queries.
///
/// Returns `(sql, param_values, next_param_idx)` without ORDER BY, LIMIT, or OFFSET.
pub(in crate::db) fn build_list_query(
    company: &Company<'_>,
    params: &ListTransactionParams<'_>,
) -> (String, Vec<Box<dyn rusqlite::types::ToSql>>, u32) {
    let mut sql = String::from("FROM transactions t");

    if params.needs_entries_join() {
        sql.push_str(
            " JOIN entries e ON e.transaction_id = t.id AND e.company_slug = t.company_slug",
        );
    }

    sql.push_str(" WHERE t.company_slug = ?1");

    params.include_reversed.exclude_reversed(&mut sql, "t.id");
    // Entry filters list a moved line under the account that holds it now.
    let hiding = params.needs_entries_join()
        && params.include_recategorized == RecategorizationVisibility::Hide;

    let mut param_idx = 2u32;
    let mut param_values: Vec<Box<dyn rusqlite::types::ToSql>> = Vec::new();
    param_values.push(Box::new(company.slug().clone()));

    // Entry-level filters
    if let Some(account) = params.account_filter {
        let _ = write!(sql, " AND e.account_code = ?{param_idx}");
        param_values.push(Box::new(account.to_string()));
        param_idx += 1;
    }

    if let Some(filter) = &params.value_filter {
        let _ = write!(sql, " AND t.currency = ?{param_idx}");
        param_values.push(Box::new(filter.currency.code().to_owned()));
        param_idx += 1;

        for (operator, bound) in [(">", filter.gt), ("<", filter.lt), ("=", filter.eq)] {
            if let Some(amount) = bound {
                let _ = write!(sql, " AND e.amount {operator} ?{param_idx}");
                param_values.push(Box::new(amount));
                param_idx += 1;
            }
        }
    }

    if let Some(tax_cat) = params.tax_category_filter {
        let _ = write!(sql, " AND e.tax_category = ?{param_idx}");
        param_values.push(Box::new(tax_cat.to_string()));
        param_idx += 1;
    }

    if let Some(direction) = params.direction_filter {
        let _ = write!(sql, " AND e.direction = ?{param_idx}");
        param_values.push(Box::new(direction));
        param_idx += 1;
    }

    // Transaction-level filters
    let mut from_placeholder = None;
    if let Some(from) = params.from_date {
        let _ = write!(sql, " AND t.date >= ?{param_idx}");
        from_placeholder = Some(format!("?{param_idx}"));
        param_values.push(Box::new(from));
        param_idx += 1;
    }

    let mut to_placeholder = None;
    if let Some(to) = params.to_date {
        let _ = write!(sql, " AND t.date <= ?{param_idx}");
        to_placeholder = Some(format!("?{param_idx}"));
        param_values.push(Box::new(to));
        param_idx += 1;
    }

    let text = TextFilters::build(params, "t", param_idx);
    if let Some(own) = text.predicate() {
        if hiding {
            // A correction stands in for the line it moved, so it also matches
            // through the original's description, reference and metadata. The
            // original's predicate reuses the same numbered placeholders.
            let original = TextFilters::build(params, "original", param_idx);
            let through = super::recategorized::correction_of_original_matching(
                company.read(),
                "t.id",
                &original.predicate().unwrap_or_else(|| "1".to_owned()),
            );
            let _ = write!(sql, " AND (({own}) OR {through})");
        } else {
            let _ = write!(sql, " AND {own}");
        }
    }
    param_idx = text.next_param;
    param_values.extend(text.values);

    if hiding {
        params.include_recategorized.exclude_superseded(
            &mut sql,
            company.read(),
            "e.id",
            super::recategorized::DateWindow {
                from: from_placeholder.as_deref(),
                to: to_placeholder.as_deref(),
            },
        );
    }

    (sql, param_values, param_idx)
}

/// Escape a substring filter for `LIKE ... ESCAPE '\\'` so it matches literally.
///
/// `%` and `_` would otherwise act as wildcards, so `100%` would match every
/// description containing `100`.
fn like_literal(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// Transaction-level text filters for one transaction alias, as SQL with
/// numbered placeholders and their values.
struct TextFilters {
    predicates: Vec<String>,
    values: Vec<Box<dyn rusqlite::types::ToSql>>,
    next_param: u32,
}

impl TextFilters {
    /// Build the description, reference, metadata substring and exact metadata
    /// predicates for `alias`, numbering placeholders from `first`.
    ///
    /// Building twice with the same `first` yields the same placeholders, so a
    /// second alias can share the first one's bound values.
    fn build(params: &ListTransactionParams<'_>, alias: &str, first: u32) -> Self {
        let mut filters = Self {
            predicates: Vec::new(),
            values: Vec::new(),
            next_param: first,
        };
        // Substring filters match literally: `%`, `_` and the escape
        // character in the value are escaped rather than treated as wildcards.
        let text = [
            (
                params.description_like.map(like_literal),
                "description LIKE '%' || ",
                " || '%' ESCAPE '\\'",
            ),
            (
                params.reference_filter.map(str::to_owned),
                "reference = ",
                "",
            ),
            (
                params.metadata_like.map(like_literal),
                "metadata LIKE '%' || ",
                " || '%' ESCAPE '\\'",
            ),
        ];
        for (value, prefix, suffix) in text {
            if let Some(value) = value {
                let index = filters.next_param;
                filters
                    .predicates
                    .push(format!("{alias}.{prefix}?{index}{suffix}"));
                filters.values.push(Box::new(value));
                filters.next_param += 1;
            }
        }
        // Exact match on top-level metadata keys: the shared `--filter-metadata`
        // rule (see `metadata_filter`).
        if !params.meta_eq.is_empty() {
            let predicate = metadata_filter::sql_predicate(
                &format!("{alias}.metadata"),
                params.meta_eq,
                filters.next_param,
            );
            filters.predicates.push(predicate.sql);
            filters.next_param = predicate.next_param;
            filters.values.extend(
                predicate
                    .params
                    .into_iter()
                    .map(|value| Box::new(value) as Box<dyn rusqlite::types::ToSql>),
            );
        }
        filters
    }

    /// All predicates joined with `AND`, or `None` without text filters.
    fn predicate(&self) -> Option<String> {
        (!self.predicates.is_empty()).then(|| self.predicates.join(" AND "))
    }
}

/// List transactions matching the given filters.
///
/// # Errors
///
/// Returns [`CliError`] on database query failure.
pub fn list_transactions(
    company: &Company<'_>,
    params: &ListTransactionParams<'_>,
) -> Result<Vec<TransactionRow>, CliError> {
    query_list(company, params, false, decode_transaction)
}

pub(crate) fn list_with_matches(
    company: &Company<'_>,
    params: &ListTransactionParams<'_>,
) -> Result<Vec<(TransactionRow, Vec<super::ids::EntryId>)>, CliError> {
    let matching = params.needs_entries_join();
    query_list(company, params, matching, |row| {
        let mut ids = if matching {
            let data: String = row.get(14)?;
            serde_json::from_str::<Vec<super::ids::EntryId>>(&data).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    14,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?
        } else {
            Vec::new()
        };
        ids.sort_unstable();
        Ok((decode_transaction(row)?, ids))
    })
}

fn query_list<T>(
    company: &Company<'_>,
    params: &ListTransactionParams<'_>,
    include_matching_ids: bool,
    decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, CliError> {
    let (where_clause, mut param_values, mut param_idx) = build_list_query(company, params);
    let (distinct, projection, group) = if include_matching_ids {
        ("", ", json_group_array(e.id)", " GROUP BY t.id")
    } else {
        (" DISTINCT", "", "")
    };
    let mut sql = format!(
        "SELECT{distinct} t.id, t.company_slug, t.description, \
         t.metadata, t.currency, t.date, t.posted_at, t.reference, t.posted_by, t.agent_uri, t.token_jti, \
         t.posting_status, t.settles_hold, t.amount_delta{projection} {where_clause}{group}"
    );

    sql.push_str(" ORDER BY t.date, t.id");

    let _ = write!(sql, " LIMIT ?{param_idx}");
    param_values.push(Box::new(params.limit));
    param_idx += 1;

    let _ = write!(sql, " OFFSET ?{param_idx}");
    param_values.push(Box::new(params.offset));

    let params_refs: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(AsRef::as_ref).collect();

    let mut stmt = company.read().prepare(&sql)?;
    let rows = stmt.query_map(params_refs.as_slice(), decode)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Count transactions matching the given filters (ignores limit/offset).
///
/// # Errors
///
/// Returns [`CliError`] on database query failure.
pub fn count_transactions(
    company: &Company<'_>,
    params: &ListTransactionParams<'_>,
) -> Result<i64, CliError> {
    let (where_clause, param_values, _) = build_list_query(company, params);

    let sql = format!("SELECT COUNT(DISTINCT t.id) {where_clause}");

    let params_refs: Vec<&dyn rusqlite::types::ToSql> =
        param_values.iter().map(AsRef::as_ref).collect();

    let count: i64 = company
        .read()
        .query_row(&sql, params_refs.as_slice(), |row| row.get(0))?;
    Ok(count)
}

/// Fetches a transaction and its entries in the given company.
///
/// # Errors
/// Returns `CliError::NotFound` if the company or transaction does not exist.
pub fn get_transaction(
    company: &Company<'_>,
    id: TransactionId,
) -> Result<(TransactionRow, Vec<EntryRow>), CliError> {
    find_transaction(company, id)?.ok_or_else(|| missing_transaction(company, id))
}

pub(super) fn find_transaction(
    company: &Company<'_>,
    id: TransactionId,
) -> Result<Option<(TransactionRow, Vec<EntryRow>)>, CliError> {
    read_transaction_by(company.read(), company.slug(), id, decode_transaction)
}

pub(super) fn find_transaction_row(
    company: &Company<'_>,
    id: TransactionId,
) -> Result<Option<TransactionRow>, CliError> {
    let reader = company.read();
    let version = reader.schema_version()?;
    read_transaction_row_by(reader, company.slug(), id, version, decode_transaction)
}

fn missing_transaction(company: &Company<'_>, id: TransactionId) -> CliError {
    CliError::NotFound(format!(
        "transaction {id} not found in company '{}'",
        company.slug()
    ))
}

/// Read the exact stored date alongside the typed row when checking audit bytes.
pub(super) fn get_transaction_for_audit(
    company: &Company<'_>,
    id: TransactionId,
) -> Result<(TransactionRow, Vec<EntryRow>, String), CliError> {
    let ((txn, date_text), entries) =
        read_transaction_by(company.read(), company.slug(), id, |row| {
            Ok((decode_transaction(row)?, row.get(5)?))
        })?
        .ok_or_else(|| missing_transaction(company, id))?;
    Ok((txn, entries, date_text))
}

fn decode_transaction(row: &rusqlite::Row<'_>) -> rusqlite::Result<TransactionRow> {
    Ok(TransactionRow {
        id: row.get(0)?,
        company_slug: row.get(1)?,
        description: row.get(2)?,
        metadata: row.get(3)?,
        currency: row.get(4)?,
        date: super::calendar_date::read(row, 5)?,
        posted_at: row.get(6)?,
        reference: row.get(7)?,
        posted_by: row.get(8)?,
        agent_uri: row.get(9)?,
        token_jti: row.get(10)?,
        posting_state: PostingState::read(row, 11)?,
    })
}

fn read_transaction_by<T>(
    conn: ReadConn<'_>,
    company: &CompanySlug,
    id: TransactionId,
    decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<(T, Vec<EntryRow>)>, CliError> {
    let version = conn.schema_version()?;
    let Some(txn) = read_transaction_row_by(conn, company, id, version, decode)? else {
        return Ok(None);
    };
    let entries = read_entries(
        conn,
        company,
        id,
        version >= super::schema::HOLDS_SCHEMA_VERSION,
    )?;
    Ok(Some((txn, entries)))
}

fn read_transaction_row_by<T>(
    conn: ReadConn<'_>,
    company: &CompanySlug,
    id: TransactionId,
    version: super::SchemaVersion,
    decode: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>, CliError> {
    let identity = if version >= super::schema::IDENTITY_SCHEMA_VERSION {
        "agent_uri, token_jti"
    } else {
        "NULL, NULL"
    };
    let lifecycle = if version >= super::schema::HOLDS_SCHEMA_VERSION {
        "posting_status, settles_hold, amount_delta"
    } else {
        "'posted', NULL, NULL"
    };
    let mut stmt = conn.prepare(&format!(
        "SELECT id, company_slug, description, metadata, currency, date, posted_at, reference, posted_by, {identity}, {lifecycle} \
         FROM transactions WHERE company_slug = ?1 AND id = ?2"
    ))?;

    Ok(stmt.query_row(params![company, id], decode).optional()?)
}

/// Fetches the entries for a transaction in this company.
///
/// # Errors
///
/// Returns `CliError::Sqlite` on database errors.
pub fn get_entries_for_transaction(
    company: &Company<'_>,
    txn_id: TransactionId,
) -> Result<Vec<EntryRow>, CliError> {
    read_entries(company.read(), company.slug(), txn_id, true)
}

fn read_entries(
    conn: ReadConn<'_>,
    company: &CompanySlug,
    txn_id: TransactionId,
    has_holds: bool,
) -> Result<Vec<EntryRow>, CliError> {
    let status = if has_holds {
        "t.posting_status"
    } else {
        "'posted'"
    };
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT e.id, e.transaction_id, e.account_code, e.company_slug, e.direction, \
         e.amount, e.memo, e.tax_category, e.status, {status} \
         FROM transactions t \
         JOIN entries e ON e.transaction_id = t.id AND e.company_slug = t.company_slug \
         WHERE t.id = ?1 AND t.company_slug = ?2 \
         ORDER BY e.id",
    ))?;

    let rows = stmt.query_map(params![txn_id, company.as_str()], |row| {
        Ok(EntryRow {
            id: row.get(0)?,
            transaction_id: row.get(1)?,
            account_code: row.get(2)?,
            company_slug: row.get(3)?,
            direction: row.get(4)?,
            amount: row.get(5)?,
            memo: row.get(6)?,
            tax_category: row.get(7)?,
            status: row.get(8)?,
            posting_status: row.get(9)?,
        })
    })?;

    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

/// Find orphaned intercompany correlations.
///
/// Returns transactions that reference a partner via `json_extract(metadata, '$.correlate')`
/// where the partner either doesn't exist or doesn't reference back.
///
/// # Errors
///
/// Returns [`CliError`] on database query failure.
pub fn find_orphaned_correlations(
    conn: ReadConn<'_>,
    _scope: AllCompanies,
) -> Result<Vec<OrphanedCorrelation>, CliError> {
    // NULL or non-JSON metadata means "no correlate" (issue #17); the guarded
    // expression is shared with the Rust-side rule in `metadata::has_correlate`.
    let own = metadata::sql_correlate("t.metadata");
    let partner = metadata::sql_correlate("t2.metadata");
    let sql = format!(
        "SELECT t.id, t.company_slug, t.description, t.date, \
                CAST({own} AS INTEGER) AS partner_id \
         FROM transactions t \
         WHERE {own} IS NOT NULL \
           AND NOT EXISTS ( \
               SELECT 1 FROM transactions t2 \
               WHERE t2.id = CAST({own} AS INTEGER) \
                 AND CAST({partner} AS INTEGER) = t.id \
           ) \
         ORDER BY t.id"
    );
    let mut stmt = conn.prepare(&sql)?;

    let rows = stmt.query_map([], |row| {
        Ok(OrphanedCorrelation {
            transaction_id: row.get(0)?,
            company_slug: row.get(1)?,
            description: row.get(2)?,
            date: super::calendar_date::read(row, 3)?,
            partner_id: row.get(4)?,
        })
    })?;

    let mut results = Vec::new();
    for row in rows {
        results.push(row?);
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use crate::db::CreateAccountParams;
    use crate::db::test_support::fixture_actor;
    use crate::identity::{Admin, Granted};

    use super::*;
    use crate::db::accounts::create_account;
    use crate::db::companies::create_company;
    use crate::db::connection::Db;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn setup() -> Result<Db, CliError> {
        let db = Db::open_in_memory()?;
        Granted::<Admin>::with_db(&db, &fixture_actor("fixture"), |grant| {
            create_company(grant, &"acme".parse()?, &"Acme Corp".parse()?, None)
        })?;
        Granted::<Admin>::with_db(&db, &fixture_actor("fixture"), |grant| {
            create_account(
                grant,
                &CreateAccountParams {
                    company_slug: &"acme".parse()?,
                    code: "1000",
                    name: "Cash",
                    account_type: beankeeper::types::AccountType::Asset,
                    default_tax_category: None,
                },
            )
        })?;
        Granted::<Admin>::with_db(&db, &fixture_actor("fixture"), |grant| {
            create_account(
                grant,
                &CreateAccountParams {
                    company_slug: &"acme".parse()?,
                    code: "4000",
                    name: "Revenue",
                    account_type: beankeeper::types::AccountType::Revenue,
                    default_tax_category: None,
                },
            )
        })?;
        Ok(db)
    }

    fn sample_entries() -> Result<Vec<PostEntryParams>, CliError> {
        Ok(vec![
            PostEntryParams {
                account_code: "1000".to_string(),
                direction: beankeeper::types::DebitOrCredit::Debit,
                amount: 5000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
            PostEntryParams {
                account_code: "4000".to_string(),
                direction: beankeeper::types::DebitOrCredit::Credit,
                amount: 5000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
        ])
    }

    fn test_actor() -> &'static Actor {
        use std::sync::OnceLock;
        static A: OnceLock<Actor> = OnceLock::new();
        A.get_or_init(|| fixture_actor("test"))
    }

    fn make_params<'a>(
        entries: &'a [PostEntryParams],
        description: &'a str,
        metadata: Option<&'a str>,
        date: &'a str,
    ) -> Result<PostTransactionParams<'a>, CliError> {
        static COMPANY: std::sync::LazyLock<Result<CompanySlug, String>> =
            std::sync::LazyLock::new(|| {
                "acme"
                    .parse::<CompanySlug>()
                    .map_err(|error| error.to_string())
            });
        Ok(PostTransactionParams {
            company_slug: COMPANY
                .as_ref()
                .map_err(|error| CliError::Validation(error.clone()))?,
            description,
            metadata,
            currency: Currency::USD,
            date: date
                .parse()
                .map_err(|error| CliError::Validation(format!("fixture date: {error}")))?,
            entries,
            correlate: None,
            reference: None,
            on_conflict: ConflictStrategy::Error,
            actor: test_actor(),
        })
    }

    #[test]
    fn post_and_get_transaction() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p = make_params(&entries, "Test sale", None, "2024-01-15")?;
        let id = post_fixture(&db, &p);
        assert!(id.is_ok());
        let PostResult::Created(id) = id? else {
            return Err("expected Created".into());
        };

        let result = get_transaction(
            &crate::db::companies::Company::bind(db.read(), "acme".parse()?)?,
            id,
        );
        assert!(result.is_ok());
        let (txn, entry_rows) = result?;
        assert_eq!(txn.description, "Test sale");
        assert_eq!(entry_rows.len(), 2);
        Ok(())
    }

    #[test]
    fn calendar_date_codec_preserves_ledger_text_and_reads_historical_dates() -> TestResult {
        let db = setup()?;
        let date = NaiveDate::from_ymd_opt(2026, 1, 5).ok_or("invalid fixture date")?;
        let (encoded, historical): (String, NaiveDate) =
            db.conn()
                .query_row("SELECT ?1, '2026-1-5'", [date], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
        assert_eq!(encoded, "2026-01-05");
        assert_eq!(historical, date);
        Ok(())
    }

    #[test]
    fn post_transaction_with_metadata() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p = make_params(&entries, "Test", Some(r#"{"ref":"INV-001"}"#), "2024-01-15")?;
        let id = post_fixture(&db, &p);
        assert!(id.is_ok());
        let PostResult::Created(id) = id? else {
            return Err("expected Created".into());
        };
        let (txn, _) = get_transaction(
            &crate::db::companies::Company::bind(db.read(), "acme".parse()?)?,
            id,
        )?;
        assert_eq!(txn.metadata.as_deref(), Some(r#"{"ref":"INV-001"}"#));
        Ok(())
    }

    #[test]
    fn storage_rejects_invalid_journals_before_writing() -> TestResult {
        let db = setup()?;
        let count = || -> rusqlite::Result<i64> {
            db.conn().query_row(
            "SELECT (SELECT COUNT(*) FROM transactions) + (SELECT COUNT(*) FROM entries) + (SELECT COUNT(*) FROM audit_log)",
            [],
            |row| row.get(0),
        )
        };
        let before = count()?;
        let mut unbalanced = sample_entries()?;
        unbalanced[0].amount = (unbalanced[0].amount.minor_units() + 1).try_into()?;
        let mut two_debits = sample_entries()?;
        two_debits[1].direction = DebitOrCredit::Debit;
        let balanced = sample_entries()?;
        for entries in [unbalanced.as_slice(), two_debits.as_slice(), &balanced[..1]] {
            let request = make_params(entries, "Invalid", None, "2026-01-05")?;
            assert!(matches!(
                post_fixture(&db, &request),
                Err(CliError::Validation(_))
            ));
        }
        assert_eq!(count()?, before);
        Ok(())
    }

    #[test]
    fn direct_post_rejects_reserved_links_before_writing() -> TestResult {
        let db = setup()?;
        let count = || -> rusqlite::Result<i64> {
            db.conn().query_row(
            "SELECT (SELECT COUNT(*) FROM transactions) + (SELECT COUNT(*) FROM entries) + (SELECT COUNT(*) FROM audit_log)",
            [],
            |row| row.get(0),
        )
        };
        let before = count()?;
        let entries = sample_entries()?;
        for key in ["correlate", "reverses", "reversed_by", "proposal_id"] {
            let metadata = format!(r#"{{"{key}":999}}"#);
            let request = make_params(&entries, "Forged link", Some(&metadata), "2024-01-15")?;
            assert!(matches!(
                post_fixture(&db, &request),
                Err(CliError::Validation(_))
            ));
        }
        assert_eq!(count()?, before);
        Ok(())
    }

    #[test]
    fn post_empty_entries_is_validation_error() -> TestResult {
        let db = setup()?;
        let p = make_params(&[], "Empty", None, "2024-01-15")?;
        let result = post_fixture(&db, &p);
        assert!(matches!(result, Err(CliError::Validation(_))));
        Ok(())
    }

    #[test]
    fn posting_entry_decodes_historical_direction_spelling() -> Result<(), serde_json::Error> {
        let mut input = serde_json::json!({
            "account_code": "1000",
            "direction": "DEBIT",
            "amount": 5000
        });
        let entry: PostEntryParams = serde_json::from_value(input.clone())?;
        assert_eq!(entry.direction, DebitOrCredit::Debit);
        assert_eq!(serde_json::to_value(entry)?["direction"], "debit");
        input["direction"] = serde_json::json!("INVALID");
        assert!(serde_json::from_value::<PostEntryParams>(input).is_err());
        Ok(())
    }

    #[test]
    fn get_missing_transaction_is_not_found() -> TestResult {
        let db = setup()?;
        let result = get_transaction(
            &crate::db::companies::Company::bind(db.read(), "acme".parse()?)?,
            crate::db::ids::fixture_id(999)?,
        );
        assert!(matches!(result, Err(CliError::NotFound(_))));
        Ok(())
    }

    #[test]
    fn list_transactions_returns_all() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p1 = make_params(&entries, "First", None, "2024-01-01")?;
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&entries, "Second", None, "2024-01-02")?;
        assert!(post_fixture(&db, &p2).is_ok());

        let lp = ListTransactionParams {
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 2);
        Ok(())
    }

    #[test]
    fn list_and_count_filter_audited_reversal_pairs_before_paging() -> TestResult {
        use crate::db::audit::{ReverseTransactionParams, grant::Reverse};

        let db = setup()?;
        let entries = sample_entries()?;
        let original = make_params(&entries, "Original", None, "2026-01-01")?;
        let active = make_params(&entries, "Active", None, "2026-01-02")?;
        let PostResult::Created(original_id) = post_fixture(&db, &original)? else {
            return Err("expected original posting".into());
        };
        let PostResult::Created(active_id) = post_fixture(&db, &active)? else {
            return Err("expected active posting".into());
        };
        let reversed = Granted::<Reverse>::with_db(&db, test_actor(), |grant| {
            audit::reverse_transaction(
                grant,
                &ReverseTransactionParams {
                    company_slug: original.company_slug,
                    id: original_id,
                    date: active.date,
                    description: None,
                    reference: None,
                },
            )
        })?;
        let PostResult::Created(reversal_id) = reversed else {
            return Err("expected reversal posting".into());
        };

        let company = Company::bind(db.read(), original.company_slug.clone())?;
        let mut filters = ListTransactionParams {
            account_filter: Some("1000"),
            limit: 1,
            ..Default::default()
        };
        assert_eq!(list_transactions(&company, &filters)?[0].id, active_id);
        assert_eq!(count_transactions(&company, &filters)?, 1);
        filters.include_reversed = ReversalVisibility::Include;
        assert_eq!(count_transactions(&company, &filters)?, 3);
        assert_eq!(list_transactions(&company, &filters)?[0].id, original_id);
        filters.offset = 2;
        assert_eq!(list_transactions(&company, &filters)?[0].id, reversal_id);
        assert_eq!(count_transactions(&company, &filters)?, 3);
        filters.include_reversed = ReversalVisibility::Hide;
        assert!(list_transactions(&company, &filters)?.is_empty());
        assert_eq!(count_transactions(&company, &filters)?, 1);
        Ok(())
    }

    #[test]
    fn list_transactions_with_account_filter() -> TestResult {
        let db = setup()?;
        Granted::<Admin>::with_db(&db, &fixture_actor("fixture"), |grant| {
            create_account(
                grant,
                &CreateAccountParams {
                    company_slug: &"acme".parse()?,
                    code: "5000",
                    name: "Expenses",
                    account_type: beankeeper::types::AccountType::Expense,
                    default_tax_category: None,
                },
            )
        })?;

        let entries1 = sample_entries()?;
        let p1 = make_params(&entries1, "Sale", None, "2024-01-01")?;
        assert!(post_fixture(&db, &p1).is_ok());

        let entries2 = vec![
            PostEntryParams {
                account_code: "5000".to_string(),
                direction: beankeeper::types::DebitOrCredit::Debit,
                amount: 1000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
            PostEntryParams {
                account_code: "1000".to_string(),
                direction: beankeeper::types::DebitOrCredit::Credit,
                amount: 1000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
        ];
        let p2 = make_params(&entries2, "Expense", None, "2024-01-02")?;
        assert!(post_fixture(&db, &p2).is_ok());

        let lp = ListTransactionParams {
            account_filter: Some("5000"),
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "Expense");
        Ok(())
    }

    #[test]
    fn list_transactions_with_date_range() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p1 = make_params(&entries, "Jan", None, "2024-01-15")?;
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&entries, "Feb", None, "2024-02-15")?;
        assert!(post_fixture(&db, &p2).is_ok());
        let p3 = make_params(&entries, "Mar", None, "2024-03-15")?;
        assert!(post_fixture(&db, &p3).is_ok());

        let lp = ListTransactionParams {
            from_date: NaiveDate::from_ymd_opt(2024, 2, 1),
            to_date: NaiveDate::from_ymd_opt(2024, 2, 28),
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "Feb");
        Ok(())
    }

    #[test]
    fn get_entries_for_transaction_respects_company_scope() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p = make_params(&entries, "Test", None, "2024-01-15")?;
        let id = post_fixture(&db, &p)?;
        let PostResult::Created(id) = id else {
            return Err("expected Created".into());
        };

        let actor = fixture_actor("fixture");
        Granted::<Admin>::with_db(&db, &actor, |grant| {
            create_company(grant, &"other".parse()?, &"Other".parse()?, None)
        })?;
        Granted::<Admin>::with_db(&db, &actor, |grant| {
            create_account(
                grant,
                &CreateAccountParams {
                    company_slug: &"other".parse()?,
                    code: "1000",
                    name: "Other cash",
                    account_type: beankeeper::types::AccountType::Asset,
                    default_tax_category: None,
                },
            )
        })?;
        db.conn().execute(
            "INSERT INTO entries (transaction_id, account_code, company_slug, direction, amount)
                 VALUES (?1, '1000', 'other', 'debit', 100)",
            params![id],
        )?;

        let company = Company::bind(db.read(), "acme".parse()?)?;
        let entry_rows = get_entries_for_transaction(&company, id)?;
        assert_eq!(entry_rows.len(), 2);
        assert_eq!(
            entry_rows[0].direction,
            beankeeper::types::DebitOrCredit::Debit
        );
        assert_eq!(
            entry_rows[1].direction,
            beankeeper::types::DebitOrCredit::Credit
        );

        let only_foreign_amount = ListTransactionParams {
            value_filter: TransactionValueFilter::from_bounds(None, None, Some(Money::usd(100)))?,
            ..Default::default()
        };
        assert!(list_transactions(&company, &only_foreign_amount)?.is_empty());
        assert_eq!(count_transactions(&company, &only_foreign_amount)?, 0);

        let other = Company::bind(db.read(), "other".parse()?)?;
        assert!(get_entries_for_transaction(&other, id)?.is_empty());
        Ok(())
    }

    #[test]
    fn transaction_reads_reject_unsupported_stored_currency() -> TestResult {
        let db = setup()?;
        let conn = db.conn();
        conn.execute(
            "INSERT INTO transactions (company_slug, description, currency, date)
             VALUES ('acme', 'Legacy transaction', 'BAD', '2024-01-15')",
            [],
        )?;
        let result = get_transaction(
            &crate::db::companies::Company::bind(ReadConn::physical(conn), "acme".parse()?)?,
            crate::db::ids::fixture_id(conn.last_insert_rowid())?,
        );
        assert!(matches!(
            result,
            Err(CliError::Sqlite(rusqlite::Error::FromSqlConversionFailure(
                ..
            )))
        ));
        Ok(())
    }

    #[test]
    fn savepoint_rolls_back_on_error() -> TestResult {
        let db = setup()?;
        // This should fail because account "9999" doesn't exist (FK constraint)
        let entries = vec![
            PostEntryParams {
                account_code: "1000".to_string(),
                direction: beankeeper::types::DebitOrCredit::Debit,
                amount: 5000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
            PostEntryParams {
                account_code: "9999".to_string(),
                direction: beankeeper::types::DebitOrCredit::Credit,
                amount: 5000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
        ];
        let p = make_params(&entries, "Bad", None, "2024-01-15")?;
        let result = post_fixture(&db, &p);
        // The foreign key violation should cause an error
        assert!(result.is_err());

        // Verify no transaction was partially committed
        let lp = ListTransactionParams {
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 0);
        Ok(())
    }

    #[test]
    fn list_transactions_with_description_filter() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p1 = make_params(&entries, "AWS monthly bill", None, "2024-01-01")?;
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&entries, "Office supplies", None, "2024-01-02")?;
        assert!(post_fixture(&db, &p2).is_ok());

        let lp = ListTransactionParams {
            description_like: Some("AWS"),
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "AWS monthly bill");
        Ok(())
    }

    #[test]
    fn substring_filters_treat_like_wildcards_literally() -> TestResult {
        assert_eq!(like_literal(r"100%_a\b"), r"100\%\_a\\b");
        let db = setup()?;
        let entries = sample_entries()?;
        for (index, description) in ["Fee 100% refund", "Fee 1000 units", "A_B", "AXB", r"C:\fee"]
            .into_iter()
            .enumerate()
        {
            let metadata = format!(r#"{{"note":"{}"}}"#, description.replace('\\', r"\\"));
            let date = format!("2024-01-0{}", index + 1);
            let params = make_params(&entries, description, Some(&metadata), &date)?;
            post_fixture(&db, &params)?;
        }
        let company = Company::bind(db.read(), "acme".parse()?)?;
        let matches = |description: Option<&str>, metadata: Option<&str>| {
            let params = ListTransactionParams {
                description_like: description,
                metadata_like: metadata,
                limit: 100,
                ..Default::default()
            };
            list_transactions(&company, &params).map(|rows| {
                rows.into_iter()
                    .map(|row| row.description)
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(matches(Some("100%"), None)?, ["Fee 100% refund"]);
        assert_eq!(matches(Some("A_B"), None)?, ["A_B"]);
        assert_eq!(matches(Some(r"C:\f"), None)?, [r"C:\fee"]);
        assert_eq!(matches(None, Some("A_B"))?, ["A_B"]);
        assert_eq!(matches(None, Some("0%"))?, ["Fee 100% refund"]);
        // Matching stays case-insensitive.
        assert_eq!(matches(Some("fee 100"), None)?.len(), 2);
        Ok(())
    }

    #[test]
    fn transaction_amount_filter_rejects_mixed_currencies_and_unbindable_amounts() {
        for (gt, lt) in [
            (Money::usd(100), Money::jpy(200)),
            (Money::usd(100), Money::usd(i128::from(i64::MAX) + 1)),
        ] {
            assert!(matches!(
                TransactionValueFilter::from_bounds(Some(gt), Some(lt), None),
                Err(CliError::Validation(_))
            ));
        }
    }

    #[test]
    fn list_transactions_with_amount_gt() -> TestResult {
        let db = setup()?;
        let small_entries = vec![
            PostEntryParams {
                account_code: "1000".into(),
                direction: beankeeper::types::DebitOrCredit::Debit,
                amount: 1000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
            PostEntryParams {
                account_code: "4000".into(),
                direction: beankeeper::types::DebitOrCredit::Credit,
                amount: 1000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
        ];
        let big_entries = vec![
            PostEntryParams {
                account_code: "1000".into(),
                direction: beankeeper::types::DebitOrCredit::Debit,
                amount: 50000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
            PostEntryParams {
                account_code: "4000".into(),
                direction: beankeeper::types::DebitOrCredit::Credit,
                amount: 50000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
        ];
        let p1 = make_params(&small_entries, "Small", None, "2024-01-01")?;
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&big_entries, "Big", None, "2024-01-02")?;
        assert!(post_fixture(&db, &p2).is_ok());

        let lp = ListTransactionParams {
            value_filter: TransactionValueFilter::from_bounds(Some(Money::usd(10000)), None, None)?,
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "Big");
        Ok(())
    }

    #[test]
    fn list_transactions_with_amount_eq() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?; // amount 5000
        let p1 = make_params(&entries, "Exact", None, "2024-01-01")?;
        assert!(post_fixture(&db, &p1).is_ok());

        let lp = ListTransactionParams {
            value_filter: TransactionValueFilter::from_bounds(None, None, Some(Money::usd(5000)))?,
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);

        let lp2 = ListTransactionParams {
            value_filter: TransactionValueFilter::from_bounds(None, None, Some(Money::usd(9999)))?,
            limit: 100,
            ..Default::default()
        };
        let list2 = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp2)?;
        assert_eq!(list2.len(), 0);
        Ok(())
    }

    #[test]
    fn list_transactions_with_reference_filter() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let mut p1 = make_params(&entries, "With ref", None, "2024-01-01")?;
        p1.reference = Some("INV-001");
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&entries, "No ref", None, "2024-01-02")?;
        assert!(post_fixture(&db, &p2).is_ok());

        let lp = ListTransactionParams {
            reference_filter: Some("INV-001"),
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "With ref");
        Ok(())
    }

    #[test]
    fn list_transactions_with_metadata_filter() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p1 = make_params(
            &entries,
            "Tagged",
            Some(r#"{"vendor":"AWS"}"#),
            "2024-01-01",
        )?;
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&entries, "Untagged", None, "2024-01-02")?;
        assert!(post_fixture(&db, &p2).is_ok());

        let lp = ListTransactionParams {
            metadata_like: Some("AWS"),
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "Tagged");
        Ok(())
    }

    #[test]
    fn list_transactions_with_direction_filter() -> TestResult {
        let db = setup()?;
        Granted::<Admin>::with_db(&db, &fixture_actor("fixture"), |grant| {
            create_account(
                grant,
                &CreateAccountParams {
                    company_slug: &"acme".parse()?,
                    code: "5000",
                    name: "Expenses",
                    account_type: beankeeper::types::AccountType::Expense,
                    default_tax_category: None,
                },
            )
        })?;

        let entries = sample_entries()?;
        let p1 = make_params(&entries, "Sale", None, "2024-01-01")?;
        assert!(post_fixture(&db, &p1).is_ok());

        // Filter for transactions where account 1000 has a debit entry
        let lp = ListTransactionParams {
            account_filter: Some("1000"),
            direction_filter: Some(DebitOrCredit::Debit),
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);

        // Filter for transactions where account 1000 has a credit entry (none)
        let lp2 = ListTransactionParams {
            account_filter: Some("1000"),
            direction_filter: Some(DebitOrCredit::Credit),
            limit: 100,
            ..Default::default()
        };
        let list2 = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp2)?;
        assert_eq!(list2.len(), 0);
        Ok(())
    }

    #[test]
    fn count_transactions_returns_count() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p1 = make_params(&entries, "First", None, "2024-01-01")?;
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&entries, "Second", None, "2024-01-02")?;
        assert!(post_fixture(&db, &p2).is_ok());
        let p3 = make_params(&entries, "Third", None, "2024-01-03")?;
        assert!(post_fixture(&db, &p3).is_ok());

        let lp = ListTransactionParams::default();
        let count = count_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(count, 3);

        let lp2 = ListTransactionParams {
            from_date: NaiveDate::from_ymd_opt(2024, 1, 2),
            ..Default::default()
        };
        let count2 = count_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp2)?;
        assert_eq!(count2, 2);
        Ok(())
    }

    #[test]
    fn list_transactions_combined_filters() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p1 = make_params(&entries, "AWS January", None, "2024-01-15")?;
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&entries, "AWS February", None, "2024-02-15")?;
        assert!(post_fixture(&db, &p2).is_ok());
        let p3 = make_params(&entries, "Office supplies", None, "2024-01-20")?;
        assert!(post_fixture(&db, &p3).is_ok());

        // Combine description + date range
        let lp = ListTransactionParams {
            description_like: Some("AWS"),
            from_date: NaiveDate::from_ymd_opt(2024, 2, 1),
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "AWS February");
        Ok(())
    }

    #[test]
    fn list_transactions_with_tax_category_filter() -> TestResult {
        let db = setup()?;
        let entries_with_tax = vec![
            PostEntryParams {
                account_code: "1000".into(),
                direction: beankeeper::types::DebitOrCredit::Debit,
                amount: 5000_i64.try_into()?,
                memo: None,
                tax_category: Some("sched-c:24b".into()),
            },
            PostEntryParams {
                account_code: "4000".into(),
                direction: beankeeper::types::DebitOrCredit::Credit,
                amount: 5000_i64.try_into()?,
                memo: None,
                tax_category: None,
            },
        ];
        let entries_no_tax = sample_entries()?;

        let p1 = make_params(&entries_with_tax, "Taxed", None, "2024-01-01")?;
        assert!(post_fixture(&db, &p1).is_ok());
        let p2 = make_params(&entries_no_tax, "Untaxed", None, "2024-01-02")?;
        assert!(post_fixture(&db, &p2).is_ok());

        let lp = ListTransactionParams {
            tax_category_filter: Some("sched-c:24b"),
            limit: 100,
            ..Default::default()
        };
        let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].description, "Taxed");
        Ok(())
    }

    #[test]
    fn post_transaction_wraps_plain_text_metadata() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let p = make_params(&entries, "Memo", Some("open:1000"), "2024-01-15")?;
        let PostResult::Created(id) = post_fixture(&db, &p)? else {
            return Err("expected Created".into());
        };
        let (txn, _) = get_transaction(
            &crate::db::companies::Company::bind(db.read(), "acme".parse()?)?,
            id,
        )?;
        assert_eq!(txn.metadata.as_deref(), Some(r#"{"memo":"open:1000"}"#));
        Ok(())
    }

    #[test]
    fn find_orphaned_correlations_tolerates_non_json_metadata() -> TestResult {
        let db = setup()?;
        // Bypass normalization to simulate rows written before schema v9.
        for meta in ["open:1000", "[1,2]", "", r#"{"correlate":42}"#] {
            db.conn().execute(
                "INSERT INTO transactions (company_slug, description, metadata, date) \
                     VALUES ('acme', 'raw', ?1, '2024-01-01')",
                params![meta],
            )?;
        }
        let orphans = find_orphaned_correlations(db.read(), AllCompanies)?;
        assert_eq!(orphans.len(), 1);
        assert_eq!(orphans[0].partner_id, 42);
        Ok(())
    }

    #[test]
    fn list_transactions_with_meta_eq_filter() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let metas = [
            r#"{"vendor":"AWS","qty":3}"#,
            r#"{"vendor":"aws"}"#,
            r#"{"memo":"vendor=AWS"}"#,
        ];
        for m in metas {
            let p = make_params(&entries, m, Some(m), "2024-01-01")?;
            assert!(post_fixture(&db, &p).is_ok());
        }
        // A pre-v9 free-text row must not break the json_extract filter.
        db.conn().execute(
            "INSERT INTO transactions (company_slug, description, metadata, date) \
                 VALUES ('acme', 'raw', 'vendor AWS', '2024-01-01')",
            [],
        )?;

        let check = |pairs: &[(&str, &str)], expected: usize| -> TestResult {
            let owned: Vec<metadata_filter::MetadataFilter> = pairs
                .iter()
                .map(|(k, v)| metadata_filter::MetadataFilter {
                    key: (*k).to_string(),
                    value: (*v).to_string(),
                })
                .collect();
            let lp = ListTransactionParams {
                meta_eq: &owned,
                ..Default::default()
            };
            let list = list_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
            assert_eq!(list.len(), expected, "filters {pairs:?}");
            assert_eq!(
                count_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?,
                i64::try_from(expected)?
            );
            Ok(())
        };
        check(&[("vendor", "AWS")], 1)?;
        check(&[("vendor", "AWS"), ("qty", "3")], 1)?;
        check(&[("vendor", "aws"), ("qty", "3")], 0)?;
        check(&[("qty", "3.0")], 0)?;
        check(&[("memo", "vendor=AWS")], 1)?;
        check(&[("missing", "")], 0)?;
        Ok(())
    }

    #[test]
    fn post_transaction_skip_conflict() -> TestResult {
        let db = setup()?;
        let entries = sample_entries()?;
        let mut p1 = make_params(&entries, "First", None, "2024-01-01")?;
        p1.reference = Some("REF-1");
        let res1 = post_fixture(&db, &p1)?;
        let PostResult::Created(id1) = res1 else {
            return Err("expected Created".into());
        };

        let retry = PostTransactionParams {
            on_conflict: ConflictStrategy::Skip,
            ..p1
        };
        let res2 = post_fixture(&db, &retry)?;
        assert_eq!(res2, PostResult::Skipped(id1));
        let changed = PostTransactionParams {
            description: "Different description",
            ..retry
        };
        assert!(matches!(
            post_fixture(&db, &changed),
            Err(CliError::ReferenceConflict(_))
        ));

        // Verify only one transaction exists
        let lp = ListTransactionParams::default();
        let count = count_transactions(&Company::bind(db.read(), "acme".parse()?)?, &lp)?;
        assert_eq!(count, 1);
        Ok(())
    }
}
