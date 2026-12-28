//! MCP schemas and conversions for aggregate payroll operations.

use beankeeper::types::Sha256Hex;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::{
    db::{
        amounts::PositiveMinorUnits,
        audit::payroll::{PayrollRunId, funding::FundingRequest},
        companies::CompanySlug,
        ids::{EntryId, TransactionId},
    },
    error::CliError,
    mcp::input_values::Text,
};

use super::{Export, PayrollAction, PayrollRequest};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PayrollPreview {
    company: Text<CompanySlug>,
    /// One or more aggregate payroll runs as a JSON string of at most 64 KiB, with no employee-level data.
    /// Shape: `{"run": {"key": {"provider", "organization", "run"}, "revision": 1, "kind":
    /// "regular" | "off_cycle" | "reversal", "period": {"start", "end"}, "pay_date",
    /// "currency", "total_minor", "components": [{"component", "amount_minor"}], "reverses":
    /// null}, "accounts": [{"component", "code"}]}`. Dates are YYYY-MM-DD and amounts are
    /// integer minor units. Components are `gross_wages`, `reimbursements`, `employer_taxes`,
    /// `employer_benefits` and `provider_fees` (debits, mapped to expense accounts) and
    /// `net_pay`, `tax_withholdings`, `benefit_withholdings` and `funding_clearing` (credits,
    /// mapped to liability accounts); each side must total `total_minor`. Instead of `run`, a
    /// processed regular or off-cycle Gusto run may be sent as `gusto`: `processed`, `organization`,
    /// `run_id`, `revision`, `period`, `check_date`, `kind` and `totals` with decimal USD strings,
    /// where every total except gross pay, net pay and employee and employer taxes must be zero.
    /// For several runs under one digest, send `runs` instead: an array of `{"run": ...}` or
    /// `{"gusto": ...}` items with distinct keys and one currency. For a Gusto annual summary, send
    /// `gusto_summary`: `{"organization", "year", "revision", "totals", "split"}`, where `totals`
    /// holds decimal USD strings `gross_pay`, `net_pay`, `employee_taxes`, `employer_taxes` and
    /// `employee_benefits_deductions`. `split` is `{"equal": [{"run_id", "period", "check_date"}]}`,
    /// which is refused unless every total divides exactly, or `{"listed": [...]}` with the same
    /// fields plus each run's own `totals`, which must add up to the annual ones. Ask the user
    /// which split is true; the summary itself does not say.
    #[schemars(length(max = 65536))]
    export_json: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PayrollImport {
    company: Text<CompanySlug>,
    /// The same aggregate JSON export string that was passed to `payroll_preview`, unchanged.
    /// See that tool's `export_json` for the shape.
    #[schemars(length(max = 65536))]
    export_json: String,
    /// Review digest returned by `payroll_preview` for this exact export and company, as 64
    /// lowercase hexadecimal characters. The import fails if the export no longer matches it.
    digest: Text<Sha256Hex>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PayrollFund {
    company: Text<CompanySlug>,
    /// Payroll run ID (`payroll_...`) returned by `payroll_import`. The run's journal must be
    /// posted, not a pending proposal.
    payroll: Text<PayrollRunId>,
    /// Entry ID of the liability credit in the payroll journal that this payment settles, as
    /// listed under liabilities by `payroll_show`.
    liability_entry: EntryId,
    /// Transaction ID of the posted withdrawal or remittance that paid the liability, as
    /// listed by `txn_list`. It cannot be the payroll journal itself.
    payment_transaction: TransactionId,
    /// Entry ID of the debit line in `payment_transaction` on the same liability account, as
    /// shown by `txn_show`.
    payment_entry: EntryId,
    /// Amount to apply, as a positive integer in the payroll currency's minor units, such as
    /// 12550 for 125.50 USD. It cannot exceed the unpaid liability or the unapplied part of
    /// the payment entry.
    #[schemars(with = "i64", range(min = 1))]
    amount_minor: PositiveMinorUnits,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PayrollShow {
    company: Text<CompanySlug>,
    /// Payroll run ID (`payroll_...`) returned by `payroll_import`.
    payroll: Text<PayrollRunId>,
}

impl TryFrom<PayrollPreview> for PayrollRequest {
    type Error = CliError;

    fn try_from(value: PayrollPreview) -> Result<Self, Self::Error> {
        Ok(Self {
            company: value.company.into_inner(),
            action: PayrollAction::Preview(Export::parse(value.export_json.as_bytes())?),
        })
    }
}

impl TryFrom<PayrollImport> for PayrollRequest {
    type Error = CliError;

    fn try_from(value: PayrollImport) -> Result<Self, Self::Error> {
        Ok(Self {
            company: value.company.into_inner(),
            action: PayrollAction::Import(
                Export::parse(value.export_json.as_bytes())?,
                value.digest.into_inner(),
            ),
        })
    }
}

impl PayrollFund {
    pub(super) fn request(&self) -> FundingRequest<'_> {
        FundingRequest {
            payroll_id: self.payroll.as_ref(),
            liability: self.liability_entry,
            payment_txn: self.payment_transaction,
            payment: self.payment_entry,
            amount: self.amount_minor,
        }
    }
}

impl From<PayrollFund> for PayrollRequest {
    fn from(value: PayrollFund) -> Self {
        Self {
            company: value.company.as_ref().clone(),
            action: PayrollAction::Fund(value),
        }
    }
}

impl From<PayrollShow> for PayrollRequest {
    fn from(value: PayrollShow) -> Self {
        Self {
            company: value.company.into_inner(),
            action: PayrollAction::Show(value.payroll.into_inner()),
        }
    }
}
