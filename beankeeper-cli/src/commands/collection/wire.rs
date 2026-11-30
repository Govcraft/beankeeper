//! MCP inputs for collection commands.

use schemars::JsonSchema;
use serde::Deserialize;

use crate::{db::companies::CompanySlug, mcp::input_values::Text, payments::stripe::CollectionId};

use crate::request::CalendarDateArg;

use super::{CheckoutArgs, CollectionCommand, DeliveryName, PaymentCollectionRequest};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CollectionCheckout {
    company: Text<CompanySlug>,
    /// Terms of the hosted checkout: invoice, amount, request key, clearing account and balance
    /// date. They are fixed once the link exists.
    terms: CheckoutArgs,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CollectionDelivery {
    company: Text<CompanySlug>,
    /// Name of a signed Stripe webhook delivery in the host's private spool, stored there as
    /// `name.json` and `name.sig`: 1 to 80 letters, digits, hyphens or underscores. No tool lists
    /// these names; the host operator supplies it.
    delivery: DeliveryName,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CollectionShow {
    company: Text<CompanySlug>,
    /// Collection ID (`collect_...`) returned by `collection_create_link` and shown on entries
    /// from `collection_exceptions`.
    collection: CollectionId,
}

impl From<CollectionCheckout> for PaymentCollectionRequest {
    fn from(input: CollectionCheckout) -> Self {
        Self {
            company: input.company.into_inner(),
            command: CollectionCommand::CreateLink(input.terms),
        }
    }
}

impl From<CollectionDelivery> for PaymentCollectionRequest {
    fn from(input: CollectionDelivery) -> Self {
        Self {
            company: input.company.into_inner(),
            command: CollectionCommand::Apply {
                delivery: input.delivery,
            },
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CollectionReceiptResolution {
    company: Text<CompanySlug>,
    /// Name of the freshly re-signed paid Checkout delivery in the host's private spool,
    /// stored there as `name.json` and `name.sig`: 1 to 80 letters, digits, hyphens or
    /// underscores. The host operator supplies it.
    delivery: DeliveryName,
    /// Accounting date as YYYY-MM-DD to post the receipt on. It must be in an open period and
    /// on or after the Stripe event date; repeating the call with the same date is safe.
    booked_on: CalendarDateArg,
}

impl From<CollectionReceiptResolution> for PaymentCollectionRequest {
    fn from(input: CollectionReceiptResolution) -> Self {
        Self {
            company: input.company.into_inner(),
            command: CollectionCommand::ResolveReceipt {
                delivery: input.delivery,
                booked_on: input.booked_on,
            },
        }
    }
}

impl From<CollectionShow> for PaymentCollectionRequest {
    fn from(input: CollectionShow) -> Self {
        Self {
            company: input.company.into_inner(),
            command: CollectionCommand::Show {
                collection: input.collection,
            },
        }
    }
}

impl PaymentCollectionRequest {
    pub(crate) const fn exceptions(company: CompanySlug) -> Self {
        Self {
            company,
            command: CollectionCommand::Exceptions,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CollectionPayout {
    company: Text<CompanySlug>,
    /// What one Stripe payout is made of: its payments, refunds, fees and posting accounts.
    /// Payments less refunds and fees must equal the recorded payout amount.
    manifest: super::store::payout::PayoutManifest,
}

impl From<CollectionPayout> for PaymentCollectionRequest {
    fn from(input: CollectionPayout) -> Self {
        Self {
            company: input.company.into_inner(),
            command: CollectionCommand::ReconcilePayout {
                manifest: input.manifest,
            },
        }
    }
}

impl PaymentCollectionRequest {
    pub(crate) const fn payouts(company: CompanySlug) -> Self {
        Self {
            company,
            command: CollectionCommand::Payouts,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CollectionRefund {
    company: Text<CompanySlug>,
    /// The recorded Stripe refund to post and the accounting date to post it on.
    terms: super::store::refund::RefundSettlement,
}

impl From<CollectionRefund> for PaymentCollectionRequest {
    fn from(input: CollectionRefund) -> Self {
        Self {
            company: input.company.into_inner(),
            command: CollectionCommand::ReconcileRefund { terms: input.terms },
        }
    }
}

impl PaymentCollectionRequest {
    pub(crate) const fn refunds(company: CompanySlug) -> Self {
        Self {
            company,
            command: CollectionCommand::Refunds,
        }
    }
}

impl PaymentCollectionRequest {
    pub(crate) const fn disputes(company: CompanySlug) -> Self {
        Self {
            company,
            command: CollectionCommand::Disputes,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CollectionEvidence {
    company: Text<CompanySlug>,
    /// One object you read from Stripe. Set `kind` to `payment`, `payout`, `refund` or
    /// `dispute` and supply that kind's fields.
    evidence: super::store::reported::ReportedEvidence,
}

impl From<CollectionEvidence> for PaymentCollectionRequest {
    fn from(input: CollectionEvidence) -> Self {
        Self {
            company: input.company.into_inner(),
            command: CollectionCommand::ReportEvidence {
                evidence: input.evidence,
            },
        }
    }
}
