//! Transport decoding for bulk corrections selected with the `txn list` filters.

use beankeeper::types::{AccountCode, Currency, DebitOrCredit};
use chrono::NaiveDate;

use super::super::reference::TransactionReference;
use super::TxnRequest;
use super::request::AmountBounds;
use super::response::TxnData;
use crate::cli::{
    TxnBulkAssociateArgs, TxnBulkAttributeArgs, TxnBulkCommand, TxnBulkFilterArgs,
    TxnBulkRecategorizeArgs,
};
use crate::db::{
    Actor, Db,
    audit::{
        bulk::{BulkChange, BulkRequest, LineSelector, SelectionToken},
        corrections::{self, BulkSubmission},
    },
    companies::CompanySlug,
    metadata_filter::{self, MetadataFilter},
    transactions::ConflictStrategy,
};
use crate::error::CliError;
use crate::mcp::{input_values::Text, inputs};
use crate::operation::Operation;

/// Selector filters before amount bounds are resolved to the book's currency.
pub(super) struct SelectorArgs {
    account: Option<AccountCode>,
    from: Option<NaiveDate>,
    to: Option<NaiveDate>,
    description: Option<String>,
    currency: Option<Currency>,
    amounts: AmountBounds,
    reference: Option<TransactionReference>,
    metadata: Option<String>,
    meta: Vec<MetadataFilter>,
    tax_category: Option<String>,
    direction: Option<DebitOrCredit>,
}

impl SelectorArgs {
    fn resolve(self, db: &Db, company: &CompanySlug) -> Result<LineSelector, CliError> {
        let value =
            db.read_snapshot(|reader| self.amounts.filter(reader, company, self.currency))?;
        Ok(LineSelector {
            account: self.account,
            from: self.from,
            to: self.to,
            description: self.description,
            value,
            reference: self.reference,
            metadata: self.metadata,
            meta: self.meta,
            tax_category: self.tax_category,
            direction: self.direction,
        })
    }
}

/// A bulk correction after transport decoding.
pub struct BulkTxnRequest {
    selector: SelectorArgs,
    change: BulkChange,
    reference: Option<TransactionReference>,
    conflict: Option<ConflictStrategy>,
    dry_run: bool,
    selection_token: Option<SelectionToken>,
}

impl BulkTxnRequest {
    pub(super) const fn operation(&self) -> Operation {
        match self.change {
            BulkChange::Recategorize { .. } => Operation::TxnBulkRecategorize,
            BulkChange::Associate { .. } => Operation::TxnBulkAssociate,
            BulkChange::Attribute { .. } => Operation::TxnBulkAttribute,
            BulkChange::ApplyRules { .. } => Operation::RuleApply,
        }
    }

    pub(super) fn execute(
        self,
        db: &Db,
        actor: &Actor,
        company: &CompanySlug,
    ) -> Result<TxnData, CliError> {
        let selector = self.selector.resolve(db, company)?;
        let request = BulkRequest::new(selector, self.change, self.reference, self.conflict)?
            .expect_selection(self.selection_token);
        Ok(
            match corrections::bulk(db, actor, company, &request, self.dry_run)? {
                BulkSubmission::Applied(outcome) => TxnData::Bulk(outcome),
                BulkSubmission::Proposed(proposal) => TxnData::CorrectionProposed(proposal),
            },
        )
    }
}

fn cli_selector(
    account: Option<AccountCode>,
    filter: &TxnBulkFilterArgs,
) -> Result<SelectorArgs, CliError> {
    Ok(SelectorArgs {
        account,
        from: filter.from,
        to: filter.to,
        description: filter.description.clone(),
        currency: filter.currency,
        amounts: [
            filter.amount_gt.as_deref().map(str::parse).transpose()?,
            filter.amount_lt.as_deref().map(str::parse).transpose()?,
            filter.amount_eq.as_deref().map(str::parse).transpose()?,
        ]
        .into(),
        reference: filter.reference.as_deref().map(str::parse).transpose()?,
        metadata: filter.metadata.clone(),
        meta: metadata_filter::parse_filters(&filter.meta)?,
        tax_category: filter.tax_category.clone(),
        direction: filter.direction,
    })
}

impl TryFrom<&TxnBulkCommand> for BulkTxnRequest {
    type Error = CliError;

    fn try_from(command: &TxnBulkCommand) -> Result<Self, Self::Error> {
        match command {
            TxnBulkCommand::Recategorize(args) => args.try_into(),
            TxnBulkCommand::Associate(args) => args.try_into(),
            TxnBulkCommand::Attribute(args) => args.try_into(),
        }
    }
}

impl TryFrom<&TxnBulkRecategorizeArgs> for BulkTxnRequest {
    type Error = CliError;

    fn try_from(args: &TxnBulkRecategorizeArgs) -> Result<Self, Self::Error> {
        Ok(Self {
            selector: cli_selector(Some(args.account.clone()), &args.filter)?,
            change: BulkChange::Recategorize {
                to_account: args.to_account.clone(),
                date: args.date.map(Into::into),
                tax_category: args.to_tax_category.clone(),
                description: args.posting_description.clone(),
            },
            reference: args.posting_reference.clone(),
            conflict: args.on_conflict.map(Into::into),
            dry_run: args.filter.dry_run,
            selection_token: args.filter.selection_token,
        })
    }
}

impl TryFrom<&TxnBulkAssociateArgs> for BulkTxnRequest {
    type Error = CliError;

    fn try_from(args: &TxnBulkAssociateArgs) -> Result<Self, Self::Error> {
        Ok(Self {
            selector: cli_selector(args.account.clone(), &args.filter)?,
            change: BulkChange::Associate {
                counterparty: args.counterparty.clone(),
                replace_existing: args.replace_existing,
            },
            reference: None,
            conflict: None,
            dry_run: args.filter.dry_run,
            selection_token: args.filter.selection_token,
        })
    }
}

impl TryFrom<&TxnBulkAttributeArgs> for BulkTxnRequest {
    type Error = CliError;

    fn try_from(args: &TxnBulkAttributeArgs) -> Result<Self, Self::Error> {
        Ok(Self {
            selector: cli_selector(Some(args.account.clone()), &args.filter)?,
            change: BulkChange::Attribute {
                project: args.project.clone(),
                date: args.date.map(Into::into),
                billable: args.billable,
                replace_existing: args.replace_existing,
            },
            reference: None,
            conflict: None,
            dry_run: args.filter.dry_run,
            selection_token: args.filter.selection_token,
        })
    }
}

/// Generate the MCP selector conversion for one bulk input type.
macro_rules! mcp_selector {
    ($input:expr, $account:expr) => {
        SelectorArgs {
            account: $account,
            from: $input.from.map(|date| date.into_inner().date()),
            to: $input.to.map(|date| date.into_inner().date()),
            description: $input.description,
            currency: $input.currency,
            amounts: [$input.amount_gt, $input.amount_lt, $input.amount_eq]
                .map(|amount| amount.map(Text::into_inner))
                .into(),
            reference: $input.reference.map(Text::into_inner),
            metadata: $input.metadata,
            meta: metadata_filter::parse_filters(&$input.meta)?,
            tax_category: $input.tax_category,
            direction: $input.direction,
        }
    };
}

impl TryFrom<inputs::TxnBulkRecategorize> for TxnRequest {
    type Error = CliError;

    fn try_from(input: inputs::TxnBulkRecategorize) -> Result<Self, Self::Error> {
        let company = input.company.into_inner();
        let request = BulkTxnRequest {
            change: BulkChange::Recategorize {
                to_account: input.to_account.into_inner(),
                date: input.date.map(|date| date.into_inner().date()),
                tax_category: input.to_tax_category,
                description: input.posting_description,
            },
            reference: input.posting_reference.map(Text::into_inner),
            conflict: input.on_conflict.map(Into::into),
            dry_run: input.dry_run,
            selection_token: input.selection_token.map(Text::into_inner),
            selector: mcp_selector!(input, Some(input.account.into_inner())),
        };
        Ok(Self::Bulk(company, request))
    }
}

impl TryFrom<inputs::TxnBulkAssociate> for TxnRequest {
    type Error = CliError;

    fn try_from(input: inputs::TxnBulkAssociate) -> Result<Self, Self::Error> {
        let company = input.company.into_inner();
        let request = BulkTxnRequest {
            change: BulkChange::Associate {
                counterparty: input.counterparty,
                replace_existing: input.replace_existing,
            },
            reference: None,
            conflict: None,
            dry_run: input.dry_run,
            selection_token: input.selection_token.map(Text::into_inner),
            selector: mcp_selector!(input, input.account.map(Text::into_inner)),
        };
        Ok(Self::Bulk(company, request))
    }
}

impl TryFrom<inputs::TxnBulkAttribute> for TxnRequest {
    type Error = CliError;

    fn try_from(input: inputs::TxnBulkAttribute) -> Result<Self, Self::Error> {
        let company = input.company.into_inner();
        let request = BulkTxnRequest {
            change: BulkChange::Attribute {
                project: input.project,
                date: input.date.map(|date| date.into_inner().date()),
                billable: input.billable,
                replace_existing: input.replace_existing,
            },
            reference: None,
            conflict: None,
            dry_run: input.dry_run,
            selection_token: input.selection_token.map(Text::into_inner),
            selector: mcp_selector!(input, Some(input.account.into_inner())),
        };
        Ok(Self::Bulk(company, request))
    }
}
