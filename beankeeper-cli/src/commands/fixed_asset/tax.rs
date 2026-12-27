//! Tax depreciation commands for registered assets, shared by CLI and MCP.

use std::collections::BTreeMap;

use beankeeper::types::AccountCode;
use clap::Args;
use schemars::{JsonSchema, Schema, json_schema};
use serde::Deserialize;

use super::{Action, FixedAssetRequest};
use crate::{
    db::{
        Actor, Db,
        amounts::PositiveMinorUnits,
        companies::{Company, CompanySlug},
        fixed_assets::{
            FixedAssetId,
            tax::{
                self, BusinessUse, DepreciationYear, FiledConvention, PriorDepreciation,
                Section179Income, SpecialAllowance, TaxClass, TaxInput, UsePercent, Vehicle,
                YearUse,
            },
        },
    },
    error::CliError,
    mcp::input_values::{Text, TextValue},
    operation::Operation,
    request::CalendarDateArg,
};

#[derive(Debug, Clone, Args)]
pub struct TaxSetArgs {
    id: FixedAssetId,
    /// MACRS property class.
    #[arg(long)]
    class: TaxClass,
    /// Elect straight line over the class's recovery period.
    #[arg(long)]
    straight_line: bool,
    /// Tax acquisition date, or an earlier written binding contract date.
    /// Defaults to the registered acquisition date.
    #[arg(long)]
    acquired_on: Option<CalendarDateArg>,
    /// Placed-in-service date for tax. Defaults to the registered date.
    #[arg(long)]
    placed_in_service: Option<CalendarDateArg>,
    /// Depreciable basis without land. Defaults to the registered cost.
    #[arg(long)]
    basis_minor: Option<PositiveMinorUnits>,
    /// Business or rental use as a percentage, such as 62.5, or as rented days
    /// over days used, such as 120/134.
    #[arg(long, default_value_t)]
    business_use_percent: UsePercent,
    /// Business use that differs in one tax year, such as 2026=60 or
    /// 2026=120/134. Repeatable.
    #[arg(long, value_name = "YEAR=PERCENT")]
    business_use_year: Vec<YearUse>,
    /// Section 179 deduction elected in the placed-in-service year.
    #[arg(long, default_value_t)]
    section_179_minor: i64,
    /// Special depreciation allowance ("bonus"). Required except for real property.
    #[arg(long)]
    special_allowance: Option<SpecialAllowance>,
    /// Vehicle type with its own deduction limits.
    #[arg(long)]
    vehicle: Option<Vehicle>,
    /// Last tax year already filed for this asset outside Beankeeper.
    #[arg(long, requires = "prior_depreciation_minor")]
    prior_through_year: Option<u16>,
    /// Tax depreciation claimed through that year, including section 179 and
    /// any special allowance.
    #[arg(long, requires = "prior_through_year")]
    prior_depreciation_minor: Option<i64>,
    /// Convention on the filed return. Omit it for real property.
    #[arg(long, requires = "prior_through_year")]
    prior_convention: Option<FiledConvention>,
}

#[derive(Debug, Clone, Args)]
pub struct TaxWorksheetArgs {
    /// Calendar tax year, 2025 or 2026.
    #[arg(long)]
    year: DepreciationYear,
    /// Taxable business income before section 179. Without it no income limit
    /// is applied.
    #[arg(long)]
    business_income_minor: Option<i64>,
    /// Section 179 deduction carried over from the previous year.
    #[arg(long, default_value_t)]
    section_179_carryover_minor: i64,
}

#[derive(Debug, Clone, Args)]
pub struct TaxPostArgs {
    /// Calendar tax year, 2025 or 2026.
    #[arg(long)]
    year: DepreciationYear,
    /// Expense account for section 179. Defaults to each asset's expense account.
    #[arg(long)]
    section_179_account: Option<AccountCode>,
}

/// One tax depreciation request.
pub(crate) enum TaxAction {
    Set(FixedAssetId, Box<TaxInput>),
    Show(FixedAssetId),
    Worksheet(DepreciationYear, Section179Income),
    Post(DepreciationYear, Option<AccountCode>),
}

fn business_use(
    percent: UsePercent,
    years: impl IntoIterator<Item = YearUse>,
) -> Result<BusinessUse, CliError> {
    let mut by_year = BTreeMap::new();
    for item in years {
        if by_year.insert(item.year, item.percent).is_some() {
            return Err(CliError::Validation(format!(
                "business use for {} is given twice",
                item.year
            )));
        }
    }
    Ok(BusinessUse { percent, by_year })
}

fn prior(
    through_year: Option<u16>,
    depreciation_minor: Option<i64>,
    convention: Option<FiledConvention>,
) -> Result<Option<PriorDepreciation>, CliError> {
    match (through_year, depreciation_minor, convention) {
        (Some(through_year), Some(depreciation_minor), convention) => Ok(Some(PriorDepreciation {
            through_year,
            depreciation_minor,
            convention,
        })),
        (None, None, None) => Ok(None),
        _ => Err(CliError::Validation(
            "prior depreciation needs both its last filed year and its amount".into(),
        )),
    }
}

impl TryFrom<&TaxSetArgs> for TaxAction {
    type Error = CliError;

    fn try_from(args: &TaxSetArgs) -> Result<Self, Self::Error> {
        Ok(Self::Set(
            args.id.clone(),
            Box::new(TaxInput {
                class: args.class,
                straight_line: args.straight_line,
                acquired_on: args.acquired_on.map(Into::into),
                placed_in_service: args.placed_in_service.map(Into::into),
                basis: args.basis_minor,
                business_use: business_use(
                    args.business_use_percent,
                    args.business_use_year.iter().copied(),
                )?,
                section_179_minor: args.section_179_minor,
                special_allowance: args.special_allowance,
                vehicle: args.vehicle,
                prior: prior(
                    args.prior_through_year,
                    args.prior_depreciation_minor,
                    args.prior_convention,
                )?,
            }),
        ))
    }
}

impl From<&TaxWorksheetArgs> for TaxAction {
    fn from(args: &TaxWorksheetArgs) -> Self {
        Self::Worksheet(
            args.year,
            Section179Income {
                business_income_minor: args.business_income_minor,
                carryover_minor: args.section_179_carryover_minor,
            },
        )
    }
}

impl From<&TaxPostArgs> for TaxAction {
    fn from(args: &TaxPostArgs) -> Self {
        Self::Post(args.year, args.section_179_account.clone())
    }
}

impl TaxAction {
    pub(super) const fn operation(&self) -> Operation {
        match self {
            Self::Set(_, _) => Operation::FixedAssetTaxSet,
            Self::Show(_) => Operation::FixedAssetTaxShow,
            Self::Worksheet(_, _) => Operation::FixedAssetTaxWorksheet,
            Self::Post(_, _) => Operation::FixedAssetTaxPost,
        }
    }

    pub(super) fn execute(
        self,
        db: &Db,
        actor: &Actor,
        company: &CompanySlug,
    ) -> Result<TaxData, CliError> {
        let book = || company.clone();
        match self {
            Self::Set(id, input) => {
                super::direct(db, actor, |grant| tax::set(grant, book(), &id, *input))
                    .map(|view| TaxData::Asset(Box::new(view)))
            }
            Self::Show(id) => db
                .read_snapshot(|reader| tax::show(&Company::bind(reader, book())?, &id))
                .map(|view| TaxData::Asset(Box::new(view))),
            Self::Worksheet(year, income) => db
                .read_snapshot(|reader| {
                    tax::worksheet(&Company::bind(reader, book())?, year, income)
                })
                .map(|sheet| TaxData::Worksheet(Box::new(sheet))),
            Self::Post(year, account) => super::direct(db, actor, |grant| {
                tax::post(grant, book(), year, account.as_ref())
            })
            .map(TaxData::Charges),
        }
    }
}

#[derive(serde::Serialize)]
#[serde(untagged)]
pub(crate) enum TaxData {
    Asset(Box<tax::TaxView>),
    Worksheet(Box<tax::Worksheet>),
    Charges(Vec<tax::PostedCharge>),
}

impl TaxData {
    pub(super) fn print(&self) {
        match self {
            Self::Asset(view) => print!("{view}"),
            Self::Worksheet(sheet) => print!("{sheet}"),
            Self::Charges(charges) if charges.is_empty() => {
                println!("Tax depreciation is already posted.");
            }
            Self::Charges(charges) => {
                for charge in charges {
                    println!("{charge}");
                }
            }
        }
    }

    pub(super) fn write_csv(
        &self,
        writer: &mut csv::Writer<impl std::io::Write>,
    ) -> Result<(), csv::Error> {
        match self {
            Self::Asset(view) => view.csv_rows().try_for_each(|row| writer.serialize(row)),
            Self::Worksheet(sheet) => sheet.csv_rows().try_for_each(|row| writer.serialize(row)),
            Self::Charges(charges) => charges
                .iter()
                .try_for_each(|charge| writer.serialize(charge.csv_row())),
        }
    }
}

impl TextValue for UsePercent {
    const NAME: &'static str = "UsePercent";
    fn schema() -> Schema {
        json_schema!({"type":"string", "pattern":"^(100(\\.0{1,2})?|[0-9]{1,2}(\\.[0-9]{1,2})?|[0-9]{1,3}/[0-9]{1,3})$"})
    }
}

/// Business use in one tax year.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct YearUseInput {
    /// Calendar tax year, such as 2026.
    #[schemars(range(min = 1987, max = 2100))]
    year: u16,
    /// Business or rental use in that year: a percentage string from 0 to 100 with up to two
    /// decimals, such as "62.5", or rented days over days used, such as "120/134".
    percent: Text<UsePercent>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FixedAssetTaxSet {
    company: Text<CompanySlug>,
    /// Fixed asset ID (`asset_...`) returned by `fixed_asset_register` and listed by
    /// `fixed_asset_list`.
    id: Text<FixedAssetId>,
    /// MACRS property class: 3-year, 5-year (computers, cars, rental appliances and carpets),
    /// 7-year (office furniture, most equipment), 10-year, 15-year (land improvements), 20-year,
    /// qualified-improvement, residential-rental (27.5 years), nonresidential-real (39 years), or
    /// the alternative system for buildings: residential-rental-ads (30 years) and
    /// nonresidential-real-ads (40 years).
    class: TaxClass,
    /// true elects straight line over the class's recovery period. Defaults to false. Omit it for
    /// real property and qualified improvements, which are always straight line.
    #[serde(default)]
    straight_line: bool,
    /// Tax acquisition date as YYYY-MM-DD, or the earlier written binding contract date. It sets
    /// the special allowance percentage. Defaults to the asset's registered acquisition date.
    acquired_on: Option<CalendarDateArg>,
    /// Date placed in service for tax, as YYYY-MM-DD. Defaults to the registered in-service date.
    placed_in_service: Option<CalendarDateArg>,
    /// Depreciable basis without land, as a positive integer in cents, before business use is
    /// applied. Defaults to the registered cost.
    #[schemars(with = "Option<i64>", range(min = 1))]
    basis_minor: Option<PositiveMinorUnits>,
    /// Business or rental use: a percentage string from 0 to 100 with up to two decimals, such as
    /// "62.5", or rented days over days used, such as "120/134". Defaults to 100.
    business_use_percent: Option<Text<UsePercent>>,
    /// Tax years whose business use differs from `business_use_percent`.
    #[serde(default)]
    business_use_by_year: Vec<YearUseInput>,
    /// Section 179 deduction elected in the placed-in-service year, as a nonnegative integer in
    /// cents. Defaults to 0. It cannot exceed the first-year business basis.
    #[serde(default)]
    section_179_minor: i64,
    /// Special depreciation allowance ("bonus"): allowed takes the percentage set by the
    /// acquisition and service dates, elect-out applies when the return elects out for the class,
    /// elect-40 is the one-time 40% election for 2025, and not-qualified is for assets the
    /// allowance excludes. Required except for real property, which never qualifies.
    special_allowance: Option<SpecialAllowance>,
    /// Vehicle type with its own deduction limits: passenger-auto (6,000 pounds or less) or
    /// heavy-suv (over 6,000 pounds). Omit it for everything else.
    vehicle: Option<Vehicle>,
    /// Last tax year already filed for this asset outside Beankeeper. Give it with
    /// `prior_depreciation_minor`; omit both for assets first depreciated here.
    prior_through_year: Option<u16>,
    /// Tax depreciation claimed through `prior_through_year`, including section 179 and any
    /// special allowance, as a nonnegative integer in cents.
    prior_depreciation_minor: Option<i64>,
    /// Convention on the filed return: half-year or mid-quarter. Required with prior
    /// depreciation, except for real property, which always uses mid-month.
    prior_convention: Option<FiledConvention>,
}

impl TryFrom<FixedAssetTaxSet> for FixedAssetRequest {
    type Error = CliError;

    fn try_from(wire: FixedAssetTaxSet) -> Result<Self, Self::Error> {
        let years = wire.business_use_by_year.into_iter().map(|item| YearUse {
            year: item.year,
            percent: item.percent.into_inner(),
        });
        let input = TaxInput {
            class: wire.class,
            straight_line: wire.straight_line,
            acquired_on: wire.acquired_on.map(Into::into),
            placed_in_service: wire.placed_in_service.map(Into::into),
            basis: wire.basis_minor,
            business_use: business_use(
                wire.business_use_percent
                    .map(Text::into_inner)
                    .unwrap_or_default(),
                years,
            )?,
            section_179_minor: wire.section_179_minor,
            special_allowance: wire.special_allowance,
            vehicle: wire.vehicle,
            prior: prior(
                wire.prior_through_year,
                wire.prior_depreciation_minor,
                wire.prior_convention,
            )?,
        };
        Ok(Self {
            company: wire.company.into_inner(),
            action: Action::Tax(TaxAction::Set(wire.id.into_inner(), Box::new(input))),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FixedAssetTaxShow {
    company: Text<CompanySlug>,
    /// Fixed asset ID (`asset_...`) whose tax facts were recorded with `fixed_asset_tax_set`.
    id: Text<FixedAssetId>,
}

impl From<FixedAssetTaxShow> for FixedAssetRequest {
    fn from(wire: FixedAssetTaxShow) -> Self {
        Self {
            company: wire.company.into_inner(),
            action: Action::Tax(TaxAction::Show(wire.id.into_inner())),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FixedAssetTaxWorksheet {
    company: Text<CompanySlug>,
    /// Calendar tax year to calculate, 2025 or 2026.
    year: DepreciationYear,
    /// Taxable business income before the section 179 deduction, as a nonnegative integer in
    /// cents (0 for a loss). It limits the section 179 deduction on Form 4562 line 12. When
    /// omitted, no income limit is applied.
    business_income_minor: Option<i64>,
    /// Section 179 deduction disallowed in the previous year and carried to this one, as a
    /// nonnegative integer in cents. Defaults to 0.
    #[serde(default)]
    section_179_carryover_minor: i64,
}

impl From<FixedAssetTaxWorksheet> for FixedAssetRequest {
    fn from(wire: FixedAssetTaxWorksheet) -> Self {
        Self {
            company: wire.company.into_inner(),
            action: Action::Tax(TaxAction::Worksheet(
                wire.year,
                Section179Income {
                    business_income_minor: wire.business_income_minor,
                    carryover_minor: wire.section_179_carryover_minor,
                },
            )),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FixedAssetTaxPost {
    company: Text<CompanySlug>,
    /// Calendar tax year to post, 2025 or 2026. Post earlier years first.
    year: DepreciationYear,
    /// Expense account code debited with section 179 deductions, for books that report them apart
    /// from other depreciation. Defaults to each asset's own expense account.
    section_179_account: Option<Text<AccountCode>>,
}

impl From<FixedAssetTaxPost> for FixedAssetRequest {
    fn from(wire: FixedAssetTaxPost) -> Self {
        Self {
            company: wire.company.into_inner(),
            action: Action::Tax(TaxAction::Post(
                wire.year,
                wire.section_179_account.map(Text::into_inner),
            )),
        }
    }
}
