//! Validated contractor tax terms and pure payment classification.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    str::FromStr,
};

use beankeeper::types::AccountCode;
use chrono::{Datelike, NaiveDate};
use mti::prelude::{MagicTypeId, MagicTypeIdExt, V7};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    db::{amounts::PositiveMinorUnits, counterparties::CounterpartyId, ids::TransactionId},
    error::CliError,
};

/// Contractor tax profile ID (taxprofile_...) of one counterparty, returned by
/// `contractor_tax_w9`.
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
#[schemars(with = "String")]
pub struct ContractorTaxProfileId(MagicTypeId);

impl ContractorTaxProfileId {
    pub(in crate::db) fn generate() -> Self {
        Self("taxprofile".create_type_id::<V7>())
    }
}

impl fmt::Display for ContractorTaxProfileId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

impl FromStr for ContractorTaxProfileId {
    type Err = ContractorTaxError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let id = raw
            .parse::<MagicTypeId>()
            .map_err(|_| ContractorTaxError::InvalidId)?;
        if id.prefix_str().as_deref() != Ok("taxprofile") {
            return Err(ContractorTaxError::InvalidId);
        }
        Ok(Self(id))
    }
}

impl TryFrom<String> for ContractorTaxProfileId {
    type Error = ContractorTaxError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        raw.parse()
    }
}

impl From<ContractorTaxProfileId> for String {
    fn from(id: ContractorTaxProfileId) -> Self {
        id.to_string()
    }
}

impl FromSql for ContractorTaxProfileId {
    fn column_result(raw: ValueRef<'_>) -> FromSqlResult<Self> {
        raw.as_str()?
            .parse()
            .map_err(|error| FromSqlError::Other(Box::new(error)))
    }
}

impl ToSql for ContractorTaxProfileId {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(self.to_string().into())
    }
}

/// Four-digit calendar tax year, such as 2025 or 2026. The contractor worksheet,
/// preview and export support 2025 and 2026.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "u16", into = "u16")]
pub struct TaxYear(#[schemars(range(min = 1000, max = 9999))] u16);

impl TryFrom<u16> for TaxYear {
    type Error = ContractorTaxError;

    fn try_from(raw: u16) -> Result<Self, Self::Error> {
        (1000..=9999)
            .contains(&raw)
            .then_some(Self(raw))
            .ok_or(ContractorTaxError::InvalidYear)
    }
}

impl From<TaxYear> for u16 {
    fn from(year: TaxYear) -> Self {
        year.0
    }
}

impl FromStr for TaxYear {
    type Err = ContractorTaxError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        raw.parse::<u16>()
            .map_err(|_| ContractorTaxError::InvalidYear)?
            .try_into()
    }
}

impl fmt::Display for TaxYear {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

/// The published IRS ruleset used for ordinary US contractor payments.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ReportingYearPolicy {
    year: TaxYear,
    source: &'static str,
    threshold_minor: i64,
}

impl TryFrom<TaxYear> for ReportingYearPolicy {
    type Error = ContractorTaxError;

    fn try_from(year: TaxYear) -> Result<Self, Self::Error> {
        match year.0 {
            2025 => Ok(Self {
                year,
                source: "https://www.irs.gov/pub/irs-prior/i1099mec--2025.pdf",
                threshold_minor: 60_000,
            }),
            2026 => Ok(Self {
                year,
                source: "https://www.irs.gov/instructions/i1099mec",
                threshold_minor: 200_000,
            }),
            _ => Err(ContractorTaxError::UnsupportedYear(year)),
        }
    }
}

impl ReportingYearPolicy {
    pub(crate) fn contains(self, date: NaiveDate) -> bool {
        date.year() == i32::from(self.year.0)
    }

    pub(crate) fn range(self) -> Result<(NaiveDate, NaiveDate), ContractorTaxError> {
        let year = i32::from(self.year.0);
        NaiveDate::from_ymd_opt(year, 1, 1)
            .zip(NaiveDate::from_ymd_opt(year, 12, 31))
            .ok_or(ContractorTaxError::InvalidYear)
    }
}

/// Validation errors leave sensitive values out of error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractorTaxError {
    InvalidId,
    InvalidYear,
    UnsupportedYear(TaxYear),
    InvalidDetails,
    EncryptionRequired,
    InvalidEvidence,
    AmbiguousEvidence,
    InvalidAdjustment,
    Overflow,
}

impl fmt::Display for ContractorTaxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::UnsupportedYear(year) => {
                return write!(formatter, "tax year {year} is unsupported; select 2025 or 2026");
            }
            Self::InvalidId => "tax profile ID must be a valid taxprofile TypeID",
            Self::InvalidYear => "tax year must be four digits",
            Self::InvalidDetails => "W-9 details require a legal name and a valid nine-digit TIN",
            Self::EncryptionRequired => "restricted W-9 details require an encrypted ledger",
            Self::InvalidEvidence => "review requires a corroborated posted USD payment or refund",
            Self::AmbiguousEvidence => "payment evidence conflicts with an issued document, allocation or identified party",
            Self::InvalidAdjustment => "refund must cite an earlier reviewed payment of the same party and cannot exceed it",
            Self::Overflow => "contractor payment totals exceed the minor-unit range",
        })
    }
}

impl std::error::Error for ContractorTaxError {}

impl From<ContractorTaxError> for CliError {
    fn from(error: ContractorTaxError) -> Self {
        Self::Validation(error.to_string())
    }
}

/// Federal classification reviewed from the recipient's W-9.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[schemars(
    description = "Federal tax classification read from the recipient's W-9: `individual`, `partnership`, `corporation`, `other` or `unknown`. Payments to individuals and partnerships count toward Form 1099-NEC, and corporations count only for legal services. Use `unknown` when nothing on file shows an exemption: its payments count, and the evidence reason is `unknown_classification`. `other` leaves the payments unresolved for the preparer."
)]
pub enum TaxClassification {
    Individual,
    Partnership,
    Corporation,
    Other,
    Unknown,
}

/// Whether the vendor's W-9 is on file: `missing` (none), `masked` (on file, but
/// this ledger holds no full taxpayer ID) or `verified` (on file with the full
/// ID, recorded through `contractor_tax_w9`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum W9Status {
    Missing,
    Masked,
    Verified,
}

impl W9Status {
    /// True when no W-9 is on file. A masked taxpayer ID still means one is.
    #[must_use]
    pub const fn is_missing(self) -> bool {
        matches!(self, Self::Missing)
    }
}

/// Redacted profile, versioned by the associated audit receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaxProfile {
    pub id: ContractorTaxProfileId,
    pub party: CounterpartyId,
    pub classification: TaxClassification,
    pub w9_status: W9Status,
}

/// How the payment was settled: `direct` (cash, check or bank transfer; counts
/// toward Form 1099-NEC), `payment_card` or `third_party_network` (excluded,
/// because the processor reports them) or `unknown` (left unresolved).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PaymentMethod {
    Direct,
    PaymentCard,
    ThirdPartyNetwork,
    Unknown,
}

/// What the payment was for: `contractor_services` or `legal_services` (both
/// count toward Form 1099-NEC box 1), `rent` (Form 1099-MISC box 1),
/// `outside_box_one` (excluded, for example goods) or `unknown` (left unresolved).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ServiceUse {
    ContractorServices,
    LegalServices,
    Rent,
    OutsideBoxOne,
    Unknown,
}

/// Ledger evidence that backs the reviewed amount. Set `kind` to
/// `bill_settlement`, `direct_payment` or `refund`; the ledger checks the
/// amount against it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvidenceSource {
    /// The journal pays this vendor's bills through `document_allocate`. Its
    /// allocations to the vendor's bills must total `amount_minor`.
    BillSettlement,
    /// The journal pays the vendor directly, with no document allocation.
    DirectPayment {
        /// Account code the money left: a cash or cash-equivalent asset
        /// account, or the card or processor liability account when method is
        /// `payment_card` or `third_party_network`. Its net outflow in the journal
        /// must equal `amount_minor`.
        #[schemars(with = "String")]
        account: AccountCode,
    },
    /// The journal records money the vendor returned for an earlier reviewed
    /// payment.
    Refund {
        /// Transaction ID of the earlier payment this refund returns. That
        /// payment must already be reviewed for the same party and method, be
        /// dated on or before the refund and not be reversed.
        original: TransactionId,
        /// Account code that received the refund: a cash or cash-equivalent
        /// asset account, or the card or processor liability account when
        /// method is `payment_card` or `third_party_network`. Its net inflow in
        /// the journal must equal `amount_minor`.
        #[schemars(with = "String")]
        account: AccountCode,
        /// Set true only when a refund dated in a different calendar year from
        /// the original payment belongs in the refund's year, as the preparer
        /// instructs. Defaults to false, which rejects a cross-year refund.
        #[serde(default)]
        confirm_cross_year: bool,
    },
}

/// Why this review is recorded, kept in the audit trail: `source_reviewed`
/// (the evidence was checked), `corrected_payment_method`,
/// `corrected_service_use`, `corrected_source` (an earlier review was wrong in
/// that field) or `preparer_determination` (the tax preparer decided).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReviewReason {
    SourceReviewed,
    CorrectedPaymentMethod,
    CorrectedServiceUse,
    CorrectedSource,
    PreparerDetermination,
}

/// Reviewed facts about one posted USD payment or refund to a vendor, used to
/// prepare Form 1099-NEC. Every field is required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PaymentReview {
    /// Transaction ID of the posted USD journal under review, from `txn_list`.
    /// It cannot be a reversal or the journal that issued an invoice or bill.
    pub posting_id: TransactionId,
    /// Counterparty ID (party_...) of the vendor that was paid, from
    /// `counterparty_list`. The counterparty must have the vendor role.
    pub party: CounterpartyId,
    /// Reviewed amount as a positive integer in cents, such as 12550 for
    /// 125.50 USD. It must match the evidence named by `source`.
    #[schemars(with = "i64", range(min = 1))]
    pub amount_minor: PositiveMinorUnits,
    /// Ledger evidence that backs the amount: a bill settlement, a direct
    /// payment from an account, or a refund of an earlier reviewed payment.
    pub source: EvidenceSource,
    /// How the payment was settled: `direct` (cash, check or bank transfer),
    /// `payment_card`, `third_party_network` or `unknown`. Only direct payments
    /// count toward Form 1099-NEC.
    pub method: PaymentMethod,
    /// What the payment was for: `contractor_services`, `legal_services`,
    /// `rent` (Form 1099-MISC box 1), `outside_box_one` (excluded, for example
    /// goods) or `unknown`.
    pub service_use: ServiceUse,
    /// True when backup withholding was taken from this payment. The worksheet
    /// then leaves the payment unresolved for the preparer.
    pub backup_withholding: bool,
    /// Why this review is recorded: `source_reviewed` for a first review, or
    /// the correction that applies when revising an earlier review.
    pub reason: ReviewReason,
}

/// What the posted journal represents at the time of reading.
#[derive(Debug, Clone)]
pub(crate) enum EvidenceKind {
    Payment(PaymentReview),
    Refund {
        review: PaymentReview,
        original: TransactionId,
        confirmed: bool,
    },
    Reversal {
        original: TransactionId,
    },
    RefundReversal {
        refund: TransactionId,
    },
    Accrual,
    NeedsReview,
    Changed,
}

/// Cash and linkage facts bound to the ledger date during snapshot loading.
#[derive(Debug, Clone)]
pub(crate) struct PaymentEvidence {
    pub posting_id: TransactionId,
    pub date: NaiveDate,
    pub party: Option<CounterpartyId>,
    pub amount_minor: i64,
    pub kind: EvidenceKind,
}

/// Public classification and an explanation for every evidence row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Included,
    Excluded,
    Unresolved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    EligibleServices,
    EligibleRent,
    NoncashBill,
    Processor,
    OutsideBoxOne,
    Corporate,
    MissingProfile,
    MissingW9,
    UnknownClassification,
    UnknownMethod,
    UnknownServiceUse,
    BackupWithholding,
    Unreviewed,
    ChangedEvidence,
    Refund,
    Reversal,
    UnlinkedAdjustment,
    CrossYearAdjustment,
    ConflictingAdjustment,
}

#[derive(Debug, Serialize)]
struct EvidenceRow {
    posting_id: TransactionId,
    date: NaiveDate,
    party: Option<CounterpartyId>,
    amount_minor: i64,
    original: Option<TransactionId>,
    decision: Outcome,
    reason: Reason,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<PaymentReview>,
}

#[derive(Debug, Default, Serialize)]
struct Totals {
    #[serde(rename = "included_minor")]
    included: i64,
    #[serde(rename = "misc_rent_minor")]
    misc_rent: i64,
    #[serde(rename = "excluded_minor")]
    excluded: i64,
    #[serde(rename = "unresolved_minor")]
    unresolved: i64,
}

impl Totals {
    fn push(
        &mut self,
        decision: Outcome,
        reason: Reason,
        service_use: Option<ServiceUse>,
        amount: i64,
    ) -> Result<(), ContractorTaxError> {
        if decision == Outcome::Included
            && (reason == Reason::EligibleRent || service_use == Some(ServiceUse::Rent))
        {
            self.misc_rent = self
                .misc_rent
                .checked_add(amount)
                .ok_or(ContractorTaxError::Overflow)?;
            return Ok(());
        }
        let field = match decision {
            Outcome::Included => &mut self.included,
            Outcome::Excluded => &mut self.excluded,
            Outcome::Unresolved => &mut self.unresolved,
        };
        *field = field
            .checked_add(amount)
            .ok_or(ContractorTaxError::Overflow)?;
        Ok(())
    }
}

#[derive(Debug, Serialize)]
struct PartyTotal {
    profile: Option<TaxProfile>,
    party: CounterpartyId,
    #[serde(flatten)]
    totals: Totals,
    meets_threshold: bool,
    meets_misc_threshold: bool,
    missing_w9: bool,
}

/// Redacted review and threshold worksheet for one calendar year.
#[derive(Debug, Serialize)]
pub struct ContractorWorksheet {
    policy: ReportingYearPolicy,
    currency: &'static str,
    totals: Totals,
    parties: Vec<PartyTotal>,
    evidence: Vec<EvidenceRow>,
}

impl ContractorWorksheet {
    pub(in crate::db) fn parties(&self) -> impl Iterator<Item = &CounterpartyId> {
        self.parties.iter().map(|row| &row.party)
    }
}

fn payment_outcome(review: &PaymentReview, profile: Option<&TaxProfile>) -> (Outcome, Reason) {
    if review.backup_withholding {
        return (Outcome::Unresolved, Reason::BackupWithholding);
    }
    match review.method {
        PaymentMethod::PaymentCard | PaymentMethod::ThirdPartyNetwork => {
            return (Outcome::Excluded, Reason::Processor);
        }
        PaymentMethod::Unknown => return (Outcome::Unresolved, Reason::UnknownMethod),
        PaymentMethod::Direct => (),
    }
    match review.service_use {
        ServiceUse::OutsideBoxOne => return (Outcome::Excluded, Reason::OutsideBoxOne),
        ServiceUse::Unknown => return (Outcome::Unresolved, Reason::UnknownServiceUse),
        ServiceUse::ContractorServices | ServiceUse::LegalServices | ServiceUse::Rent => (),
    }
    let Some(profile) = profile else {
        return (Outcome::Unresolved, Reason::MissingProfile);
    };
    let classified = match (profile.classification, review.service_use) {
        (TaxClassification::Individual | TaxClassification::Partnership, ServiceUse::Rent) => {
            (Outcome::Included, Reason::EligibleRent)
        }
        (TaxClassification::Individual | TaxClassification::Partnership, _)
        | (TaxClassification::Corporation, ServiceUse::LegalServices) => {
            (Outcome::Included, Reason::EligibleServices)
        }
        (TaxClassification::Corporation, _) => (Outcome::Excluded, Reason::Corporate),
        // A payer reports unless the payee is shown to be exempt
        // (26 CFR 1.6041-3(p)(1) and 1.6049-4(c)(1)(ii)(A)).
        (TaxClassification::Unknown, _) => (Outcome::Included, Reason::UnknownClassification),
        (TaxClassification::Other, _) => (Outcome::Unresolved, Reason::UnknownClassification),
    };
    match classified {
        (Outcome::Included, Reason::EligibleServices | Reason::EligibleRent)
            if profile.w9_status.is_missing() =>
        {
            (Outcome::Included, Reason::MissingW9)
        }
        _ => classified,
    }
}

struct Original<'a> {
    payment: &'a PaymentEvidence,
    decision: Outcome,
    remaining: i64,
}

fn adjustment_outcome(
    adjustment: &PaymentEvidence,
    original: Option<&mut Original<'_>>,
    confirmed: bool,
    reason: Reason,
) -> (Outcome, Reason) {
    let Some(original) = original else {
        return (Outcome::Unresolved, Reason::UnlinkedAdjustment);
    };
    if adjustment.date.year() != original.payment.date.year() && !confirmed {
        return (Outcome::Unresolved, Reason::CrossYearAdjustment);
    }
    if adjustment.date < original.payment.date
        || adjustment.party != original.payment.party
        || adjustment.amount_minor <= 0
        || adjustment.amount_minor > original.remaining
    {
        return (Outcome::Unresolved, Reason::ConflictingAdjustment);
    }
    original.remaining -= adjustment.amount_minor;
    (original.decision, reason)
}

struct AdjustmentState<'a> {
    originals: BTreeMap<TransactionId, Original<'a>>,
    refunds: BTreeMap<TransactionId, (TransactionId, NaiveDate, i64)>,
}

impl AdjustmentState<'_> {
    /// What the row's payment was for. An adjustment follows the payment it
    /// changes, so both land in the same form's total.
    fn service_use(&self, kind: &EvidenceKind) -> Option<ServiceUse> {
        let original = match kind {
            EvidenceKind::Payment(review) => return Some(review.service_use),
            EvidenceKind::Refund { original, .. } | EvidenceKind::Reversal { original } => original,
            EvidenceKind::RefundReversal { refund } => &self.refunds.get(refund)?.0,
            EvidenceKind::Accrual | EvidenceKind::NeedsReview | EvidenceKind::Changed => {
                return None;
            }
        };
        match &self.originals.get(original)?.payment.kind {
            EvidenceKind::Payment(review) => Some(review.service_use),
            _ => None,
        }
    }

    fn refund(
        &mut self,
        payment: &PaymentEvidence,
        original: TransactionId,
        review: &PaymentReview,
        confirmed: bool,
    ) -> (Outcome, Reason) {
        let original_payment = self.originals.get_mut(&original);
        if original_payment.as_ref().is_some_and(|source| {
            matches!(&source.payment.kind, EvidenceKind::Payment(current) if current.method != review.method)
        }) {
            return (Outcome::Unresolved, Reason::ConflictingAdjustment);
        }
        let outcome = adjustment_outcome(payment, original_payment, confirmed, Reason::Refund);
        if outcome.1 == Reason::Refund {
            self.refunds.insert(
                payment.posting_id,
                (original, payment.date, payment.amount_minor),
            );
        }
        outcome
    }

    fn undo_refund(
        &mut self,
        reversal: &PaymentEvidence,
        refund: TransactionId,
    ) -> (Outcome, Reason) {
        let Some((original, date, amount)) = self.refunds.get(&refund).copied() else {
            return (Outcome::Unresolved, Reason::UnlinkedAdjustment);
        };
        if date.year() != reversal.date.year() {
            return (Outcome::Unresolved, Reason::CrossYearAdjustment);
        }
        let Some(payment) = self.originals.get_mut(&original) else {
            return (Outcome::Unresolved, Reason::UnlinkedAdjustment);
        };
        let Some(remaining) = payment.remaining.checked_add(amount) else {
            return (Outcome::Unresolved, Reason::ConflictingAdjustment);
        };
        if reversal.party != payment.payment.party
            || amount != reversal.amount_minor
            || remaining > payment.payment.amount_minor
            || reversal.date < date
        {
            return (Outcome::Unresolved, Reason::ConflictingAdjustment);
        }
        payment.remaining = remaining;
        self.refunds.remove(&refund);
        (payment.decision, Reason::Reversal)
    }
}

pub(crate) fn classify_payments(
    snapshot: &[PaymentEvidence],
    profiles: &BTreeMap<CounterpartyId, TaxProfile>,
    policy: ReportingYearPolicy,
) -> Result<ContractorWorksheet, ContractorTaxError> {
    let mut payments = snapshot.iter().collect::<Vec<_>>();
    payments.sort_unstable_by_key(|payment| (payment.date, payment.posting_id));
    let mut seen = BTreeSet::new();
    let mut originals = BTreeMap::new();
    for payment in &payments {
        if !seen.insert(payment.posting_id) {
            return Err(ContractorTaxError::AmbiguousEvidence);
        }
        if let EvidenceKind::Payment(review) = &payment.kind {
            let (decision, _) = payment_outcome(review, profiles.get(&review.party));
            originals.insert(
                payment.posting_id,
                Original {
                    payment,
                    decision,
                    remaining: payment.amount_minor,
                },
            );
        }
    }
    let mut adjustments = AdjustmentState {
        originals,
        refunds: BTreeMap::new(),
    };
    let mut evidence = Vec::new();
    let mut totals = Totals::default();
    let mut parties = BTreeMap::<_, Totals>::new();
    for payment in payments {
        let service_use = adjustments.service_use(&payment.kind);
        let row = classify_row(payment, profiles, &mut adjustments);
        if !policy.contains(row.date) {
            continue;
        }
        totals.push(row.decision, row.reason, service_use, row.amount_minor)?;
        if let Some(party) = &row.party {
            parties.entry(party.clone()).or_default().push(
                row.decision,
                row.reason,
                service_use,
                row.amount_minor,
            )?;
        }
        evidence.push(row);
    }
    let parties = parties
        .into_iter()
        .map(|(party, totals)| {
            let profile = profiles.get(&party).cloned();
            PartyTotal {
                missing_w9: profile
                    .as_ref()
                    .is_none_or(|profile| profile.w9_status.is_missing()),
                meets_threshold: totals.included >= policy.threshold_minor,
                meets_misc_threshold: totals.misc_rent >= policy.threshold_minor,
                profile,
                party,
                totals,
            }
        })
        .collect();
    Ok(ContractorWorksheet {
        policy,
        currency: "USD",
        totals,
        parties,
        evidence,
    })
}

fn classify_row(
    payment: &PaymentEvidence,
    profiles: &BTreeMap<CounterpartyId, TaxProfile>,
    adjustments: &mut AdjustmentState<'_>,
) -> EvidenceRow {
    let (related, sign, (decision, reason)) = match &payment.kind {
        EvidenceKind::Payment(review) => (
            None,
            1,
            payment_outcome(review, profiles.get(&review.party)),
        ),
        EvidenceKind::Refund {
            review,
            original,
            confirmed,
        } => (
            Some(*original),
            -1,
            adjustments.refund(payment, *original, review, *confirmed),
        ),
        EvidenceKind::Reversal { original } => (
            Some(*original),
            -1,
            adjustment_outcome(
                payment,
                adjustments.originals.get_mut(original),
                false,
                Reason::Reversal,
            ),
        ),
        EvidenceKind::RefundReversal { refund } => {
            (Some(*refund), 1, adjustments.undo_refund(payment, *refund))
        }
        EvidenceKind::Accrual => (None, 0, (Outcome::Excluded, Reason::NoncashBill)),
        EvidenceKind::NeedsReview => (None, 1, (Outcome::Unresolved, Reason::Unreviewed)),
        EvidenceKind::Changed => (None, 1, (Outcome::Unresolved, Reason::ChangedEvidence)),
    };
    EvidenceRow {
        posting_id: payment.posting_id,
        date: payment.date,
        party: payment.party.clone(),
        amount_minor: payment.amount_minor * sign,
        original: related,
        decision,
        reason,
        review: match &payment.kind {
            EvidenceKind::Payment(review) | EvidenceKind::Refund { review, .. } => {
                Some(review.clone())
            }
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(day: &str) -> Result<NaiveDate, CliError> {
        day.parse()
            .map_err(|_| ContractorTaxError::InvalidYear.into())
    }

    fn review(party: &CounterpartyId, cents: i64, id: i64) -> Result<PaymentReview, CliError> {
        Ok(PaymentReview {
            posting_id: TransactionId::try_from(id)?,
            party: party.clone(),
            amount_minor: PositiveMinorUnits::try_from(cents)?,
            source: EvidenceSource::BillSettlement,
            method: PaymentMethod::Direct,
            service_use: ServiceUse::ContractorServices,
            backup_withholding: false,
            reason: ReviewReason::SourceReviewed,
        })
    }

    fn profile(party: &CounterpartyId, classification: TaxClassification) -> TaxProfile {
        TaxProfile {
            id: ContractorTaxProfileId::generate(),
            party: party.clone(),
            classification,
            w9_status: W9Status::Verified,
        }
    }

    fn payment(review: PaymentReview, date: &str) -> Result<PaymentEvidence, CliError> {
        Ok(PaymentEvidence {
            posting_id: review.posting_id,
            date: at(date)?,
            party: Some(review.party.clone()),
            amount_minor: review.amount_minor.minor_units(),
            kind: EvidenceKind::Payment(review),
        })
    }

    #[test]
    fn ordinary_corporation_excluded_while_legal_services_and_other_facts_follow_policy()
    -> Result<(), CliError> {
        let party = CounterpartyId::generate();
        let corporation = profile(&party, TaxClassification::Corporation);
        let mut terms = review(&party, 60_000, 1)?;
        assert_eq!(
            payment_outcome(&terms, None),
            (Outcome::Unresolved, Reason::MissingProfile)
        );
        assert_eq!(
            payment_outcome(&terms, Some(&corporation)),
            (Outcome::Excluded, Reason::Corporate)
        );
        terms.service_use = ServiceUse::LegalServices;
        assert_eq!(
            payment_outcome(&terms, Some(&corporation)),
            (Outcome::Included, Reason::EligibleServices)
        );
        terms.method = PaymentMethod::ThirdPartyNetwork;
        assert_eq!(
            payment_outcome(&terms, Some(&corporation)),
            (Outcome::Excluded, Reason::Processor)
        );
        terms.method = PaymentMethod::Unknown;
        assert_eq!(
            payment_outcome(&terms, Some(&corporation)),
            (Outcome::Unresolved, Reason::UnknownMethod)
        );
        terms.backup_withholding = true;
        assert_eq!(
            payment_outcome(&terms, Some(&corporation)),
            (Outcome::Unresolved, Reason::BackupWithholding)
        );
        Ok(())
    }

    #[test]
    fn refunds_reversals_and_year_scope_preserve_dated_amounts() -> Result<(), CliError> {
        let party = CounterpartyId::generate();
        let profile = profile(&party, TaxClassification::Individual);
        let profiles = BTreeMap::from([(party.clone(), profile)]);
        let initial = payment(review(&party, 60_000, 1)?, "2025-02-01")?;
        let refund = payment(review(&party, 5_000, 3)?, "2025-04-01")?;
        let refund_kind = EvidenceKind::Refund {
            review: review(&party, 5_000, 3)?,
            original: initial.posting_id,
            confirmed: false,
        };
        let undo_refund = PaymentEvidence {
            kind: EvidenceKind::RefundReversal {
                refund: refund.posting_id,
            },
            date: at("2025-05-01")?,
            posting_id: TransactionId::try_from(4)?,
            ..refund.clone()
        };
        let next = payment(review(&party, 60_000, 5)?, "2026-01-01")?;
        let policy = ReportingYearPolicy::try_from("2025".parse::<TaxYear>()?)?;
        let rows = [
            next,
            undo_refund,
            PaymentEvidence {
                kind: refund_kind,
                ..refund
            },
            initial,
        ];
        let worksheet = classify_payments(&rows, &profiles, policy)?;
        assert_eq!(worksheet.totals.included, 60_000);
        assert_eq!(worksheet.totals.misc_rent, 0);
        assert!(worksheet.parties[0].meets_threshold);
        assert_eq!(worksheet.evidence.len(), 3);
        assert_eq!(worksheet.evidence[1].amount_minor, -5_000);
        assert_eq!(worksheet.evidence[2].amount_minor, 5_000);
        assert!(matches!(
            classify_payments(&[rows[0].clone(), rows[0].clone()], &profiles, policy),
            Err(ContractorTaxError::AmbiguousEvidence)
        ));
        Ok(())
    }

    #[test]
    fn rent_adjustments_change_the_rent_total() -> Result<(), CliError> {
        let party = CounterpartyId::generate();
        let profiles = BTreeMap::from([(
            party.clone(),
            profile(&party, TaxClassification::Individual),
        )]);
        let rent = |cents, id| -> Result<PaymentReview, CliError> {
            Ok(PaymentReview {
                service_use: ServiceUse::Rent,
                ..review(&party, cents, id)?
            })
        };
        let policy = ReportingYearPolicy::try_from("2025".parse::<TaxYear>()?)?;
        let first = payment(rent(90_000, 1)?, "2025-02-01")?;
        let second = payment(rent(70_000, 2)?, "2025-03-01")?;
        let reversal = PaymentEvidence {
            posting_id: TransactionId::try_from(3)?,
            date: at("2025-03-02")?,
            kind: EvidenceKind::Reversal {
                original: second.posting_id,
            },
            ..second.clone()
        };
        // The refund's own review may name another use; the payment decides.
        let refund = PaymentEvidence {
            kind: EvidenceKind::Refund {
                review: review(&party, 5_000, 4)?,
                original: first.posting_id,
                confirmed: false,
            },
            ..payment(review(&party, 5_000, 4)?, "2025-04-01")?
        };
        let undo_refund = PaymentEvidence {
            posting_id: TransactionId::try_from(5)?,
            date: at("2025-05-01")?,
            kind: EvidenceKind::RefundReversal {
                refund: refund.posting_id,
            },
            ..refund.clone()
        };
        let mut rows = vec![first, second, reversal, refund];
        let worksheet = classify_payments(&rows, &profiles, policy)?;
        assert_eq!(worksheet.totals.misc_rent, 85_000);
        assert_eq!(worksheet.totals.included, 0);
        assert_eq!(worksheet.parties[0].totals.misc_rent, 85_000);
        rows.push(undo_refund);
        let worksheet = classify_payments(&rows, &profiles, policy)?;
        assert_eq!(worksheet.totals.misc_rent, 90_000);
        assert_eq!(worksheet.totals.included, 0);
        Ok(())
    }

    #[test]
    fn missing_w9_profiles_classify_without_a_stored_tin() -> Result<(), CliError> {
        let party = CounterpartyId::generate();
        let profile = TaxProfile {
            id: ContractorTaxProfileId::generate(),
            party: party.clone(),
            classification: TaxClassification::Individual,
            w9_status: W9Status::Missing,
        };
        let terms = review(&party, 60_000, 1)?;
        assert_eq!(
            payment_outcome(&terms, Some(&profile)),
            (Outcome::Included, Reason::MissingW9)
        );
        let mut rent = terms.clone();
        rent.service_use = ServiceUse::Rent;
        assert_eq!(
            payment_outcome(&rent, Some(&profile)),
            (Outcome::Included, Reason::MissingW9)
        );
        // Form 1099-MISC exempts rent paid to a corporation.
        let landlord = TaxProfile {
            classification: TaxClassification::Corporation,
            w9_status: W9Status::Verified,
            ..profile
        };
        assert_eq!(
            payment_outcome(&rent, Some(&landlord)),
            (Outcome::Excluded, Reason::Corporate)
        );
        Ok(())
    }

    #[test]
    fn masked_w9_is_on_file_and_unknown_vendors_are_reported() -> Result<(), CliError> {
        let party = CounterpartyId::generate();
        let masked = TaxProfile {
            w9_status: W9Status::Masked,
            ..profile(&party, TaxClassification::Individual)
        };
        let terms = review(&party, 60_000, 1)?;
        assert_eq!(
            payment_outcome(&terms, Some(&masked)),
            (Outcome::Included, Reason::EligibleServices)
        );
        for w9_status in [W9Status::Missing, W9Status::Masked, W9Status::Verified] {
            let unknown = TaxProfile {
                w9_status,
                ..profile(&party, TaxClassification::Unknown)
            };
            assert_eq!(
                payment_outcome(&terms, Some(&unknown)),
                (Outcome::Included, Reason::UnknownClassification)
            );
        }
        assert_eq!(
            payment_outcome(&terms, Some(&profile(&party, TaxClassification::Other))),
            (Outcome::Unresolved, Reason::UnknownClassification)
        );
        Ok(())
    }
}
