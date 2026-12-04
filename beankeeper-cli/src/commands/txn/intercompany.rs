//! CLI and MCP inputs for a paired intercompany journal.

use beankeeper::types::{AccountCode, Currency};
use clap::Args;

use super::super::reference::TransactionReference;
use super::{MajorAmount, TxnRequest, response::TxnData};
use crate::cli::CalendarDateArg;
use crate::db::{
    Actor, Db,
    audit::grant::PostingGrant,
    companies::CompanySlug,
    transactions::intercompany::{BookSide, IntercompanyPosting},
};
use crate::error::CliError;
use crate::mcp::inputs::TxnIntercompany;

/// Arguments for posting a debit and credit in each of two books.
#[derive(Debug, Clone, Args)]
pub struct IntercompanyArgs {
    /// Slug of the second book, different from --company.
    #[arg(long)]
    other_company: CompanySlug,
    /// Debit account in the first book.
    #[arg(long)]
    debit: AccountCode,
    /// Credit account in the first book.
    #[arg(long)]
    credit: AccountCode,
    /// Debit account in the second book.
    #[arg(long)]
    other_debit: AccountCode,
    /// Credit account in the second book.
    #[arg(long)]
    other_credit: AccountCode,
    /// Positive decimal amount for both journals, in major units.
    #[arg(long)]
    amount: MajorAmount,
    /// ISO 4217 currency of both journals.
    #[arg(long)]
    currency: Currency,
    /// Date of both journals, as YYYY-MM-DD.
    #[arg(long)]
    date: CalendarDateArg,
    /// Description recorded in both books.
    #[arg(short, long)]
    description: String,
    /// Stable reference for both journals. An identical retry returns the existing IDs.
    #[arg(short, long)]
    reference: TransactionReference,
}

impl TryFrom<(CompanySlug, &IntercompanyArgs)> for IntercompanyPosting {
    type Error = CliError;

    fn try_from((company, args): (CompanySlug, &IntercompanyArgs)) -> Result<Self, CliError> {
        Self::new(
            [
                BookSide::new(company, args.debit.clone(), args.credit.clone())?,
                BookSide::new(
                    args.other_company.clone(),
                    args.other_debit.clone(),
                    args.other_credit.clone(),
                )?,
            ],
            args.amount.minor_units(args.currency)?.try_into()?,
            args.currency,
            args.date.into(),
            args.description.clone(),
            args.reference.clone(),
        )
    }
}

impl TryFrom<TxnIntercompany> for TxnRequest {
    type Error = CliError;

    fn try_from(input: TxnIntercompany) -> Result<Self, CliError> {
        let currency = input.currency.into_inner();
        Ok(Self::Intercompany(IntercompanyPosting::new(
            [
                BookSide::new(
                    input.company.into_inner(),
                    input.debit.into_inner(),
                    input.credit.into_inner(),
                )?,
                BookSide::new(
                    input.other_company.into_inner(),
                    input.other_debit.into_inner(),
                    input.other_credit.into_inner(),
                )?,
            ],
            input
                .amount
                .into_inner()
                .minor_units(currency)?
                .try_into()?,
            currency,
            input.date.into_inner().date(),
            input.description,
            input.reference.into_inner(),
        )?))
    }
}

pub(super) fn post(
    db: &Db,
    actor: &Actor,
    request: &IntercompanyPosting,
) -> Result<TxnData, CliError> {
    let pair = PostingGrant::with_db(db, actor, |grant| match grant {
        PostingGrant::Direct(grant) => request.post(grant),
        PostingGrant::Proposal(_) => Err(CliError::Forbidden(
            "intercompany posting requires direct ledger/post access".into(),
        )),
    })?;
    Ok(TxnData::Intercompany(pair))
}
