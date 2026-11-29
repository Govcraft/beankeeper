//! `bk report aging` -- receivables / payables aging report (issue #26).
//!
//! # Model and assumptions
//!
//! The ledger has **no invoice or due-date model**. The aging report therefore
//! works from the raw entries posted to each aged account:
//!
//! - For an **asset** account (receivables) a transaction whose net effect on
//!   the account is a debit is a *charge*; a net credit is a *settlement*.
//! - For a **liability** account (payables) a net credit is a *charge*; a net
//!   debit is a *settlement*.
//!
//! Entries are netted per transaction. Transactions are processed in
//! `(date, charges before settlements, id)` order. Settlements are matched to
//! charges by one of two methods ([`MatchMethod`]):
//!
//! - **Specific identification** (default, issue #386): a settlement linked
//!   to a charge is applied to that charge first; any excess, and unlinked
//!   settlements, fall back to FIFO. Broken links are reported as
//!   [`UnmatchedLink`]s and the settlement is applied FIFO. Books without
//!   links therefore age exactly as under FIFO.
//! - **FIFO**: every settlement is applied to the oldest open charges and
//!   links are ignored.
//!
//! # Link sources (issue #386)
//!
//! A settlement links to a charge through a typed payment link
//! (`txn link SETTLEMENT CHARGE --kind payment`, [`PaymentLinks`]) or its
//! metadata (key `applies_to` by default, [`LinkSpec`]). Both get the same
//! checks and unmatched reasons. When a settlement has payment links they are
//! used; a metadata link that names other transactions is reported as
//! [`UnmatchedReason::DisagreesWithPaymentLink`] ([`Movement::match_links`]).
//!
//! # Matching summary (issue #386)
//!
//! Every amount applied to a charge is recorded as an [`Application`], by
//! link or by FIFO (including unapplied credit that a later charge consumes).
//! Open items list their applications, and [`MatchingSummary`] counts the
//! settlements and totals the amounts applied each way, so a reader can see
//! how much of the result rests on the oldest-first assumption. A settlement
//! applied partly by link and partly by FIFO counts once in each.
//!
//! # Link resolution (issue #387)
//!
//! A link value is one target or an array of targets, applied in order. Each
//! target resolves against every posted transaction in the company
//! ([`find_link_target`], [`LinkTarget::resolve_with`]):
//!
//! - A string resolves first to the transaction whose reference equals it
//!   exactly ([`LinkResolution::Reference`]), including `#`-prefixed strings
//!   such as `"#122"`.
//! - Otherwise `"txn:<id>"` (prefix in any case, a positive integer without
//!   sign or leading zeros) or a JSON positive integer is a transaction id
//!   ([`LinkResolution::ExplicitId`]). New references may not start with
//!   `txn:` ([`super::reference::check_new`]), so only a reference stored
//!   before that rule can take precedence. Any other `txn:` string that
//!   matches no reference is invalid ([`LinkTarget::Reserved`]).
//! - Otherwise a canonical positive integer string (`"122"`, never `"0122"`)
//!   is used as a transaction id ([`LinkResolution::IntegerFallback`]).
//!   Prefer `txn:<id>` or the charge's reference: invoice numbers look
//!   exactly like this fallback.
//!
//! Every unmatched link names the transaction it resolved to, if any, with
//! how it was resolved ([`ResolvedLink`]). Writing the `applies_to` key
//! (posting or import) reports what the value resolves to now ([`LinkNote`]),
//! without rejecting the write; a dry-run import names a row of its own batch
//! by position and reference, and a caller without read access sees only how
//! each target resolved. Settlement-mode reconciliation and the summary's
//! aged-balance attention items use the same rules.
//!
//! A settlement larger than the open charges becomes an *unapplied credit*,
//! which is consumed by later charges before they open. Credit-side entries
//! on a receivable (credit notes, write-offs, reversals) are settlements like
//! payments; debit-side entries (refunds paid out, chargebacks) are charges.
//! Payables mirror this. Each charge's remaining open amount is aged from its
//! **transaction date** (`as_of - date`, in days) and placed into a bucket.
//!
//! The invariant `total_open - unapplied_credit == account balance` (in the
//! account's normal direction, as of the date, for the selected currency)
//! always holds, and at most one of the two is non-zero per counterparty.
//!
//! With `--group-by-metadata <key>` the transaction metadata is parsed
//! leniently as JSON; when it is an object holding a string or number under
//! `key` that value is the counterparty, otherwise the counterparty is
//! [`UNASSIGNED`]. Matching runs independently per counterparty.
//!
//! # Several accounts (issue #29)
//!
//! `--account` is repeatable, and `--include-children` adds every account
//! whose code starts with an account's [`child_prefix`] (its code minus
//! trailing zeros). Every selected account is aged on its own, exactly as in a
//! single-account run, so the combined totals are the sums of the
//! single-account totals and a settlement link never resolves to another
//! account (it is reported as [`UnmatchedReason::OtherAccount`]). All
//! accounts must share one [`AgingKind`] ([`common_kind`]). The
//! [`MultiAgingReport`] keeps the per-account reports and also merges each
//! counterparty's groups across accounts ([`combine`]).
//!
//! # Metadata filter (issue #30)
//!
//! With `--filter-metadata`, matching still runs on every movement; only then
//! are the open items restricted to charges whose metadata matches
//! ([`restrict_to_charges`]). A filtered charge therefore keeps its original
//! age and shows what is still open after every settlement applied to it.
//! Unapplied credit cannot be attributed to a charge and is not shown.

use super::report::{AccountSelector, ChartRequest, ReportOutput, ReportPresentation};
use crate::db::companies::Company;
use crate::db::ids::TransactionId;
use crate::operation::Operation;
use crate::request::NonEmpty;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::num::NonZeroU32;

use beankeeper::types::{Amount, Currency, Money};
use chrono::NaiveDate;
use comfy_table::modifiers::UTF8_ROUND_CORNERS;
use comfy_table::presets::UTF8_FULL;
use comfy_table::{Cell, CellAlignment, ContentArrangement, Table};
use rusqlite::{OptionalExtension, params, params_from_iter};
use serde::Serialize;
use serde_json::Value;

use crate::cli::{AgingMethodArg, Cli, OutputFormat};
use crate::db;
use crate::db::amounts::PositiveMinorUnits;
use crate::db::connection::{Db, ReadConn};
use crate::db::metadata_filter::{self, MetadataFilter};
use crate::error::CliError;
use crate::output::amounts::{MoneyField, format_minor_grouped};

/// Counterparty label used when metadata does not carry the grouping key
/// (missing key, non-JSON or non-object metadata, or an unsupported value).
pub const UNASSIGNED: &str = "(unassigned)";

/// Default metadata key linking a settlement to the charge it pays.
pub const DEFAULT_LINK_KEY: &str = "applies_to";

/// Display label for the single group when no grouping is requested.
const ALL_LABEL: &str = "(all)";

/// Options for `bk report aging`.
#[derive(Debug, Clone, Copy)]
pub struct AgingOptions<'a> {
    /// Account codes to age (at least one).
    pub accounts: &'a [String],
    /// Also age every child of each account (see [`child_prefix`]).
    pub include_children: bool,
    /// As-of date (`YYYY-MM-DD`); defaults to today.
    pub as_of: Option<NaiveDate>,
    /// Comma-separated ascending bucket bounds in days.
    pub buckets: &'a str,
    /// Optional metadata key to group by.
    pub group_by_metadata: Option<&'a str>,
    /// Optional currency filter.
    pub currency: Option<Currency>,
    /// Settlement matching method.
    pub method: MatchMethod,
    /// Metadata key holding settlement links (specific method only).
    pub link_key: Option<&'a str>,
    /// List individual open charges in table and CSV output.
    pub detail: bool,
    /// Combine counterparty rows across accounts in table and CSV output.
    pub group_across_accounts: bool,
    /// `KEY=VALUE` filters selecting which open charges are shown.
    pub filter_metadata: &'a [String],
}

// ---------------------------------------------------------------------------
// Pure model
// ---------------------------------------------------------------------------

/// Whether the aged account is a receivable (asset) or payable (liability).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgingKind {
    /// Asset account: charges are debits, settlements are credits.
    Receivable,
    /// Liability account: charges are credits, settlements are debits.
    Payable,
}

impl AgingKind {
    /// Map a lowercase account type to an aging kind.
    #[must_use]
    pub fn from_account_type(account_type: beankeeper::types::AccountType) -> Option<Self> {
        match account_type {
            beankeeper::types::AccountType::Asset => Some(Self::Receivable),
            beankeeper::types::AccountType::Liability => Some(Self::Payable),
            beankeeper::types::AccountType::Equity
            | beankeeper::types::AccountType::Revenue
            | beankeeper::types::AccountType::Expense => None,
        }
    }

    /// Signed charge amount for a transaction's debit/credit totals.
    ///
    /// # Errors
    /// Returns validation if the difference exceeds the supported range.
    pub fn charge_amount(
        self,
        debit_total: Amount,
        credit_total: Amount,
    ) -> Result<Amount, CliError> {
        let (charge, settlement) = match self {
            Self::Receivable => (debit_total, credit_total),
            Self::Payable => (credit_total, debit_total),
        };
        charge.checked_sub(settlement).ok_or_else(aging_overflow)
    }

    fn title(self) -> &'static str {
        match self {
            Self::Receivable => "Receivables Aging",
            Self::Payable => "Payables Aging",
        }
    }

    fn net_credit_note(self) -> &'static str {
        match self {
            Self::Receivable => {
                "CR = net credit: settlements exceed the open charges (the customer has \
                 prepaid or overpaid); shown as unapplied credit and a negative net."
            }
            Self::Payable => {
                "CR = net credit: settlements exceed the open charges (we have prepaid \
                 or overpaid the vendor); shown as unapplied credit and a negative net."
            }
        }
    }
}

/// How settlements are matched to charges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MatchMethod {
    /// Apply every settlement to the oldest open charges.
    Fifo,
    /// Apply a linked settlement to its charge first, then FIFO (default).
    #[default]
    Specific,
}

impl From<AgingMethodArg> for MatchMethod {
    fn from(arg: AgingMethodArg) -> Self {
        match arg {
            AgingMethodArg::Fifo => Self::Fifo,
            AgingMethodArg::Specific => Self::Specific,
        }
    }
}

impl MatchMethod {
    fn basis(self) -> &'static str {
        match self {
            Self::Fifo => "fifo-by-transaction-date",
            Self::Specific => "specific-then-fifo-by-transaction-date",
        }
    }
}

/// Prefix of the explicit transaction-ID form of a link string, `txn:<id>`.
///
/// The prefix is matched without regard to ASCII case and is reserved: new
/// transaction references may not start with it
/// ([`super::reference::RESERVED_PREFIX`]). A reference stored before it was
/// reserved still wins when it equals the link string exactly.
pub const EXPLICIT_ID_PREFIX: &str = super::reference::RESERVED_PREFIX;

/// A reference from a settlement to the charge it pays.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum LinkTarget {
    /// The charge's `reference`, given as any other string. Only when no
    /// transaction in the company has this reference and the string is a
    /// canonical positive integer (no sign or leading zeros) is it used as a
    /// transaction id (an *integer fallback*).
    Reference(String),
    /// The charge's transaction id, given as a JSON integer.
    TransactionId(TransactionId),
    /// The charge's transaction id, given as a canonical `txn:<id>` string
    /// (`raw`, trimmed). A stored reference equal to `raw` wins.
    ExplicitId { raw: String, id: TransactionId },
    /// A string with the reserved `txn:` prefix that is not a canonical id.
    /// It resolves only to a stored reference equal to it, and is otherwise
    /// an invalid link.
    Reserved(String),
    /// The target of a typed `payment` link from the settlement.
    PaymentLink(TransactionId),
    /// The issue posting of a typed document a `document allocate` record
    /// applies the settlement to (`document` is the document number).
    Allocation {
        document: String,
        charge: TransactionId,
    },
}

/// Where a settlement's link to a charge comes from, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkSource {
    /// A `document allocate` record applying the settlement to a typed
    /// invoice or bill.
    Allocation,
    /// A `txn link SETTLEMENT CHARGE --kind payment` record.
    PaymentLink,
    /// The settlement's metadata link (`applies_to` by default).
    Metadata,
}

impl LinkSource {
    /// The stable code published in JSON.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Allocation => "allocation",
            Self::PaymentLink => "payment_link",
            Self::Metadata => "metadata",
        }
    }
}

/// How a link target was resolved to a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkResolution {
    /// A transaction has the link string as its reference.
    Reference,
    /// A JSON integer or a `txn:<id>` string named the transaction id.
    ExplicitId,
    /// A digits-only string matched no reference and was used as an id.
    IntegerFallback,
    /// A typed `payment` link named the transaction.
    PaymentLink,
    /// A document allocation named the document's issue posting.
    Allocation,
}

impl LinkResolution {
    /// The stable code published in JSON as `resolved_by`.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Reference => "reference",
            Self::ExplicitId => "explicit_id",
            Self::IntegerFallback => "integer_fallback",
            Self::PaymentLink => "payment_link",
            Self::Allocation => "allocation",
        }
    }

    /// Short phrase used in text output.
    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Reference => "by reference",
            Self::ExplicitId => "by explicit id",
            Self::IntegerFallback => "by integer fallback",
            Self::PaymentLink => "by payment link",
            Self::Allocation => "by document allocation",
        }
    }
}

/// The transaction a link target names, and how it was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub transaction_id: TransactionId,
    pub resolution: LinkResolution,
}

impl LinkTarget {
    /// The link as it appears in metadata (string or number), trimmed.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Reference(s) | Self::ExplicitId { raw: s, .. } | Self::Reserved(s) => {
                Value::String(s.clone())
            }
            Self::TransactionId(id) => Value::from(id.get()),
            Self::PaymentLink(id) => Value::String(format!("{EXPLICIT_ID_PREFIX}{id}")),
            Self::Allocation { document, .. } => Value::String(document.clone()),
        }
    }

    /// Where the link comes from.
    #[must_use]
    pub const fn source(&self) -> LinkSource {
        match self {
            Self::Allocation { .. } => LinkSource::Allocation,
            Self::PaymentLink(_) => LinkSource::PaymentLink,
            Self::Reference(_)
            | Self::TransactionId(_)
            | Self::ExplicitId { .. }
            | Self::Reserved(_) => LinkSource::Metadata,
        }
    }

    /// Parse one string link value (`None` for an empty string).
    ///
    /// A string with the `txn:` prefix (any ASCII case) followed by a
    /// positive integer without sign or leading zeros is an explicit id; any
    /// other `txn:` string is [`LinkTarget::Reserved`]. Everything else is a
    /// reference.
    #[must_use]
    pub fn parse_str(raw: &str) -> Option<Self> {
        let value = raw.trim();
        if value.is_empty() {
            return None;
        }
        let target = if super::reference::is_reserved(value) {
            match canonical_id(&value[EXPLICIT_ID_PREFIX.len()..]) {
                Some(id) => Self::ExplicitId {
                    raw: value.to_string(),
                    id,
                },
                None => Self::Reserved(value.to_string()),
            }
        } else {
            Self::Reference(value.to_string())
        };
        Some(target)
    }

    /// Why a target that names no transaction is not honoured: a reserved
    /// `txn:` string that is not a canonical id is [`UnmatchedReason::Invalid`],
    /// anything else [`UnmatchedReason::NotFound`].
    #[must_use]
    pub const fn unresolved_reason(&self) -> UnmatchedReason {
        match self {
            Self::Reserved(_) => UnmatchedReason::Invalid,
            Self::Reference(_)
            | Self::TransactionId(_)
            | Self::ExplicitId { .. }
            | Self::PaymentLink(_)
            | Self::Allocation { .. } => UnmatchedReason::NotFound,
        }
    }

    /// Apply the resolution rule using the given lookups.
    ///
    /// A string resolves first to the transaction whose reference equals it
    /// exactly. Otherwise a canonical `txn:<id>` (or a JSON integer) resolves
    /// when that transaction exists, and a canonical positive integer string
    /// is tried as an id (integer fallback). A JSON integer is never looked
    /// up as a reference.
    ///
    /// # Errors
    ///
    /// Returns the first lookup error.
    pub fn resolve_with<E>(
        &self,
        by_reference: impl FnOnce(&str) -> Result<Option<TransactionId>, E>,
        exists: impl FnOnce(TransactionId) -> Result<bool, E>,
    ) -> Result<Option<ResolvedTarget>, E> {
        let found = |id, resolution| ResolvedTarget {
            transaction_id: id,
            resolution,
        };
        let (reference, by_id) = match self {
            Self::TransactionId(id) => {
                return Ok(exists(*id)?.then(|| found(*id, LinkResolution::ExplicitId)));
            }
            Self::PaymentLink(id) => {
                return Ok(exists(*id)?.then(|| found(*id, LinkResolution::PaymentLink)));
            }
            Self::Allocation { charge, .. } => {
                return Ok(exists(*charge)?.then(|| found(*charge, LinkResolution::Allocation)));
            }
            Self::ExplicitId { raw, id } => (raw, Some((*id, LinkResolution::ExplicitId))),
            Self::Reserved(raw) => (raw, None),
            Self::Reference(reference) => (
                reference,
                canonical_id(reference).map(|id| (id, LinkResolution::IntegerFallback)),
            ),
        };
        if let Some(id) = by_reference(reference)? {
            return Ok(Some(found(id, LinkResolution::Reference)));
        }
        match by_id {
            Some((id, resolution)) => Ok(exists(id)?.then(|| found(id, resolution))),
            None => Ok(None),
        }
    }
}

/// A positive id written without sign, leading zeros or other characters,
/// that fits the transaction id type.
fn canonical_id(digits: &str) -> Option<TransactionId> {
    let canonical = !digits.is_empty()
        && !digits.starts_with('0')
        && digits.bytes().all(|b| b.is_ascii_digit());
    canonical.then(|| digits.parse().ok()).flatten()
}

/// Resolves link targets to transactions.
pub trait LinkResolver {
    /// The transaction `target` names, if any.
    fn resolve(&self, target: &LinkTarget) -> Option<ResolvedTarget>;
}

/// A settlement's link specification, parsed from its metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LinkSpec {
    /// No link (key absent, null, empty array, or metadata not an object).
    #[default]
    None,
    /// One or more targets, applied in order.
    Targets(Vec<LinkTarget>),
    /// The key is present but its value is not a non-empty string, a positive
    /// integer, or an array of those, or it is a malformed `txn:` string.
    Invalid(Value),
}

impl LinkSpec {
    /// The targets of a valid link (empty for no link or an invalid one).
    #[must_use]
    pub fn targets(&self) -> &[LinkTarget] {
        match self {
            Self::Targets(targets) => targets,
            Self::None | Self::Invalid(_) => &[],
        }
    }

    /// The link value as written (canonical form for `txn:` ids); `None`
    /// when there is no link.
    #[must_use]
    pub fn value(&self) -> Option<Value> {
        match self {
            Self::None => None,
            Self::Invalid(raw) => Some(raw.clone()),
            Self::Targets(targets) => Some(match targets.as_slice() {
                [one] => one.to_json(),
                many => Value::Array(many.iter().map(LinkTarget::to_json).collect()),
            }),
        }
    }
}

/// Settlement links recorded with `txn link SETTLEMENT CHARGE --kind payment`.
///
/// A link counts at an as-of date when the audit receipt that created it is
/// dated (UTC) on or before that date; a link recorded later is kept apart
/// so a report for a past date says why it was not used
/// ([`UnmatchedReason::LinkAfterAsOf`]). An undone link no longer counts at
/// any date. Each settlement's charges are kept in the order the links were
/// created, and each target's sources too, so a link recorded the wrong way
/// round (charge to settlement) can be reported
/// ([`UnmatchedReason::ReversedDirection`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PaymentLinks {
    by_source: HashMap<TransactionId, Vec<TransactionId>>,
    by_target: HashMap<TransactionId, Vec<TransactionId>>,
    later: HashMap<TransactionId, Vec<TransactionId>>,
}

impl PaymentLinks {
    /// The company's active payment links, split at `as_of` by the date of
    /// their creation receipt (`None` counts every active link).
    ///
    /// # Errors
    ///
    /// Returns database errors.
    pub fn load(
        conn: ReadConn<'_>,
        company: &str,
        as_of: Option<NaiveDate>,
    ) -> Result<Self, CliError> {
        let mut stmt = conn.prepare_cached(
            "SELECT link.source_id, link.target_id, receipt.changed_at \
             FROM active_transaction_links link \
             JOIN audit_log receipt ON receipt.id = link.receipt \
             WHERE link.company_slug = ?1 AND link.link_kind = 'payment' \
             ORDER BY link.receipt",
        )?;
        let rows = stmt.query_map(params![company], |row| {
            Ok((
                row.get::<_, TransactionId>(0)?,
                row.get::<_, TransactionId>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut links = Self::default();
        for row in rows {
            let (source, target, created) = row?;
            let created = created.and_then(|at| recorded_on(&at, &chrono::Local));
            links.insert(source, target, created_after(created, as_of));
        }
        Ok(links)
    }

    fn insert(&mut self, source: TransactionId, target: TransactionId, later: bool) {
        if later {
            self.later.entry(source).or_default().push(target);
        } else {
            self.by_source.entry(source).or_default().push(target);
            self.by_target.entry(target).or_default().push(source);
        }
    }

    /// The charges a settlement's payment links name, in order.
    #[must_use]
    pub fn targets(&self, settlement: TransactionId) -> &[TransactionId] {
        self.by_source.get(&settlement).map_or(&[], Vec::as_slice)
    }

    /// Links from `settlement` recorded after the as-of date.
    #[must_use]
    pub fn later_targets(&self, settlement: TransactionId) -> &[TransactionId] {
        self.later.get(&settlement).map_or(&[], Vec::as_slice)
    }

    /// The sources of the links that point at `transaction`.
    #[must_use]
    pub fn sources(&self, transaction: TransactionId) -> &[TransactionId] {
        self.by_target.get(&transaction).map_or(&[], Vec::as_slice)
    }

    /// Links recorded after the as-of date (`(source, target)` pairs), for
    /// tests that model a past as-of without a database.
    #[must_use]
    pub fn with_later(
        mut self,
        pairs: impl IntoIterator<Item = (TransactionId, TransactionId)>,
    ) -> Self {
        for (source, target) in pairs {
            self.insert(source, target, true);
        }
        self
    }
}

/// The calendar day, in `zone`, on which an audit receipt was recorded.
///
/// Receipts are stamped in UTC (`YYYY-MM-DD HH:MM:SS`), while transaction
/// dates and the as-of date are the owner's local calendar days. A link
/// recorded at 19:00 in UTC-6 belongs to that local day, not to the next UTC
/// day. `None` when the timestamp cannot be read.
fn recorded_on<Tz: chrono::TimeZone>(changed_at: &str, zone: &Tz) -> Option<NaiveDate> {
    let utc = chrono::NaiveDateTime::parse_from_str(changed_at, "%Y-%m-%d %H:%M:%S").ok()?;
    Some(zone.from_utc_datetime(&utc).naive_local().date())
}

/// Whether a link created on `created` is recorded after `as_of`. A link
/// whose creation date is unknown counts at every date.
fn created_after(created: Option<NaiveDate>, as_of: Option<NaiveDate>) -> bool {
    matches!((created, as_of), (Some(created), Some(as_of)) if created > as_of)
}

impl FromIterator<(TransactionId, TransactionId)> for PaymentLinks {
    fn from_iter<I: IntoIterator<Item = (TransactionId, TransactionId)>>(pairs: I) -> Self {
        let mut links = Self::default();
        for (settlement, charge) in pairs {
            links.insert(settlement, charge, false);
        }
        links
    }
}

/// Whether a document allocation applies at the report's as-of date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocationStatus {
    /// Effective on or before the as-of date and not revoked by then.
    Active,
    /// Effective only after the as-of date.
    AfterAsOf,
    /// Revoked on or before the as-of date.
    Reversed,
}

/// A `document allocate` record: part of a settlement applied to the issue
/// posting of a typed invoice or bill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Allocation {
    /// The allocation id.
    pub id: String,
    /// The document id.
    pub document_id: String,
    /// The document number (the `link` shown for the allocation).
    pub document: String,
    /// The document's issue posting.
    pub charge: TransactionId,
    /// The allocated amount (positive).
    pub amount: i64,
    pub status: AllocationStatus,
}

impl Allocation {
    /// The allocation as a link target.
    #[must_use]
    pub fn target(&self) -> LinkTarget {
        LinkTarget::Allocation {
            document: self.document.clone(),
            charge: self.charge,
        }
    }
}

/// The status of an allocation effective `effective_on` and revoked
/// `reversed_on` at `as_of`.
#[must_use]
pub fn allocation_status(
    effective_on: NaiveDate,
    reversed_on: Option<NaiveDate>,
    as_of: NaiveDate,
) -> AllocationStatus {
    if effective_on > as_of {
        AllocationStatus::AfterAsOf
    } else if reversed_on.is_some_and(|reversed| reversed <= as_of) {
        AllocationStatus::Reversed
    } else {
        AllocationStatus::Active
    }
}

/// A company's document allocations by settlement transaction, in effective
/// order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Allocations(HashMap<TransactionId, Vec<Allocation>>);

impl Allocations {
    /// Every allocation of the company's documents, with its status at
    /// `as_of`. Allocations belong to one company: another company's
    /// allocations are never loaded.
    ///
    /// # Errors
    ///
    /// Returns database errors.
    pub fn load(conn: ReadConn<'_>, company: &str, as_of: NaiveDate) -> Result<Self, CliError> {
        let mut stmt = conn.prepare_cached(
            "SELECT allocation.source_id, allocation.id, allocation.document_id, doc.number, \
                    doc.posting_id, allocation.effective_on, allocation.reversed_on, \
                    allocation.amount_minor \
             FROM document_allocations allocation \
             JOIN book_documents doc ON doc.company_slug = allocation.company_slug \
                  AND doc.id = allocation.document_id \
             WHERE allocation.company_slug = ?1 AND doc.posting_id IS NOT NULL \
             ORDER BY allocation.effective_on, allocation.id",
        )?;
        let rows = stmt.query_map(params![company], |row| {
            let effective_on = db::calendar_date::read(row, 5)?;
            let reversed_on: Option<String> = row.get(6)?;
            Ok((
                row.get::<_, TransactionId>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, TransactionId>(4)?,
                effective_on,
                reversed_on,
                row.get::<_, i64>(7)?,
            ))
        })?;
        let mut by_source: HashMap<TransactionId, Vec<Allocation>> = HashMap::new();
        for row in rows {
            let (source, id, document_id, document, charge, effective_on, reversed_on, amount) =
                row?;
            let reversed_on = reversed_on
                .map(|raw| {
                    raw.parse::<NaiveDate>().map_err(|e| {
                        CliError::Database(format!("allocation {id} has a bad reversal date: {e}"))
                    })
                })
                .transpose()?;
            by_source.entry(source).or_default().push(Allocation {
                id,
                document_id,
                document,
                charge,
                amount,
                status: allocation_status(effective_on, reversed_on, as_of),
            });
        }
        Ok(Self(by_source))
    }

    /// The allocations of `settlement`, in effective order.
    #[must_use]
    pub fn of(&self, settlement: TransactionId) -> &[Allocation] {
        self.0.get(&settlement).map_or(&[], Vec::as_slice)
    }
}

impl FromIterator<(TransactionId, Allocation)> for Allocations {
    fn from_iter<I: IntoIterator<Item = (TransactionId, Allocation)>>(pairs: I) -> Self {
        let mut by_source: HashMap<TransactionId, Vec<Allocation>> = HashMap::new();
        for (settlement, allocation) in pairs {
            by_source.entry(settlement).or_default().push(allocation);
        }
        Self(by_source)
    }
}

/// Each transaction reversed by `txn reverse` (or a posting undo) paired
/// with its reversal, both ways round.
///
/// A reversal mirrors every entry of its original, so on any account the
/// two nets cancel exactly. Aging drops both when both are dated on or
/// before the as-of date: the charge (or settlement) never happened. A
/// reversal dated after the as-of date leaves the original standing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reversals(HashMap<TransactionId, TransactionId>);

impl Reversals {
    /// Every reversal pair of `company`.
    ///
    /// # Errors
    ///
    /// Returns database errors.
    pub fn load(conn: ReadConn<'_>, company: &str) -> Result<Self, CliError> {
        Ok(db::audit::reversal_pairs(conn, company)?
            .into_iter()
            .collect())
    }

    /// The members of `present` whose original or reversal is also present:
    /// the pairs that cancel out among these transactions.
    #[must_use]
    pub fn cancelled(&self, present: &HashSet<TransactionId>) -> HashSet<TransactionId> {
        present
            .iter()
            .copied()
            .filter(|id| self.0.get(id).is_some_and(|other| present.contains(other)))
            .collect()
    }
}

impl FromIterator<(TransactionId, TransactionId)> for Reversals {
    /// From `(original, reversal)` pairs.
    fn from_iter<I: IntoIterator<Item = (TransactionId, TransactionId)>>(pairs: I) -> Self {
        let mut partner = HashMap::new();
        for (original, reversal) in pairs {
            partner.insert(original, reversal);
            partner.insert(reversal, original);
        }
        Self(partner)
    }
}

/// A link that was not honoured, before it is tied to a settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkProblem {
    /// The link as written (see [`UnmatchedLink::link`]).
    pub link: Value,
    pub target: Option<LinkTarget>,
    pub resolved: Option<ResolvedTarget>,
    pub reason: UnmatchedReason,
    /// The allocation, for an allocation problem.
    pub allocation: Option<Allocation>,
}

impl LinkProblem {
    fn of(target: LinkTarget, resolved: Option<ResolvedTarget>, reason: UnmatchedReason) -> Self {
        Self {
            link: target.to_json(),
            target: Some(target),
            resolved,
            reason,
            allocation: None,
        }
    }

    /// A metadata link reported as a whole (`target` is `None`).
    const fn whole(link: Value, reason: UnmatchedReason) -> Self {
        Self {
            link,
            target: None,
            resolved: None,
            reason,
            allocation: None,
        }
    }

    const fn invalid(link: Value) -> Self {
        Self::whole(link, UnmatchedReason::Invalid)
    }
}

/// What a metadata link next to applied payment links (to the charges
/// `applied`) reports: nothing when absent or naming exactly those charges,
/// [`UnmatchedReason::Invalid`] when invalid, else
/// [`UnmatchedReason::DisagreesWithPaymentLink`].
fn metadata_beside_payment(
    metadata: &LinkSpec,
    applied: &BTreeSet<TransactionId>,
    resolver: &dyn LinkResolver,
) -> Option<LinkProblem> {
    match metadata {
        LinkSpec::None => None,
        LinkSpec::Invalid(raw) => Some(LinkProblem::invalid(raw.clone())),
        LinkSpec::Targets(targets) => {
            let named: Option<BTreeSet<TransactionId>> = targets
                .iter()
                .map(|t| resolver.resolve(t).map(|r| r.transaction_id))
                .collect();
            if named.as_ref() == Some(applied) {
                return None;
            }
            metadata
                .value()
                .map(|value| LinkProblem::whole(value, UnmatchedReason::DisagreesWithPaymentLink))
        }
    }
}

/// The payment and metadata links a settlement's unallocated amount
/// follows ([`Movement::plan_links`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkPlan {
    /// Every link considered, in order: a usable charge to apply, or why
    /// the link is not honoured.
    pub entries: Vec<PlanEntry>,
    /// The source the usable charges come from (`None` when there are none).
    pub used: Option<LinkSource>,
}

/// One link of a [`LinkPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanEntry {
    /// Apply to this charge.
    Apply(LinkTarget, ResolvedCharge),
    /// Not honoured.
    Problem(LinkProblem),
}

impl LinkPlan {
    fn push_problem(&mut self, problem: LinkProblem) {
        self.entries.push(PlanEntry::Problem(problem));
    }

    fn has_apply(entries: &[PlanEntry]) -> bool {
        entries.iter().any(|e| matches!(e, PlanEntry::Apply(..)))
    }
}

/// Checks a resolved link against the account: `Ok` for an earlier charge in
/// the same group, otherwise why not.
pub type ChargeCheck<'a> = dyn Fn(ResolvedTarget) -> Result<ResolvedCharge, UnmatchedReason> + 'a;

#[derive(Debug, Clone, PartialEq, Eq)]
struct SettlementLinks {
    metadata: LinkSpec,
    /// Charges named by typed `payment` links counted at the as-of date.
    payment: Vec<TransactionId>,
    /// Charges named by payment links recorded after the as-of date.
    later: Vec<TransactionId>,
    /// Sources of payment links that point at this settlement.
    reversed_from: Vec<TransactionId>,
    /// Document allocations of this settlement.
    allocations: Vec<Allocation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AgedMovement {
    Charge(PositiveMinorUnits),
    Settlement {
        amount: PositiveMinorUnits,
        links: Box<SettlementLinks>,
    },
    /// Occupies a linkable transaction identity without opening or closing a charge.
    Neutral,
}

/// One transaction's net effect on the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Movement {
    pub transaction_id: TransactionId,
    pub date: NaiveDate,
    pub description: String,
    pub reference: Option<String>,
    kind: AgedMovement,
}

impl Movement {
    /// Classifies the account-normal net amount and retains links on settlements.
    ///
    /// # Errors
    ///
    /// Returns [`CliError::Validation`] when the settlement magnitude exceeds the supported amount.
    pub fn new(
        transaction_id: TransactionId,
        date: NaiveDate,
        description: String,
        reference: Option<String>,
        amount: Amount,
        links: LinkSpec,
    ) -> Result<Self, CliError> {
        let kind = if amount == Amount::ZERO {
            AgedMovement::Neutral
        } else {
            let magnitude = amount.checked_abs().ok_or_else(aging_overflow)?;
            let magnitude =
                PositiveMinorUnits::try_from(magnitude).map_err(|_| aging_overflow())?;
            if amount > Amount::ZERO {
                AgedMovement::Charge(magnitude)
            } else {
                AgedMovement::Settlement {
                    amount: magnitude,
                    links: Box::new(SettlementLinks {
                        metadata: links,
                        payment: Vec::new(),
                        later: Vec::new(),
                        reversed_from: Vec::new(),
                        allocations: Vec::new(),
                    }),
                }
            }
        };
        Ok(Self {
            transaction_id,
            date,
            description,
            reference,
            kind,
        })
    }

    fn signed_amount(&self) -> i64 {
        match self.kind {
            AgedMovement::Charge(amount) => amount.minor_units(),
            AgedMovement::Settlement { amount, .. } => -amount.minor_units(),
            AgedMovement::Neutral => 0,
        }
    }

    pub(super) const fn is_charge(&self) -> bool {
        matches!(self.kind, AgedMovement::Charge(_))
    }

    pub(super) fn settlement(&self) -> Option<(i64, &LinkSpec)> {
        match &self.kind {
            AgedMovement::Settlement { amount, links } => {
                Some((amount.minor_units(), &links.metadata))
            }
            AgedMovement::Charge(_) | AgedMovement::Neutral => None,
        }
    }

    fn settlement_links(&self) -> Option<&SettlementLinks> {
        match &self.kind {
            AgedMovement::Settlement { links, .. } => Some(links),
            AgedMovement::Charge(_) | AgedMovement::Neutral => None,
        }
    }

    /// The link specification of a settlement (`None` for other movements).
    #[must_use]
    pub fn links(&self) -> Option<&LinkSpec> {
        self.settlement().map(|(_, links)| links)
    }

    /// Attach this settlement's typed payment links, those recorded after the
    /// as-of date, and the links that point at it (no effect on other
    /// movements).
    #[must_use]
    pub fn with_payment_links(mut self, links: &PaymentLinks) -> Self {
        let id = self.transaction_id;
        if let AgedMovement::Settlement { links: own, .. } = &mut self.kind {
            own.payment = links.targets(id).to_vec();
            own.later = links.later_targets(id).to_vec();
            own.reversed_from = links.sources(id).to_vec();
        }
        self
    }

    /// Attach this settlement's document allocations (no effect on other
    /// movements).
    #[must_use]
    pub fn with_allocations(mut self, allocations: &Allocations) -> Self {
        let id = self.transaction_id;
        if let AgedMovement::Settlement { links, .. } = &mut self.kind {
            links.allocations = allocations.of(id).to_vec();
        }
        self
    }

    /// The charges this settlement's typed payment links name.
    #[must_use]
    pub fn payment_links(&self) -> &[TransactionId] {
        self.settlement_links().map_or(&[], |l| &l.payment)
    }

    /// This settlement's document allocations.
    #[must_use]
    pub fn allocations(&self) -> &[Allocation] {
        self.settlement_links().map_or(&[], |l| &l.allocations)
    }

    /// Every link target this settlement carries, from every source.
    pub fn link_targets(&self) -> impl Iterator<Item = LinkTarget> + '_ {
        let links = self.settlement_links();
        let metadata = links.map(|l| l.metadata.targets()).unwrap_or_default();
        let payment = links.map_or(&[][..], |l| l.payment.as_slice());
        let later = links.map_or(&[][..], |l| l.later.as_slice());
        let reversed = links.map_or(&[][..], |l| l.reversed_from.as_slice());
        metadata
            .iter()
            .cloned()
            .chain(
                payment
                    .iter()
                    .chain(later)
                    .chain(reversed)
                    .map(|&id| LinkTarget::PaymentLink(id)),
            )
            .chain(self.allocations().iter().map(Allocation::target))
    }

    /// The links this settlement's unallocated amount follows.
    ///
    /// Payment links win, but only for the targets they validly resolve to:
    /// when at least one payment link names a usable charge, those charges
    /// are applied, every broken payment link is reported with its own
    /// reason, and a metadata link that names other transactions is reported
    /// as [`UnmatchedReason::DisagreesWithPaymentLink`] (an invalid one as
    /// [`UnmatchedReason::Invalid`]). When no payment link is usable, each is
    /// reported and the metadata link applies as if there were none.
    ///
    /// Payment links recorded after the as-of date are reported as
    /// [`UnmatchedReason::LinkAfterAsOf`], and a payment link pointing at
    /// this settlement from a charge (`is_charge`) as
    /// [`UnmatchedReason::ReversedDirection`]; neither applies.
    #[must_use]
    pub fn plan_links(
        &self,
        resolver: &dyn LinkResolver,
        check: &ChargeCheck<'_>,
        is_charge: &dyn Fn(TransactionId) -> bool,
    ) -> LinkPlan {
        let Some(links) = self.settlement_links() else {
            return LinkPlan::default();
        };
        let evaluate = |target: LinkTarget| {
            let found = resolver.resolve(&target);
            match found.map_or(Err(target.unresolved_reason()), check) {
                Ok(charge) => PlanEntry::Apply(target, charge),
                Err(reason) => PlanEntry::Problem(LinkProblem::of(target, found, reason)),
            }
        };
        let flagged = |id: TransactionId, reason| {
            let target = LinkTarget::PaymentLink(id);
            let found = resolver.resolve(&target);
            LinkProblem::of(target, found, reason)
        };
        let mut plan = LinkPlan::default();
        for &id in links.reversed_from.iter().filter(|&&id| is_charge(id)) {
            plan.push_problem(flagged(id, UnmatchedReason::ReversedDirection));
        }
        for &id in &links.later {
            plan.push_problem(flagged(id, UnmatchedReason::LinkAfterAsOf));
        }
        let payment: Vec<PlanEntry> = links
            .payment
            .iter()
            .map(|&id| evaluate(LinkTarget::PaymentLink(id)))
            .collect();
        if LinkPlan::has_apply(&payment) {
            let applied: BTreeSet<TransactionId> = payment
                .iter()
                .filter_map(|e| match e {
                    PlanEntry::Apply(_, charge) => Some(charge.transaction_id),
                    PlanEntry::Problem(_) => None,
                })
                .collect();
            plan.entries.extend(payment);
            if let Some(problem) = metadata_beside_payment(&links.metadata, &applied, resolver) {
                plan.push_problem(problem);
            }
            plan.used = Some(LinkSource::PaymentLink);
            return plan;
        }
        plan.entries.extend(payment);
        let metadata: Vec<PlanEntry> = match &links.metadata {
            LinkSpec::None => Vec::new(),
            LinkSpec::Invalid(raw) => vec![PlanEntry::Problem(LinkProblem::invalid(raw.clone()))],
            LinkSpec::Targets(targets) => targets.iter().cloned().map(evaluate).collect(),
        };
        if LinkPlan::has_apply(&metadata) {
            plan.used = Some(LinkSource::Metadata);
        }
        plan.entries.extend(metadata);
        plan
    }
}

/// How part of a settlement was applied to a charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppliedBy {
    /// A document allocation applied exactly this amount to the document's
    /// issue posting.
    Allocation,
    /// A payment or metadata link named the charge.
    Link,
    /// Oldest-first, because no usable link covered this amount.
    Fifo,
}

impl AppliedBy {
    const fn code(self) -> &'static str {
        match self {
            Self::Allocation => "allocation",
            Self::Link => "link",
            Self::Fifo => "fifo",
        }
    }
}

/// Part of a settlement applied to a charge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Application {
    pub settlement_transaction_id: TransactionId,
    pub settlement_date: NaiveDate,
    /// The amount applied (positive).
    pub amount: i64,
    pub by: AppliedBy,
}

/// The number of settlements applied one way, and the amount.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchTally {
    pub settlements: usize,
    pub amount: i128,
}

/// How settlements were applied to charges: by document allocation, by
/// link, or by FIFO.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MatchingSummary {
    pub allocated: MatchTally,
    pub linked: MatchTally,
    pub fifo: MatchTally,
}

impl MatchingSummary {
    /// Count the distinct settlements and total the amounts per basis. A
    /// settlement counts once per basis however many charges and accounts
    /// it was applied to.
    pub fn from_applications<'a>(applications: impl IntoIterator<Item = &'a Application>) -> Self {
        let mut seen: HashSet<(TransactionId, AppliedBy)> = HashSet::new();
        let mut summary = Self::default();
        for a in applications {
            let tally = match a.by {
                AppliedBy::Allocation => &mut summary.allocated,
                AppliedBy::Link => &mut summary.linked,
                AppliedBy::Fifo => &mut summary.fifo,
            };
            if seen.insert((a.settlement_transaction_id, a.by)) {
                tally.settlements += 1;
            }
            tally.amount += i128::from(a.amount);
        }
        summary
    }

    /// The total applied by every basis.
    #[must_use]
    pub const fn applied(&self) -> i128 {
        self.allocated.amount + self.linked.amount + self.fifo.amount
    }
}

fn aging_overflow() -> CliError {
    CliError::Validation("aging amount exceeds the supported minor-unit range".to_string())
}

/// A charge with a remaining open amount after settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenItem {
    pub transaction_id: TransactionId,
    pub date: NaiveDate,
    pub description: String,
    pub reference: Option<String>,
    /// The charge's original amount.
    pub original: i64,
    /// The amount still open after settlements.
    pub open: i64,
    /// The settlement amounts applied to this charge: document allocations
    /// first, then the rest in the order they were applied.
    pub applied: Vec<Application>,
}

/// Why a settlement's link was not honoured (the settlement's amount then
/// follows the next link source, or FIFO).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmatchedReason {
    /// No transaction in the company has that reference or id.
    NotFound,
    /// The transaction exists but has no entries on this account in this
    /// currency.
    NotOnAccount,
    /// The transaction is on this account but is not a charge (it is a
    /// settlement or nets to zero).
    NotACharge,
    /// The charge is dated after the settlement (a same-day charge is fine:
    /// charges are processed before settlements within a date).
    ChargeAfterSettlement,
    /// The linked transaction is on this account but dated after `--as-of`.
    AfterAsOf,
    /// The charge belongs to a different counterparty group.
    OtherCounterparty,
    /// The charge is on another of the selected accounts; links resolve
    /// within one account only.
    OtherAccount,
    /// The link value has an unsupported type.
    Invalid,
    /// The settlement's usable payment links name other transactions than
    /// this metadata link; the payment links are used instead.
    DisagreesWithPaymentLink,
    /// A payment link points from a charge to this settlement: it was
    /// recorded the wrong way round and is ignored.
    ReversedDirection,
    /// The payment link was recorded (its audit receipt is dated) after the
    /// as-of date, so it is ignored for this date.
    LinkAfterAsOf,
    /// The document allocation takes effect after the as-of date.
    AllocatedAfterAsOf,
    /// The document allocation was revoked on or before the as-of date.
    AllocationReversed,
    /// The linked charge was reversed (`txn reverse`) on or before the
    /// as-of date, so it is no longer open.
    ChargeReversed,
}

impl UnmatchedReason {
    /// The stable code published in JSON.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NotOnAccount => "not_on_account",
            Self::NotACharge => "not_a_charge",
            Self::ChargeAfterSettlement => "charge_after_settlement",
            Self::AfterAsOf => "after_as_of",
            Self::OtherCounterparty => "other_counterparty",
            Self::OtherAccount => "other_account",
            Self::Invalid => "invalid",
            Self::DisagreesWithPaymentLink => "disagrees_with_payment_link",
            Self::ReversedDirection => "reversed_direction",
            Self::LinkAfterAsOf => "link_after_as_of",
            Self::AllocatedAfterAsOf => "allocated_after_as_of",
            Self::AllocationReversed => "allocation_reversed",
            Self::ChargeReversed => "charge_reversed",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::NotFound => "no transaction has that reference or id",
            Self::NotOnAccount => "that transaction is not on this account/currency",
            Self::NotACharge => "that transaction is not a charge on this account",
            Self::ChargeAfterSettlement => "that charge is dated after the settlement",
            Self::AfterAsOf => "that transaction is dated after the as-of date",
            Self::OtherCounterparty => "that charge belongs to another counterparty",
            Self::OtherAccount => {
                "that charge is on another selected account (links resolve within one account)"
            }
            Self::Invalid => {
                "the link must be a reference string, a `txn:<id>` string, a positive \
                 integer, or an array of these"
            }
            Self::DisagreesWithPaymentLink => {
                "the settlement's payment links (txn link --kind payment) name other \
                 transactions"
            }
            Self::ReversedDirection => {
                "the payment link runs from the charge to the settlement; the source must \
                 be the payment and the target the charge"
            }
            Self::LinkAfterAsOf => "the payment link was recorded after the as-of date",
            Self::AllocatedAfterAsOf => "the allocation takes effect after the as-of date",
            Self::AllocationReversed => "the allocation was revoked on or before the as-of date",
            Self::ChargeReversed => {
                "that charge was reversed (txn reverse) on or before the as-of date"
            }
        }
    }
}

impl Serialize for UnmatchedReason {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.code())
    }
}

/// What a settlement was applied by instead of a link it could not use
/// (`fallback` in JSON).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fallback {
    /// Its other document allocations covered the whole settlement.
    Allocation,
    /// Its usable payment links.
    PaymentLink,
    /// Its usable metadata link targets.
    Metadata,
    /// Oldest-first (or unapplied credit).
    Fifo,
}

impl Fallback {
    const fn code(self) -> &'static str {
        match self {
            Self::Allocation => "allocation",
            Self::PaymentLink => "payment_link",
            Self::Metadata => "metadata",
            Self::Fifo => "fifo",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Self::Allocation => "its other allocations cover it",
            Self::PaymentLink => "its payment links are applied instead",
            Self::Metadata => "its other metadata link targets are applied instead",
            Self::Fifo => "applied FIFO",
        }
    }
}

impl Serialize for Fallback {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.code())
    }
}

/// A settlement link that could not be honoured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnmatchedLink {
    pub settlement_transaction_id: TransactionId,
    pub settlement_date: NaiveDate,
    /// The settlement's full amount (positive).
    pub settlement_amount: i64,
    /// The link value as it appeared in metadata, `"txn:<id>"` for a payment
    /// link, or the document number for an allocation.
    pub link: Value,
    /// The parsed target (`None` for an invalid or disagreeing metadata link).
    pub target: Option<LinkTarget>,
    /// The transaction the target resolved to (`None` when it names none).
    pub resolved: Option<ResolvedTarget>,
    pub reason: UnmatchedReason,
    /// What the settlement was applied by instead.
    pub fallback: Fallback,
    /// The allocation, for an allocation that was not applied.
    pub allocation: Option<Allocation>,
    /// The settlement's counterparty (filled in by [`build_report`]).
    pub counterparty: Option<String>,
    /// The aged account the settlement is on (filled in per account).
    pub account: Option<String>,
}

impl UnmatchedLink {
    /// Where the link comes from.
    #[must_use]
    pub fn source(&self) -> LinkSource {
        self.target
            .as_ref()
            .map_or(LinkSource::Metadata, LinkTarget::source)
    }
}

/// Result of matching settlements to charges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MatchResult {
    /// Charges with a non-zero open amount, oldest first.
    pub open_items: Vec<OpenItem>,
    /// Settlements in excess of the open charges (non-negative).
    pub unapplied_credit: i128,
    /// Links that could not be honoured (specific method only).
    pub unmatched_links: Vec<UnmatchedLink>,
    /// How every applied amount was matched, fully settled charges included.
    pub matching: MatchingSummary,
    /// Every amount applied to a charge, fully settled charges included.
    pub applications: Vec<ChargeApplication>,
}

/// An application and the charge it was applied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChargeApplication {
    pub charge: TransactionId,
    pub application: Application,
}

impl MatchResult {
    /// Sum of all open amounts.
    #[must_use]
    pub fn total_open(&self) -> i128 {
        self.open_items.iter().map(|i| i128::from(i.open)).sum()
    }
}

/// Processing order: date, then charges before settlements, then id.
///
/// Putting charges first within a date lets a same-day settlement link to its
/// charge. For FIFO this does not change any open amount: a same-day charge
/// is the youngest, so it is settled last either way.
fn sorted_movements(movements: &[Movement]) -> Vec<&Movement> {
    let mut sorted: Vec<&Movement> = movements.iter().collect();
    sorted.sort_by_key(|m| (m.date, !m.is_charge(), m.transaction_id));
    sorted
}

/// Lookup of link targets among a set of movements.
pub(super) struct TargetIndex<'a> {
    by_reference: HashMap<&'a str, &'a Movement>,
    by_id: HashMap<TransactionId, &'a Movement>,
}

/// A usable link target: a charge on the account and its amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedCharge {
    pub transaction_id: TransactionId,
    amount: PositiveMinorUnits,
}

impl ResolvedCharge {
    /// The charge's full amount.
    #[must_use]
    pub fn amount(self) -> i64 {
        self.amount.minor_units()
    }
}

impl<'a> TargetIndex<'a> {
    pub(super) fn new(movements: impl IntoIterator<Item = &'a Movement>) -> Self {
        let mut by_reference = HashMap::new();
        let mut by_id = HashMap::new();
        for movement in movements {
            if let Some(reference) = movement.reference.as_deref() {
                by_reference.entry(reference).or_insert(movement);
            }
            by_id.insert(movement.transaction_id, movement);
        }
        Self {
            by_reference,
            by_id,
        }
    }

    /// The charge `id` names among these movements, whatever its date.
    /// [`UnmatchedReason::NotFound`] means the transaction is not here.
    pub(super) fn charge(&self, id: TransactionId) -> Result<ResolvedCharge, UnmatchedReason> {
        let charge = self
            .by_id
            .get(&id)
            .copied()
            .ok_or(UnmatchedReason::NotFound)?;
        match charge.kind {
            AgedMovement::Charge(amount) => Ok(ResolvedCharge {
                transaction_id: charge.transaction_id,
                amount,
            }),
            AgedMovement::Settlement { .. } | AgedMovement::Neutral => {
                Err(UnmatchedReason::NotACharge)
            }
        }
    }

    /// Whether `id` is a charge among these movements.
    pub(super) fn is_charge(&self, id: TransactionId) -> bool {
        self.by_id.get(&id).is_some_and(|m| m.is_charge())
    }

    /// Check that a resolved link names an earlier charge among these
    /// movements, without applying a settlement or FIFO fallback.
    /// [`UnmatchedReason::NotFound`] means the transaction is not here.
    pub(super) fn check(
        &self,
        resolved: ResolvedTarget,
        settlement: &Movement,
    ) -> Result<ResolvedCharge, UnmatchedReason> {
        let charge = self.charge(resolved.transaction_id)?;
        let dated_after = self
            .by_id
            .get(&charge.transaction_id)
            .is_some_and(|m| m.date > settlement.date);
        if dated_after {
            Err(UnmatchedReason::ChargeAfterSettlement)
        } else {
            Ok(charge)
        }
    }
}

/// Resolution among these movements only (references and ids they carry).
impl LinkResolver for TargetIndex<'_> {
    fn resolve(&self, target: &LinkTarget) -> Option<ResolvedTarget> {
        let resolved: Result<_, std::convert::Infallible> = target.resolve_with(
            |reference| Ok(self.by_reference.get(reference).map(|m| m.transaction_id)),
            |id| Ok(self.by_id.contains_key(&id)),
        );
        resolved.unwrap_or_else(|never| match never {})
    }
}

/// Settlement amount not yet applied to any charge, consumed oldest first by
/// later charges.
#[derive(Debug, Clone, Copy)]
struct Credit {
    settlement_transaction_id: TransactionId,
    settlement_date: NaiveDate,
    amount: i64,
}

/// What the document allocations of a run applied before the dated pass.
#[derive(Default)]
struct Allocated {
    /// Allocation applications per charge.
    charges: HashMap<TransactionId, Vec<Application>>,
    /// Allocated amount per settlement.
    settlements: HashMap<TransactionId, i64>,
    /// Allocations that were not applied, per settlement.
    problems: HashMap<TransactionId, Vec<LinkProblem>>,
}

/// Apply every settlement's active document allocations: each applies its
/// exact amount, up to what is left on the charge and on the settlement,
/// whatever the dates (an allocation may pay an invoice issued after the
/// payment). Allocations that are not active, or whose document's issue
/// posting is not a charge among `movements`, are problems.
fn allocate_documents(sorted: &[&Movement], index: &TargetIndex<'_>) -> Allocated {
    let mut out = Allocated::default();
    let mut charge_left: HashMap<TransactionId, i64> = HashMap::new();
    for m in sorted {
        let Some((amount, _)) = m.settlement() else {
            continue;
        };
        let mut left = amount;
        for a in m.allocations() {
            let reason = match a.status {
                AllocationStatus::AfterAsOf => Some(UnmatchedReason::AllocatedAfterAsOf),
                AllocationStatus::Reversed => Some(UnmatchedReason::AllocationReversed),
                AllocationStatus::Active => match index.charge(a.charge) {
                    Err(reason) => Some(reason),
                    Ok(charge) => {
                        let open = charge_left
                            .entry(charge.transaction_id)
                            .or_insert_with(|| charge.amount());
                        let take = a.amount.min(*open).min(left);
                        if take > 0 {
                            *open -= take;
                            left -= take;
                            out.charges.entry(charge.transaction_id).or_default().push(
                                Application {
                                    settlement_transaction_id: m.transaction_id,
                                    settlement_date: m.date,
                                    amount: take,
                                    by: AppliedBy::Allocation,
                                },
                            );
                        }
                        None
                    }
                },
            };
            if let Some(reason) = reason {
                let target = a.target();
                out.problems
                    .entry(m.transaction_id)
                    .or_default()
                    .push(LinkProblem {
                        link: target.to_json(),
                        target: Some(target),
                        resolved: Some(ResolvedTarget {
                            transaction_id: a.charge,
                            resolution: LinkResolution::Allocation,
                        }),
                        reason,
                        allocation: Some(a.clone()),
                    });
            }
        }
        if left < amount {
            out.settlements.insert(m.transaction_id, amount - left);
        }
    }
    out
}

/// Mutable state of a matching run.
struct Matcher<'a> {
    sorted: Vec<&'a Movement>,
    index: Option<TargetIndex<'a>>,
    /// Resolves link targets; `None` resolves among the movements themselves.
    resolver: Option<&'a dyn LinkResolver>,
    /// Charges on the whole account (every group), to recognise a payment
    /// link recorded the wrong way round; `None` uses this run's movements.
    account_charges: Option<&'a dyn Fn(TransactionId) -> bool>,
    /// What document allocations applied before the dated pass.
    allocated: Allocated,
    /// Charges in processing order (including fully settled ones).
    charges: Vec<OpenItem>,
    /// Transaction id -> index into `charges`.
    charge_pos: HashMap<TransactionId, usize>,
    /// All charges before this index have nothing open.
    fifo_start: usize,
    /// Total of `credits` (wide: many settlements can exceed `i64`).
    unapplied: i128,
    credits: VecDeque<Credit>,
    unmatched: Vec<UnmatchedLink>,
}

impl<'a> Matcher<'a> {
    fn new(
        movements: &'a [Movement],
        method: MatchMethod,
        resolver: Option<&'a dyn LinkResolver>,
        account_charges: Option<&'a dyn Fn(TransactionId) -> bool>,
    ) -> Self {
        let sorted = sorted_movements(movements);
        let index =
            (method == MatchMethod::Specific).then(|| TargetIndex::new(sorted.iter().copied()));
        let allocated = index
            .as_ref()
            .map(|index| allocate_documents(&sorted, index))
            .unwrap_or_default();
        Self {
            sorted,
            index,
            resolver,
            account_charges,
            allocated,
            charges: Vec::new(),
            charge_pos: HashMap::new(),
            fifo_start: 0,
            unapplied: 0,
            credits: VecDeque::new(),
            unmatched: Vec::new(),
        }
    }

    fn run(mut self) -> MatchResult {
        for movement in std::mem::take(&mut self.sorted) {
            match &movement.kind {
                AgedMovement::Charge(amount) => self.charge(movement, *amount),
                AgedMovement::Settlement { amount, .. } => self.settle(movement, *amount),
                AgedMovement::Neutral => {}
            }
        }
        let applications: Vec<ChargeApplication> = self
            .charges
            .iter()
            .flat_map(|c| {
                c.applied.iter().map(|&application| ChargeApplication {
                    charge: c.transaction_id,
                    application,
                })
            })
            .collect();
        MatchResult {
            matching: MatchingSummary::from_applications(
                applications.iter().map(|a| &a.application),
            ),
            applications,
            open_items: self.charges.into_iter().filter(|c| c.open > 0).collect(),
            unapplied_credit: self.unapplied,
            unmatched_links: self.unmatched,
        }
    }

    /// Open a charge net of its document allocations, then consume unapplied
    /// credit oldest first.
    fn charge(&mut self, m: &Movement, amount: PositiveMinorUnits) {
        let amount = amount.minor_units();
        let mut applied = self
            .allocated
            .charges
            .remove(&m.transaction_id)
            .unwrap_or_default();
        let allocated: i64 = applied.iter().map(|a| a.amount).sum();
        let mut open = amount - allocated;
        let before_credit = open;
        while open > 0 {
            let Some(credit) = self.credits.front_mut() else {
                break;
            };
            let take = open.min(credit.amount);
            credit.amount -= take;
            open -= take;
            applied.push(Application {
                settlement_transaction_id: credit.settlement_transaction_id,
                settlement_date: credit.settlement_date,
                amount: take,
                by: AppliedBy::Fifo,
            });
            if credit.amount == 0 {
                self.credits.pop_front();
            }
        }
        self.unapplied -= i128::from(before_credit - open);
        self.charge_pos.insert(m.transaction_id, self.charges.len());
        self.charges.push(OpenItem {
            transaction_id: m.transaction_id,
            date: m.date,
            description: m.description.clone(),
            reference: m.reference.clone(),
            original: amount,
            open,
            applied,
        });
    }

    fn settle(&mut self, m: &Movement, amount: PositiveMinorUnits) {
        let allocated = self
            .allocated
            .settlements
            .get(&m.transaction_id)
            .copied()
            .unwrap_or(0);
        let mut problems = self
            .allocated
            .problems
            .remove(&m.transaction_id)
            .unwrap_or_default();
        let unallocated = amount.minor_units() - allocated;
        // A fully allocated settlement still has its links checked, so a
        // broken one is reported.
        let (mut payment, used, link_problems) = self.apply_links(m, unallocated);
        problems.extend(link_problems);
        let fallback = match used {
            _ if allocated > 0 && unallocated == 0 => Fallback::Allocation,
            Some(LinkSource::PaymentLink) => Fallback::PaymentLink,
            Some(LinkSource::Metadata) => Fallback::Metadata,
            Some(LinkSource::Allocation) | None => Fallback::Fifo,
        };
        self.unmatched.extend(
            problems
                .into_iter()
                .map(|p| unmatched(m, amount, p, fallback)),
        );
        while payment > 0 {
            let Some(c) = self.charges.get_mut(self.fifo_start) else {
                break;
            };
            let take = payment.min(c.open);
            if take > 0 {
                c.open -= take;
                payment -= take;
                c.applied.push(Application {
                    settlement_transaction_id: m.transaction_id,
                    settlement_date: m.date,
                    amount: take,
                    by: AppliedBy::Fifo,
                });
            }
            if c.open == 0 {
                self.fifo_start += 1;
            }
        }
        if payment > 0 {
            self.unapplied += i128::from(payment);
            self.credits.push_back(Credit {
                settlement_transaction_id: m.transaction_id,
                settlement_date: m.date,
                amount: payment,
            });
        }
    }

    /// Apply `payment` to the settlement's usable linked charges; returns
    /// the excess, the link source used and the links not honoured.
    fn apply_links(
        &mut self,
        m: &Movement,
        mut payment: i64,
    ) -> (i64, Option<LinkSource>, Vec<LinkProblem>) {
        let Some(index) = self.index.as_ref() else {
            return (payment, None, Vec::new());
        };
        let resolver: &dyn LinkResolver = match self.resolver {
            Some(resolver) => resolver,
            None => index,
        };
        let account_charges = self.account_charges;
        let check = |r: ResolvedTarget| index.check(r, m);
        let is_charge =
            |id: TransactionId| account_charges.map_or_else(|| index.is_charge(id), |is| is(id));
        let plan = m.plan_links(resolver, &check, &is_charge);
        let mut problems = Vec::new();
        for entry in plan.entries {
            let charge = match entry {
                PlanEntry::Problem(problem) => {
                    problems.push(problem);
                    continue;
                }
                PlanEntry::Apply(_, charge) => charge,
            };
            // A usable charge is dated on or before the settlement, so it
            // has been opened already.
            let open = self
                .charge_pos
                .get(&charge.transaction_id)
                .and_then(|&ci| self.charges.get_mut(ci));
            if let Some(c) = open {
                let take = payment.min(c.open);
                if take > 0 {
                    c.open -= take;
                    payment -= take;
                    c.applied.push(Application {
                        settlement_transaction_id: m.transaction_id,
                        settlement_date: m.date,
                        amount: take,
                        by: AppliedBy::Link,
                    });
                }
            }
        }
        (payment, plan.used, problems)
    }
}

fn unmatched(
    m: &Movement,
    amount: PositiveMinorUnits,
    problem: LinkProblem,
    fallback: Fallback,
) -> UnmatchedLink {
    UnmatchedLink {
        settlement_transaction_id: m.transaction_id,
        settlement_date: m.date,
        settlement_amount: amount.minor_units(),
        link: problem.link,
        target: problem.target,
        resolved: problem.resolved,
        reason: problem.reason,
        fallback,
        allocation: problem.allocation,
        counterparty: None,
        account: None,
    }
}

/// Apply settlements FIFO against the oldest open charges.
///
/// Movements are processed in `(date, charges first, transaction_id)` order.
/// Settlements in excess of the open charges accumulate as an unapplied
/// credit, which later charges consume first. Consequently
/// `total_open() - unapplied_credit` always equals the sum of the movement
/// amounts, and at most one of the two is non-zero. Document allocations and
/// links are ignored.
#[must_use]
pub fn apply_fifo(movements: &[Movement]) -> MatchResult {
    Matcher::new(movements, MatchMethod::Fifo, None, None).run()
}

/// Apply settlements by specific identification, falling back to FIFO.
///
/// First every settlement's active document allocations apply their exact
/// amounts to the documents' issue postings among `movements`. Then, in
/// processing order, the unallocated amount of a settlement whose payment
/// links or [`LinkSpec`] name earlier charges in `movements` is applied to
/// those charges, in the order listed, up to each one's open amount
/// ([`Movement::plan_links`]). The excess, and settlements without links,
/// are applied FIFO. A link to a target that is not in `movements`
/// ([`UnmatchedReason::NotFound`]), is not a charge, or comes after the
/// settlement is recorded in `unmatched_links` and ignored. The
/// `total_open() - unapplied_credit` invariant still holds. Links resolve
/// among `movements` only; see [`apply_specific_with`].
#[must_use]
pub fn apply_specific(movements: &[Movement]) -> MatchResult {
    Matcher::new(movements, MatchMethod::Specific, None, None).run()
}

/// Like [`apply_specific`], with link targets resolved by `resolver` (for
/// example company-wide, so a reference elsewhere in the company is never
/// mistaken for an integer fallback here).
#[must_use]
pub fn apply_specific_with(movements: &[Movement], resolver: &dyn LinkResolver) -> MatchResult {
    Matcher::new(movements, MatchMethod::Specific, Some(resolver), None).run()
}

/// Like [`apply_specific_with`] for one group of an account, recognising a
/// reversed payment link from any charge on the account (`account_charges`
/// says whether a transaction is one).
#[must_use]
pub fn apply_specific_in(
    movements: &[Movement],
    resolver: &dyn LinkResolver,
    account_charges: &dyn Fn(TransactionId) -> bool,
) -> MatchResult {
    Matcher::new(
        movements,
        MatchMethod::Specific,
        Some(resolver),
        Some(account_charges),
    )
    .run()
}

/// An aging bucket: amounts aged `min_days..=max_days` (open-ended when
/// `max_days` is `None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bucket {
    label: String,
    min_days: i64,
    max_days: Option<i64>,
}

impl Bucket {
    fn range(&self) -> BucketRange {
        BucketRange {
            start: self.min_days,
            end: self.max_days,
        }
    }
}

/// Validated aging buckets covering every non-negative age.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Buckets {
    current: Bucket,
    bounded: Vec<Bucket>,
    tail: Bucket,
}

impl Default for Buckets {
    fn default() -> Self {
        Self {
            current: Bucket {
                label: "Current".into(),
                min_days: 0,
                max_days: Some(0),
            },
            bounded: [(1, 30), (31, 60), (61, 90)]
                .into_iter()
                .map(|(min_days, max_days)| Bucket {
                    label: format!("{min_days}-{max_days}"),
                    min_days,
                    max_days: Some(max_days),
                })
                .collect(),
            tail: Bucket {
                label: "90+".into(),
                min_days: 91,
                max_days: None,
            },
        }
    }
}

impl std::str::FromStr for Buckets {
    type Err = CliError;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        let mut bounded = Vec::new();
        let mut lower = 1;
        for part in spec.split(',') {
            let part = part.trim();
            let upper = i64::from(parse_bucket_bound(part)?.get());
            if upper < lower {
                return Err(CliError::Validation(format!(
                    "--buckets values must be strictly ascending (got '{spec}')"
                )));
            }
            bounded.push(Bucket {
                label: format!("{lower}-{upper}"),
                min_days: lower,
                max_days: Some(upper),
            });
            lower = upper + 1;
        }
        Ok(Self {
            current: Bucket {
                label: "Current".to_string(),
                min_days: 0,
                max_days: Some(0),
            },
            bounded,
            tail: Bucket {
                label: format!("{}+", lower - 1),
                min_days: lower,
                max_days: None,
            },
        })
    }
}

fn parse_bucket_bound(part: &str) -> Result<NonZeroU32, CliError> {
    let value = part.parse().map_err(|_| {
        CliError::Validation(format!(
            "invalid --buckets value '{part}': expected positive integers like 30,60,90"
        ))
    })?;
    NonZeroU32::new(value).ok_or_else(|| {
        CliError::Validation("--buckets values must be positive integers".to_string())
    })
}

impl Buckets {
    fn iter(&self) -> impl Iterator<Item = &Bucket> {
        std::iter::once(&self.current)
            .chain(&self.bounded)
            .chain(std::iter::once(&self.tail))
    }

    fn classify(&self, age_days: i64) -> &Bucket {
        if age_days <= 0 {
            return &self.current;
        }
        self.bounded
            .iter()
            .find(|bucket| bucket.max_days.is_some_and(|max| age_days <= max))
            .unwrap_or(&self.tail)
    }

    fn amounts<'a>(&'a self, totals: &BucketTotals) -> impl Iterator<Item = (&'a Bucket, i64)> {
        self.iter().map(|bucket| (bucket, totals.amount(bucket)))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct BucketRange {
    start: i64,
    end: Option<i64>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct BucketTotals(BTreeMap<BucketRange, i64>);

impl BucketTotals {
    fn amount(&self, bucket: &Bucket) -> i64 {
        self.0.get(&bucket.range()).copied().unwrap_or_default()
    }

    fn add(&mut self, bucket: BucketRange, amount: i64) -> Result<(), CliError> {
        let total = self.0.entry(bucket).or_default();
        *total = total.checked_add(amount).ok_or_else(aging_overflow)?;
        Ok(())
    }

    fn merge(&mut self, other: &Self) -> Result<(), CliError> {
        for (&bucket, &amount) in &other.0 {
            self.add(bucket, amount)?;
        }
        Ok(())
    }

    fn sum(&self) -> Result<i64, CliError> {
        checked_sum(self.0.values().copied())
    }
}

fn checked_sum(amounts: impl Iterator<Item = i64>) -> Result<i64, CliError> {
    // The maximum number of i64 values in a Rust collection cannot overflow i128.
    let total = amounts.map(i128::from).sum::<i128>();
    i64::try_from(total).map_err(|_| aging_overflow())
}

fn bucket_ages(buckets: &Buckets, items: &[AgedItem]) -> Result<BucketTotals, CliError> {
    items
        .iter()
        .try_fold(BucketTotals::default(), |mut totals, item| {
            totals.add(buckets.classify(item.age_days).range(), item.item.open)?;
            Ok(totals)
        })
}

/// The value under `key` when `metadata` is a JSON object (lenient: free
/// text, invalid JSON and non-objects yield `None`).
fn metadata_value(metadata: Option<&str>, key: &str) -> Option<Value> {
    let parsed: Value = serde_json::from_str(metadata?).ok()?;
    match parsed {
        Value::Object(mut map) => map.remove(key),
        _ => None,
    }
}

/// Extract a counterparty from free-text metadata.
///
/// Lenient: when the metadata is a JSON object holding a non-empty string or
/// a number under `key`, that value is returned; otherwise [`UNASSIGNED`].
#[must_use]
pub fn counterparty_from_metadata(metadata: Option<&str>, key: &str) -> String {
    match metadata_value(metadata, key) {
        Some(Value::String(s)) if !s.trim().is_empty() => s,
        Some(Value::Number(n)) => n.to_string(),
        _ => UNASSIGNED.to_string(),
    }
}

/// Parse a settlement link from metadata.
///
/// Lenient: metadata that is not a JSON object, a missing key, `null` and an
/// empty array mean no link. A `txn:<id>` string (prefix in any case) or a
/// positive integer is a transaction id, any other non-empty string is a
/// reference (trimmed), and an array of those several links applied in
/// order. Anything else, including a malformed `txn:` string, is
/// [`LinkSpec::Invalid`].
#[must_use]
pub fn parse_link_spec(metadata: Option<&str>, key: &str) -> LinkSpec {
    link_spec_from_value(metadata_value(metadata, key))
}

/// Parse a link value already taken from metadata (see [`parse_link_spec`]).
fn link_spec_from_value(value: Option<Value>) -> LinkSpec {
    fn one(v: &Value) -> Option<LinkTarget> {
        match v {
            Value::String(s) => LinkTarget::parse_str(s),
            Value::Number(n) => n
                .as_i64()
                .and_then(|id| id.try_into().ok())
                .map(LinkTarget::TransactionId),
            _ => None,
        }
    }
    match value {
        None | Some(Value::Null) => LinkSpec::None,
        Some(Value::Array(items)) if items.is_empty() => LinkSpec::None,
        Some(Value::Array(items)) => match items.iter().map(one).collect::<Option<Vec<_>>>() {
            Some(targets) => LinkSpec::Targets(targets),
            None => LinkSpec::Invalid(Value::Array(items)),
        },
        Some(other) => match one(&other) {
            Some(t) => LinkSpec::Targets(vec![t]),
            None => LinkSpec::Invalid(other),
        },
    }
}

/// An open item with its age and bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgedItem {
    pub item: OpenItem,
    pub age_days: i64,
}

/// Which applications a matching summary counts (`matching.scope` in JSON).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchingScope {
    /// Every settlement applied to any charge on the account, fully settled
    /// charges included.
    #[default]
    AllSettlements,
    /// Only the amounts applied to the open items shown (`--filter-metadata`
    /// is in use), so each level's summary covers exactly its rows.
    ShownItems,
}

/// Aging result for one counterparty (or the single ungrouped group).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupAging {
    /// `None` when the report is not grouped.
    pub counterparty: Option<String>,
    pub items: Vec<AgedItem>,
    bucket_totals: BucketTotals,
    pub total_open: i64,
    pub unapplied_credit: i64,
    /// How this group's settlements were applied.
    pub matching: MatchingSummary,
    /// The applications [`GroupAging::matching`] counts.
    pub applications: Vec<ChargeApplication>,
}

impl GroupAging {
    /// `total_open - unapplied_credit`; negative means a net credit.
    #[must_use]
    pub fn net(&self) -> i64 {
        self.total_open - self.unapplied_credit
    }
}

/// The complete aging report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgingReport {
    pub method: MatchMethod,
    buckets: Buckets,
    pub groups: Vec<GroupAging>,
    bucket_totals: BucketTotals,
    pub total_open: i64,
    pub unapplied_credit: i64,
    /// Net movements of the account (normal direction) as of the date.
    pub account_balance: i64,
    /// Links and allocations that were not honoured.
    pub unmatched_links: Vec<UnmatchedLink>,
    /// How the account's settlements were applied: the groups' applications
    /// counted together, each settlement once per basis.
    pub matching: MatchingSummary,
    /// What the matching summaries count.
    pub matching_scope: MatchingScope,
}

impl AgingReport {
    /// The validated bucket definitions shared by this report's rows.
    #[must_use]
    pub const fn buckets(&self) -> &Buckets {
        &self.buckets
    }

    /// `total_open - unapplied_credit`; always equals `account_balance`.
    #[must_use]
    pub fn net(&self) -> i64 {
        self.total_open - self.unapplied_credit
    }

    fn applications(&self) -> impl Iterator<Item = &Application> {
        self.groups
            .iter()
            .flat_map(|g| g.applications.iter().map(|a| &a.application))
    }
}

/// Run the matching per group and bucket the open amounts.
///
/// Groups are ordered by counterparty name. With the specific method, link
/// targets are resolved by `links`; a link that resolves outside its own
/// group but to a transaction of another group is reported as
/// [`UnmatchedReason::OtherCounterparty`] (or [`UnmatchedReason::NotACharge`]).
/// A payment link from any charge on the account to a settlement is reported
/// on the settlement as [`UnmatchedReason::ReversedDirection`].
///
/// # Errors
///
/// Returns [`CliError::Validation`] if an amount exceeds the supported range.
pub fn build_report(
    grouped: Vec<(Option<String>, Movement)>,
    as_of: NaiveDate,
    buckets: Buckets,
    method: MatchMethod,
    links: &dyn LinkResolver,
) -> Result<AgingReport, CliError> {
    let mut by_group: BTreeMap<Option<String>, Vec<Movement>> = BTreeMap::new();
    let mut account_balance = Amount::ZERO;
    let mut account_charges = HashSet::new();
    for (key, m) in grouped {
        account_balance = account_balance
            .checked_add(Amount::from(m.signed_amount()))
            .ok_or_else(aging_overflow)?;
        if m.is_charge() {
            account_charges.insert(m.transaction_id);
        }
        by_group.entry(key).or_default().push(m);
    }

    let mut bucket_totals = BucketTotals::default();
    let mut groups = Vec::with_capacity(by_group.len());
    let mut unmatched_links = Vec::new();

    for (counterparty, movements) in &by_group {
        let result = match method {
            MatchMethod::Fifo => apply_fifo(movements),
            MatchMethod::Specific => {
                apply_specific_in(movements, links, &|id| account_charges.contains(&id))
            }
        };
        let items: Vec<AgedItem> = result
            .open_items
            .into_iter()
            .map(|item| {
                let age_days = (as_of - item.date).num_days().max(0);
                AgedItem { item, age_days }
            })
            .collect();
        let g_totals = bucket_ages(&buckets, &items)?;
        bucket_totals.merge(&g_totals)?;
        unmatched_links.extend(result.unmatched_links.into_iter().map(|mut u| {
            u.counterparty.clone_from(counterparty);
            u
        }));
        groups.push(GroupAging {
            counterparty: counterparty.clone(),
            items,
            total_open: g_totals.sum()?,
            bucket_totals: g_totals,
            unapplied_credit: i64::try_from(result.unapplied_credit)
                .map_err(|_| aging_overflow())?,
            matching: result.matching,
            applications: result.applications,
        });
    }

    if by_group.len() > 1 {
        classify_cross_group(&by_group, &mut unmatched_links);
    }
    unmatched_links.sort_by_key(|u| (u.settlement_date, u.settlement_transaction_id));

    let total_open = bucket_totals.sum()?;
    let unapplied_credit = checked_sum(groups.iter().map(|g| g.unapplied_credit))?;

    let mut report = AgingReport {
        method,
        buckets,
        groups,
        bucket_totals,
        total_open,
        unapplied_credit,
        account_balance: i64::try_from(account_balance.minor_units())
            .map_err(|_| aging_overflow())?,
        unmatched_links,
        matching: MatchingSummary::default(),
        matching_scope: MatchingScope::AllSettlements,
    };
    report.matching = MatchingSummary::from_applications(report.applications());
    Ok(report)
}

/// Re-classify `NotFound` links whose target sits in another group.
fn classify_cross_group(
    by_group: &BTreeMap<Option<String>, Vec<Movement>>,
    unmatched: &mut [UnmatchedLink],
) {
    let index = TargetIndex::new(by_group.values().flatten());
    for u in unmatched
        .iter_mut()
        .filter(|u| u.reason == UnmatchedReason::NotFound)
    {
        let found = u
            .resolved
            .and_then(|r| index.by_id.get(&r.transaction_id).copied());
        if let Some(m) = found {
            u.reason = if m.is_charge() {
                UnmatchedReason::OtherCounterparty
            } else {
                UnmatchedReason::NotACharge
            };
        }
    }
}

// ---------------------------------------------------------------------------
// Several accounts and metadata filter (issues #29, #30)
// ---------------------------------------------------------------------------

/// The code prefix shared by an account's children: the code minus trailing
/// zeros (`1200` -> `12`, `1210` -> `121`). `None` when nothing is left
/// (`0`, `000`).
#[must_use]
pub fn child_prefix(code: &str) -> Option<&str> {
    let prefix = code.trim_end_matches('0');
    (!prefix.is_empty()).then_some(prefix)
}

/// The accounts to age: each requested code and, with `include_children`,
/// every code in `all_codes` starting with its [`child_prefix`].
/// Deduplicated and sorted by code.
///
/// # Errors
///
/// Returns [`CliError::Validation`] when `include_children` is set for a code
/// with no prefix (all zeros), which would select every account.
pub fn select_accounts(
    requested: &[String],
    all_codes: &[&str],
    include_children: bool,
) -> Result<Vec<String>, CliError> {
    let mut selected = BTreeSet::new();
    for code in requested {
        selected.insert(code.clone());
        if include_children {
            let prefix = child_prefix(code).ok_or_else(|| {
                CliError::Validation(format!(
                    "--include-children: account code '{code}' has no prefix to match \
                     children on (it is all zeros)"
                ))
            })?;
            selected.extend(
                all_codes
                    .iter()
                    .filter(|c| c.starts_with(prefix))
                    .map(ToString::to_string),
            );
        }
    }
    Ok(selected.into_iter().collect())
}

fn validated_child_prefix(code: &str) -> Result<&str, CliError> {
    child_prefix(code).ok_or_else(|| {
        CliError::Validation(format!(
            "--include-children: account code '{code}' has no prefix to match children on (it is all zeros)"
        ))
    })
}

/// The aging kind shared by every selected account.
///
/// # Errors
///
/// Returns [`CliError::Validation`] for an account that is neither an asset
/// nor a liability, and for a mix of the two (they age opposite sides).
pub fn common_kind(accounts: &[db::AccountRow]) -> Result<AgingKind, CliError> {
    let mut kinds: Vec<(AgingKind, &str)> = Vec::with_capacity(accounts.len());
    for a in accounts {
        let kind = AgingKind::from_account_type(a.account_type).ok_or_else(|| {
            CliError::Validation(format!(
                "account {} is a {} account; aging supports only asset (receivable) \
                 and liability (payable) accounts",
                a.code,
                a.account_type.code()
            ))
        })?;
        kinds.push((kind, &a.code));
    }
    let receivable = kinds.iter().find(|(k, _)| *k == AgingKind::Receivable);
    let payable = kinds.iter().find(|(k, _)| *k == AgingKind::Payable);
    match (receivable, payable) {
        (Some((_, asset)), Some((_, liability))) => Err(CliError::Validation(format!(
            "cannot age asset account {asset} and liability account {liability} in one run: \
             receivables age debits and payables age credits; run them separately"
        ))),
        (Some(_), None) => Ok(AgingKind::Receivable),
        (None, Some(_)) => Ok(AgingKind::Payable),
        (None, None) => Err(CliError::Validation(
            "no account to age: pass --account".to_string(),
        )),
    }
}

/// Restrict a report to the open items whose charge transaction id passes
/// `keep` (the charges matching `--filter-metadata`).
///
/// Matching already ran on every movement, so the kept items carry their
/// original age and the amount still open after settlements. Unapplied
/// credit cannot be attributed to a charge and is dropped, as are groups
/// left without items. `account_balance` and `unmatched_links` are kept.
/// The matching summaries are recounted from the amounts applied to the
/// items kept ([`MatchingScope::ShownItems`]), so every level's summary
/// covers exactly its rows and the top level counts each settlement once.
///
/// # Errors
///
/// Returns [`CliError::Validation`] if a restricted total exceeds the supported range.
pub fn restrict_to_charges(
    report: &mut AgingReport,
    keep: impl Fn(TransactionId) -> bool,
) -> Result<(), CliError> {
    for g in &mut report.groups {
        g.items.retain(|a| keep(a.item.transaction_id));
        let shown: HashSet<TransactionId> = g.items.iter().map(|a| a.item.transaction_id).collect();
        g.applications.retain(|a| shown.contains(&a.charge));
        g.matching =
            MatchingSummary::from_applications(g.applications.iter().map(|a| &a.application));
        g.bucket_totals = bucket_ages(&report.buckets, &g.items)?;
        g.total_open = g.bucket_totals.sum()?;
        g.unapplied_credit = 0;
    }
    report.groups.retain(|g| !g.items.is_empty());
    report.bucket_totals = BucketTotals::default();
    for g in &report.groups {
        report.bucket_totals.merge(&g.bucket_totals)?;
    }
    report.total_open = report.bucket_totals.sum()?;
    report.unapplied_credit = 0;
    report.matching = MatchingSummary::from_applications(report.applications());
    report.matching_scope = MatchingScope::ShownItems;
    Ok(())
}

/// One account's aging inside a multi-account report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountAging {
    pub account: db::AccountRow,
    pub report: AgingReport,
}

/// A counterparty's aging combined across accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CombinedGroup {
    pub counterparty: Option<String>,
    /// `(account code, item)`, ordered by date then transaction id.
    pub items: Vec<(String, AgedItem)>,
    bucket_totals: BucketTotals,
    pub total_open: i64,
    pub unapplied_credit: i64,
    /// How this counterparty's settlements were applied on every account,
    /// each settlement counted once per basis.
    pub matching: MatchingSummary,
}

impl CombinedGroup {
    /// `total_open - unapplied_credit`; negative means a net credit.
    #[must_use]
    pub fn net(&self) -> i64 {
        self.total_open - self.unapplied_credit
    }
}

/// The aging of one or more accounts of the same kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiAgingReport {
    pub kind: AgingKind,
    pub method: MatchMethod,
    buckets: Buckets,
    /// Per-account reports, ordered by account code.
    pub accounts: Vec<AccountAging>,
    /// Counterparty groups combined across accounts.
    pub groups: Vec<CombinedGroup>,
    bucket_totals: BucketTotals,
    pub total_open: i64,
    pub unapplied_credit: i64,
    /// Sum of the accounts' balances (normal direction) as of the date.
    pub account_balance: i64,
    /// Every account's unmatched links, ordered by settlement date then id.
    pub unmatched_links: Vec<UnmatchedLink>,
    /// How the accounts' settlements were applied, each settlement counted
    /// once per basis even when it was applied on several accounts.
    pub matching: MatchingSummary,
    /// What the matching summaries count.
    pub matching_scope: MatchingScope,
}

impl MultiAgingReport {
    /// The validated bucket definitions shared by this report's rows.
    #[must_use]
    pub const fn buckets(&self) -> &Buckets {
        &self.buckets
    }

    /// `total_open - unapplied_credit`.
    #[must_use]
    pub fn net(&self) -> i64 {
        self.total_open - self.unapplied_credit
    }
}

/// Combine per-account reports: totals are the sums of the accounts' totals,
/// and each counterparty's groups are merged across accounts.
///
/// # Errors
///
/// Returns [`CliError::Validation`] if accounts use different bucket ranges
/// or a combined total exceeds the supported amount range.
pub fn combine(
    kind: AgingKind,
    method: MatchMethod,
    buckets: Buckets,
    accounts: Vec<AccountAging>,
) -> Result<MultiAgingReport, CliError> {
    let mut bucket_totals = BucketTotals::default();
    let mut by_group: BTreeMap<Option<String>, CombinedGroup> = BTreeMap::new();
    let mut unmatched_links = Vec::new();
    let mut group_applications: BTreeMap<Option<String>, Vec<Application>> = BTreeMap::new();
    let mut matching_scope = MatchingScope::AllSettlements;
    for a in &accounts {
        if a.report.matching_scope == MatchingScope::ShownItems {
            matching_scope = MatchingScope::ShownItems;
        }
        if a.report.buckets != buckets {
            return Err(CliError::Validation(
                "cannot combine aging reports with different bucket ranges".to_string(),
            ));
        }
        bucket_totals.merge(&a.report.bucket_totals)?;
        for g in &a.report.groups {
            let c = by_group
                .entry(g.counterparty.clone())
                .or_insert_with(|| CombinedGroup {
                    counterparty: g.counterparty.clone(),
                    items: Vec::new(),
                    bucket_totals: BucketTotals::default(),
                    total_open: 0,
                    unapplied_credit: 0,
                    matching: MatchingSummary::default(),
                });
            group_applications
                .entry(g.counterparty.clone())
                .or_default()
                .extend(g.applications.iter().map(|a| a.application));
            c.items.extend(
                g.items
                    .iter()
                    .map(|item| (a.account.code.clone(), item.clone())),
            );
            c.bucket_totals.merge(&g.bucket_totals)?;
            c.total_open = c
                .total_open
                .checked_add(g.total_open)
                .ok_or_else(aging_overflow)?;
            c.unapplied_credit = c
                .unapplied_credit
                .checked_add(g.unapplied_credit)
                .ok_or_else(aging_overflow)?;
        }
        unmatched_links.extend(a.report.unmatched_links.iter().cloned());
    }
    let groups = by_group
        .into_values()
        .map(|mut g| {
            g.items
                .sort_by_key(|(_, a)| (a.item.date, a.item.transaction_id));
            g.matching = group_applications
                .get(&g.counterparty)
                .map(MatchingSummary::from_applications)
                .unwrap_or_default();
            g
        })
        .collect();
    unmatched_links.sort_by_key(|u| (u.settlement_date, u.settlement_transaction_id));
    let matching =
        MatchingSummary::from_applications(accounts.iter().flat_map(|a| a.report.applications()));
    Ok(MultiAgingReport {
        matching_scope,
        kind,
        method,
        buckets,
        total_open: bucket_totals.sum()?,
        unapplied_credit: checked_sum(accounts.iter().map(|a| a.report.unapplied_credit))?,
        account_balance: checked_sum(accounts.iter().map(|a| a.report.account_balance))?,
        bucket_totals,
        groups,
        accounts,
        unmatched_links,
        matching,
    })
}

// ---------------------------------------------------------------------------
// Database access
// ---------------------------------------------------------------------------

/// A transaction's net debits/credits on the account.
struct TxnTotals {
    id: TransactionId,
    date: NaiveDate,
    description: String,
    reference: Option<String>,
    metadata: Option<String>,
    debit_total: i64,
    credit_total: i64,
    /// Whether the metadata matches `--filter-metadata` (always with none).
    matches_filter: bool,
}

/// Load per-transaction totals for the account, dated on or before `as_of`.
fn load_account_transactions(
    conn: ReadConn<'_>,
    company: &str,
    account: &str,
    scope: &AgingScope<'_>,
) -> Result<Vec<TxnTotals>, CliError> {
    let filter = metadata_filter::sql_predicate("t.metadata", scope.filters, 5);
    let mut stmt = conn.prepare(&format!(
        "SELECT t.id, t.date, t.description, t.reference, t.metadata, \
            COALESCE(SUM(CASE WHEN e.direction = 'debit' THEN e.amount ELSE 0 END), 0), \
            COALESCE(SUM(CASE WHEN e.direction = 'credit' THEN e.amount ELSE 0 END), 0), \
            {} \
         FROM entries e \
         JOIN posted_transactions t ON t.id = e.transaction_id \
         WHERE e.company_slug = ?1 AND e.account_code = ?2 \
           AND t.currency = ?3 AND t.date <= ?4 \
         GROUP BY t.id \
         ORDER BY t.date, t.id",
        filter.sql
    ))?;
    let currency_code = scope.currency.code();
    let mut values: Vec<&dyn rusqlite::ToSql> =
        vec![&company, &account, &currency_code, &scope.as_of];
    values.extend(
        filter
            .params
            .iter()
            .map(|param| param as &dyn rusqlite::ToSql),
    );
    let rows = stmt.query_map(params_from_iter(values), |row| {
        Ok(TxnTotals {
            id: row.get(0)?,
            date: db::calendar_date::read(row, 1)?,
            description: row.get(2)?,
            reference: row.get(3)?,
            metadata: row.get(4)?,
            debit_total: row.get(5)?,
            credit_total: row.get(6)?,
            matches_filter: row.get(7)?,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(CliError::from)
}

/// The company transaction a link points at, if any, by the resolution rule
/// of [`LinkTarget::resolve_with`] applied to every posted transaction in the
/// company.
///
/// # Errors
///
/// Returns database errors.
pub(crate) fn find_link_target(
    conn: ReadConn<'_>,
    company: &str,
    target: &LinkTarget,
) -> Result<Option<ResolvedTarget>, CliError> {
    target.resolve_with(
        |reference| {
            conn.prepare_cached(
                "SELECT id FROM posted_transactions WHERE company_slug = ?1 AND reference = ?2",
            )?
            .query_row(params![company, reference], |row| row.get(0))
            .optional()
            .map_err(CliError::from)
        },
        |id| {
            conn.prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM posted_transactions WHERE company_slug = ?1 AND id = ?2)",
            )?
            .query_row(params![company, id], |row| row.get(0))
            .map_err(CliError::from)
        },
    )
}

/// A transaction a link resolved to, as shown to the reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedTransaction {
    pub transaction_id: TransactionId,
    pub reference: Option<String>,
    pub date: NaiveDate,
    /// The transaction's total: the sum of its debits, in its own currency.
    pub amount: Money,
}

impl LinkedTransaction {
    fn load(
        conn: ReadConn<'_>,
        company: &str,
        id: TransactionId,
    ) -> Result<Option<Self>, CliError> {
        conn.prepare_cached(
            "SELECT t.id, t.reference, t.date, t.currency, \
                COALESCE(SUM(CASE WHEN e.direction = 'debit' THEN e.amount ELSE 0 END), 0) \
             FROM posted_transactions t \
             LEFT JOIN entries e ON e.transaction_id = t.id AND e.company_slug = t.company_slug \
             WHERE t.company_slug = ?1 AND t.id = ?2 \
             GROUP BY t.id",
        )?
        .query_row(params![company, id], |row| {
            let currency: Currency = row.get(3)?;
            Ok(Self {
                transaction_id: row.get(0)?,
                reference: row.get(1)?,
                date: db::calendar_date::read(row, 2)?,
                amount: Money::from_minor(i128::from(row.get::<_, i64>(4)?), currency),
            })
        })
        .optional()
        .map_err(CliError::from)
    }
}

/// A link's resolved transaction with how it was resolved; serialized as the
/// `resolved` object of link reports and write-time notes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLink {
    pub resolution: LinkResolution,
    pub transaction: LinkedTransaction,
}

impl ResolvedLink {
    /// One-line description, e.g. `transaction #122 (by integer fallback;
    /// reference INV-9, 2026-01-03, 300.00 USD)`.
    #[must_use]
    pub fn describe(&self) -> String {
        let t = &self.transaction;
        let reference = t
            .reference
            .as_deref()
            .map_or_else(|| "no reference".to_string(), |r| format!("reference {r}"));
        format!(
            "transaction #{} ({}; {reference}, {}, {} {})",
            t.transaction_id,
            self.resolution.describe(),
            t.date.format("%Y-%m-%d"),
            crate::output::amounts::format_money(t.amount),
            t.amount.currency().code(),
        )
    }
}

impl Serialize for ResolvedLink {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let t = &self.transaction;
        let mut map = serializer.serialize_map(Some(7))?;
        map.serialize_entry("transaction_id", &t.transaction_id)?;
        map.serialize_entry("reference", &t.reference)?;
        map.serialize_entry("date", &t.date.format("%Y-%m-%d").to_string())?;
        MoneyField::new("amount", t.amount).write_to(&mut map)?;
        map.serialize_entry("currency", t.amount.currency().code())?;
        map.serialize_entry("resolved_by", &self.resolution)?;
        map.end()
    }
}

/// Company-wide resolution of link targets, with the resolved transactions.
#[derive(Debug, Default)]
pub struct CompanyLinks {
    targets: HashMap<LinkTarget, Option<ResolvedTarget>>,
    transactions: HashMap<TransactionId, LinkedTransaction>,
}

impl CompanyLinks {
    /// Resolve every target of `specs` not resolved yet.
    ///
    /// # Errors
    ///
    /// Returns database errors.
    pub fn add<'s>(
        &mut self,
        conn: ReadConn<'_>,
        company: &str,
        specs: impl IntoIterator<Item = &'s LinkSpec>,
    ) -> Result<(), CliError> {
        self.add_targets(
            conn,
            company,
            specs.into_iter().flat_map(LinkSpec::targets).cloned(),
        )
    }

    /// Resolve every link target of `movements`, from either source.
    ///
    /// # Errors
    ///
    /// Returns database errors.
    pub fn add_movements<'m>(
        &mut self,
        conn: ReadConn<'_>,
        company: &str,
        movements: impl IntoIterator<Item = &'m Movement>,
    ) -> Result<(), CliError> {
        self.add_targets(
            conn,
            company,
            movements.into_iter().flat_map(Movement::link_targets),
        )
    }

    fn add_targets(
        &mut self,
        conn: ReadConn<'_>,
        company: &str,
        targets: impl IntoIterator<Item = LinkTarget>,
    ) -> Result<(), CliError> {
        for target in targets {
            if self.targets.contains_key(&target) {
                continue;
            }
            let resolved = find_link_target(conn, company, &target)?;
            if let Some(r) = resolved
                && !self.transactions.contains_key(&r.transaction_id)
                && let Some(t) = LinkedTransaction::load(conn, company, r.transaction_id)?
            {
                self.transactions.insert(r.transaction_id, t);
            }
            self.targets.insert(target, resolved);
        }
        Ok(())
    }

    /// The resolved transaction with its details.
    #[must_use]
    pub fn describe(&self, resolved: ResolvedTarget) -> Option<ResolvedLink> {
        self.transactions
            .get(&resolved.transaction_id)
            .map(|t| ResolvedLink {
                resolution: resolved.resolution,
                transaction: t.clone(),
            })
    }

    /// The resolved transaction of `target`, if it was added and names one.
    #[must_use]
    pub fn describe_target(&self, target: &LinkTarget) -> Option<ResolvedLink> {
        self.resolve(target).and_then(|r| self.describe(r))
    }
}

impl LinkResolver for CompanyLinks {
    fn resolve(&self, target: &LinkTarget) -> Option<ResolvedTarget> {
        self.targets.get(target).copied().flatten()
    }
}

/// What a written settlement link resolves to at write time.
#[derive(Debug, Clone, Serialize)]
pub struct LinkNote {
    /// The metadata key (always [`DEFAULT_LINK_KEY`]).
    pub key: &'static str,
    /// The value as written.
    pub value: Value,
    /// Each target in order with the transaction it resolves to now.
    pub targets: Vec<LinkNoteTarget>,
    /// Problems a later report would show, in plain words.
    pub warnings: Vec<String>,
    /// The caller may not read transactions, so the resolved transactions'
    /// references, dates and amounts are left out ([`LinkNote::withhold_details`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub details_withheld: bool,
    /// The value is not a valid link specification at all.
    #[serde(skip)]
    invalid: bool,
}

/// One target of a [`LinkNote`].
#[derive(Debug, Clone, Serialize)]
pub struct LinkNoteTarget {
    pub link: Value,
    pub resolved: Option<NoteResolution>,
    #[serde(skip)]
    target: LinkTarget,
}

/// What a [`LinkNote`] reports about the transaction one target resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoteResolution {
    /// A posted transaction, with its reference, date and amount.
    Posted(ResolvedLink),
    /// A row of the same uncommitted dry-run batch: its 1-based position and
    /// reference. It has no transaction id, because none is kept.
    BatchRow {
        resolution: LinkResolution,
        row: usize,
        reference: String,
    },
    /// Details withheld from a caller without read access: how the target
    /// resolved, and the transaction id only when the caller wrote it
    /// (an explicit id or an integer fallback).
    Withheld {
        resolution: LinkResolution,
        transaction_id: Option<TransactionId>,
    },
}

impl NoteResolution {
    /// How the target resolved.
    #[must_use]
    pub const fn resolution(&self) -> LinkResolution {
        match self {
            Self::Posted(r) => r.resolution,
            Self::BatchRow { resolution, .. } | Self::Withheld { resolution, .. } => *resolution,
        }
    }

    /// The transaction id this note may show, if any.
    #[must_use]
    pub const fn transaction_id(&self) -> Option<TransactionId> {
        match self {
            Self::Posted(r) => Some(r.transaction.transaction_id),
            Self::BatchRow { .. } => None,
            Self::Withheld { transaction_id, .. } => *transaction_id,
        }
    }

    /// One-line description for text output.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Posted(r) => r.describe(),
            Self::BatchRow {
                resolution,
                row,
                reference,
            } => format!(
                "row {row} of this dry-run batch ({}; reference {reference}, not posted)",
                resolution.describe()
            ),
            Self::Withheld {
                resolution,
                transaction_id,
            } => {
                let subject = transaction_id.map_or_else(
                    || "a posted transaction".to_string(),
                    |id| format!("transaction #{id}"),
                );
                format!(
                    "{subject} ({}; details need read access)",
                    resolution.describe()
                )
            }
        }
    }

    /// The same resolution without details the caller did not write.
    fn withheld(self) -> Self {
        match self {
            Self::Posted(r) => Self::Withheld {
                resolution: r.resolution,
                transaction_id: (r.resolution != LinkResolution::Reference)
                    .then_some(r.transaction.transaction_id),
            },
            other @ (Self::BatchRow { .. } | Self::Withheld { .. }) => other,
        }
    }
}

impl Serialize for NoteResolution {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        match self {
            Self::Posted(r) => r.serialize(serializer),
            Self::BatchRow {
                resolution,
                row,
                reference,
            } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("batch_row", row)?;
                map.serialize_entry("reference", reference)?;
                map.serialize_entry("resolved_by", resolution)?;
                map.end()
            }
            Self::Withheld {
                resolution,
                transaction_id,
            } => {
                let mut map = serializer.serialize_map(None)?;
                if let Some(id) = transaction_id {
                    map.serialize_entry("transaction_id", id)?;
                }
                map.serialize_entry("resolved_by", resolution)?;
                map.end()
            }
        }
    }
}

/// The plain-words warnings a [`LinkNote`] carries for its targets.
fn link_warnings(value: &Value, invalid: bool, targets: &[LinkNoteTarget]) -> Vec<String> {
    let invalid_warning = |shown: &Value| {
        format!(
            "{DEFAULT_LINK_KEY} {shown} is invalid: {}; aging and settlement reports ignore it",
            UnmatchedReason::Invalid.describe()
        )
    };
    let mut warnings = Vec::new();
    if invalid {
        warnings.push(invalid_warning(value));
    }
    for t in targets {
        let link = &t.link;
        let Some(resolved) = &t.resolved else {
            warnings.push(match &t.target {
                LinkTarget::Reserved(_) => invalid_warning(link),
                LinkTarget::Reference(_) => format!(
                    "{DEFAULT_LINK_KEY} {link} matches no transaction yet; reports show \
                     not_found until a transaction with that reference is posted"
                ),
                LinkTarget::TransactionId(_)
                | LinkTarget::ExplicitId { .. }
                | LinkTarget::PaymentLink(_)
                | LinkTarget::Allocation { .. } => format!(
                    "{DEFAULT_LINK_KEY} {link} names no transaction; reports show not_found"
                ),
            });
            continue;
        };
        match (resolved, resolved.resolution()) {
            (NoteResolution::BatchRow { row, reference, .. }, LinkResolution::IntegerFallback) => {
                warnings.push(format!(
                    "{DEFAULT_LINK_KEY} {link} matches no reference, so it was read as a \
                     transaction ID (integer fallback) that in this dry run belongs to row \
                     {row} (reference {reference}); write that row's reference \
                     \"{reference}\" to link it"
                ));
            }
            (NoteResolution::BatchRow { row, reference, .. }, LinkResolution::ExplicitId) => {
                warnings.push(format!(
                    "{DEFAULT_LINK_KEY} {link} names a transaction that exists only in this dry \
                     run (row {row}, reference {reference}); the imported row may get another \
                     ID, so write its reference \"{reference}\" to link it"
                ));
            }
            (r, LinkResolution::IntegerFallback) => {
                if let Some(id) = r.transaction_id() {
                    warnings.push(format!(
                        "{DEFAULT_LINK_KEY} {link} matches no reference, so it was read as \
                         transaction ID {id} (integer fallback); write \
                         \"{EXPLICIT_ID_PREFIX}{id}\" to link that transaction, or the \
                         charge's reference to link the charge"
                    ));
                }
            }
            (
                _,
                LinkResolution::Reference
                | LinkResolution::ExplicitId
                | LinkResolution::PaymentLink
                | LinkResolution::Allocation,
            ) => {}
        }
    }
    warnings
}

impl LinkNote {
    /// The note for stored metadata, `None` when it carries no
    /// [`DEFAULT_LINK_KEY`] link. Resolution reflects the ledger now; a link
    /// may legitimately precede its charge, so nothing here rejects a write.
    ///
    /// # Errors
    ///
    /// Returns database errors.
    pub fn for_metadata(
        conn: ReadConn<'_>,
        company: &str,
        metadata: Option<&str>,
    ) -> Result<Option<Self>, CliError> {
        let Some(value) = metadata_value(metadata, DEFAULT_LINK_KEY) else {
            return Ok(None);
        };
        let spec = link_spec_from_value(Some(value.clone()));
        if spec == LinkSpec::None {
            return Ok(None);
        }
        let mut links = CompanyLinks::default();
        links.add(conn, company, [&spec])?;
        Ok(Some(Self::new(value, &spec, &links)))
    }

    fn new(value: Value, spec: &LinkSpec, links: &CompanyLinks) -> Self {
        let targets = spec
            .targets()
            .iter()
            .map(|target| LinkNoteTarget {
                link: target.to_json(),
                resolved: links.describe_target(target).map(NoteResolution::Posted),
                target: target.clone(),
            })
            .collect();
        Self {
            key: DEFAULT_LINK_KEY,
            value,
            targets,
            warnings: Vec::new(),
            details_withheld: false,
            invalid: matches!(spec, LinkSpec::Invalid(_)),
        }
        .with_warnings()
    }

    fn with_warnings(mut self) -> Self {
        self.warnings = link_warnings(&self.value, self.invalid, &self.targets);
        self
    }

    /// Report targets that resolve to a row of the same uncommitted dry-run
    /// batch as that row (1-based position and reference), without the
    /// transaction id the rolled-back row had.
    #[must_use]
    pub fn within_batch(mut self, rows: &HashMap<TransactionId, (usize, String)>) -> Self {
        for t in &mut self.targets {
            if let Some(NoteResolution::Posted(r)) = &t.resolved
                && let Some((row, reference)) = rows.get(&r.transaction.transaction_id)
            {
                t.resolved = Some(NoteResolution::BatchRow {
                    resolution: r.resolution,
                    row: *row,
                    reference: reference.clone(),
                });
            }
        }
        self.with_warnings()
    }

    /// Leave out what the caller did not write and may not read: the
    /// resolved transactions' references, dates and amounts, and the id of a
    /// transaction found by reference. Whether and how each target resolved
    /// stays.
    #[must_use]
    pub fn withhold_details(mut self) -> Self {
        for t in &mut self.targets {
            t.resolved = t.resolved.take().map(NoteResolution::withheld);
        }
        self.details_withheld = true;
        self.with_warnings()
    }

    /// The note as `actor` may see it: in full when it may read transactions,
    /// otherwise with details withheld.
    ///
    /// # Errors
    ///
    /// Returns database errors from the authorization check.
    pub fn for_reader(self, conn: ReadConn<'_>, actor: &db::Actor) -> Result<Self, CliError> {
        Ok(
            if crate::identity::may_perform(conn, actor, Operation::TxnShow)? {
                self
            } else {
                self.withhold_details()
            },
        )
    }

    /// Text lines for CLI output: one per target, then the warnings.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .targets
            .iter()
            .filter_map(|t| {
                t.resolved
                    .as_ref()
                    .map(|r| format!("[note] {} {} -> {}", self.key, t.link, r.describe()))
            })
            .collect();
        lines.extend(self.warnings.iter().map(|w| format!("[warn] {w}")));
        lines
    }
}

/// Re-classify links still `NotFound` after matching using the whole
/// company's transactions: a resolved transaction that is not loaded is on
/// this account and currency but dated after `as_of`, on another selected
/// account, or not on any selected account at all.
fn classify_with_db(
    conn: ReadConn<'_>,
    company: &str,
    (account, reversed): (&str, &HashSet<TransactionId>),
    scope: &AgingScope<'_>,
    unmatched: &mut [UnmatchedLink],
) -> Result<(), CliError> {
    for u in unmatched
        .iter_mut()
        .filter(|u| u.reason == UnmatchedReason::NotFound)
    {
        let Some(id) = u.resolved.map(|r| r.transaction_id) else {
            continue;
        };
        if reversed.contains(&id) {
            u.reason = UnmatchedReason::ChargeReversed;
            continue;
        }
        let mut stmt = conn.prepare_cached(
            "SELECT DISTINCT e.account_code FROM entries e \
             JOIN posted_transactions t ON t.id = e.transaction_id \
             WHERE e.transaction_id = ?1 AND e.company_slug = ?2 AND t.currency = ?3",
        )?;
        let on: Vec<String> = stmt
            .query_map(params![id, company, scope.currency.code()], |row| {
                row.get(0)
            })?
            .collect::<Result<_, _>>()?;
        u.reason = if on.iter().any(|c| c == account) {
            UnmatchedReason::AfterAsOf
        } else if on.iter().any(|c| scope.selected.contains(c)) {
            UnmatchedReason::OtherAccount
        } else {
            UnmatchedReason::NotOnAccount
        };
    }
    Ok(())
}

/// Resolve the requested codes (plus children) to account rows.
/// Resolve the report currency via the shared report resolver
/// ([`super::report_currency::resolve_report_currency`]).
fn resolve_currency(
    conn: ReadConn<'_>,
    company: &str,
    explicit: Option<Currency>,
) -> Result<Currency, CliError> {
    super::report_currency::resolve_report_currency(conn, company, explicit)
}

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

/// Everything shared by the per-account aging runs.
struct AgingScope<'a> {
    kind: AgingKind,
    as_of: NaiveDate,
    currency: Currency,
    buckets: Buckets,
    method: MatchMethod,
    group_by: Option<&'a str>,
    parties: Option<&'a db::counterparties::LinkedParties>,
    link_key: Option<&'a str>,
    /// Typed payment links (empty with the FIFO method).
    payment_links: &'a PaymentLinks,
    /// Document allocations (empty with the FIFO method).
    allocations: &'a Allocations,
    /// Reversal pairs, which cancel out under either method.
    reversals: &'a Reversals,
    filters: &'a [MetadataFilter],
    /// Codes of every selected account.
    selected: &'a [String],
}

/// Age one account: load, match, filter, and classify unmatched links.
fn age_account(
    conn: ReadConn<'_>,
    company: &str,
    account: db::AccountRow,
    scope: &AgingScope<'_>,
    links: &mut CompanyLinks,
) -> Result<AccountAging, CliError> {
    let rows = load_account_transactions(conn, company, &account.code, scope)?;
    let reversed = scope
        .reversals
        .cancelled(&rows.iter().map(|r| r.id).collect());
    let mut keep = HashSet::new();
    let mut grouped = Vec::with_capacity(rows.len());
    for r in rows.into_iter().filter(|r| !reversed.contains(&r.id)) {
        let date = r.date;
        if r.matches_filter {
            keep.insert(r.id);
        }
        let metadata_label = |key| counterparty_from_metadata(r.metadata.as_deref(), key);
        let key = scope.parties.map_or_else(
            || scope.group_by.map(metadata_label),
            |parties| {
                let key = scope.group_by.unwrap_or(match scope.kind {
                    AgingKind::Receivable => "customer",
                    AgingKind::Payable => "vendor",
                });
                Some(parties.group_label(r.id, || metadata_label(key)))
            },
        );
        let links = scope.link_key.map_or(LinkSpec::None, |k| {
            parse_link_spec(r.metadata.as_deref(), k)
        });
        grouped.push((
            key,
            Movement::new(
                r.id,
                date,
                r.description,
                r.reference,
                scope
                    .kind
                    .charge_amount(r.debit_total.into(), r.credit_total.into())?,
                links,
            )?
            .with_payment_links(scope.payment_links)
            .with_allocations(scope.allocations),
        ));
    }

    links.add_movements(conn, company, grouped.iter().map(|(_, m)| m))?;
    let mut report = build_report(
        grouped,
        scope.as_of,
        scope.buckets.clone(),
        scope.method,
        links,
    )?;
    if !scope.filters.is_empty() {
        restrict_to_charges(&mut report, |id| keep.contains(&id))?;
    }
    classify_with_db(
        conn,
        company,
        (&account.code, &reversed),
        scope,
        &mut report.unmatched_links,
    )?;
    for u in &mut report.unmatched_links {
        u.account = Some(account.code.clone());
    }
    Ok(AccountAging { account, report })
}

/// Unvalidated values used to build the report's aging selection.
pub(crate) struct AgingSelection {
    pub accounts: NonEmpty<AccountSelector>,
    pub include_children: bool,
    pub as_of: crate::request::LocalDate,
    pub buckets: Option<String>,
    pub group_by: Option<String>,
    pub group_by_counterparty: db::counterparties::CounterpartyGrouping,
    pub currency: Option<Currency>,
    pub method: MatchMethod,
    pub link_key: Option<String>,
    pub detail: bool,
    pub across: bool,
    pub filters: Vec<String>,
}

pub(crate) struct AgingRequest {
    accounts: AgingAccounts,
    as_of: crate::request::LocalDate,
    currency: Option<Currency>,
    projection: AgingProjection,
    buckets: Buckets,
}

struct AgingProjection {
    matching: AgingMatching,
    grouping: AgingGrouping,
    group_by_counterparty: bool,
    filters: Vec<MetadataFilter>,
    detail: bool,
    include_children: bool,
}

struct AgingLinkKey(String);

impl Default for AgingLinkKey {
    fn default() -> Self {
        Self(DEFAULT_LINK_KEY.to_owned())
    }
}

impl TryFrom<String> for AgingLinkKey {
    type Error = CliError;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        if key.trim().is_empty() {
            return Err(CliError::Validation("--link-key must not be empty".into()));
        }
        Ok(Self(key))
    }
}

enum AgingMatching {
    Fifo,
    Specific(AgingLinkKey),
}

impl TryFrom<(MatchMethod, Option<String>)> for AgingMatching {
    type Error = CliError;

    fn try_from((method, link_key): (MatchMethod, Option<String>)) -> Result<Self, Self::Error> {
        match (method, link_key) {
            (MatchMethod::Fifo, None) => Ok(Self::Fifo),
            (MatchMethod::Fifo, Some(_)) => Err(CliError::Validation(
                "--link-key only applies with --method specific".into(),
            )),
            (MatchMethod::Specific, link_key) => Ok(Self::Specific(
                link_key
                    .map(AgingLinkKey::try_from)
                    .transpose()?
                    .unwrap_or_default(),
            )),
        }
    }
}

impl AgingMatching {
    fn method(&self) -> MatchMethod {
        match self {
            Self::Fifo => MatchMethod::Fifo,
            Self::Specific(_) => MatchMethod::Specific,
        }
    }

    fn link_key(&self) -> Option<&str> {
        match self {
            Self::Fifo => None,
            Self::Specific(key) => Some(&key.0),
        }
    }
}

enum AgingGrouping {
    Ungrouped { combine: bool },
    PerAccount(String),
    AcrossAccounts(String),
}

impl From<(Option<String>, bool)> for AgingGrouping {
    fn from((key, across): (Option<String>, bool)) -> Self {
        match (key, across) {
            (Some(key), false) => Self::PerAccount(key),
            (Some(key), true) => Self::AcrossAccounts(key),
            // Preserve the presentation preference even when no grouping key was supplied.
            (None, combine) => Self::Ungrouped { combine },
        }
    }
}

impl AgingGrouping {
    fn key(&self) -> Option<&str> {
        match self {
            Self::Ungrouped { .. } => None,
            Self::PerAccount(key) | Self::AcrossAccounts(key) => Some(key),
        }
    }

    fn across(&self) -> bool {
        matches!(
            self,
            Self::AcrossAccounts(_) | Self::Ungrouped { combine: true }
        )
    }
}

impl TryFrom<&[String]> for NonEmpty<AccountSelector> {
    type Error = CliError;

    fn try_from(accounts: &[String]) -> Result<Self, Self::Error> {
        Self::try_from(accounts.iter().cloned().map(Into::into).collect::<Vec<_>>())
            .map_err(|_| CliError::Usage("provide at least one --account".into()))
    }
}

struct AgingAccounts {
    accounts: NonEmpty<AccountSelector>,
    child_prefixes: Vec<String>,
}

impl TryFrom<(NonEmpty<AccountSelector>, bool)> for AgingAccounts {
    type Error = CliError;

    fn try_from(
        (accounts, include_children): (NonEmpty<AccountSelector>, bool),
    ) -> Result<Self, Self::Error> {
        let child_prefixes = if include_children {
            accounts
                .iter()
                .map(|code| validated_child_prefix(code.as_ref()).map(str::to_owned))
                .collect::<Result<_, _>>()?
        } else {
            Vec::new()
        };
        Ok(Self {
            accounts,
            child_prefixes,
        })
    }
}

impl AgingAccounts {
    fn resolve(self, company: &Company<'_>) -> Result<Vec<db::AccountRow>, CliError> {
        let mut selected = BTreeMap::new();
        for code in self.accounts.iter() {
            if !selected.contains_key(code.as_ref()) {
                let account = db::accounts::get_account(company, code.as_ref())?;
                selected.insert(account.code.clone(), account);
            }
        }
        if !self.child_prefixes.is_empty() {
            let all = db::accounts::list_accounts(
                company,
                &db::ListAccountParams {
                    type_filter: None,
                    name_filter: None,
                },
            )?;
            for account in all {
                if self
                    .child_prefixes
                    .iter()
                    .any(|prefix| account.code.starts_with(prefix))
                {
                    selected.entry(account.code.clone()).or_insert(account);
                }
            }
        }
        Ok(selected.into_values().collect())
    }
}

impl TryFrom<AgingSelection> for AgingRequest {
    type Error = CliError;

    fn try_from(selection: AgingSelection) -> Result<Self, Self::Error> {
        Ok(Self {
            accounts: (selection.accounts, selection.include_children).try_into()?,
            as_of: selection.as_of,
            currency: selection.currency,
            buckets: selection
                .buckets
                .as_deref()
                .map(str::parse)
                .transpose()?
                .unwrap_or_default(),
            projection: AgingProjection {
                matching: (selection.method, selection.link_key).try_into()?,
                grouping: (selection.group_by, selection.across).into(),
                group_by_counterparty: selection.group_by_counterparty.into(),
                filters: metadata_filter::parse_filters(&selection.filters)?,
                detail: selection.detail,
                include_children: selection.include_children,
            },
        })
    }
}

impl TryFrom<&crate::cli::AgingCommandArgs> for AgingRequest {
    type Error = CliError;

    fn try_from(args: &crate::cli::AgingCommandArgs) -> Result<Self, Self::Error> {
        if args.group_across_accounts
            && args.group_by_metadata.is_none()
            && !args.group_by_counterparty.unwrap_or_default()
        {
            return Err(CliError::Usage(
                "--group-across-accounts requires --group-by-counterparty or --group-by-metadata"
                    .into(),
            ));
        }
        AgingSelection {
            accounts: args.account.as_slice().try_into()?,
            include_children: args.include_children,
            as_of: args.as_of.map(NaiveDate::from).into(),
            buckets: args.buckets.clone(),
            group_by: args.group_by_metadata.clone(),
            group_by_counterparty: args.group_by_counterparty.unwrap_or_default().into(),
            currency: args.currency,
            method: args.method.map(Into::into).unwrap_or_default(),
            link_key: args.link_key.clone(),
            detail: args.detail,
            across: args.group_across_accounts,
            filters: args.filter_metadata.clone(),
        }
        .try_into()
    }
}

impl TryFrom<&AgingOptions<'_>> for AgingRequest {
    type Error = CliError;

    fn try_from(options: &AgingOptions<'_>) -> Result<Self, Self::Error> {
        AgingSelection {
            accounts: options.accounts.try_into()?,
            include_children: options.include_children,
            as_of: options.as_of.into(),
            buckets: Some(options.buckets.to_owned()),
            group_by: options.group_by_metadata.map(str::to_owned),
            group_by_counterparty: db::counterparties::CounterpartyGrouping::default(),
            currency: options.currency,
            method: options.method,
            link_key: options.link_key.map(str::to_owned),
            detail: options.detail,
            across: options.group_across_accounts,
            filters: options.filter_metadata.to_vec(),
        }
        .try_into()
    }
}

/// Execute `bk report aging`.
///
/// # Errors
///
/// Returns errors for invalid selections, missing data or rendering failures.
pub fn run(
    cli: &Cli,
    db: &Db,
    company: &str,
    opts: &AgingOptions<'_>,
    format: OutputFormat,
    use_color: bool,
) -> Result<(), CliError> {
    let request = AgingRequest::try_from(opts)?;
    let report = db.read_snapshot(|reader| {
        let company = Company::bind(reader, company.parse()?)?;
        request.compute(reader, &company)
    })?;
    let mut stdout = std::io::stdout().lock();
    let mut output = ReportOutput::new(format, use_color, &mut stdout);
    report.render(
        &ReportPresentation::cli(
            cli,
            Operation::ReportAging,
            company,
            ChartRequest::default(),
        ),
        &mut output,
    )
}

pub(super) struct AgingResponse {
    report: MultiAgingReport,
    links: CompanyLinks,
    selected: Vec<String>,
    as_of: NaiveDate,
    currency: Currency,
    projection: AgingProjection,
}

impl AgingRequest {
    pub(super) fn compute(
        self,
        reader: ReadConn<'_>,
        company: &Company<'_>,
    ) -> Result<AgingResponse, CliError> {
        let accounts = self.accounts.resolve(company)?;
        let selected: Vec<_> = accounts
            .iter()
            .map(|account| account.code.clone())
            .collect();
        let kind = common_kind(&accounts)?;
        let slug = company.slug().as_str();
        let currency = resolve_currency(reader, slug, self.currency)?;
        let as_of = self.as_of.into();
        let parties = self
            .projection
            .group_by_counterparty
            .then(|| db::counterparties::linked_party_labels(company, as_of, currency))
            .transpose()?;
        let method = self.projection.matching.method();
        let (payment_links, allocations) = match method {
            MatchMethod::Specific => (
                PaymentLinks::load(reader, slug, Some(as_of))?,
                Allocations::load(reader, slug, as_of)?,
            ),
            MatchMethod::Fifo => (PaymentLinks::default(), Allocations::default()),
        };
        let reversals = Reversals::load(reader, slug)?;
        let scope = AgingScope {
            kind,
            as_of,
            currency,
            buckets: self.buckets,
            method,
            group_by: self.projection.grouping.key(),
            parties: parties.as_ref(),
            link_key: self.projection.matching.link_key(),
            payment_links: &payment_links,
            allocations: &allocations,
            reversals: &reversals,
            filters: &self.projection.filters,
            selected: &selected,
        };
        let mut links = CompanyLinks::default();
        let per_account = accounts
            .into_iter()
            .map(|account| age_account(reader, slug, account, &scope, &mut links))
            .collect::<Result<Vec<_>, _>>()?;
        let report = combine(kind, method, scope.buckets, per_account)?;
        Ok(AgingResponse {
            report,
            links,
            selected,
            as_of,
            currency,
            projection: self.projection,
        })
    }
}

impl AgingResponse {
    pub(super) fn render(
        &self,
        context: &ReportPresentation<'_>,
        output: &mut ReportOutput<'_>,
    ) -> Result<(), CliError> {
        let report = &self.report;
        let as_of = self.as_of.to_string();
        let ctx = RenderContext {
            kind: report.kind,
            as_of: &as_of,
            currency: self.currency,
            group_by: if self.projection.group_by_counterparty {
                Some("counterparty")
            } else {
                self.projection.grouping.key()
            },
            link_key: self.projection.matching.link_key(),
            detail: self.projection.detail,
            across: self.projection.grouping.across(),
            include_children: self.projection.include_children,
            filters: &self.projection.filters,
            links: &self.links,
        };
        match output.format {
            OutputFormat::Table => writeln!(
                output.writer,
                "{}",
                render_table(report, &ctx, output.use_color)
            )?,
            OutputFormat::Json => {
                output.write_json(context.meta(), aging_json(report, &ctx), None)?;
            }
            OutputFormat::Csv => write!(output.writer, "{}", render_csv(report, &ctx)?)?,
        }
        if !context.quiet {
            for unmatched in &report.unmatched_links {
                eprintln!("[warn] {}", describe_unmatched(unmatched, report, &ctx));
            }
            eprintln!(
                "[ok] aging report generated for account{} {}",
                if self.selected.len() == 1 { "" } else { "s" },
                self.selected.join(", "),
            );
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Summary rows (shared by table and CSV)
// ---------------------------------------------------------------------------

/// What a summary row totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowKind {
    /// One counterparty (within an account, or across accounts).
    Counterparty,
    /// One account: its only row when ungrouped, else its subtotal.
    Account,
    /// The grand total.
    Total,
}

impl RowKind {
    fn csv(self) -> &'static str {
        match self {
            Self::Counterparty => "counterparty",
            Self::Account => "account",
            Self::Total => "total",
        }
    }
}

/// One line of the summary, with the open items it totals (`--detail`).
struct SummaryRow<'a> {
    kind: RowKind,
    account: Option<&'a db::AccountRow>,
    /// Counterparty label (grouped reports only).
    counterparty: Option<&'a str>,
    bucket_totals: &'a BucketTotals,
    total_open: i64,
    unapplied_credit: i64,
    matching: MatchingSummary,
    /// `(account code, item)` for leaf rows; empty for subtotals.
    items: Vec<(&'a str, &'a AgedItem)>,
}

impl SummaryRow<'_> {
    fn net(&self) -> i64 {
        self.total_open - self.unapplied_credit
    }
}

fn account_row(a: &AccountAging, with_items: bool) -> SummaryRow<'_> {
    SummaryRow {
        kind: RowKind::Account,
        account: Some(&a.account),
        counterparty: None,
        bucket_totals: &a.report.bucket_totals,
        total_open: a.report.total_open,
        unapplied_credit: a.report.unapplied_credit,
        matching: a.report.matching,
        items: if with_items {
            a.report
                .groups
                .iter()
                .flat_map(|g| g.items.iter().map(|i| (a.account.code.as_str(), i)))
                .collect()
        } else {
            Vec::new()
        },
    }
}

/// The summary rows, in display order:
///
/// - ungrouped: one `Account` row per account (carrying its items);
/// - grouped: per account, its `Counterparty` rows then (with several
///   accounts) an `Account` subtotal; with `across`, the combined
///   `Counterparty` rows first, then (with several accounts) the `Account`
///   subtotals;
///
/// and finally the `Total` row.
fn summary_rows<'a>(r: &'a MultiAgingReport, ctx: &RenderContext<'_>) -> Vec<SummaryRow<'a>> {
    let multi = r.accounts.len() > 1;
    let mut rows = Vec::new();
    if ctx.group_by.is_none() {
        rows.extend(r.accounts.iter().map(|a| account_row(a, true)));
    } else if ctx.across {
        rows.extend(r.groups.iter().map(|g| SummaryRow {
            kind: RowKind::Counterparty,
            account: None,
            counterparty: Some(g.counterparty.as_deref().unwrap_or(ALL_LABEL)),
            bucket_totals: &g.bucket_totals,
            total_open: g.total_open,
            unapplied_credit: g.unapplied_credit,
            matching: g.matching,
            items: g.items.iter().map(|(c, i)| (c.as_str(), i)).collect(),
        }));
        if multi {
            rows.extend(r.accounts.iter().map(|a| account_row(a, false)));
        }
    } else {
        for a in &r.accounts {
            rows.extend(a.report.groups.iter().map(|g| {
                SummaryRow {
                    kind: RowKind::Counterparty,
                    account: Some(&a.account),
                    counterparty: Some(group_label(g)),
                    bucket_totals: &g.bucket_totals,
                    total_open: g.total_open,
                    unapplied_credit: g.unapplied_credit,
                    matching: g.matching,
                    items: g
                        .items
                        .iter()
                        .map(|i| (a.account.code.as_str(), i))
                        .collect(),
                }
            }));
            if multi {
                rows.push(account_row(a, false));
            }
        }
    }
    rows.push(SummaryRow {
        kind: RowKind::Total,
        account: None,
        counterparty: None,
        bucket_totals: &r.bucket_totals,
        total_open: r.total_open,
        unapplied_credit: r.unapplied_credit,
        matching: r.matching,
        items: Vec::new(),
    });
    rows
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

struct RenderContext<'a> {
    kind: AgingKind,
    as_of: &'a str,
    currency: Currency,
    group_by: Option<&'a str>,
    link_key: Option<&'a str>,
    detail: bool,
    across: bool,
    include_children: bool,
    filters: &'a [MetadataFilter],
    /// Details of the transactions links resolved to.
    links: &'a CompanyLinks,
}

/// Note printed with the table explaining the aging basis.
fn basis_note(method: MatchMethod, link_key: Option<&str>) -> String {
    let matching = match method {
        MatchMethod::Fifo => {
            "settlements are applied FIFO to the oldest open charges; document allocations and \
             links are ignored"
                .to_string()
        }
        MatchMethod::Specific => format!(
            "document allocations apply their exact amounts to the allocated invoice or bill; \
             the rest of a settlement linked to a charge (payment links, or metadata key `{}`) \
             is applied to that charge next, and anything left FIFO to the oldest open charges",
            link_key.unwrap_or(DEFAULT_LINK_KEY)
        ),
    };
    format!(
        "Ages are measured from transaction dates, not due dates; {matching}. Transactions \
         dated after the as-of date are ignored, and a reversed transaction and its reversal \
         (txn reverse) cancel out."
    )
}

/// One-line description of an unmatched link (warnings and table output).
fn describe_unmatched(u: &UnmatchedLink, r: &MultiAgingReport, ctx: &RenderContext<'_>) -> String {
    let account = u
        .account
        .as_deref()
        .filter(|_| r.accounts.len() > 1)
        .map_or_else(String::new, |a| format!("{a}, "));
    let who = u
        .counterparty
        .as_deref()
        .map_or_else(String::new, |c| format!(", {c}"));
    let resolved = u
        .resolved
        .and_then(|r| ctx.links.describe(r))
        .map_or_else(String::new, |r| {
            format!("resolved to {}, but ", r.describe())
        });
    let shown = u
        .link
        .as_str()
        .map_or_else(|| u.link.to_string(), str::to_string);
    let link = match (u.source(), u.reason) {
        (LinkSource::PaymentLink, UnmatchedReason::ReversedDirection) => {
            format!("payment link from charge {shown} to this settlement")
        }
        (LinkSource::PaymentLink, _) => format!("payment link to {shown}"),
        (LinkSource::Allocation, _) => {
            let amount = u.allocation.as_ref().map_or_else(String::new, |a| {
                format!(" of {}", format_minor_grouped(a.amount, ctx.currency))
            });
            format!("allocation{amount} to document {shown}")
        }
        (LinkSource::Metadata, _) => format!(
            "link {}={}",
            ctx.link_key.unwrap_or(DEFAULT_LINK_KEY),
            u.link
        ),
    };
    let fix = match (u.reason, u.target.as_ref()) {
        (UnmatchedReason::ReversedDirection, Some(LinkTarget::PaymentLink(charge))) => format!(
            " (undo that link and record txn link {} {charge} --kind payment: the source is \
             the payment, the target the charge)",
            u.settlement_transaction_id.get()
        ),
        _ => String::new(),
    };
    format!(
        "settlement txn {} ({account}{}{who}, {}): {link} ignored -- {resolved}{}{fix}; {}",
        u.settlement_transaction_id.get(),
        u.settlement_date.format("%Y-%m-%d"),
        format_minor_grouped(u.settlement_amount, ctx.currency),
        u.reason.describe(),
        u.fallback.describe(),
    )
}

/// `n settlement(s) (amount)` for the matching summary.
fn describe_tally(tally: MatchTally, currency: Currency) -> String {
    format!(
        "{} settlement{} ({})",
        tally.settlements,
        if tally.settlements == 1 { "" } else { "s" },
        format_minor_grouped(tally.amount, currency),
    )
}

/// How a report's matching summary is labelled and explained.
#[derive(Debug, Clone, Copy)]
struct MatchingView<'a> {
    method: MatchMethod,
    /// The metadata link key in use.
    link_key: Option<&'a str>,
    scope: MatchingScope,
    currency: Currency,
}

/// The matching summary line, and a note when any amount was applied FIFO.
fn matching_lines(m: MatchingSummary, view: MatchingView<'_>) -> Vec<String> {
    let scope = match view.scope {
        MatchingScope::AllSettlements => "",
        MatchingScope::ShownItems => " (amounts applied to the items shown)",
    };
    let mut lines = vec![format!(
        "Matching{scope}: {} applied by document allocation; {} applied by link; {} applied \
         oldest-first (FIFO).",
        describe_tally(m.allocated, view.currency),
        describe_tally(m.linked, view.currency),
        describe_tally(m.fifo, view.currency),
    )];
    if m.fifo.amount > 0 {
        let why = match view.method {
            MatchMethod::Fifo => "--method fifo ignores document allocations and links",
            MatchMethod::Specific => "no allocation or usable link said which charge it paid",
        };
        lines.push(format!(
            "Note: {} was applied to the oldest open charges because {why}, so the ages of \
             the charges left open assume oldest-first payment. Allocate payments to typed \
             invoices and bills (document allocate), or link them to journal charges (txn link \
             PAYMENT CHARGE --kind payment, or {} metadata), to age them exactly.",
            format_minor_grouped(m.fifo.amount, view.currency),
            view.link_key.unwrap_or(DEFAULT_LINK_KEY),
        ));
    }
    lines
}

/// One line per settlement amount applied to an open charge (`--detail`).
fn describe_applications(applied: &[Application], currency: Currency) -> String {
    applied
        .iter()
        .map(|a| {
            format!(
                "txn {} {} {} {}",
                a.settlement_transaction_id,
                a.settlement_date.format("%Y-%m-%d"),
                format_minor_grouped(a.amount, currency),
                match a.by {
                    AppliedBy::Allocation => "by allocation",
                    AppliedBy::Link => "by link",
                    AppliedBy::Fifo => "FIFO",
                },
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}
fn group_label(g: &GroupAging) -> &str {
    g.counterparty.as_deref().unwrap_or(ALL_LABEL)
}

fn styled(text: &str, style: anstyle::Style, use_color: bool) -> String {
    if use_color {
        format!("{style}{text}{reset}", reset = anstyle::Reset)
    } else {
        text.to_string()
    }
}

/// Net amount for display: a net credit is negative and marked `CR`.
fn format_net(net: i64, currency: Currency) -> String {
    let amount = format_minor_grouped(net, currency);
    if net < 0 {
        format!("{amount} CR")
    } else {
        amount
    }
}

fn new_table() -> Table {
    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_content_arrangement(ContentArrangement::Dynamic);
    table
}

fn right(text: String) -> Cell {
    Cell::new(text).set_alignment(CellAlignment::Right)
}

/// Whether the summary table needs an Account column: always without
/// grouping (the account is the row), and with several accounts.
fn shows_account_column(r: &MultiAgingReport, ctx: &RenderContext<'_>) -> bool {
    ctx.group_by.is_none() || r.accounts.len() > 1
}

/// The label columns of a summary row (Account and/or Counterparty).
fn label_cells(row: &SummaryRow<'_>, account_col: bool, grouped: bool) -> Vec<String> {
    let account = match (row.kind, row.account) {
        (RowKind::Total, _) => "Total".to_string(),
        (RowKind::Account, Some(a)) if !grouped => format!("{} {}", a.code, a.name),
        (_, Some(a)) => a.code.clone(),
        (_, None) => String::new(),
    };
    let counterparty = match row.kind {
        RowKind::Counterparty => row.counterparty.unwrap_or_default().to_string(),
        RowKind::Account => "Subtotal".to_string(),
        RowKind::Total if account_col => String::new(),
        RowKind::Total => "Total".to_string(),
    };
    match (account_col, grouped) {
        (true, true) => vec![account, counterparty],
        (true, false) => vec![account],
        (false, _) => vec![counterparty],
    }
}

fn render_summary_table(
    r: &MultiAgingReport,
    rows: &[SummaryRow<'_>],
    ctx: &RenderContext<'_>,
    use_color: bool,
) -> Table {
    let bold = anstyle::Style::new().bold();
    let currency = ctx.currency;
    let account_col = shows_account_column(r, ctx);
    let mut table = new_table();

    let mut header = Vec::new();
    if account_col {
        header.push("Account".to_string());
    }
    if let Some(k) = ctx.group_by {
        header.push(format!("Counterparty ({k})"));
    }
    header.extend(r.buckets.iter().map(|b| b.label.clone()));
    header.extend(["Total Open", "Unapplied Credit", "Net"].map(str::to_string));
    table.set_header(
        header
            .iter()
            .map(|h| Cell::new(styled(h, bold, use_color)))
            .collect::<Vec<_>>(),
    );

    for row in rows {
        let emphasis = row.kind != RowKind::Counterparty && ctx.group_by.is_some()
            || row.kind == RowKind::Total;
        let cell = |text: String| {
            if emphasis {
                styled(&text, bold, use_color)
            } else {
                text
            }
        };
        let mut cells: Vec<Cell> = label_cells(row, account_col, ctx.group_by.is_some())
            .into_iter()
            .map(|t| Cell::new(cell(t)))
            .collect();
        cells.extend(
            r.buckets
                .amounts(row.bucket_totals)
                .map(|(_, value)| right(cell(format_minor_grouped(value, currency)))),
        );
        cells.push(right(cell(format_minor_grouped(row.total_open, currency))));
        cells.push(right(cell(format_minor_grouped(
            row.unapplied_credit,
            currency,
        ))));
        cells.push(right(cell(format_net(row.net(), currency))));
        table.add_row(cells);
    }
    table
}

/// Title of a leaf row's open-item table; the account is named only when
/// several accounts are aged.
fn detail_title(row: &SummaryRow<'_>, multi: bool) -> String {
    match (row.account, row.counterparty) {
        (Some(a), Some(c)) if multi => format!("{} / {c}", a.code),
        (Some(a), None) => format!("{} {}", a.code, a.name),
        (_, Some(c)) => c.to_string(),
        (None, None) => ALL_LABEL.to_string(),
    }
}

/// Open-item tables for `--detail`, one per leaf row.
fn render_detail(
    r: &MultiAgingReport,
    rows: &[SummaryRow<'_>],
    ctx: &RenderContext<'_>,
    use_color: bool,
) -> Vec<String> {
    let bold = anstyle::Style::new().bold();
    let currency = ctx.currency;
    let multi = r.accounts.len() > 1;
    let leaf = if ctx.group_by.is_some() {
        RowKind::Counterparty
    } else {
        RowKind::Account
    };
    let mut lines = Vec::new();
    for row in rows.iter().filter(|row| row.kind == leaf) {
        lines.push(String::new());
        lines.push(styled(
            &format!("Open items -- {}", detail_title(row, multi)),
            bold,
            use_color,
        ));
        if row.items.is_empty() {
            lines.push("  (no open items)".to_string());
        } else {
            let mut table = new_table();
            let mut header = Vec::new();
            if multi {
                header.push("Account");
            }
            header.extend([
                "Date",
                "Txn",
                "Reference",
                "Description",
                "Age",
                "Bucket",
                "Original",
                "Open",
                "Settlements applied",
            ]);
            table.set_header(
                header
                    .into_iter()
                    .map(|h| Cell::new(styled(h, bold, use_color)))
                    .collect::<Vec<_>>(),
            );
            for (code, a) in &row.items {
                let mut cells = Vec::new();
                if multi {
                    cells.push(Cell::new(code));
                }
                cells.extend([
                    Cell::new(a.item.date.format("%Y-%m-%d")),
                    right(a.item.transaction_id.to_string()),
                    Cell::new(a.item.reference.as_deref().unwrap_or("")),
                    Cell::new(&a.item.description),
                    right(a.age_days.to_string()),
                    Cell::new(&r.buckets.classify(a.age_days).label),
                    right(format_minor_grouped(a.item.original, currency)),
                    right(format_minor_grouped(a.item.open, currency)),
                    Cell::new(describe_applications(&a.item.applied, currency)),
                ]);
                table.add_row(cells);
            }
            lines.push(table.to_string());
        }
        if row.unapplied_credit > 0 {
            lines.push(format!(
                "  Unapplied credit: {} (net {})",
                format_minor_grouped(row.unapplied_credit, currency),
                format_net(row.net(), currency)
            ));
        }
    }
    lines
}

/// Report title: the account, or the number and codes of the accounts.
fn title(r: &MultiAgingReport, ctx: &RenderContext<'_>) -> String {
    let accounts = match r.accounts.as_slice() {
        [one] => format!("{} {}", one.account.code, one.account.name),
        many => format!(
            "{} accounts ({})",
            many.len(),
            many.iter()
                .map(|a| a.account.code.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    format!(
        "{} -- {accounts} as of {} ({})",
        ctx.kind.title(),
        ctx.as_of,
        ctx.currency.code()
    )
}

/// The closing lines: tie-out to the balance (or the filter caveat), basis,
/// and the net-credit note.
fn footer(r: &MultiAgingReport, ctx: &RenderContext<'_>, use_color: bool) -> Vec<String> {
    let dim = anstyle::Style::new().dimmed();
    let currency = ctx.currency;
    let balance_label = if r.accounts.len() > 1 {
        format!("Combined balance of {} accounts", r.accounts.len())
    } else {
        "Account balance".to_string()
    };
    let mut lines = vec![String::new()];
    if ctx.filters.is_empty() {
        lines.push(format!(
            "{balance_label}: {} = total open {} - unapplied credit {}",
            format_net(r.account_balance, currency),
            format_minor_grouped(r.total_open, currency),
            format_minor_grouped(r.unapplied_credit, currency),
        ));
    } else {
        lines.push(format!(
            "{balance_label} (unfiltered): {}",
            format_net(r.account_balance, currency)
        ));
        lines.push(styled(
            "Filtered: only open charges whose metadata matches are shown, net of every \
             settlement applied to them; unapplied credit is not shown.",
            dim,
            use_color,
        ));
    }
    lines.push(styled(&basis_note(r.method, ctx.link_key), dim, use_color));
    lines.extend(matching_lines(
        r.matching,
        MatchingView {
            method: r.method,
            link_key: ctx.link_key,
            scope: r.matching_scope,
            currency,
        },
    ));
    let net_credit = r
        .accounts
        .iter()
        .flat_map(|a| &a.report.groups)
        .any(|g| g.net() < 0);
    if net_credit {
        lines.push(styled(ctx.kind.net_credit_note(), dim, use_color));
    }
    lines
}

fn render_table(r: &MultiAgingReport, ctx: &RenderContext<'_>, use_color: bool) -> String {
    let bold = anstyle::Style::new().bold();
    let rows = summary_rows(r, ctx);

    let mut lines = vec![styled(&title(r, ctx), bold, use_color)];
    if !ctx.filters.is_empty() {
        lines.push(format!(
            "Metadata filter: {}",
            metadata_filter::describe(ctx.filters)
        ));
    }
    lines.push(String::new());
    lines.push(render_summary_table(r, &rows, ctx, use_color).to_string());

    if ctx.detail {
        lines.extend(render_detail(r, &rows, ctx, use_color));
    }

    if !r.unmatched_links.is_empty() {
        lines.push(String::new());
        lines.push(styled("Unmatched links (not honoured):", bold, use_color));
        for u in &r.unmatched_links {
            lines.push(format!("  {}", describe_unmatched(u, r, ctx)));
        }
    }

    lines.extend(footer(r, ctx, use_color));
    lines.join("\n")
}

#[derive(Serialize)]
struct BucketAmountJson<'a> {
    label: &'a str,
    #[serde(flatten)]
    amount: MoneyField,
}

#[derive(Serialize)]
struct OpenItemJson<'a> {
    account: &'a str,
    transaction_id: TransactionId,
    date: String,
    reference: Option<&'a str>,
    description: &'a str,
    age_days: i64,
    bucket: &'a str,
    #[serde(flatten)]
    original_amount: MoneyField,
    #[serde(flatten)]
    open_amount: MoneyField,
    /// The settlement amounts applied to this charge, in order.
    applied: Vec<ApplicationJson>,
}

#[derive(Serialize)]
struct ApplicationJson {
    settlement_transaction_id: TransactionId,
    settlement_date: String,
    #[serde(flatten)]
    amount: MoneyField,
    by: AppliedBy,
}

#[derive(Serialize)]
struct TallyJson {
    settlements: usize,
    #[serde(flatten)]
    amount: MoneyField,
}

/// How settlements were applied: by document allocation, by link, or
/// oldest-first (FIFO).
#[derive(Serialize)]
struct MatchingJson {
    /// What the tallies count: `all_settlements`, or `shown_items` under
    /// `--filter-metadata`.
    scope: MatchingScope,
    allocated: TallyJson,
    linked: TallyJson,
    fifo: TallyJson,
}

impl MatchingJson {
    fn new(m: MatchingSummary, scope: MatchingScope, currency: Currency) -> Self {
        let tally = |t: MatchTally| TallyJson {
            settlements: t.settlements,
            amount: MoneyField::new("amount", Money::from_minor(t.amount, currency)),
        };
        Self {
            scope,
            allocated: tally(m.allocated),
            linked: tally(m.linked),
            fifo: tally(m.fifo),
        }
    }
}

/// The allocation an unmatched entry is about.
#[derive(Serialize)]
struct AllocationJson<'a> {
    id: &'a str,
    document_id: &'a str,
    document_number: &'a str,
    charge_transaction_id: TransactionId,
    #[serde(flatten)]
    amount: MoneyField,
    /// `active`, `after_as_of` or `reversed` at the as-of date.
    status: &'static str,
}

impl<'a> AllocationJson<'a> {
    fn new(a: &'a Allocation, currency: Currency) -> Self {
        Self {
            id: &a.id,
            document_id: &a.document_id,
            document_number: &a.document,
            charge_transaction_id: a.charge,
            amount: money_field("amount", a.amount, currency),
            status: match a.status {
                AllocationStatus::Active => "active",
                AllocationStatus::AfterAsOf => "after_as_of",
                AllocationStatus::Reversed => "reversed",
            },
        }
    }
}

#[derive(Serialize)]
struct GroupJson<'a> {
    counterparty: Option<&'a str>,
    #[serde(flatten)]
    totals: TotalsJson<'a>,
    matching: MatchingJson,
    open_items: Vec<OpenItemJson<'a>>,
}

#[derive(Serialize)]
struct TotalsJson<'a> {
    buckets: Vec<BucketAmountJson<'a>>,
    #[serde(flatten)]
    total_open: MoneyField,
    #[serde(flatten)]
    unapplied_credit: MoneyField,
    #[serde(flatten)]
    net: MoneyField,
    net_credit: bool,
}

#[derive(Serialize)]
struct UnmatchedLinkJson<'a> {
    account: Option<&'a str>,
    settlement_transaction_id: TransactionId,
    settlement_date: String,
    #[serde(flatten)]
    settlement_amount: MoneyField,
    counterparty: Option<&'a str>,
    /// `allocation`, `payment_link` or `metadata`.
    source: LinkSource,
    link: &'a Value,
    /// The transaction the link resolved to (`null` when it names none).
    resolved: Option<ResolvedLink>,
    reason: UnmatchedReason,
    /// What the settlement was applied by instead: `allocation`,
    /// `payment_link`, `metadata` or `fifo`.
    fallback: Fallback,
    /// The allocation, for `source: allocation` (`null` otherwise).
    allocation: Option<AllocationJson<'a>>,
}

#[derive(Serialize)]
struct AccountAgingJson<'a> {
    code: &'a str,
    name: &'a str,
    r#type: &'a str,
    groups: Vec<GroupJson<'a>>,
    totals: TotalsJson<'a>,
    matching: MatchingJson,
    #[serde(flatten)]
    account_balance: MoneyField,
    unmatched_links: Vec<UnmatchedLinkJson<'a>>,
}

#[derive(Serialize)]
struct AgingJson<'a> {
    kind: AgingKind,
    as_of: &'a str,
    currency: &'a str,
    include_children: bool,
    group_by: Option<&'a str>,
    group_across_accounts: bool,
    metadata_filters: &'a [MetadataFilter],
    method: MatchMethod,
    link_key: Option<&'a str>,
    basis: &'static str,
    /// How every settlement was applied (before any metadata filter).
    matching: MatchingJson,
    buckets: Vec<&'a Bucket>,
    accounts: Vec<AccountAgingJson<'a>>,
    groups: Vec<GroupJson<'a>>,
    totals: TotalsJson<'a>,
    #[serde(flatten)]
    account_balance: MoneyField,
    unmatched_links: Vec<UnmatchedLinkJson<'a>>,
}

fn money_field(key: &'static str, amount: i64, currency: Currency) -> MoneyField {
    MoneyField::new(key, Money::from_minor(i128::from(amount), currency))
}

fn bucket_amounts<'a>(
    buckets: &'a Buckets,
    amounts: &BucketTotals,
    currency: Currency,
) -> Vec<BucketAmountJson<'a>> {
    buckets
        .amounts(amounts)
        .map(|(b, amount)| BucketAmountJson {
            label: &b.label,
            amount: money_field("amount", amount, currency),
        })
        .collect()
}

fn item_json<'a>(
    buckets: &'a Buckets,
    account: &'a str,
    a: &'a AgedItem,
    currency: Currency,
) -> OpenItemJson<'a> {
    OpenItemJson {
        account,
        transaction_id: a.item.transaction_id,
        date: a.item.date.format("%Y-%m-%d").to_string(),
        reference: a.item.reference.as_deref(),
        description: &a.item.description,
        age_days: a.age_days,
        bucket: &buckets.classify(a.age_days).label,
        original_amount: money_field("original_amount", a.item.original, currency),
        open_amount: money_field("open_amount", a.item.open, currency),
        applied: a
            .item
            .applied
            .iter()
            .map(|p| ApplicationJson {
                settlement_transaction_id: p.settlement_transaction_id,
                settlement_date: p.settlement_date.format("%Y-%m-%d").to_string(),
                amount: money_field("amount", p.amount, currency),
                by: p.by,
            })
            .collect(),
    }
}

fn totals_json<'a>(
    buckets: &'a Buckets,
    bucket_totals: &BucketTotals,
    total_open: i64,
    unapplied_credit: i64,
    currency: Currency,
) -> TotalsJson<'a> {
    let net = total_open - unapplied_credit;
    TotalsJson {
        buckets: bucket_amounts(buckets, bucket_totals, currency),
        total_open: money_field("total_open", total_open, currency),
        unapplied_credit: money_field("unapplied_credit", unapplied_credit, currency),
        net: money_field("net", net, currency),
        net_credit: net < 0,
    }
}

fn unmatched_json<'a>(
    links: &'a [UnmatchedLink],
    resolved: &CompanyLinks,
    currency: Currency,
) -> Vec<UnmatchedLinkJson<'a>> {
    links
        .iter()
        .map(|u| UnmatchedLinkJson {
            account: u.account.as_deref(),
            settlement_transaction_id: u.settlement_transaction_id,
            settlement_date: u.settlement_date.format("%Y-%m-%d").to_string(),
            settlement_amount: money_field("settlement_amount", u.settlement_amount, currency),
            counterparty: u.counterparty.as_deref(),
            source: u.source(),
            link: &u.link,
            resolved: u.resolved.and_then(|r| resolved.describe(r)),
            reason: u.reason,
            fallback: u.fallback,
            allocation: u
                .allocation
                .as_ref()
                .map(|a| AllocationJson::new(a, currency)),
        })
        .collect()
}

fn account_json<'a>(
    buckets: &'a Buckets,
    a: &'a AccountAging,
    links: &CompanyLinks,
    currency: Currency,
) -> AccountAgingJson<'a> {
    let r = &a.report;
    let code = a.account.code.as_str();
    AccountAgingJson {
        code,
        name: &a.account.name,
        r#type: a.account.account_type.code(),
        groups: r
            .groups
            .iter()
            .map(|g| GroupJson {
                counterparty: g.counterparty.as_deref(),
                totals: totals_json(
                    buckets,
                    &g.bucket_totals,
                    g.total_open,
                    g.unapplied_credit,
                    currency,
                ),
                matching: MatchingJson::new(g.matching, r.matching_scope, currency),
                open_items: g
                    .items
                    .iter()
                    .map(|i| item_json(buckets, code, i, currency))
                    .collect(),
            })
            .collect(),
        totals: totals_json(
            buckets,
            &r.bucket_totals,
            r.total_open,
            r.unapplied_credit,
            currency,
        ),
        matching: MatchingJson::new(r.matching, r.matching_scope, currency),
        account_balance: money_field("account_balance", r.account_balance, currency),
        unmatched_links: unmatched_json(&r.unmatched_links, links, currency),
    }
}

/// JSON output: per-account sections (`accounts[]`), the counterparty groups
/// combined across accounts (`groups[]`), and combined `totals`. Amounts are
/// minor units; every open item names its `account`.
fn aging_json<'a>(r: &'a MultiAgingReport, ctx: &'a RenderContext<'_>) -> AgingJson<'a> {
    let b = &r.buckets;
    let currency = ctx.currency;
    let groups = r
        .groups
        .iter()
        .map(|g| GroupJson {
            counterparty: g.counterparty.as_deref(),
            totals: totals_json(
                b,
                &g.bucket_totals,
                g.total_open,
                g.unapplied_credit,
                currency,
            ),
            matching: MatchingJson::new(g.matching, r.matching_scope, currency),
            open_items: g
                .items
                .iter()
                .map(|(code, i)| item_json(b, code, i, currency))
                .collect(),
        })
        .collect();

    AgingJson {
        kind: ctx.kind,
        as_of: ctx.as_of,
        currency: ctx.currency.code(),
        include_children: ctx.include_children,
        group_by: ctx.group_by,
        group_across_accounts: ctx.across,
        metadata_filters: ctx.filters,
        method: r.method,
        link_key: ctx.link_key,
        basis: r.method.basis(),
        matching: MatchingJson::new(r.matching, r.matching_scope, currency),
        buckets: b.iter().collect(),
        accounts: r
            .accounts
            .iter()
            .map(|a| account_json(b, a, ctx.links, currency))
            .collect(),
        groups,
        totals: totals_json(
            b,
            &r.bucket_totals,
            r.total_open,
            r.unapplied_credit,
            currency,
        ),
        account_balance: money_field("account_balance", r.account_balance, currency),
        unmatched_links: unmatched_json(&r.unmatched_links, ctx.links, currency),
    }
}

fn csv_error(e: &csv::Error) -> CliError {
    CliError::General(format!("CSV serialization failed: {e}"))
}

fn csv_finish(wtr: csv::Writer<Vec<u8>>) -> Result<String, CliError> {
    let bytes = wtr
        .into_inner()
        .map_err(|e| CliError::General(format!("CSV flush failed: {e}")))?;
    String::from_utf8(bytes)
        .map_err(|e| CliError::General(format!("CSV output is not valid UTF-8: {e}")))
}

/// Item columns of the detail CSV.
const ITEM_COLUMNS: [&str; 8] = [
    "transaction_id",
    "date",
    "reference",
    "description",
    "age_days",
    "bucket",
    "original_amount",
    "open_amount",
];

/// Matching summary columns of the CSV, after `net`.
const MATCHING_COLUMNS: [&str; 6] = [
    "allocated_settlements",
    "allocated_amount",
    "linked_settlements",
    "linked_amount",
    "fifo_settlements",
    "fifo_amount",
];

fn matching_cells(m: MatchingSummary) -> [String; 6] {
    [
        m.allocated.settlements.to_string(),
        m.allocated.amount.to_string(),
        m.linked.settlements.to_string(),
        m.linked.amount.to_string(),
        m.fifo.settlements.to_string(),
        m.fifo.amount.to_string(),
    ]
}

/// `txn:amount:by` per application (`by` is `allocation`, `link` or
/// `fifo`), `;`-separated (the detail `applied` cell).
fn applied_cell(applied: &[Application]) -> String {
    applied
        .iter()
        .map(|a| {
            format!(
                "{}:{}:{}",
                a.settlement_transaction_id,
                a.amount,
                a.by.code()
            )
        })
        .collect::<Vec<_>>()
        .join(";")
}

/// CSV output. Amounts are in minor units; `net` is negative for a net credit.
///
/// Columns: `row_type, account, counterparty`, (with `--detail`) the
/// [`ITEM_COLUMNS`], then `<buckets...>, total_open, unapplied_credit, net`,
/// the [`MATCHING_COLUMNS`] and (with `--detail`) `applied`.
/// Rows follow the summary order (see [`summary_rows`]): `row_type` is
/// `counterparty`, `account` (an account's only row when ungrouped, else its
/// subtotal; subtotals appear only with several accounts) or `total`. With
/// `--detail`, `item` rows (one per open charge, its open amount in its
/// bucket column, the settlements applied to it in the matching columns and
/// `applied`) precede the row that totals them.
fn render_csv(r: &MultiAgingReport, ctx: &RenderContext<'_>) -> Result<String, CliError> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    let item_cols = if ctx.detail { ITEM_COLUMNS.len() } else { 0 };

    let mut header = vec!["row_type", "account", "counterparty"];
    if ctx.detail {
        header.extend(ITEM_COLUMNS);
    }
    header.extend(r.buckets.iter().map(|b| b.label.as_str()));
    header.extend(["total_open", "unapplied_credit", "net"]);
    header.extend(MATCHING_COLUMNS);
    if ctx.detail {
        header.push("applied");
    }
    wtr.write_record(&header).map_err(|e| csv_error(&e))?;

    let leaf = if ctx.group_by.is_some() {
        RowKind::Counterparty
    } else {
        RowKind::Account
    };
    for row in summary_rows(r, ctx) {
        if ctx.detail && row.kind == leaf {
            for (code, a) in &row.items {
                let item_bucket = r.buckets.classify(a.age_days);
                let mut rec = vec![
                    "item".to_string(),
                    (*code).to_string(),
                    row.counterparty.unwrap_or_default().to_string(),
                    a.item.transaction_id.to_string(),
                    a.item.date.format("%Y-%m-%d").to_string(),
                    a.item.reference.clone().unwrap_or_default(),
                    a.item.description.clone(),
                    a.age_days.to_string(),
                    item_bucket.label.clone(),
                    a.item.original.to_string(),
                    a.item.open.to_string(),
                ];
                rec.extend(r.buckets.iter().map(|bucket| {
                    if bucket == item_bucket {
                        a.item.open.to_string()
                    } else {
                        String::new()
                    }
                }));
                rec.extend([a.item.open.to_string(), String::new(), String::new()]);
                rec.extend(matching_cells(MatchingSummary::from_applications(
                    &a.item.applied,
                )));
                rec.push(applied_cell(&a.item.applied));
                wtr.write_record(&rec).map_err(|e| csv_error(&e))?;
            }
        }
        let mut rec = vec![
            row.kind.csv().to_string(),
            row.account.map(|a| a.code.clone()).unwrap_or_default(),
            row.counterparty.unwrap_or_default().to_string(),
        ];
        rec.extend(std::iter::repeat_n(String::new(), item_cols));
        rec.extend(
            r.buckets
                .amounts(row.bucket_totals)
                .map(|(_, value)| value.to_string()),
        );
        rec.push(row.total_open.to_string());
        rec.push(row.unapplied_credit.to_string());
        rec.push(row.net().to_string());
        rec.extend(matching_cells(row.matching));
        if ctx.detail {
            rec.push(String::new());
        }
        wtr.write_record(&rec).map_err(|e| csv_error(&e))?;
    }
    csv_finish(wtr)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap_or_else(|e| panic!("bad date {s}: {e}"))
    }

    fn mv(id: i64, date: &str, amount: i128) -> Result<Movement, CliError> {
        movement_with_links(id, date, amount, LinkSpec::None)
    }

    fn movement_with_links(
        id: i64,
        date: &str,
        amount: i128,
        links: LinkSpec,
    ) -> Result<Movement, CliError> {
        Movement::new(
            crate::db::ids::fixture_id(id)?,
            d(date),
            format!("txn {id}"),
            Some(format!("R{id}")),
            amount.into(),
            links,
        )
    }

    /// A settlement linked to the given targets.
    fn linked(
        id: i64,
        date: &str,
        amount: i128,
        targets: Vec<LinkTarget>,
    ) -> Result<Movement, CliError> {
        movement_with_links(id, date, amount, LinkSpec::Targets(targets))
    }

    fn explicit(raw: &str) -> Result<LinkTarget, CliError> {
        match LinkTarget::parse_str(raw) {
            Some(target @ LinkTarget::ExplicitId { .. }) => Ok(target),
            other => Err(CliError::Validation(format!("{raw:?} parsed as {other:?}"))),
        }
    }

    fn by_ref(r: &str) -> LinkTarget {
        LinkTarget::Reference(r.to_string())
    }

    fn open_of(r: &MatchResult) -> Vec<(i64, i64)> {
        r.open_items
            .iter()
            .map(|i| (i.transaction_id.get(), i.open))
            .collect()
    }

    fn test_buckets(spec: &str) -> Buckets {
        spec.parse()
            .unwrap_or_else(|error| panic!("test buckets: {error}"))
    }

    fn default_buckets() -> Buckets {
        test_buckets("30,60,90")
    }

    fn bucket_values(buckets: &Buckets, totals: &BucketTotals) -> Vec<i64> {
        buckets.amounts(totals).map(|(_, value)| value).collect()
    }

    fn report_for(
        grouped: Vec<(Option<String>, Movement)>,
        as_of: NaiveDate,
        buckets: Buckets,
        method: MatchMethod,
    ) -> AgingReport {
        // Resolve links among every group's movements, as the company would.
        let movements: Vec<Movement> = grouped.iter().map(|(_, m)| m.clone()).collect();
        let links = TargetIndex::new(&movements);
        build_report(grouped, as_of, buckets, method, &links)
            .unwrap_or_else(|error| panic!("test aging report: {error}"))
    }

    #[test]
    fn aging_totals_project_money_without_an_envelope() -> Result<(), Box<dyn std::error::Error>> {
        let buckets = default_buckets();
        let mut totals = BucketTotals::default();
        totals.add(buckets.current.range(), 1234)?;
        let data = serde_json::to_value(totals_json(&buckets, &totals, 1234, 3000, Currency::BHD))?;
        assert_eq!(data["buckets"][0]["amount"], 1234);
        assert_eq!(data["buckets"][0]["amount_display"], "1.234");
        assert_eq!(data["total_open_display"], "1.234");
        assert_eq!(data["unapplied_credit_display"], "3.000");
        assert_eq!(data["net_display"], "-1.766");
        assert_eq!(data["net_credit"], true);
        Ok(())
    }

    #[test]
    fn fifo_partial_payments_settle_oldest_first() -> Result<(), CliError> {
        let r = apply_fifo(&[
            mv(1, "2026-01-01", 1000)?,
            mv(2, "2026-02-01", 500)?,
            mv(3, "2026-02-15", -1200)?,
        ]);
        assert_eq!(r.unapplied_credit, 0);
        assert_eq!(r.open_items.len(), 1);
        assert_eq!(r.open_items[0].transaction_id.get(), 2);
        assert_eq!(r.open_items[0].original, 500);
        assert_eq!(r.open_items[0].open, 300);
        Ok(())
    }

    #[test]
    fn fifo_overpayment_becomes_unapplied_credit() -> Result<(), CliError> {
        let r = apply_fifo(&[mv(1, "2026-01-01", 1000)?, mv(2, "2026-01-10", -1500)?]);
        assert_eq!(r.open_items, Vec::<OpenItem>::new());
        assert_eq!(r.unapplied_credit, 500);
        Ok(())
    }

    #[test]
    fn fifo_unapplied_credit_is_consumed_by_later_charges() -> Result<(), CliError> {
        let r = apply_fifo(&[
            mv(1, "2026-01-01", -300)?,
            mv(2, "2026-01-05", 200)?,
            mv(3, "2026-01-06", 500)?,
        ]);
        assert_eq!(r.unapplied_credit, 0);
        assert_eq!(r.open_items.len(), 1);
        assert_eq!(r.open_items[0].transaction_id.get(), 3);
        assert_eq!(r.open_items[0].open, 400);
        Ok(())
    }

    #[test]
    fn fifo_sorts_by_date_then_id() -> Result<(), CliError> {
        // Payment listed first but dated after the charge.
        let r = apply_fifo(&[mv(5, "2026-03-01", -100)?, mv(9, "2026-02-01", 100)?]);
        assert_eq!(r.open_items, Vec::<OpenItem>::new());
        assert_eq!(r.unapplied_credit, 0);
        Ok(())
    }

    #[test]
    fn fifo_ignores_zero_net_movements() -> Result<(), CliError> {
        let r = apply_fifo(&[mv(1, "2026-01-01", 0)?]);
        assert_eq!(r, MatchResult::default());
        Ok(())
    }

    #[test]
    fn fifo_invariant_open_minus_unapplied_equals_balance() -> Result<(), CliError> {
        let cases: Vec<Vec<Movement>> = vec![
            vec![mv(1, "2026-01-01", 100)?, mv(2, "2026-01-02", -40)?],
            vec![mv(1, "2026-01-01", 100)?, mv(2, "2026-01-02", -400)?],
            vec![
                mv(1, "2026-01-01", -50)?,
                mv(2, "2026-01-02", 30)?,
                mv(3, "2026-01-03", -10)?,
                mv(4, "2026-01-04", 500)?,
                mv(5, "2026-01-05", -200)?,
            ],
        ];
        for movements in cases {
            let balance: i128 = movements
                .iter()
                .map(|m| i128::from(m.signed_amount()))
                .sum();
            let r = apply_fifo(&movements);
            assert_eq!(r.total_open() - r.unapplied_credit, balance);
            assert!(r.total_open() == 0 || r.unapplied_credit == 0);
        }
        Ok(())
    }

    #[test]
    fn default_buckets_labels_and_ranges() {
        let buckets = default_buckets();
        let labels: Vec<&str> = buckets.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["Current", "1-30", "31-60", "61-90", "90+"]);
    }

    #[test]
    fn bucket_boundaries() {
        let b = default_buckets();
        assert_eq!(b.classify(0).label, "Current");
        assert_eq!(b.classify(1).label, "1-30");
        assert_eq!(b.classify(30).label, "1-30");
        assert_eq!(b.classify(31).label, "31-60");
        assert_eq!(b.classify(60).label, "31-60");
        assert_eq!(b.classify(61).label, "61-90");
        assert_eq!(b.classify(90).label, "61-90");
        assert_eq!(b.classify(91).label, "90+");
        assert_eq!(b.classify(10_000).label, "90+");
    }

    #[test]
    fn custom_buckets() {
        let b = test_buckets("15,45");
        let labels: Vec<&str> = b.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["Current", "1-15", "16-45", "45+"]);
        assert_eq!(b.classify(16).label, "16-45");
        assert_eq!(b.classify(46).label, "45+");
    }

    #[test]
    fn parse_buckets_validation() {
        assert_eq!(test_buckets(" 7 , 14 "), test_buckets("7,14"));
        for bad in ["", "0,30", "30,30", "60,30", "abc", "-5", "30,,60"] {
            assert!(
                matches!(bad.parse::<Buckets>(), Err(CliError::Validation(_))),
                "expected validation error for {bad:?}"
            );
        }
    }

    #[test]
    fn aging_rejects_overflow_instead_of_wrapping_bucket_total() -> Result<(), CliError> {
        let result = build_report(
            vec![
                (None, mv(1, "2026-01-01", i128::from(i64::MAX))?),
                (None, mv(2, "2026-01-01", 1)?),
            ],
            d("2026-02-01"),
            default_buckets(),
            MatchMethod::Fifo,
            &TargetIndex::new(&[]),
        );
        assert!(matches!(result, Err(CliError::Validation(_))));
        Ok(())
    }

    #[test]
    fn large_intermediate_credit_is_retained_until_matching_completes() -> Result<(), CliError> {
        let report = report_for(
            vec![
                (None, mv(1, "2026-01-01", -i128::from(i64::MAX))?),
                (None, mv(2, "2026-01-02", -i128::from(i64::MAX))?),
                (None, mv(3, "2026-01-03", i128::from(i64::MAX))?),
                (None, mv(4, "2026-01-04", i128::from(i64::MAX))?),
            ],
            d("2026-02-01"),
            default_buckets(),
            MatchMethod::Fifo,
        );
        assert_eq!(report.total_open, 0);
        assert_eq!(report.unapplied_credit, 0);
        assert_eq!(report.account_balance, 0);
        Ok(())
    }

    #[test]
    fn neutral_movement_is_a_known_target_but_cannot_be_settled() -> Result<(), CliError> {
        let result = apply_specific(&[
            mv(1, "2026-01-01", 0)?,
            linked(
                2,
                "2026-01-02",
                -10,
                vec![LinkTarget::TransactionId(crate::db::ids::fixture_id(1)?)],
            )?,
        ]);
        assert_eq!(result.unapplied_credit, 10);
        assert_eq!(
            result.unmatched_links[0].reason,
            UnmatchedReason::NotACharge
        );
        Ok(())
    }

    #[test]
    fn combine_rejects_different_ranges_even_when_bucket_counts_match()
    -> Result<(), Box<dyn std::error::Error>> {
        let account = AccountAging {
            account: account("1110", "asset")?,
            report: report_for(
                vec![(None, mv(1, "2026-01-01", 100)?)],
                d("2026-02-01"),
                test_buckets("20,40,60"),
                MatchMethod::Fifo,
            ),
        };
        let result = combine(
            AgingKind::Receivable,
            MatchMethod::Fifo,
            default_buckets(),
            vec![account],
        );
        assert!(matches!(result, Err(CliError::Validation(_))));
        Ok(())
    }

    #[test]
    fn counterparty_parsing_is_lenient() {
        let k = "customer";
        assert_eq!(
            counterparty_from_metadata(Some(r#"{"customer":"Acme"}"#), k),
            "Acme"
        );
        assert_eq!(
            counterparty_from_metadata(Some(r#"{"customer":42}"#), k),
            "42"
        );
        assert_eq!(
            counterparty_from_metadata(Some(r#"{"customer":null}"#), k),
            UNASSIGNED
        );
        assert_eq!(
            counterparty_from_metadata(Some(r#"{"customer":{"x":1}}"#), k),
            UNASSIGNED
        );
        assert_eq!(
            counterparty_from_metadata(Some(r#"{"vendor":"X"}"#), k),
            UNASSIGNED
        );
        assert_eq!(
            counterparty_from_metadata(Some("INV-001 for Acme"), k),
            UNASSIGNED
        );
        assert_eq!(counterparty_from_metadata(Some("[1,2]"), k), UNASSIGNED);
        assert_eq!(counterparty_from_metadata(None, k), UNASSIGNED);
    }

    #[test]
    fn build_report_buckets_and_grand_total_matches_balance() -> Result<(), CliError> {
        let as_of = d("2026-06-30");
        let grouped = vec![
            (Some("A".to_string()), mv(1, "2026-06-30", 100)?), // current
            (Some("A".to_string()), mv(2, "2026-06-10", 200)?), // 20 days
            (Some("A".to_string()), mv(3, "2026-04-01", 300)?), // 90 days
            (Some("B".to_string()), mv(4, "2026-01-01", 400)?), // 180 days
            (Some("B".to_string()), mv(5, "2026-06-01", -450)?), // pays 4 + 50 over
            (Some("A".to_string()), mv(6, "2026-06-15", -100)?), // pays half of 3
        ];
        let r = report_for(grouped, as_of, default_buckets(), MatchMethod::Fifo);

        assert_eq!(r.groups.len(), 2);
        let a = &r.groups[0];
        assert_eq!(a.counterparty.as_deref(), Some("A"));
        assert_eq!(
            bucket_values(&r.buckets, &a.bucket_totals),
            vec![100, 200, 0, 200, 0]
        );
        assert_eq!(a.unapplied_credit, 0);
        let b = &r.groups[1];
        assert_eq!(bucket_values(&r.buckets, &b.bucket_totals), vec![0; 5]);
        assert_eq!(b.unapplied_credit, 50);

        assert_eq!(
            bucket_values(&r.buckets, &r.bucket_totals),
            vec![100, 200, 0, 200, 0]
        );
        assert_eq!(r.total_open, 500);
        assert_eq!(r.unapplied_credit, 50);
        assert_eq!(r.account_balance, 450);
        assert_eq!(r.net(), r.account_balance);
        assert_eq!(r.bucket_totals.sum().ok(), Some(r.total_open));
        Ok(())
    }

    #[test]
    fn grouping_changes_fifo_application() -> Result<(), CliError> {
        // Ungrouped, the payment settles the oldest charge (X's); grouped, it
        // belongs to Y and settles Y's charge.
        let rows = |grouped: bool| -> Result<_, CliError> {
            let key = |s: &str| grouped.then(|| s.to_string());
            Ok(vec![
                (key("X"), mv(1, "2026-01-01", 100)?),
                (key("Y"), mv(2, "2026-02-01", 100)?),
                (key("Y"), mv(3, "2026-02-02", -100)?),
            ])
        };
        let as_of = d("2026-03-01");
        let ungrouped = report_for(rows(false)?, as_of, default_buckets(), MatchMethod::Fifo);
        assert_eq!(ungrouped.groups.len(), 1);
        assert_eq!(ungrouped.groups[0].items[0].item.transaction_id.get(), 2);

        let grouped = report_for(rows(true)?, as_of, default_buckets(), MatchMethod::Fifo);
        assert_eq!(grouped.groups.len(), 2);
        assert_eq!(grouped.groups[0].items[0].item.transaction_id.get(), 1);
        assert_eq!(grouped.groups[1].items, Vec::<AgedItem>::new());
        assert_eq!(grouped.net(), ungrouped.net());
        Ok(())
    }

    #[test]
    fn fifo_ignores_links() -> Result<(), CliError> {
        let r = apply_fifo(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-02-01", 100)?,
            linked(3, "2026-02-10", -100, vec![by_ref("R2")])?,
        ]);
        assert_eq!(open_of(&r), vec![(2, 100)]);
        assert_eq!(r.unmatched_links, Vec::<UnmatchedLink>::new());
        Ok(())
    }

    #[test]
    fn fifo_same_day_order_does_not_change_open_amounts() -> Result<(), CliError> {
        // Settlement id before the same-day charge id: charges sort first, but
        // the result equals strict (date, id) processing.
        let r = apply_fifo(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-01-05", -150)?,
            mv(3, "2026-01-05", 100)?,
        ]);
        assert_eq!(open_of(&r), vec![(3, 50)]);
        assert_eq!(r.unapplied_credit, 0);
        Ok(())
    }

    #[test]
    fn specific_short_payment_on_recent_item() -> Result<(), CliError> {
        let movements = [
            mv(1, "2026-01-01", 1000)?,
            mv(2, "2026-03-01", 500)?,
            linked(3, "2026-03-10", -300, vec![by_ref("R2")])?,
        ];
        let specific = apply_specific(&movements);
        assert_eq!(open_of(&specific), vec![(1, 1000), (2, 200)]);
        assert_eq!(specific.unmatched_links, Vec::<UnmatchedLink>::new());
        // FIFO would have reduced the oldest item instead.
        assert_eq!(open_of(&apply_fifo(&movements)), vec![(1, 700), (2, 500)]);
        Ok(())
    }

    #[test]
    fn specific_excess_and_unlinked_fall_back_to_fifo() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-02-01", 100)?,
            mv(3, "2026-03-01", 100)?,
            // 100 to charge 3, excess 50 FIFO to charge 1.
            linked(4, "2026-03-05", -150, vec![by_ref("R3")])?,
            // Unlinked: FIFO to the rest of charge 1, then charge 2.
            mv(5, "2026-03-06", -70)?,
        ]);
        assert_eq!(open_of(&r), vec![(2, 80)]);
        assert_eq!(r.unapplied_credit, 0);
        assert_eq!(r.unmatched_links, Vec::<UnmatchedLink>::new());
        Ok(())
    }

    #[test]
    fn specific_links_by_id_explicit_id_and_integer_fallback() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-02-01", 100)?,
            mv(3, "2026-02-02", 100)?,
            linked(
                4,
                "2026-03-01",
                -100,
                vec![LinkTarget::TransactionId(crate::db::ids::fixture_id(2)?)],
            )?,
            linked(5, "2026-03-02", -40, vec![explicit("txn:3")?])?,
            linked(6, "2026-03-03", -10, vec![by_ref("3")])?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 100), (3, 50)]);
        assert_eq!(r.unmatched_links, Vec::<UnmatchedLink>::new());
        Ok(())
    }

    #[test]
    fn hash_prefixed_strings_are_references_only() -> Result<(), CliError> {
        // "#3" names no reference here and is never read as transaction 3.
        let mut c2 = mv(2, "2026-01-02", 100)?;
        c2.reference = Some("#122".to_string());
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            c2,
            mv(3, "2026-01-03", 100)?,
            linked(4, "2026-02-01", -30, vec![by_ref("#3")])?,
            linked(5, "2026-02-02", -20, vec![by_ref("#122")])?,
        ]);
        // 30 FIFO off charge 1; 20 off charge 2 by its "#122" reference.
        assert_eq!(open_of(&r), vec![(1, 70), (2, 80), (3, 100)]);
        assert_eq!(r.unmatched_links.len(), 1);
        let u = &r.unmatched_links[0];
        assert_eq!(u.link, Value::from("#3"));
        assert_eq!(u.reason, UnmatchedReason::NotFound);
        assert_eq!(u.resolved, None);
        Ok(())
    }

    #[test]
    fn link_resolution_rule_is_pure_and_explicit() -> Result<(), CliError> {
        let id = crate::db::ids::fixture_id;
        let refs: HashMap<&str, TransactionId> = [("INV-9", id(9)?), ("122", id(5)?)].into();
        let known = [id(5)?, id(9)?, id(122)?, id(7)?];
        let resolve = |target: &LinkTarget| -> Option<ResolvedTarget> {
            let r: Result<_, std::convert::Infallible> = target.resolve_with(
                |reference| Ok(refs.get(reference).copied()),
                |tid| Ok(known.contains(&tid)),
            );
            r.unwrap_or_else(|never| match never {})
        };
        let found = |n, resolution| -> Result<Option<ResolvedTarget>, CliError> {
            Ok(Some(ResolvedTarget {
                transaction_id: id(n)?,
                resolution,
            }))
        };
        // A reference wins, even over a digits-only string that names an id.
        assert_eq!(
            resolve(&by_ref("INV-9")),
            found(9, LinkResolution::Reference)?
        );
        assert_eq!(
            resolve(&by_ref("122")),
            found(5, LinkResolution::Reference)?
        );
        // Digits-only without a matching reference: integer fallback.
        assert_eq!(
            resolve(&by_ref("7")),
            found(7, LinkResolution::IntegerFallback)?
        );
        assert_eq!(resolve(&by_ref("8")), None);
        // `#` never means an id.
        assert_eq!(resolve(&by_ref("#7")), None);
        // Explicit ids name a transaction when no reference equals the string.
        for target in [explicit("txn:122")?, LinkTarget::TransactionId(id(122)?)] {
            assert_eq!(resolve(&target), found(122, LinkResolution::ExplicitId)?);
        }
        assert_eq!(resolve(&explicit("txn:8")?), None);
        Ok(())
    }

    #[test]
    fn integer_fallback_requires_a_canonical_positive_integer() -> Result<(), CliError> {
        let id = crate::db::ids::fixture_id;
        let known = [id(7)?, id(122)?];
        let resolve = |target: &LinkTarget| -> Option<ResolvedTarget> {
            let r: Result<_, std::convert::Infallible> =
                target.resolve_with(|_| Ok(None), |tid| Ok(known.contains(&tid)));
            r.unwrap_or_else(|never| match never {})
        };
        assert_eq!(
            resolve(&by_ref("122")),
            Some(ResolvedTarget {
                transaction_id: id(122)?,
                resolution: LinkResolution::IntegerFallback,
            })
        );
        // A zero-padded or signed number is an invoice number, never an id.
        for raw in ["0122", "07", "0", "+7", "-7", "00", "99999999999999999999"] {
            assert_eq!(resolve(&by_ref(raw)), None, "{raw:?}");
        }
        Ok(())
    }

    #[test]
    fn a_stored_txn_reference_wins_over_the_explicit_id() -> Result<(), CliError> {
        // References stored before `txn:` was reserved: "txn:122" names
        // transaction 5 and "TXN:INV-5" names transaction 9.
        let id = crate::db::ids::fixture_id;
        let refs: HashMap<&str, TransactionId> =
            [("txn:122", id(5)?), ("TXN:INV-5", id(9)?)].into();
        let known = [id(5)?, id(9)?, id(122)?, id(123)?];
        let resolve = |target: &LinkTarget| -> Option<ResolvedTarget> {
            let r: Result<_, std::convert::Infallible> = target.resolve_with(
                |reference| Ok(refs.get(reference).copied()),
                |tid| Ok(known.contains(&tid)),
            );
            r.unwrap_or_else(|never| match never {})
        };
        let found = |n, resolution| -> Result<Option<ResolvedTarget>, CliError> {
            Ok(Some(ResolvedTarget {
                transaction_id: id(n)?,
                resolution,
            }))
        };
        assert_eq!(
            resolve(&explicit("txn:122")?),
            found(5, LinkResolution::Reference)?
        );
        // The reference must equal the link string exactly.
        assert_eq!(
            resolve(&explicit("TXN:122")?),
            found(122, LinkResolution::ExplicitId)?
        );
        assert_eq!(
            resolve(&explicit("txn:123")?),
            found(123, LinkResolution::ExplicitId)?
        );
        // A non-canonical `txn:` string resolves only by reference.
        let reserved = LinkTarget::parse_str("TXN:INV-5");
        assert_eq!(reserved, Some(LinkTarget::Reserved("TXN:INV-5".into())));
        let reserved = reserved.unwrap_or_else(|| by_ref("unreachable"));
        assert_eq!(resolve(&reserved), found(9, LinkResolution::Reference)?);
        let unknown = LinkTarget::Reserved("txn:INV-6".into());
        assert_eq!(resolve(&unknown), None);
        assert_eq!(unknown.unresolved_reason(), UnmatchedReason::Invalid);
        assert_eq!(
            by_ref("INV-6").unresolved_reason(),
            UnmatchedReason::NotFound
        );
        Ok(())
    }

    #[test]
    fn a_reserved_target_does_not_invalidate_its_array() -> Result<(), CliError> {
        // INV-7 still applies; the unknown `TXN:INV-5` alone is invalid.
        let mut c1 = mv(1, "2026-01-01", 100)?;
        c1.reference = Some("INV-7".to_string());
        let spec = parse_link_spec(
            Some(r#"{"applies_to":["INV-7","TXN:INV-5"]}"#),
            "applies_to",
        );
        assert_eq!(
            spec,
            LinkSpec::Targets(vec![
                by_ref("INV-7"),
                LinkTarget::Reserved("TXN:INV-5".into())
            ])
        );
        let r = apply_specific(&[
            c1,
            mv(2, "2026-01-02", 100)?,
            movement_with_links(3, "2026-02-01", -40, spec)?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 60), (2, 100)]);
        assert_eq!(r.unmatched_links.len(), 1);
        assert_eq!(r.unmatched_links[0].reason, UnmatchedReason::Invalid);
        assert_eq!(r.unmatched_links[0].link, Value::from("TXN:INV-5"));
        Ok(())
    }

    #[test]
    fn explicit_id_strings_parse_strictly() -> Result<(), CliError> {
        let id = crate::db::ids::fixture_id;
        let explicit_id = |raw: &str, n| -> Result<Option<LinkTarget>, CliError> {
            Ok(Some(LinkTarget::ExplicitId {
                raw: raw.to_string(),
                id: id(n)?,
            }))
        };
        let reserved = |raw: &str| Some(LinkTarget::Reserved(raw.to_string()));
        for (raw, expected) in [
            ("txn:122", explicit_id("txn:122", 122)?),
            (" TXN:7 ", explicit_id("TXN:7", 7)?),
            ("Txn:7", explicit_id("Txn:7", 7)?),
            ("txn:", reserved("txn:")),
            ("txn:0", reserved("txn:0")),
            ("txn:012", reserved("txn:012")),
            ("txn:+5", reserved("txn:+5")),
            ("txn:-5", reserved("txn:-5")),
            ("txn: 5", reserved("txn: 5")),
            ("txn:5a", reserved("txn:5a")),
            (
                "txn:99999999999999999999",
                reserved("txn:99999999999999999999"),
            ),
            ("", None),
            ("  ", None),
            ("#122", Some(by_ref("#122"))),
            ("122", Some(by_ref("122"))),
            ("txn-122", Some(by_ref("txn-122"))),
            ("INV:122", Some(by_ref("INV:122"))),
        ] {
            assert_eq!(LinkTarget::parse_str(raw), expected, "{raw:?}");
        }
        // The link is shown as written (trimmed).
        assert_eq!(explicit(" TXN:7 ")?.to_json(), Value::from("TXN:7"));
        Ok(())
    }

    #[test]
    fn company_resolution_overrides_local_integer_fallback() -> Result<(), CliError> {
        // Charge 2 is on this account; elsewhere in the company a transaction
        // has reference "2". The link "2" means that reference, not charge 2.
        struct Company(TransactionId);
        impl LinkResolver for Company {
            fn resolve(&self, target: &LinkTarget) -> Option<ResolvedTarget> {
                (target == &by_ref("2")).then_some(ResolvedTarget {
                    transaction_id: self.0,
                    resolution: LinkResolution::Reference,
                })
            }
        }
        let movements = [
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-01-02", 100)?,
            linked(3, "2026-01-03", -100, vec![by_ref("2")])?,
        ];
        let local = apply_specific(&movements);
        assert_eq!(open_of(&local), vec![(1, 100)]);
        let company = apply_specific_with(&movements, &Company(crate::db::ids::fixture_id(40)?));
        assert_eq!(open_of(&company), vec![(2, 100)]);
        assert_eq!(company.unmatched_links.len(), 1);
        assert_eq!(
            company.unmatched_links[0].resolved,
            Some(ResolvedTarget {
                transaction_id: crate::db::ids::fixture_id(40)?,
                resolution: LinkResolution::Reference,
            })
        );
        Ok(())
    }

    /// Company links where each `(link, id, resolution, reference)` resolves
    /// to a 2026-01-05 USD 300.00 transaction.
    fn company_links(
        resolved: &[(&str, i64, LinkResolution, &str)],
    ) -> Result<(CompanyLinks, LinkSpec), CliError> {
        let mut links = CompanyLinks::default();
        let mut targets = Vec::new();
        for &(link, n, resolution, reference) in resolved {
            let target = LinkTarget::parse_str(link)
                .ok_or_else(|| CliError::Validation(format!("bad link {link:?}")))?;
            let transaction_id = crate::db::ids::fixture_id(n)?;
            links.targets.insert(
                target.clone(),
                Some(ResolvedTarget {
                    transaction_id,
                    resolution,
                }),
            );
            links.transactions.insert(
                transaction_id,
                LinkedTransaction {
                    transaction_id,
                    reference: Some(reference.to_string()),
                    date: d("2026-01-05"),
                    amount: Money::from_minor(30_000, Currency::USD),
                },
            );
            targets.push(target);
        }
        Ok((links, LinkSpec::Targets(targets)))
    }

    fn note_json(note: &LinkNote) -> Result<Value, CliError> {
        serde_json::to_value(note).map_err(|e| CliError::Validation(e.to_string()))
    }

    #[test]
    fn dry_run_notes_name_the_batch_row_and_never_its_rolled_back_id() -> Result<(), CliError> {
        let (links, spec) = company_links(&[
            ("INV-9", 12, LinkResolution::Reference, "INV-9"),
            ("12", 12, LinkResolution::IntegerFallback, "INV-9"),
            ("txn:12", 12, LinkResolution::ExplicitId, "INV-9"),
            ("INV-1", 3, LinkResolution::Reference, "INV-1"),
        ])?;
        let value = Value::from(vec!["INV-9", "12", "txn:12", "INV-1"]);
        let full = LinkNote::new(value, &spec, &links);
        // Before the batch mapping the fallback advises the id it found.
        assert!(full.warnings.iter().any(|w| w.contains("\"txn:12\"")));
        let rows = HashMap::from([(crate::db::ids::fixture_id(12)?, (2, "INV-9".to_string()))]);
        let note = full.within_batch(&rows);
        let json = note_json(&note)?;
        for i in 0..3 {
            let resolved = &json["targets"][i]["resolved"];
            assert_eq!(resolved["batch_row"], 2, "{resolved}");
            assert_eq!(resolved["reference"], "INV-9");
            assert!(resolved.get("transaction_id").is_none(), "{resolved}");
        }
        assert_eq!(json["targets"][0]["resolved"]["resolved_by"], "reference");
        assert_eq!(
            json["targets"][1]["resolved"]["resolved_by"],
            "integer_fallback"
        );
        // A committed transaction outside the batch keeps its id.
        assert_eq!(json["targets"][3]["resolved"]["transaction_id"], 3);
        // No warning tells the caller to write an id that will not exist.
        assert_eq!(note.warnings.len(), 2, "{:?}", note.warnings);
        assert!(
            note.warnings
                .iter()
                .all(|w| !w.contains("write \"txn:") && !w.contains("ID 12")),
            "{:?}",
            note.warnings
        );
        assert!(note.warnings[0].contains("row 2 (reference INV-9)"));
        assert!(note.lines()[0].contains("row 2 of this dry-run batch"));
        Ok(())
    }

    #[test]
    fn withheld_notes_keep_only_how_a_link_resolved() -> Result<(), CliError> {
        let (links, spec) = company_links(&[
            ("txn:57", 57, LinkResolution::ExplicitId, "INV-57"),
            ("INV-9", 9, LinkResolution::Reference, "INV-9"),
            ("12", 12, LinkResolution::IntegerFallback, "SECRET"),
        ])?;
        let value = Value::from(vec!["txn:57", "INV-9", "12"]);
        let note = LinkNote::new(value, &spec, &links).withhold_details();
        let json = note_json(&note)?;
        assert_eq!(json["details_withheld"], true);
        assert_eq!(
            json["targets"][0]["resolved"],
            serde_json::json!({"transaction_id": 57, "resolved_by": "explicit_id"})
        );
        // Found by reference: the caller did not write the id, so it is left out.
        assert_eq!(
            json["targets"][1]["resolved"],
            serde_json::json!({"resolved_by": "reference"})
        );
        assert_eq!(
            json["targets"][2]["resolved"],
            serde_json::json!({"transaction_id": 12, "resolved_by": "integer_fallback"})
        );
        let text = format!("{json} {:?}", note.lines());
        for secret in ["INV-57", "SECRET", "2026-01-05", "300.00", "30000", "USD"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert!(note.warnings[0].contains("\"txn:12\""));
        // A full note says nothing about withholding.
        let (links, spec) = company_links(&[("INV-9", 9, LinkResolution::Reference, "INV-9")])?;
        let full = note_json(&LinkNote::new(Value::from("INV-9"), &spec, &links))?;
        assert!(full.get("details_withheld").is_none());
        assert_eq!(full["targets"][0]["resolved"]["reference"], "INV-9");
        Ok(())
    }

    #[test]
    fn unmatched_links_carry_their_resolved_transaction() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-01-02", -50)?,
            linked(3, "2026-01-03", -10, vec![by_ref("2")])?,
        ]);
        assert_eq!(r.unmatched_links.len(), 1);
        let u = &r.unmatched_links[0];
        assert_eq!(u.reason, UnmatchedReason::NotACharge);
        assert_eq!(
            u.resolved,
            Some(ResolvedTarget {
                transaction_id: crate::db::ids::fixture_id(2)?,
                resolution: LinkResolution::IntegerFallback,
            })
        );
        Ok(())
    }

    #[test]
    fn specific_reference_wins_over_id() -> Result<(), CliError> {
        // Charge 1 has reference "2"; the string "2" names it, not txn 2.
        let mut c1 = mv(1, "2026-01-01", 100)?;
        c1.reference = Some("2".to_string());
        let r = apply_specific(&[
            c1,
            mv(2, "2026-01-02", 100)?,
            linked(3, "2026-01-03", -100, vec![by_ref("2")])?,
        ]);
        assert_eq!(open_of(&r), vec![(2, 100)]);
        Ok(())
    }

    #[test]
    fn specific_multiple_targets_in_order() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-02-01", 100)?,
            mv(3, "2026-03-01", 100)?,
            linked(4, "2026-03-05", -150, vec![by_ref("R3"), by_ref("R2")])?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 100), (2, 50)]);
        Ok(())
    }

    #[test]
    fn specific_reversal_cancels_its_charge() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-02-01", 250)?,
            linked(3, "2026-02-03", -250, vec![by_ref("R2")])?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 100)]);
        Ok(())
    }

    #[test]
    fn specific_same_day_link_works() -> Result<(), CliError> {
        // Settlement posted before its same-day charge (lower id).
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            linked(2, "2026-02-01", -60, vec![by_ref("R3")])?,
            mv(3, "2026-02-01", 60)?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 100)]);
        assert_eq!(r.unmatched_links, Vec::<UnmatchedLink>::new());
        Ok(())
    }

    #[test]
    fn specific_invalid_links_fall_back_to_fifo() -> Result<(), CliError> {
        let invalid =
            movement_with_links(9, "2026-04-04", -10, LinkSpec::Invalid(Value::Bool(true)))?;
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-02-01", 100)?,
            linked(3, "2026-02-05", -10, vec![by_ref("NOPE")])?,
            linked(4, "2026-02-06", -10, vec![by_ref("R5")])?, // later charge
            mv(5, "2026-03-01", 100)?,
            linked(6, "2026-03-02", -10, vec![by_ref("R4")])?, // a settlement
            invalid,
        ]);
        assert_eq!(open_of(&r), vec![(1, 60), (2, 100), (5, 100)]);
        let reasons: Vec<(i64, UnmatchedReason)> = r
            .unmatched_links
            .iter()
            .map(|u| (u.settlement_transaction_id.get(), u.reason))
            .collect();
        assert_eq!(
            reasons,
            vec![
                (3, UnmatchedReason::NotFound),
                (4, UnmatchedReason::ChargeAfterSettlement),
                (6, UnmatchedReason::NotACharge),
                (9, UnmatchedReason::Invalid),
            ]
        );
        assert_eq!(r.unmatched_links[0].link, Value::from("NOPE"));
        assert_eq!(r.unmatched_links[0].settlement_amount, 10);
        Ok(())
    }

    #[test]
    fn specific_link_to_settled_charge_falls_back_without_warning() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-02-01", 100)?,
            linked(3, "2026-02-05", -100, vec![by_ref("R2")])?,
            linked(4, "2026-02-06", -30, vec![by_ref("R2")])?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 70)]);
        assert_eq!(r.unmatched_links, Vec::<UnmatchedLink>::new());
        Ok(())
    }

    #[test]
    fn specific_overpayment_and_net_credit() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            linked(2, "2026-01-05", -180, vec![by_ref("R1")])?,
            mv(3, "2026-01-10", 50)?, // consumes credit
        ]);
        assert_eq!(r.open_items, Vec::<OpenItem>::new());
        assert_eq!(r.unapplied_credit, 30);
        Ok(())
    }

    #[test]
    fn specific_invariant_open_minus_unapplied_equals_balance() -> Result<(), CliError> {
        let movements = vec![
            mv(1, "2026-01-01", 100)?,
            linked(2, "2026-01-02", -40, vec![by_ref("R4")])?,
            mv(3, "2026-01-03", 300)?,
            mv(4, "2026-01-03", 30)?,
            linked(5, "2026-01-04", -500, vec![by_ref("R3"), by_ref("R1")])?,
            mv(6, "2026-01-05", 120)?,
            linked(
                7,
                "2026-01-06",
                -4,
                vec![LinkTarget::TransactionId(crate::db::ids::fixture_id(6)?)],
            )?,
        ];
        let balance: i128 = movements
            .iter()
            .map(|m| i128::from(m.signed_amount()))
            .sum();
        let r = apply_specific(&movements);
        assert_eq!(r.total_open() - r.unapplied_credit, balance);
        assert!(r.total_open() == 0 || r.unapplied_credit == 0);
        // Link 2 -> 4 is "after settlement" (FIFO 40 off charge 1); txn 5
        // clears 3 and the rest of 1, its 140 excess clears 4 and leaves 110
        // credit; charge 6 consumes the 110, and txn 7 takes 4 more off it.
        assert_eq!(open_of(&r), vec![(6, 6)]);
        assert_eq!(r.unapplied_credit, 0);
        Ok(())
    }

    #[test]
    fn parse_link_spec_is_lenient() -> Result<(), CliError> {
        let k = "applies_to";
        assert_eq!(
            parse_link_spec(Some(r#"{"applies_to":" INV-1 "}"#), k),
            LinkSpec::Targets(vec![by_ref("INV-1")])
        );
        assert_eq!(
            parse_link_spec(Some(r#"{"applies_to":42}"#), k),
            LinkSpec::Targets(vec![LinkTarget::TransactionId(crate::db::ids::fixture_id(
                42
            )?)])
        );
        assert_eq!(
            parse_link_spec(Some(r##"{"applies_to":["A",7,"txn:8","#9"]}"##), k),
            LinkSpec::Targets(vec![
                by_ref("A"),
                LinkTarget::TransactionId(crate::db::ids::fixture_id(7)?),
                explicit("txn:8")?,
                by_ref("#9"),
            ])
        );
        assert_eq!(
            parse_link_spec(Some(r#"{"applies_to":["A","txn:x"]}"#), k),
            LinkSpec::Targets(vec![by_ref("A"), LinkTarget::Reserved("txn:x".into())])
        );
        for none in [
            None,
            Some("free text"),
            Some("[1,2]"),
            Some(r#"{"other":"x"}"#),
            Some(r#"{"applies_to":null}"#),
            Some(r#"{"applies_to":[]}"#),
        ] {
            assert_eq!(parse_link_spec(none, k), LinkSpec::None, "{none:?}");
        }
        for bad in [
            r#"{"applies_to":true}"#,
            r#"{"applies_to":""}"#,
            r#"{"applies_to":-3}"#,
            r#"{"applies_to":1.5}"#,
            r#"{"applies_to":{"x":1}}"#,
            r#"{"applies_to":["A",false]}"#,
        ] {
            assert!(
                matches!(parse_link_spec(Some(bad), k), LinkSpec::Invalid(_)),
                "{bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn build_report_flags_links_to_other_counterparties() -> Result<(), CliError> {
        let a = || Some("A".to_string());
        let b = || Some("B".to_string());
        let grouped = vec![
            (a(), mv(1, "2026-01-01", 100)?),
            (b(), mv(2, "2026-01-02", 100)?),
            (b(), mv(3, "2026-01-03", -5)?),
            (b(), linked(4, "2026-01-04", -50, vec![by_ref("R1")])?),
            (b(), linked(5, "2026-01-05", -10, vec![by_ref("R9")])?),
            (a(), linked(6, "2026-01-06", -1, vec![by_ref("R3")])?),
        ];
        let r = report_for(
            grouped,
            d("2026-02-01"),
            default_buckets(),
            MatchMethod::Specific,
        );
        let reasons: Vec<(i64, Option<&str>, UnmatchedReason)> = r
            .unmatched_links
            .iter()
            .map(|u| {
                (
                    u.settlement_transaction_id.get(),
                    u.counterparty.as_deref(),
                    u.reason,
                )
            })
            .collect();
        assert_eq!(
            reasons,
            vec![
                (4, Some("B"), UnmatchedReason::OtherCounterparty),
                (5, Some("B"), UnmatchedReason::NotFound),
                (6, Some("A"), UnmatchedReason::NotACharge),
            ]
        );
        // B's settlements stay within B (FIFO fallback).
        assert_eq!(r.groups[0].total_open, 99);
        assert_eq!(r.groups[1].total_open, 35);
        assert_eq!(r.net(), r.account_balance);
        Ok(())
    }

    #[test]
    fn group_net_credit() -> Result<(), CliError> {
        let r = report_for(
            vec![
                (Some("A".to_string()), mv(1, "2026-01-01", 100)?),
                (Some("A".to_string()), mv(2, "2026-01-02", -130)?),
            ],
            d("2026-02-01"),
            default_buckets(),
            MatchMethod::Fifo,
        );
        assert_eq!(r.groups[0].net(), -30);
        assert_eq!(format_net(r.groups[0].net(), Currency::USD), "-0.30 CR");
        assert_eq!(format_net(30, Currency::USD), "0.30");
        Ok(())
    }

    #[test]
    fn link_key_resolution() -> Result<(), CliError> {
        let selection =
            |method, key: Option<&str>| AgingMatching::try_from((method, key.map(str::to_owned)));
        assert_eq!(selection(MatchMethod::Fifo, None)?.link_key(), None);
        assert!(selection(MatchMethod::Fifo, Some("x")).is_err());
        assert_eq!(
            selection(MatchMethod::Specific, None)?.link_key(),
            Some(DEFAULT_LINK_KEY)
        );
        assert_eq!(
            selection(MatchMethod::Specific, Some("invoice"))?.link_key(),
            Some("invoice")
        );
        assert!(selection(MatchMethod::Specific, Some(" ")).is_err());
        Ok(())
    }

    #[test]
    fn charge_amount_by_kind() {
        assert_eq!(
            AgingKind::Receivable
                .charge_amount(Amount::new(500), Amount::new(200))
                .ok(),
            Some(Amount::new(300))
        );
        assert_eq!(
            AgingKind::Payable
                .charge_amount(Amount::new(500), Amount::new(200))
                .ok(),
            Some(Amount::new(-300))
        );
        assert_eq!(
            AgingKind::from_account_type(beankeeper::types::AccountType::Revenue),
            None
        );
    }

    #[test]
    fn format_amount_basic() {
        assert_eq!(format_minor_grouped(123_456, Currency::USD), "1,234.56");
        assert_eq!(format_minor_grouped(-5, Currency::USD), "-0.05");
        assert_eq!(format_minor_grouped(5000, Currency::JPY), "5,000");
    }

    #[test]
    fn resolve_currency_rules() {
        let db = Db::open_in_memory().unwrap_or_else(|e| panic!("open db: {e}"));
        db::test_support::create_company(&db, "c", "C")
            .unwrap_or_else(|e| panic!("insert company: {e}"));
        let usd = resolve_currency(db.read(), "c", None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(usd.code(), "USD");

        db::test_support::insert_legacy_transaction(&db, "c", "EUR")
            .unwrap_or_else(|e| panic!("insert txn: {e}"));
        let eur = resolve_currency(db.read(), "c", None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(eur.code(), "EUR");

        db::test_support::insert_legacy_transaction(&db, "c", "GBP")
            .unwrap_or_else(|e| panic!("insert txn: {e}"));
        assert!(matches!(
            resolve_currency(db.read(), "c", None),
            Err(CliError::Validation(_))
        ));
        let gbp =
            resolve_currency(db.read(), "c", Some(Currency::GBP)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(gbp.code(), "GBP");
    }

    fn account(code: &str, ty: &str) -> Result<db::AccountRow, Box<dyn std::error::Error>> {
        Ok(db::AccountRow {
            company_slug: "c".parse()?,
            code: code.to_string(),
            name: format!("Account {code}"),
            account_type: ty.parse().unwrap_or_else(|error| panic!("{error}")),
            cash_class: beankeeper::types::CashClass::default(),
            created_at: String::new(),
            default_tax_category: None,
        })
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn child_prefix_strips_trailing_zeros() {
        assert_eq!(child_prefix("1200"), Some("12"));
        assert_eq!(child_prefix("1210"), Some("121"));
        assert_eq!(child_prefix("1201"), Some("1201"));
        assert_eq!(child_prefix("AR"), Some("AR"));
        assert_eq!(child_prefix("1000"), Some("1"));
        assert_eq!(child_prefix("0"), None);
        assert_eq!(child_prefix("000"), None);
    }

    #[test]
    fn select_accounts_expands_children_and_dedupes() {
        let all = ["1000", "1200", "1210", "1220", "1300", "2000", "12000"];
        let pick = |req: &[&str], children| select_accounts(&strings(req), &all, children);
        assert_eq!(
            pick(&["1220", "1210"], false).ok(),
            Some(strings(&["1210", "1220"]))
        );
        assert_eq!(
            pick(&["1200"], true).ok(),
            Some(strings(&["1200", "12000", "1210", "1220"]))
        );
        // Children of a leaf: itself only (and longer codes under it).
        assert_eq!(pick(&["1210", "1210"], true).ok(), Some(strings(&["1210"])));
        // Without --include-children the code is kept even if not in `all`.
        assert_eq!(pick(&["9999"], false).ok(), Some(strings(&["9999"])));
        assert!(matches!(
            pick(&["0000"], true),
            Err(CliError::Validation(_))
        ));
    }

    #[test]
    fn common_kind_rejects_mixes_and_non_ar_ap() -> Result<(), Box<dyn std::error::Error>> {
        let asset = account("1100", "asset")?;
        let asset2 = account("1200", "asset")?;
        let liability = account("2000", "liability")?;
        assert_eq!(
            common_kind(&[asset.clone(), asset2]).ok(),
            Some(AgingKind::Receivable)
        );
        assert_eq!(
            common_kind(std::slice::from_ref(&liability)).ok(),
            Some(AgingKind::Payable)
        );
        let mixed = common_kind(&[asset.clone(), liability]);
        assert!(
            matches!(&mixed, Err(CliError::Validation(m)) if m.contains("1100") && m.contains("2000")),
            "{mixed:?}"
        );
        assert!(matches!(
            common_kind(&[asset, account("4000", "revenue")?]),
            Err(CliError::Validation(_))
        ));
        assert!(common_kind(&[]).is_err());
        Ok(())
    }

    #[test]
    fn restrict_keeps_matching_charges_after_matching() -> Result<(), CliError> {
        let as_of = d("2026-06-30");
        let grouped = vec![
            (Some("A".to_string()), mv(1, "2026-01-01", 400)?), // 180 days
            (Some("A".to_string()), mv(2, "2026-06-20", 200)?), // 10 days
            (Some("B".to_string()), mv(3, "2026-06-01", 100)?),
            (Some("A".to_string()), mv(4, "2026-06-25", -150)?), // FIFO -> 1
            (Some("C".to_string()), mv(5, "2026-06-25", -70)?),  // credit only
        ];
        let mut r = report_for(grouped, as_of, default_buckets(), MatchMethod::Fifo);
        assert_eq!(r.unapplied_credit, 70);
        restrict_to_charges(&mut r, |id| matches!(id.get(), 1 | 5))
            .unwrap_or_else(|error| panic!("restrict test report: {error}"));

        // Only charge 1 survives: still 180 days old, net of the payment.
        assert_eq!(r.groups.len(), 1);
        assert_eq!(r.groups[0].counterparty.as_deref(), Some("A"));
        assert_eq!(r.groups[0].items.len(), 1);
        assert_eq!(r.groups[0].items[0].age_days, 180);
        assert_eq!(r.groups[0].items[0].item.open, 250);
        assert_eq!(
            bucket_values(&r.buckets, &r.groups[0].bucket_totals),
            vec![0, 0, 0, 0, 250]
        );
        assert_eq!(
            bucket_values(&r.buckets, &r.bucket_totals),
            vec![0, 0, 0, 0, 250]
        );
        assert_eq!(r.total_open, 250);
        // Unapplied credit is not attributable to a charge.
        assert_eq!(r.unapplied_credit, 0);
        assert_eq!(r.account_balance, 480);
        Ok(())
    }

    #[test]
    fn combine_sums_accounts_and_merges_counterparties() -> Result<(), Box<dyn std::error::Error>> {
        let as_of = d("2026-06-30");
        let east = report_for(
            vec![
                (Some("A".to_string()), mv(1, "2026-06-30", 100)?),
                (Some("B".to_string()), mv(2, "2026-01-01", 50)?),
            ],
            as_of,
            default_buckets(),
            MatchMethod::Fifo,
        );
        let west = report_for(
            vec![
                (Some("A".to_string()), mv(3, "2026-06-10", 30)?),
                (Some("A".to_string()), mv(4, "2026-06-20", -40)?),
            ],
            as_of,
            default_buckets(),
            MatchMethod::Fifo,
        );
        let accounts = vec![
            AccountAging {
                account: account("1110", "asset")?,
                report: east.clone(),
            },
            AccountAging {
                account: account("1120", "asset")?,
                report: west.clone(),
            },
        ];
        let r = combine(
            AgingKind::Receivable,
            MatchMethod::Fifo,
            default_buckets(),
            accounts,
        )
        .unwrap_or_else(|error| panic!("combine test reports: {error}"));
        assert_eq!(r.total_open, east.total_open + west.total_open);
        assert_eq!(r.unapplied_credit, 10);
        assert_eq!(r.account_balance, 140);
        assert_eq!(r.net(), r.account_balance);
        assert_eq!(
            bucket_values(&r.buckets, &r.bucket_totals),
            vec![100, 0, 0, 0, 50]
        );

        let a = &r.groups[0];
        assert_eq!(a.counterparty.as_deref(), Some("A"));
        assert_eq!(a.total_open, 100);
        assert_eq!(a.unapplied_credit, 10);
        assert_eq!(a.net(), 90);
        let codes: Vec<&str> = a.items.iter().map(|(c, _)| c.as_str()).collect();
        assert_eq!(codes, ["1110"]);
        assert_eq!(r.groups[1].counterparty.as_deref(), Some("B"));
        assert_eq!(r.groups[1].items[0].0, "1110");
        Ok(())
    }

    // -----------------------------------------------------------------
    // Issue #386: specific by default, payment links, matching summary.
    // -----------------------------------------------------------------

    fn id(n: i64) -> TransactionId {
        crate::db::ids::fixture_id(n).unwrap_or_else(|e| panic!("fixture id {n}: {e}"))
    }

    /// A settlement with the given typed payment links (and metadata link).
    fn paid(
        settlement: i64,
        date: &str,
        amount: i128,
        charges: &[i64],
        metadata: LinkSpec,
    ) -> Result<Movement, CliError> {
        let links: PaymentLinks = charges.iter().map(|&c| (id(settlement), id(c))).collect();
        Ok(movement_with_links(settlement, date, amount, metadata)?.with_payment_links(&links))
    }

    /// An allocation of `amount` to document `INV-<charge>` (issue posting
    /// `charge`).
    fn alloc(charge: i64, amount: i64, status: AllocationStatus) -> Allocation {
        Allocation {
            id: format!("alloc-{charge}-{amount}"),
            document_id: format!("doc-{charge}"),
            document: format!("INV-{charge}"),
            charge: id(charge),
            amount,
            status,
        }
    }

    fn active(charge: i64, amount: i64) -> Allocation {
        alloc(charge, amount, AllocationStatus::Active)
    }

    fn allocated(m: Movement, allocations: Vec<Allocation>) -> Movement {
        let settlement = m.transaction_id;
        let all: Allocations = allocations.into_iter().map(|a| (settlement, a)).collect();
        m.with_allocations(&all)
    }

    fn applied_of(item: &OpenItem) -> Vec<(i64, i64, AppliedBy)> {
        item.applied
            .iter()
            .map(|a| (a.settlement_transaction_id.get(), a.amount, a.by))
            .collect()
    }

    fn reasons_of(r: &MatchResult) -> Vec<(i64, UnmatchedReason, LinkSource)> {
        r.unmatched_links
            .iter()
            .map(|u| (u.settlement_transaction_id.get(), u.reason, u.source()))
            .collect()
    }

    fn fallbacks_of(r: &MatchResult) -> Vec<Fallback> {
        r.unmatched_links.iter().map(|u| u.fallback).collect()
    }

    fn tally(settlements: usize, amount: i128) -> MatchTally {
        MatchTally {
            settlements,
            amount,
        }
    }

    #[test]
    fn specific_is_the_default_method() {
        assert_eq!(MatchMethod::default(), MatchMethod::Specific);
    }

    #[test]
    fn unlinked_books_age_identically_under_both_methods() -> Result<(), CliError> {
        let movements = vec![
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-02-01", -150)?,
            mv(3, "2026-02-01", 300)?,
            mv(4, "2026-03-01", -900)?,
            mv(5, "2026-03-05", 200)?,
            mv(6, "2026-03-06", 0)?,
            mv(7, "2026-04-01", 500)?,
            mv(8, "2026-04-02", -100)?,
        ];
        assert_eq!(apply_specific(&movements), apply_fifo(&movements));
        Ok(())
    }

    #[test]
    fn applications_record_link_and_fifo_including_consumed_credit() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-02-01", 300)?,
            // All 150 by link to R2.
            linked(3, "2026-02-10", -150, vec![by_ref("R2")])?,
            // Unlinked: 400 to R1, 150 to R2, 50 left as credit.
            mv(4, "2026-02-20", -600)?,
            // A later charge consumes the credit oldest first.
            mv(5, "2026-03-01", 80)?,
        ]);
        assert_eq!(open_of(&r), vec![(5, 30)]);
        assert_eq!(applied_of(&r.open_items[0]), vec![(4, 50, AppliedBy::Fifo)]);
        assert_eq!(r.unapplied_credit, 0);
        assert_eq!(
            r.matching,
            MatchingSummary {
                allocated: MatchTally::default(),
                linked: tally(1, 150),
                fifo: tally(1, 600),
            }
        );
        Ok(())
    }

    #[test]
    fn a_split_settlement_counts_in_both_tallies() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-02-01", 100)?,
            // 100 by link to R2, the 50 excess oldest-first to R1.
            linked(3, "2026-02-10", -150, vec![by_ref("R2")])?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 350)]);
        assert_eq!(applied_of(&r.open_items[0]), vec![(3, 50, AppliedBy::Fifo)]);
        assert_eq!(r.matching.linked, tally(1, 100));
        assert_eq!(r.matching.fifo, tally(1, 50));
        Ok(())
    }

    #[test]
    fn fifo_method_ignores_links_and_allocations() -> Result<(), CliError> {
        let r = apply_fifo(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-01-05", 100)?,
            linked(3, "2026-02-10", -150, vec![by_ref("R2")])?,
            allocated(mv(4, "2026-02-11", -100)?, vec![active(2, 100)]),
        ]);
        assert_eq!(open_of(&r), vec![(1, 150), (2, 100)]);
        assert_eq!(
            applied_of(&r.open_items[0]),
            vec![(3, 150, AppliedBy::Fifo), (4, 100, AppliedBy::Fifo)]
        );
        assert_eq!(r.matching.allocated, MatchTally::default());
        assert_eq!(r.matching.linked, MatchTally::default());
        assert_eq!(r.matching.fifo, tally(2, 250));
        assert_eq!(r.unmatched_links, Vec::new());
        Ok(())
    }

    #[test]
    fn payment_links_are_specific_links() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-02-01", 300)?,
            paid(3, "2026-02-10", -100, &[2], LinkSpec::None)?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 400), (2, 200)]);
        assert_eq!(
            applied_of(&r.open_items[1]),
            vec![(3, 100, AppliedBy::Link)]
        );
        assert_eq!(r.unmatched_links, Vec::new());
        assert_eq!(r.matching.linked.amount, 100);
        Ok(())
    }

    #[test]
    fn agreeing_metadata_and_payment_links_report_nothing() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-02-01", 300)?,
            paid(
                3,
                "2026-02-10",
                -100,
                &[2],
                LinkSpec::Targets(vec![by_ref("R2")]),
            )?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 400), (2, 200)]);
        assert_eq!(r.unmatched_links, Vec::new());
        Ok(())
    }

    #[test]
    fn metadata_disagrees_only_with_an_applied_payment_link() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-02-01", 300)?,
            paid(
                3,
                "2026-02-10",
                -100,
                &[2],
                LinkSpec::Targets(vec![by_ref("R1")]),
            )?,
            // Invalid metadata next to an applied payment link is invalid.
            paid(
                4,
                "2026-02-11",
                -50,
                &[2],
                LinkSpec::Invalid(Value::Bool(true)),
            )?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 400), (2, 150)]);
        assert_eq!(
            reasons_of(&r),
            vec![
                (
                    3,
                    UnmatchedReason::DisagreesWithPaymentLink,
                    LinkSource::Metadata
                ),
                (4, UnmatchedReason::Invalid, LinkSource::Metadata),
            ]
        );
        assert_eq!(r.unmatched_links[0].link, Value::String("R1".into()));
        assert_eq!(
            fallbacks_of(&r),
            vec![Fallback::PaymentLink, Fallback::PaymentLink]
        );
        Ok(())
    }

    #[test]
    fn a_broken_payment_link_falls_back_to_a_valid_metadata_link() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-01-05", 300)?,
            mv(3, "2026-03-01", 200)?,
            // The payment link names a later charge; the metadata link R2 is
            // valid, so it applies and nothing disagrees.
            paid(
                4,
                "2026-02-10",
                -100,
                &[3],
                LinkSpec::Targets(vec![by_ref("R2")]),
            )?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 400), (2, 200), (3, 200)]);
        assert_eq!(
            applied_of(&r.open_items[1]),
            vec![(4, 100, AppliedBy::Link)]
        );
        assert_eq!(
            reasons_of(&r),
            vec![(
                4,
                UnmatchedReason::ChargeAfterSettlement,
                LinkSource::PaymentLink
            )]
        );
        assert_eq!(fallbacks_of(&r), vec![Fallback::Metadata]);
        Ok(())
    }

    #[test]
    fn valid_payment_links_apply_and_each_broken_one_is_reported() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-01-05", 300)?,
            mv(3, "2026-03-01", 200)?,
            // Valid to 2; later charge 3 and missing 99 are broken. The
            // metadata names exactly the charges applied, so it agrees.
            paid(
                4,
                "2026-02-10",
                -100,
                &[3, 2, 99],
                LinkSpec::Targets(vec![by_ref("R2")]),
            )?,
        ]);
        assert_eq!(open_of(&r), vec![(1, 400), (2, 200), (3, 200)]);
        assert_eq!(
            reasons_of(&r),
            vec![
                (
                    4,
                    UnmatchedReason::ChargeAfterSettlement,
                    LinkSource::PaymentLink
                ),
                (4, UnmatchedReason::NotFound, LinkSource::PaymentLink),
            ]
        );
        assert_eq!(
            fallbacks_of(&r),
            vec![Fallback::PaymentLink, Fallback::PaymentLink]
        );
        Ok(())
    }

    #[test]
    fn broken_payment_links_get_the_metadata_reasons() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-03-01", 300)?,
            mv(3, "2026-01-15", -10)?,
            // To a later charge, to a settlement, and to nothing.
            paid(4, "2026-02-10", -100, &[2, 3, 99], LinkSpec::None)?,
        ]);
        assert_eq!(
            reasons_of(&r),
            vec![
                (
                    4,
                    UnmatchedReason::ChargeAfterSettlement,
                    LinkSource::PaymentLink
                ),
                (4, UnmatchedReason::NotACharge, LinkSource::PaymentLink),
                (4, UnmatchedReason::NotFound, LinkSource::PaymentLink),
            ]
        );
        let resolved = r.unmatched_links[0].resolved.map(|t| t.resolution);
        assert_eq!(resolved, Some(LinkResolution::PaymentLink));
        assert_eq!(r.unmatched_links[0].link, Value::String("txn:2".into()));
        assert_eq!(fallbacks_of(&r), vec![Fallback::Fifo; 3]);
        // The payment fell back to FIFO.
        assert_eq!(open_of(&r), vec![(1, 290), (2, 300)]);
        Ok(())
    }

    #[test]
    fn a_reversed_payment_link_is_reported_on_the_settlement_and_ignored() -> Result<(), CliError> {
        // Recorded as `txn link 2 3 --kind payment`: source = the charge,
        // target = the payment.
        let reversed: PaymentLinks = [(id(2), id(3))].into_iter().collect();
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-01-05", 300)?.with_payment_links(&reversed),
            mv(3, "2026-02-10", -100)?.with_payment_links(&reversed),
        ]);
        // Applied FIFO to the oldest charge, not by link.
        assert_eq!(open_of(&r), vec![(1, 300), (2, 300)]);
        assert_eq!(
            reasons_of(&r),
            vec![(
                3,
                UnmatchedReason::ReversedDirection,
                LinkSource::PaymentLink
            )]
        );
        assert_eq!(r.unmatched_links[0].link, Value::String("txn:2".into()));
        assert_eq!(fallbacks_of(&r), vec![Fallback::Fifo]);
        assert_eq!(r.matching.linked, MatchTally::default());
        Ok(())
    }

    #[test]
    fn a_payment_link_recorded_after_the_as_of_date_is_ignored() -> Result<(), CliError> {
        let links = PaymentLinks::default().with_later([(id(3), id(2))]);
        let r = apply_specific(&[
            mv(1, "2026-01-01", 400)?,
            mv(2, "2026-01-05", 300)?,
            mv(3, "2026-02-10", -100)?.with_payment_links(&links),
        ]);
        assert_eq!(open_of(&r), vec![(1, 300), (2, 300)]);
        assert_eq!(
            reasons_of(&r),
            vec![(3, UnmatchedReason::LinkAfterAsOf, LinkSource::PaymentLink)]
        );
        Ok(())
    }

    #[test]
    fn a_receipt_is_dated_on_the_local_day_it_was_recorded() {
        // 19:00 on 30 June in UTC-6 is 01:00 UTC on 1 July: the link was
        // recorded on 30 June for an owner whose as-of dates are local.
        let west = chrono::FixedOffset::west_opt(6 * 3600);
        let east = chrono::FixedOffset::east_opt(9 * 3600);
        let (Some(west), Some(east)) = (west, east) else {
            panic!("fixed offsets within a day are valid");
        };
        assert_eq!(
            recorded_on("2026-07-01 01:00:00", &west),
            Some(d("2026-06-30"))
        );
        assert!(!created_after(
            recorded_on("2026-07-01 01:00:00", &west),
            Some(d("2026-06-30"))
        ));
        // 08:00 on 1 July in UTC+9 is 23:00 UTC on 30 June: recorded after a
        // 30 June period end, so it must not change that report.
        assert_eq!(
            recorded_on("2026-06-30 23:00:00", &east),
            Some(d("2026-07-01"))
        );
        assert!(created_after(
            recorded_on("2026-06-30 23:00:00", &east),
            Some(d("2026-06-30"))
        ));
        assert_eq!(
            recorded_on("2026-06-30 23:00:00", &chrono::Utc),
            Some(d("2026-06-30"))
        );
        assert_eq!(recorded_on("not a timestamp", &chrono::Utc), None);
    }

    #[test]
    fn link_codes_match_the_published_json() -> Result<(), serde_json::Error> {
        for source in [
            LinkSource::Allocation,
            LinkSource::PaymentLink,
            LinkSource::Metadata,
        ] {
            assert_eq!(serde_json::to_value(source)?, source.code());
        }
        for resolution in [
            LinkResolution::Reference,
            LinkResolution::ExplicitId,
            LinkResolution::IntegerFallback,
            LinkResolution::PaymentLink,
            LinkResolution::Allocation,
        ] {
            assert_eq!(serde_json::to_value(resolution)?, resolution.code());
        }
        Ok(())
    }

    #[test]
    fn created_after_compares_the_receipt_date_with_the_as_of_date() {
        let (jan, feb) = (Some(d("2026-01-31")), Some(d("2026-02-01")));
        assert!(created_after(feb, jan));
        assert!(!created_after(jan, jan));
        assert!(!created_after(jan, feb));
        assert!(!created_after(None, jan));
        assert!(!created_after(feb, None));
    }

    #[test]
    fn two_payments_over_linking_one_charge_spill_oldest_first() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-01-02", 100)?,
            paid(3, "2026-02-01", -80, &[1], LinkSpec::None)?,
            // Only 20 is left on 1; the other 60 goes oldest-first to 2.
            paid(4, "2026-02-02", -80, &[1], LinkSpec::None)?,
        ]);
        assert_eq!(open_of(&r), vec![(2, 40)]);
        assert_eq!(applied_of(&r.open_items[0]), vec![(4, 60, AppliedBy::Fifo)]);
        assert_eq!(r.matching.linked, tally(2, 100));
        assert_eq!(r.matching.fifo, tally(1, 60));
        assert_eq!(r.unmatched_links, Vec::new());
        Ok(())
    }

    #[test]
    fn an_allocation_applies_first_then_links_then_fifo() -> Result<(), CliError> {
        let settlement = allocated(
            paid(4, "2026-02-10", -450, &[3], LinkSpec::None)?,
            vec![active(2, 200)],
        );
        let r = apply_specific(&[
            mv(1, "2026-01-01", 300)?,
            mv(2, "2026-01-02", 200)?,
            mv(3, "2026-01-03", 100)?,
            settlement,
        ]);
        // 200 allocated to 2, 100 linked to 3, 150 FIFO to 1.
        assert_eq!(open_of(&r), vec![(1, 150)]);
        assert_eq!(
            r.matching,
            MatchingSummary {
                allocated: tally(1, 200),
                linked: tally(1, 100),
                fifo: tally(1, 150),
            }
        );
        let on_two: Vec<_> = r
            .applications
            .iter()
            .filter(|a| a.charge == id(2))
            .map(|a| (a.application.amount, a.application.by))
            .collect();
        assert_eq!(on_two, vec![(200, AppliedBy::Allocation)]);
        Ok(())
    }

    #[test]
    fn an_allocation_ignores_dates_and_comes_first_in_applied() -> Result<(), CliError> {
        let r = apply_specific(&[
            // A prepayment allocated to an invoice issued later.
            allocated(mv(1, "2026-01-01", -100)?, vec![active(3, 100)]),
            mv(2, "2026-01-02", 50)?,
            mv(3, "2026-01-05", 300)?,
            mv(4, "2026-01-06", -20)?,
        ]);
        assert_eq!(open_of(&r), vec![(2, 30), (3, 200)]);
        assert_eq!(
            applied_of(&r.open_items[1]),
            vec![(1, 100, AppliedBy::Allocation)]
        );
        Ok(())
    }

    #[test]
    fn an_over_allocation_leaves_the_excess_with_the_settlement() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            allocated(mv(2, "2026-01-10", -150)?, vec![active(1, 150)]),
        ]);
        assert_eq!(open_of(&r), Vec::new());
        assert_eq!(r.unapplied_credit, 50);
        assert_eq!(r.matching.allocated, tally(1, 100));
        Ok(())
    }

    #[test]
    fn allocations_that_do_not_apply_are_reported() -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-01-02", -10)?,
            allocated(
                mv(3, "2026-01-10", -100)?,
                vec![
                    alloc(1, 40, AllocationStatus::AfterAsOf),
                    alloc(1, 30, AllocationStatus::Reversed),
                    active(99, 10),
                    active(2, 10),
                ],
            ),
        ]);
        assert_eq!(
            reasons_of(&r),
            vec![
                (
                    3,
                    UnmatchedReason::AllocatedAfterAsOf,
                    LinkSource::Allocation
                ),
                (
                    3,
                    UnmatchedReason::AllocationReversed,
                    LinkSource::Allocation
                ),
                (3, UnmatchedReason::NotFound, LinkSource::Allocation),
                (3, UnmatchedReason::NotACharge, LinkSource::Allocation),
            ]
        );
        assert_eq!(fallbacks_of(&r), vec![Fallback::Fifo; 4]);
        let first = &r.unmatched_links[0];
        assert_eq!(first.link, Value::String("INV-1".into()));
        assert_eq!(first.allocation.as_ref().map(|a| a.amount), Some(40));
        assert_eq!(
            first.resolved.map(|t| t.resolution),
            Some(LinkResolution::Allocation)
        );
        assert_eq!(r.matching.allocated, MatchTally::default());
        Ok(())
    }

    #[test]
    fn a_fully_allocated_settlement_reports_broken_links_with_allocation_fallback()
    -> Result<(), CliError> {
        let r = apply_specific(&[
            mv(1, "2026-01-01", 100)?,
            allocated(
                linked(2, "2026-01-10", -100, vec![by_ref("R404")])?,
                vec![active(1, 100)],
            ),
        ]);
        assert_eq!(open_of(&r), Vec::new());
        assert_eq!(
            reasons_of(&r),
            vec![(2, UnmatchedReason::NotFound, LinkSource::Metadata)]
        );
        assert_eq!(fallbacks_of(&r), vec![Fallback::Allocation]);
        Ok(())
    }

    #[test]
    fn allocation_status_follows_effective_and_reversal_dates() {
        let as_of = d("2026-03-31");
        assert_eq!(
            allocation_status(d("2026-03-31"), None, as_of),
            AllocationStatus::Active
        );
        assert_eq!(
            allocation_status(d("2026-04-01"), None, as_of),
            AllocationStatus::AfterAsOf
        );
        assert_eq!(
            allocation_status(d("2026-01-01"), Some(d("2026-03-31")), as_of),
            AllocationStatus::Reversed
        );
        assert_eq!(
            allocation_status(d("2026-01-01"), Some(d("2026-04-01")), as_of),
            AllocationStatus::Active
        );
    }

    #[test]
    fn invariant_holds_with_mixed_link_sources() -> Result<(), CliError> {
        let movements = vec![
            mv(1, "2026-01-01", 100)?,
            mv(2, "2026-01-02", 250)?,
            paid(3, "2026-01-03", -120, &[2], LinkSpec::None)?,
            linked(4, "2026-01-04", -500, vec![by_ref("R1"), by_ref("R2")])?,
            mv(5, "2026-01-05", 90)?,
            paid(
                6,
                "2026-01-06",
                -40,
                &[5],
                LinkSpec::Targets(vec![by_ref("R1")]),
            )?,
            mv(7, "2026-01-07", -15)?,
            mv(8, "2026-01-08", 300)?,
            allocated(mv(9, "2026-01-09", -200)?, vec![active(8, 150)]),
        ];
        let balance: i128 = movements
            .iter()
            .map(|m| i128::from(m.signed_amount()))
            .sum();
        let r = apply_specific(&movements);
        assert_eq!(r.total_open() - r.unapplied_credit, balance);
        assert!(r.total_open() == 0 || r.unapplied_credit == 0);
        let settled: i128 = movements
            .iter()
            .filter_map(Movement::settlement)
            .map(|(amount, _)| i128::from(amount))
            .sum();
        // Everything settled was applied to a charge, or is still credit.
        assert_eq!(r.matching.applied() + r.unapplied_credit, settled);
        Ok(())
    }

    #[test]
    fn report_matching_is_counted_from_the_groups_applications()
    -> Result<(), Box<dyn std::error::Error>> {
        let as_of = d("2026-06-30");
        let r = report_for(
            vec![
                (Some("A".into()), mv(1, "2026-01-01", 100)?),
                (Some("A".into()), mv(2, "2026-02-01", -60)?),
                (Some("B".into()), mv(3, "2026-01-01", 200)?),
                (
                    Some("B".into()),
                    linked(4, "2026-02-01", -50, vec![by_ref("R3")])?,
                ),
            ],
            as_of,
            default_buckets(),
            MatchMethod::Specific,
        );
        assert_eq!(r.groups[0].matching.fifo.amount, 60);
        assert_eq!(r.groups[1].matching.linked.amount, 50);
        assert_eq!(r.matching.fifo, tally(1, 60));
        assert_eq!(r.matching.linked, tally(1, 50));
        assert_eq!(r.matching_scope, MatchingScope::AllSettlements);
        let combined = combine(
            AgingKind::Receivable,
            MatchMethod::Specific,
            default_buckets(),
            vec![AccountAging {
                account: account("1110", "asset")?,
                report: r.clone(),
            }],
        )?;
        assert_eq!(combined.matching, r.matching);
        assert_eq!(combined.groups[1].matching, r.groups[1].matching);
        Ok(())
    }

    #[test]
    fn combined_matching_counts_a_settlement_on_two_accounts_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let as_of = d("2026-06-30");
        // Settlement 3 credits both receivable accounts.
        let first = report_for(
            vec![
                (None, mv(1, "2026-01-01", 100)?),
                (None, mv(3, "2026-02-01", -60)?),
            ],
            as_of,
            default_buckets(),
            MatchMethod::Specific,
        );
        let second = report_for(
            vec![
                (None, mv(2, "2026-01-01", 50)?),
                (None, mv(3, "2026-02-01", -40)?),
            ],
            as_of,
            default_buckets(),
            MatchMethod::Specific,
        );
        let combined = combine(
            AgingKind::Receivable,
            MatchMethod::Specific,
            default_buckets(),
            vec![
                AccountAging {
                    account: account("1110", "asset")?,
                    report: first,
                },
                AccountAging {
                    account: account("1120", "asset")?,
                    report: second,
                },
            ],
        )?;
        assert_eq!(combined.matching.fifo, tally(1, 100));
        assert_eq!(combined.groups[0].matching.fifo, tally(1, 100));
        Ok(())
    }

    #[test]
    fn filtered_matching_counts_only_the_items_shown_at_every_level()
    -> Result<(), Box<dyn std::error::Error>> {
        let as_of = d("2026-06-30");
        let mut r = report_for(
            vec![
                (Some("A".into()), mv(1, "2026-01-01", 100)?),
                (Some("A".into()), mv(2, "2026-01-02", 100)?),
                (
                    Some("A".into()),
                    linked(3, "2026-02-01", -30, vec![by_ref("R2")])?,
                ),
                (Some("A".into()), mv(4, "2026-02-02", -20)?),
                (Some("B".into()), mv(5, "2026-01-01", 100)?),
                (Some("B".into()), mv(6, "2026-02-01", -10)?),
            ],
            as_of,
            default_buckets(),
            MatchMethod::Specific,
        );
        // Show only charge 2 (A) and 5 (B).
        restrict_to_charges(&mut r, |t| t == id(2) || t == id(5))?;
        assert_eq!(r.matching_scope, MatchingScope::ShownItems);
        assert_eq!(r.groups[0].matching.linked, tally(1, 30));
        assert_eq!(r.groups[0].matching.fifo, MatchTally::default());
        assert_eq!(r.groups[1].matching.fifo, tally(1, 10));
        let summed: i128 = r.groups.iter().map(|g| g.matching.applied()).sum();
        assert_eq!(r.matching.applied(), summed);
        assert_eq!(r.matching.linked, tally(1, 30));
        assert_eq!(r.matching.fifo, tally(1, 10));
        Ok(())
    }

    fn view(method: MatchMethod, link_key: Option<&str>) -> MatchingView<'_> {
        MatchingView {
            method,
            link_key,
            scope: MatchingScope::AllSettlements,
            currency: Currency::USD,
        }
    }

    #[test]
    fn matching_lines_add_a_note_only_for_fifo_amounts() {
        let linked_only = MatchingSummary {
            allocated: tally(1, 2_500),
            linked: tally(2, 50_000),
            fifo: MatchTally::default(),
        };
        let lines = matching_lines(linked_only, view(MatchMethod::Specific, None));
        assert_eq!(
            lines,
            vec![
                "Matching: 1 settlement (25.00) applied by document allocation; 2 settlements \
                 (500.00) applied by link; 0 settlements (0.00) applied oldest-first (FIFO)."
                    .to_string()
            ]
        );
        let mut guessed = linked_only;
        guessed.fifo = tally(1, 1_000);
        let lines = matching_lines(guessed, view(MatchMethod::Specific, None));
        assert_eq!(lines.len(), 2);
        assert!(lines[1].starts_with("Note: 10.00 was applied"), "{lines:?}");
        assert!(lines[1].contains("applies_to metadata"), "{lines:?}");
        let lines = matching_lines(guessed, view(MatchMethod::Fifo, None));
        assert!(
            lines[1].contains("--method fifo ignores document allocations and links"),
            "{lines:?}"
        );
    }

    #[test]
    fn the_matching_note_names_the_link_key_in_use_and_the_scope() {
        let m = MatchingSummary {
            fifo: tally(1, 1_000),
            ..MatchingSummary::default()
        };
        let lines = matching_lines(m, view(MatchMethod::Specific, Some("paid_invoice")));
        assert!(lines[1].contains("paid_invoice metadata"), "{lines:?}");
        assert!(!lines[1].contains("applies_to"), "{lines:?}");
        let shown = MatchingView {
            scope: MatchingScope::ShownItems,
            ..view(MatchMethod::Specific, None)
        };
        let lines = matching_lines(m, shown);
        assert!(
            lines[0].starts_with("Matching (amounts applied to the items shown):"),
            "{lines:?}"
        );
    }

    /// A small xorshift generator, so the randomized test is reproducible.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        fn int(&mut self, n: u64) -> i64 {
            i64::try_from(self.below(n)).unwrap_or(0)
        }

        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }
    }

    /// Random books: charges, settlements and neutral movements in two
    /// groups, with metadata links (valid, broken and invalid), payment links
    /// (valid, broken, reversed and recorded after the as-of date) and
    /// allocations (active, after the as-of date, reversed, to a missing or
    /// non-charge posting, and over-allocated).
    fn random_books(rng: &mut Rng) -> Result<Vec<(Option<String>, Movement)>, CliError> {
        let n = 2 + rng.int(14);
        let start = d("2026-01-01");
        let mut specs = Vec::new();
        for k in 1..=n {
            let date = start + chrono::Days::new(rng.below(60));
            let amount = match rng.below(10) {
                0 => 0,
                1..=5 => 1 + i128::from(rng.int(500)),
                _ => -(1 + i128::from(rng.int(500))),
            };
            let group = if rng.chance(50) { "A" } else { "B" };
            specs.push((k, date, amount, group));
        }
        let any_id = |rng: &mut Rng| 1 + rng.int(u64::try_from(n).unwrap_or(1) + 2);
        let mut pairs = Vec::new();
        let mut later = Vec::new();
        for _ in 0..rng.below(u64::try_from(n).unwrap_or(1)) {
            let (source, target) = (any_id(rng), any_id(rng));
            if rng.chance(20) {
                later.push((id(source), id(target)));
            } else {
                pairs.push((id(source), id(target)));
            }
        }
        let payment_links = pairs
            .into_iter()
            .collect::<PaymentLinks>()
            .with_later(later);
        let mut allocations = Vec::new();
        for &(k, _, amount, _) in &specs {
            if amount < 0 {
                for _ in 0..rng.below(3) {
                    let status = match rng.below(6) {
                        0 => AllocationStatus::AfterAsOf,
                        1 => AllocationStatus::Reversed,
                        _ => AllocationStatus::Active,
                    };
                    allocations.push((id(k), alloc(any_id(rng), 1 + rng.int(400), status)));
                }
            }
        }
        let allocations: Allocations = allocations.into_iter().collect();
        let mut out = Vec::new();
        for (k, date, amount, group) in specs {
            let links = match rng.below(5) {
                0 => LinkSpec::Invalid(Value::Bool(true)),
                1 | 2 => LinkSpec::Targets(
                    (0..=rng.below(2))
                        .map(|_| by_ref(&format!("R{}", any_id(rng))))
                        .collect(),
                ),
                _ => LinkSpec::None,
            };
            let m = Movement::new(
                id(k),
                date,
                format!("txn {k}"),
                Some(format!("R{k}")),
                amount.into(),
                links,
            )?
            .with_payment_links(&payment_links)
            .with_allocations(&allocations);
            out.push((Some(group.to_string()), m));
        }
        Ok(out)
    }

    #[test]
    fn randomized_books_keep_the_aging_invariants_under_both_methods() -> Result<(), CliError> {
        let as_of = d("2026-03-31");
        for seed in 1..=400_u64 {
            let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed.wrapping_mul(0x2545_F491));
            let books = random_books(&mut rng)?;
            let settled: i128 = books
                .iter()
                .filter_map(|(_, m)| m.settlement())
                .map(|(amount, _)| i128::from(amount))
                .sum();
            let mut group_balance: BTreeMap<Option<String>, i64> = BTreeMap::new();
            for (g, m) in &books {
                *group_balance.entry(g.clone()).or_default() += m.signed_amount();
            }
            for method in [MatchMethod::Specific, MatchMethod::Fifo] {
                let r = report_for(books.clone(), as_of, default_buckets(), method);
                let ctx = format!("seed {seed}, {method:?}");
                assert_eq!(r.net(), r.account_balance, "{ctx}");
                for g in &r.groups {
                    assert_eq!(
                        g.net(),
                        group_balance.get(&g.counterparty).copied().unwrap_or(0),
                        "{ctx}"
                    );
                    assert!(g.total_open == 0 || g.unapplied_credit == 0, "{ctx}");
                    for item in &g.items {
                        let applied: i64 = item.item.applied.iter().map(|a| a.amount).sum();
                        assert_eq!(item.item.original - item.item.open, applied, "{ctx}");
                    }
                }
                let m = r.matching;
                let applied: i128 = r.applications().map(|a| i128::from(a.amount)).sum();
                assert_eq!(
                    m.allocated.amount + m.linked.amount + m.fifo.amount,
                    applied,
                    "{ctx}"
                );
                assert_eq!(applied + i128::from(r.unapplied_credit), settled, "{ctx}");
                let by_groups: i128 = r.groups.iter().map(|g| g.matching.applied()).sum();
                assert_eq!(by_groups, applied, "{ctx}");
                if method == MatchMethod::Fifo {
                    assert_eq!(m.allocated, MatchTally::default(), "{ctx}");
                    assert_eq!(m.linked, MatchTally::default(), "{ctx}");
                    assert!(r.unmatched_links.is_empty(), "{ctx}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_reversal_cancels_its_original_only_when_both_are_present() {
        // 2 reversed by 5, 3 reversed by 9.
        let reversals: Reversals = [(id(2), id(5)), (id(3), id(9))].into_iter().collect();
        let present: HashSet<_> = [1, 2, 3, 5].into_iter().map(id).collect();
        // 9 is dated after the as-of date: 3 stands.
        let expected: HashSet<_> = [id(2), id(5)].into_iter().collect();
        assert_eq!(reversals.cancelled(&present), expected);
        assert!(Reversals::default().cancelled(&present).is_empty());
    }
}
