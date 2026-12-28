use schemars::{JsonSchema, Schema, json_schema};
use serde::Deserialize;

use super::{Action, FixedAssetRequest, RegisterArgs};
use crate::{
    commands::reference::TransactionReference,
    db::{
        amounts::PositiveMinorUnits,
        companies::CompanySlug,
        fixed_assets::{Disposal, FixedAssetId},
        ids::TransactionId,
    },
    error::CliError,
    mcp::input_values::{Text, TextValue},
    request::CalendarDateArg,
};
use beankeeper::types::{AccountCode, AccountName, Currency};

impl TextValue for FixedAssetId {
    const NAME: &'static str = "FixedAssetId";
    fn schema() -> Schema {
        json_schema!({"type":"string", "pattern":"^asset_[0-9a-z]{26}$"})
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FixedAssetRegister {
    company: Text<CompanySlug>,
    /// Display name of the asset, such as Delivery van. Nonblank.
    name: Text<AccountName>,
    /// Three-letter ISO 4217 currency code of the asset's cost, such as USD. It must be the
    /// company's functional currency.
    currency: Text<Currency>,
    /// Purchase date as YYYY-MM-DD: the date of the acquisition transaction, existing or newly
    /// posted, unless `opening_date` is given. It cannot be later than `in_service`.
    acquired_on: CalendarDateArg,
    /// Date of the opening journal as YYYY-MM-DD, for an asset acquired before the books start.
    /// Give it with that journal as `acquisition_transaction`, and give the original dates as
    /// `acquired_on` and `in_service`. Omit it for other assets.
    opening_date: Option<CalendarDateArg>,
    /// Date the asset was placed in service, as YYYY-MM-DD. Depreciation is charged at each
    /// month end for every complete calendar month after this date, or after `opening_date` if
    /// that is later.
    in_service: CalendarDateArg,
    /// Acquisition cost as a positive integer in the currency's minor units, such as 2400000
    /// for 24,000.00 USD.
    #[schemars(with = "i64", range(min = 1))]
    cost_minor: PositiveMinorUnits,
    /// Residual value that is never depreciated, as a nonnegative integer in minor units, such
    /// as 200000 for 2,000.00 USD. Defaults to 0. Salvage plus opening depreciation cannot
    /// exceed cost.
    #[serde(default)]
    salvage_minor: i64,
    /// Depreciation already taken before the asset was registered here, as a nonnegative
    /// integer in minor units. Defaults to 0, and must be 0 when `offset_account` is used.
    #[serde(default)]
    opening_depreciation_minor: i64,
    /// Useful life in whole months, from 1 to 1200, such as 60 for five years. Book depreciation
    /// is straight-line over this life. With `opening_date`, give the life left at that date.
    /// Required unless `tax_basis` is true.
    #[schemars(range(min = 1, max = 1200))]
    life_months: Option<u16>,
    /// true keeps the asset on the federal tax basis: the ledger carries tax depreciation posted
    /// with `fixed_asset_tax_post` and there is no book life, so omit `life_months` and
    /// `salvage_minor`. Defaults to false.
    #[serde(default)]
    tax_basis: bool,
    /// Asset account code that carries the asset's cost, as listed by `account_list`. It must be
    /// an active asset account in the functional currency.
    cost_account: Text<AccountCode>,
    /// Accumulated depreciation account code, credited by each charge, as listed by
    /// `account_list`. It must be an active asset-type (contra) account other than
    /// `cost_account`.
    accumulated_account: Text<AccountCode>,
    /// Expense account code debited by each depreciation charge, as listed by `account_list`.
    expense_account: Text<AccountCode>,
    /// Transaction ID of an already posted purchase, as listed by `txn_list`: dated
    /// `acquired_on`, or `opening_date` if given, with one debit of `cost_minor` to
    /// `cost_account`. Supply this alone, or omit it and give `offset_account` with `reference`.
    acquisition_transaction: Option<TransactionId>,
    /// Account code credited when Beankeeper posts the purchase itself, such as the bank or
    /// loan account: an asset, liability or equity account. Give it with `reference`; omit both
    /// when `acquisition_transaction` is supplied.
    offset_account: Option<Text<AccountCode>>,
    /// Unique reference for the purchase transaction Beankeeper posts, such as ASSET-1001. It
    /// makes a retry safe. Required with `offset_account`; omit it with
    /// `acquisition_transaction`.
    reference: Option<Text<TransactionReference>>,
}

impl TryFrom<FixedAssetRegister> for FixedAssetRequest {
    type Error = CliError;
    fn try_from(wire: FixedAssetRegister) -> Result<Self, Self::Error> {
        let args = RegisterArgs {
            name: wire.name.into_inner(),
            currency: wire.currency.into_inner(),
            acquired_on: wire.acquired_on,
            opening_date: wire.opening_date,
            in_service: wire.in_service,
            cost_minor: wire.cost_minor,
            salvage_minor: wire.salvage_minor,
            opening_depreciation_minor: wire.opening_depreciation_minor,
            life_months: wire.life_months.map(TryInto::try_into).transpose()?,
            tax_basis: wire.tax_basis,
            cost_account: wire.cost_account.into_inner(),
            accumulated_account: wire.accumulated_account.into_inner(),
            expense_account: wire.expense_account.into_inner(),
            acquisition_transaction: wire.acquisition_transaction,
            offset_account: wire.offset_account.map(Text::into_inner),
            reference: wire.reference.map(Text::into_inner),
        };
        Ok(Self {
            company: wire.company.into_inner(),
            action: Action::Register(Box::new(args.into_input()?)),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FixedAssetAt {
    company: Text<CompanySlug>,
    /// Fixed asset ID (`asset_...`) returned by `fixed_asset_register` and listed by
    /// `fixed_asset_list`.
    id: Text<FixedAssetId>,
    /// Cutoff date as YYYY-MM-DD. `fixed_asset_show` values the asset as of this date;
    /// `fixed_asset_preview` and `fixed_asset_depreciate` cover every month-end charge dated on
    /// or before it. Required.
    date: CalendarDateArg,
}

impl FixedAssetAt {
    pub(crate) fn show(self) -> FixedAssetRequest {
        FixedAssetRequest {
            company: self.company.into_inner(),
            action: Action::Show(self.id.into_inner(), self.date.into()),
        }
    }

    pub(crate) fn preview(self) -> FixedAssetRequest {
        FixedAssetRequest {
            company: self.company.into_inner(),
            action: Action::Preview(self.id.into_inner(), self.date.into()),
        }
    }

    pub(crate) fn depreciate(self) -> FixedAssetRequest {
        FixedAssetRequest {
            company: self.company.into_inner(),
            action: Action::Depreciate(self.id.into_inner(), self.date.into()),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FixedAssetList {
    company: Text<CompanySlug>,
    /// Valuation date as YYYY-MM-DD. Each asset's accumulated depreciation and book value are
    /// reported as of this date. Required.
    as_of: CalendarDateArg,
}

impl From<FixedAssetList> for FixedAssetRequest {
    fn from(wire: FixedAssetList) -> Self {
        Self {
            company: wire.company.into_inner(),
            action: Action::List(wire.as_of.into()),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FixedAssetDispose {
    company: Text<CompanySlug>,
    /// Fixed asset ID (`asset_...`) to dispose of, returned by `fixed_asset_register` and listed
    /// by `fixed_asset_list`.
    id: Text<FixedAssetId>,
    /// Disposal date as YYYY-MM-DD, on or after the in-service date and any opening date. For
    /// an asset with a book life, depreciation through the preceding month end must already be
    /// posted with `fixed_asset_depreciate`. For an asset on the tax basis, earlier tax years
    /// must be posted with `fixed_asset_tax_post`.
    date: CalendarDateArg,
    /// Sale proceeds as a nonnegative integer in the asset currency's minor units, such as
    /// 500000 for 5,000.00 USD. Defaults to 0, meaning the asset was scrapped for nothing.
    #[serde(default)]
    proceeds_minor: i64,
    /// Asset account code debited with the proceeds, such as the bank or a receivable account.
    /// Required when `proceeds_minor` is above 0; omit it when there are no proceeds.
    proceeds_account: Option<Text<AccountCode>>,
    /// Revenue account code credited when proceeds exceed book value (cost less accumulated
    /// depreciation). Always required, because the gain or loss is computed by the tool.
    gain_account: Text<AccountCode>,
    /// Expense account code debited when proceeds fall short of book value. Always required;
    /// only the gain or the loss account that applies is posted.
    loss_account: Text<AccountCode>,
}

impl From<FixedAssetDispose> for FixedAssetRequest {
    fn from(wire: FixedAssetDispose) -> Self {
        Self {
            company: wire.company.into_inner(),
            action: Action::Dispose(Disposal {
                asset: wire.id.into_inner(),
                date: wire.date.into(),
                proceeds_minor: wire.proceeds_minor,
                proceeds_account: wire.proceeds_account.map(Text::into_inner),
                gain_account: wire.gain_account.into_inner(),
                loss_account: wire.loss_account.into_inner(),
            }),
        }
    }
}
