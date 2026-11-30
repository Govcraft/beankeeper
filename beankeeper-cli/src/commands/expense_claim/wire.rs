use base64::prelude::{BASE64_STANDARD, Engine as _};
use beankeeper::types::Sha256Hex;
use schemars::JsonSchema;
use serde::Deserialize;

use super::{ExpenseRequest, TransactionReference, Work};
use crate::{
    db::{
        companies::CompanySlug,
        expense_claims::{
            ChangeRequest, ClaimAction, ClaimTerms, DraftRequest, ExpenseClaimId, Findings,
            MAX_RECEIPT_BYTES, ReceiptFile, ReceiptIntakeId, SuppliedFindings,
        },
        ids::TransactionId,
    },
    error::CliError,
    mcp::input_values::Text,
    operation::Operation,
    request::CalendarDateArg,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpenseIntakeInput {
    company: Text<CompanySlug>,
    /// Original file name of the receipt, such as receipt-1001.pdf: a leaf name of at most 255
    /// bytes with no path separators. Optional; omit to store the receipt unnamed.
    filename: Option<String>,
    /// Standard Base64 of one PNG, JPEG or PDF receipt, at most 5 MiB after decoding. Uploading
    /// the same bytes again returns the existing receipt intake.
    #[schemars(length(min = 1, max = 6_990_508))]
    content_base64: String,
    /// SHA-256 of the decoded receipt bytes the findings were read from, as 64 lowercase
    /// hexadecimal characters. Optional; when given, intake fails unless it matches the upload.
    #[schemars(with = "Option<Text<Sha256Hex>>")]
    findings_hash: Option<Sha256Hex>,
    /// Unconfirmed OCR suggestions read from the receipt: merchant, date, currency and total.
    /// Optional; omit when nothing was extracted. They never become claim terms on their own.
    findings: Option<Findings>,
}

impl TryFrom<ExpenseIntakeInput> for ExpenseRequest {
    type Error = CliError;
    fn try_from(input: ExpenseIntakeInput) -> Result<Self, Self::Error> {
        let encoded = input.content_base64;
        if encoded.len() > MAX_RECEIPT_BYTES.div_ceil(3) * 4 {
            return Err(CliError::Validation(
                "receipt must fit in 5 MiB after decoding".into(),
            ));
        }
        let content = BASE64_STANDARD
            .decode(encoded)
            .map_err(|error| CliError::Validation(format!("invalid receipt Base64: {error}")))?;
        let file = ReceiptFile::new(
            content,
            input.filename,
            &SuppliedFindings {
                expected_digest: input.findings_hash,
                findings: input.findings.unwrap_or_default(),
            },
        )?;
        Ok(Self {
            company: input.company.into_inner(),
            work: Work::Intake(Box::new(file)),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpenseReceiptInput {
    company: Text<CompanySlug>,
    /// Receipt intake ID (`receiptin_...`) returned by `expense_claim_receipt_intake`. A claim
    /// shows the same ID as `terms.receipt`.
    id: ReceiptIntakeId,
}

impl From<ExpenseReceiptInput> for ExpenseRequest {
    fn from(input: ExpenseReceiptInput) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Receipt(input.id),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpenseShowInput {
    company: Text<CompanySlug>,
    /// Expense claim ID (`claim_...`) returned by `expense_claim_create` and listed by
    /// `expense_claim_list`.
    id: ExpenseClaimId,
}

impl From<ExpenseShowInput> for ExpenseRequest {
    fn from(input: ExpenseShowInput) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Show(input.id),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpenseCreateInput {
    company: Text<CompanySlug>,
    /// Idempotency key you choose for this create request, such as claim-1001; it is not the
    /// claim ID. Repeating it with identical terms returns the existing claim; with different
    /// terms the call fails.
    reference: Text<TransactionReference>,
    /// Confirmed facts of the expense: claimant, receipt, merchant, date, currency, total,
    /// account splits and how it was paid.
    terms: ClaimTerms,
    /// Why another claim for the same receipt is legitimate, in 1 to 512 bytes. Required only
    /// when the receipt is already attached to another claim; otherwise omit.
    duplicate_reason: Option<String>,
}

impl From<ExpenseCreateInput> for ExpenseRequest {
    fn from(input: ExpenseCreateInput) -> Self {
        Self {
            company: input.company.into_inner(),
            work: Work::Create(Box::new(DraftRequest {
                terms: input.terms,
                reference: input.reference.into_inner(),
                duplicate_reason: input.duplicate_reason,
            })),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub(crate) struct ExpenseRevisionInput {
    company: Text<CompanySlug>,
    /// Expense claim ID (`claim_...`) to change, returned by `expense_claim_create` and listed by
    /// `expense_claim_list`. This identifies the claim; `reference` does not.
    id: ExpenseClaimId,
    /// Revision of the claim you last read, checked for optimistic concurrency. Returned by
    /// `expense_claim_show` and by every claim change; starts at 1 and rises by 1 per change.
    /// A stale value fails, names the current revision and changes nothing.
    #[schemars(range(min = 1))]
    revision: u16,
    /// Idempotency key you choose for this one change, such as claim-1001-submit: nonblank and
    /// new for this claim. Repeating the identical call returns the recorded result; reusing it
    /// for a different change fails.
    reference: Text<TransactionReference>,
}

impl ExpenseRevisionInput {
    fn action(self, op: Operation, action: ClaimAction) -> ExpenseRequest {
        ExpenseRequest {
            company: self.company.into_inner(),
            work: Work::Change(
                op,
                ChangeRequest {
                    claim: self.id,
                    reference: self.reference.into_inner(),
                    expected_revision: self.revision,
                    action,
                },
            ),
        }
    }

    pub(crate) fn submit(self) -> ExpenseRequest {
        self.action(Operation::ExpenseSubmit, ClaimAction::Submit)
    }

    pub(crate) fn approve(self) -> ExpenseRequest {
        self.action(Operation::ExpenseApprove, ClaimAction::Approve)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpenseAmendInput {
    #[serde(flatten)]
    change: ExpenseRevisionInput,
    /// Complete replacement terms; fields are replaced, not merged. The receipt and claimant
    /// must match the current claim, as shown by `expense_claim_show`.
    terms: ClaimTerms,
}

impl From<ExpenseAmendInput> for ExpenseRequest {
    fn from(input: ExpenseAmendInput) -> Self {
        input.change.action(
            Operation::ExpenseAmend,
            ClaimAction::Amend(Box::new(input.terms)),
        )
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpenseRejectInput {
    #[serde(flatten)]
    change: ExpenseRevisionInput,
    /// Explanation of the rejection for the claimant, in 1 to 512 bytes. It is stored on the
    /// claim and cleared when the claim is amended.
    reason: String,
}

impl From<ExpenseRejectInput> for ExpenseRequest {
    fn from(input: ExpenseRejectInput) -> Self {
        input
            .change
            .action(Operation::ExpenseReject, ClaimAction::Reject(input.reason))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpensePaymentInput {
    #[serde(flatten)]
    change: ExpenseRevisionInput,
    /// Transaction ID of the posted reimbursement, as returned by `txn_post` and listed by
    /// `txn_list`. It must have exactly two lines: a debit to the claim's payable account, of at
    /// most the unpaid balance, and a credit to an asset account.
    transaction: TransactionId,
}

impl From<ExpensePaymentInput> for ExpenseRequest {
    fn from(input: ExpensePaymentInput) -> Self {
        input.change.action(
            Operation::ExpenseRecordPayment,
            ClaimAction::RecordPayment(input.transaction),
        )
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExpenseVoidInput {
    #[serde(flatten)]
    change: ExpenseRevisionInput,
    /// Posting date of the cancelling journal as YYYY-MM-DD. Required; it cannot be earlier
    /// than the claim's `incurred_on` date.
    date: CalendarDateArg,
    /// Why the approved claim is being cancelled, in 1 to 512 bytes.
    reason: String,
}

impl From<ExpenseVoidInput> for ExpenseRequest {
    fn from(input: ExpenseVoidInput) -> Self {
        input.change.action(
            Operation::ExpenseVoid,
            ClaimAction::Void {
                on: input.date.into(),
                reason: input.reason,
            },
        )
    }
}
