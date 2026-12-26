//! Company-scoped securities and append-only, audited investment lots.

use std::collections::BTreeMap;
use std::{fmt, str::FromStr};

use beankeeper::{
    core::investments::{
        InvestmentError, LotMethod, PositiveQuantity, Quantity, allocate_cost, market_value,
    },
    types::{
        Account, AccountType, Currency, DebitOrCredit, Money, MoneyError, NonNegativeMoney,
        PositiveMoney,
    },
};
use chrono::NaiveDate;
use mti::prelude::{MagicTypeId, MagicTypeIdExt, V7};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef};
use rusqlite::{OptionalExtension, ToSql, params};
use serde::{Serialize, Serializer};

use super::audit::savepoint::AuditedTx;
use super::connection::{Db, ReadConn};
use super::{Actor, PostEntryParams, PostResult, PostTransactionParams, audit};
use crate::error::CliError;
use crate::identity::{Granted, Post};

macro_rules! investment_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
        pub struct $name(MagicTypeId);

        impl $name {
            pub(super) fn new() -> Self {
                Self($prefix.create_type_id::<V7>())
            }

            /// The canonical `TypeID` stored and serialized at I/O boundaries.
            #[must_use]
            pub fn as_str(&self) -> &str {
                self.0.as_str()
            }
        }

        impl std::str::FromStr for $name {
            type Err = CliError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                let id = value.parse::<MagicTypeId>().map_err(|error| invalid(error.to_string()))?;
                if id.prefix_str().map_err(|error| invalid(error.to_string()))? != $prefix {
                    return Err(invalid(concat!("expected a ", $prefix, " TypeID")));
                }
                Ok(Self(id))
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.as_str())
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                value.as_str()?.parse().map_err(other_sql_error)
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(ToSqlOutput::from(self.as_str()))
            }
        }
    };
}

investment_id!(
    #[doc = "An immutable investment acquisition lot identifier."]
    LotId,
    "lot"
);
investment_id!(
    #[doc = "An immutable dated price observation identifier."]
    PriceId,
    "price"
);
investment_id!(
    #[doc = "An immutable allocation of basis to disposed shares identifier."]
    ReliefId,
    "relief"
);
investment_id!(
    #[doc = "An immutable restoration of shares after a reversed sale."]
    RestorationId,
    "restore"
);

/// Valid lot-selection modes for a disposal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum LotSelection {
    /// Oldest lot first.
    #[default]
    Fifo,
    /// Newest lot first.
    Lifo,
    /// Dispose only from this lot.
    Specific(LotId),
}

impl LotSelection {
    /// Resolves the two external flags into a valid selection.
    ///
    /// # Errors
    /// Returns validation error if specific selection has no lot or an ordered mode has one.
    pub fn from_flags(method: LotMethod, lot: Option<LotId>) -> Result<Self, CliError> {
        (Some(method), lot).try_into()
    }

    fn method(&self) -> LotMethod {
        match self {
            Self::Fifo => LotMethod::Fifo,
            Self::Lifo => LotMethod::Lifo,
            Self::Specific(_) => LotMethod::Specific,
        }
    }

    fn includes(&self, lot: &LotId) -> bool {
        match self {
            Self::Fifo | Self::Lifo => true,
            Self::Specific(selected) => selected == lot,
        }
    }
}

impl TryFrom<(Option<LotMethod>, Option<LotId>)> for LotSelection {
    type Error = CliError;

    fn try_from((method, lot): (Option<LotMethod>, Option<LotId>)) -> Result<Self, Self::Error> {
        match (method.unwrap_or_default(), lot) {
            (LotMethod::Fifo, None) => Ok(Self::Fifo),
            (LotMethod::Lifo, None) => Ok(Self::Lifo),
            (LotMethod::Specific, Some(lot)) => Ok(Self::Specific(lot)),
            _ => Err(invalid(
                "--method specific requires exactly one --lot; other methods do not accept --lot",
            )),
        }
    }
}

/// Company-scoped security symbol with a validated ASCII ticker format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecuritySymbol(Box<str>);

impl AsRef<str> for SecuritySymbol {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SecuritySymbol {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_ref())
    }
}

impl FromStr for SecuritySymbol {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.is_empty()
            || value.len() > 32
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-_:".contains(&byte))
        {
            return Err(invalid(
                "symbol must be 1-32 ASCII letters, digits, '.', '-', '_' or ':'",
            ));
        }
        Ok(Self(value.into()))
    }
}

/// A nonblank display name for a security.
#[derive(Debug, Clone)]
pub struct SecurityName(Box<str>);

impl AsRef<str> for SecurityName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl FromStr for SecurityName {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.trim().is_empty() {
            return Err(invalid("security name must not be empty"));
        }
        Ok(Self(value.into()))
    }
}

/// Immutable security identity. Symbols are case-sensitive within a company.
#[derive(Debug, Clone, Serialize)]
pub struct Security {
    pub symbol: String,
    pub name: String,
    #[serde(serialize_with = "serialize_display")]
    pub currency: Currency,
}

/// New security definition.
#[derive(Debug, Clone)]
pub struct SecurityParams {
    /// Validated company-scoped ticker symbol.
    pub symbol: SecuritySymbol,
    /// Nonblank display name.
    pub name: SecurityName,
    /// Currency used for all trades and prices.
    pub currency: Currency,
}

/// Dated price per whole share.
pub struct PriceParams {
    pub symbol: String,
    pub date: NaiveDate,
    pub price: NonNegativeMoney,
}

/// Immutable observed price.
#[derive(Debug, Clone, Serialize)]
pub struct Price {
    #[serde(serialize_with = "serialize_display")]
    pub currency: Currency,
    pub id: PriceId,
    pub symbol: String,
    pub date: NaiveDate,
    #[serde(serialize_with = "serialize_minor")]
    pub price: NonNegativeMoney,
}

/// How an investment trade settles against cash already on the books.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TradeSettlement {
    /// Post the cash leg of the trade. Use this when the statement has not
    /// already imported the cash movement.
    #[default]
    Cash,
    /// Cash was already imported. Verify that posting and settle against its
    /// contra account so cash is not counted twice.
    Imported(super::ids::TransactionId),
    /// No cash moved. Post the investment against `offset`, such as wage or
    /// staking income for an RSU vest or reward lot.
    NonCash { offset: String },
}

impl TradeSettlement {
    /// Parse CLI or MCP settlement flags into a validated settlement.
    ///
    /// # Errors
    /// Returns [`CliError`] when imported settlement has no transaction or
    /// non-cash settlement has no offset account.
    pub fn from_flags(
        kind: Option<&str>,
        from_transaction: Option<super::ids::TransactionId>,
        offset: Option<String>,
    ) -> Result<Self, CliError> {
        match kind.unwrap_or("cash") {
            "cash" => {
                if from_transaction.is_some() || offset.is_some() {
                    return Err(invalid(
                        "cash settlement does not take --from-transaction or --offset",
                    ));
                }
                Ok(Self::Cash)
            }
            "imported" => from_transaction
                .map(Self::Imported)
                .ok_or_else(|| invalid("imported settlement requires --from-transaction")),
            "noncash" | "non-cash" => offset
                .map(|offset| Self::NonCash { offset })
                .ok_or_else(|| invalid("noncash settlement requires --offset")),
            other => Err(invalid(format!(
                "settlement must be cash, imported, or noncash, got '{other}'"
            ))),
        }
    }
}

/// Purchase inputs. Cost is the total cash paid, including any fees.
pub struct BuyParams {
    pub symbol: String,
    pub quantity: PositiveQuantity,
    pub cost: PositiveMoney,
    pub date: NaiveDate,
    pub asset: String,
    pub cash: String,
    pub settlement: TradeSettlement,
    pub reference: Option<String>,
}

/// Sale inputs. Proceeds are net cash received, after any fees.
pub struct SellParams {
    pub symbol: String,
    pub quantity: PositiveQuantity,
    pub proceeds: NonNegativeMoney,
    pub date: NaiveDate,
    pub asset: String,
    pub cash: String,
    pub settlement: TradeSettlement,
    pub gain: String,
    pub selection: LotSelection,
    pub reference: Option<String>,
}

/// A lot with original and currently remaining quantity and basis.
#[derive(Debug, Clone, Serialize)]
pub struct Lot {
    #[serde(serialize_with = "serialize_display")]
    pub currency: Currency,
    pub id: LotId,
    pub symbol: String,
    pub asset: String,
    pub acquired_date: NaiveDate,
    pub transaction_id: super::ids::TransactionId,
    #[serde(serialize_with = "serialize_display")]
    pub quantity: PositiveQuantity,
    #[serde(serialize_with = "serialize_minor")]
    pub cost_basis: PositiveMoney,
    #[serde(serialize_with = "serialize_display")]
    pub remaining_quantity: Quantity,
    #[serde(serialize_with = "serialize_minor")]
    pub remaining_cost_basis: NonNegativeMoney,
}

/// Basis relieved from a single lot by a sale.
#[derive(Debug, Clone, Serialize)]
pub struct Relief {
    pub lot_id: LotId,
    #[serde(serialize_with = "serialize_display")]
    pub quantity: PositiveQuantity,
    #[serde(serialize_with = "serialize_minor")]
    pub cost_basis: NonNegativeMoney,
}

/// One atomic trade and its basis allocation.
#[derive(Debug, Clone, Serialize)]
pub struct Trade {
    #[serde(serialize_with = "serialize_display")]
    pub currency: Currency,
    pub transaction_id: super::ids::TransactionId,
    pub lot_id: Option<LotId>,
    #[serde(serialize_with = "serialize_display")]
    pub quantity: PositiveQuantity,
    #[serde(serialize_with = "serialize_minor")]
    pub cost_basis: NonNegativeMoney,
    #[serde(serialize_with = "serialize_minor")]
    pub proceeds: NonNegativeMoney,
    #[serde(serialize_with = "serialize_minor")]
    pub realized_gain: Money,
    pub relief: Vec<Relief>,
}

/// A position at a date, with absent valuations when no price is available.
#[derive(Debug, Clone, Serialize)]
pub struct Holding {
    pub symbol: String,
    pub asset: String,
    #[serde(serialize_with = "serialize_display")]
    pub currency: Currency,
    #[serde(serialize_with = "serialize_display")]
    pub quantity: Quantity,
    #[serde(serialize_with = "serialize_minor")]
    pub cost_basis: NonNegativeMoney,
    #[serde(serialize_with = "serialize_optional_minor::<_, NonNegativeMoney>")]
    pub latest_price: Option<NonNegativeMoney>,
    pub price_date: Option<NaiveDate>,
    #[serde(serialize_with = "serialize_optional_minor::<_, NonNegativeMoney>")]
    pub market_value: Option<NonNegativeMoney>,
    #[serde(serialize_with = "serialize_optional_minor::<_, Money>")]
    pub unrealized_gain: Option<Money>,
}

fn invalid(message: impl Into<String>) -> CliError {
    CliError::Validation(message.into())
}

fn domain(error: InvestmentError) -> CliError {
    CliError::Bean(error.into())
}

fn money_error(error: MoneyError) -> CliError {
    CliError::Bean(error.into())
}

pub(super) fn minor(value: impl Into<Money>) -> Result<i64, CliError> {
    i64::try_from(value.into().amount().minor_units())
        .map_err(|_| domain(InvestmentError::Overflow))
}

fn require_currency(money: Money, expected: Currency) -> Result<(), CliError> {
    let actual = money.currency();
    if actual == expected {
        Ok(())
    } else {
        Err(money_error(MoneyError::CurrencyMismatch {
            expected,
            actual,
        }))
    }
}

fn stored_money(units: i64, currency: Currency) -> Result<NonNegativeMoney, CliError> {
    NonNegativeMoney::new(Money::from_minor(i128::from(units), currency))
        .map_err(|error| CliError::Database(error.to_string()))
}

fn other_sql_error(error: impl std::error::Error + Send + Sync + 'static) -> FromSqlError {
    FromSqlError::Other(Box::new(error))
}

// SQLite keeps exact 128-bit share atom counts as text.
pub(super) struct StoredAtoms(pub(super) PositiveQuantity);

impl FromSql for StoredAtoms {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let atoms = value.as_str()?.parse().map_err(other_sql_error)?;
        PositiveQuantity::from_atoms(atoms)
            .map(Self)
            .map_err(other_sql_error)
    }
}

impl ToSql for StoredAtoms {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.atoms().to_string()))
    }
}

struct StoredDate(NaiveDate);

impl FromSql for StoredDate {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        value.as_str()?.parse().map(Self).map_err(other_sql_error)
    }
}

fn serialize_display<S: Serializer>(
    value: &impl fmt::Display,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn serialize_minor<S: Serializer, T: Copy + Into<Money>>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let value = minor(*value).map_err(serde::ser::Error::custom)?;
    serializer.serialize_i64(value)
}

fn serialize_optional_minor<'a, S: Serializer, T: Copy + Into<Money> + 'a>(
    value: impl Into<Option<&'a T>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let value = value
        .into()
        .copied()
        .map(minor)
        .transpose()
        .map_err(serde::ser::Error::custom)?;
    value.serialize(serializer)
}

fn security_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Security> {
    Ok(Security {
        symbol: row.get(0)?,
        name: row.get(1)?,
        currency: row.get(2)?,
    })
}

/// Read a security in this company.
///
/// # Errors
/// Returns not-found or storage errors.
pub fn get_security(
    scope: &super::companies::Company<'_>,
    symbol: &str,
) -> Result<Security, CliError> {
    let conn = scope.read();
    let company = scope.slug();
    conn.query_row(
        "SELECT symbol, name, currency FROM securities WHERE company_slug = ?1 AND symbol = ?2",
        params![company, symbol],
        security_row,
    )
    .optional()?
    .ok_or_else(|| {
        CliError::NotFound(format!(
            "security '{symbol}' not found in company '{company}'"
        ))
    })
}

/// Register a security with an immutable currency and audit snapshot.
///
/// # Errors
/// Returns a storage error for a duplicate symbol or a missing company.
pub fn create_security(
    grant: Granted<'_, Post>,
    company: &crate::db::companies::CompanySlug,
    p: &SecurityParams,
) -> Result<Security, CliError> {
    grant.mutate("sp_security_create", |tx, actor| {
        super::companies::get_company(tx.read(), company)?;
        audit::investment::store_security(tx, actor, company, p)
    })
}

/// List securities, sorted by symbol.
///
/// # Errors
/// Returns storage errors or not-found for an unknown company.
pub fn list_securities(scope: &super::companies::Company<'_>) -> Result<Vec<Security>, CliError> {
    let conn = scope.read();
    let company = scope.slug();
    let mut stmt = conn.prepare(
        "SELECT symbol,name,currency FROM securities WHERE company_slug = ?1 ORDER BY symbol",
    )?;
    Ok(stmt
        .query_map([company], security_row)?
        .collect::<Result<_, _>>()?)
}

/// Append a dated price; an existing observation cannot be overwritten.
///
/// # Errors
/// Rejects out-of-range or wrong-currency prices, unknown securities and duplicate dates.
pub fn record_price(
    grant: Granted<'_, Post>,
    company: &crate::db::companies::CompanySlug,
    p: &PriceParams,
) -> Result<Price, CliError> {
    let stored_price = minor(p.price)?;
    grant.mutate("sp_security_price", |tx, actor| {
        let security = get_security(
            &crate::db::companies::Company::bind(tx.read(), company.clone())?,
            &p.symbol,
        )?;
        require_currency(p.price.money(), security.currency)?;
        let price = Price {
            currency: security.currency,
            id: PriceId::new(),
            symbol: p.symbol.clone(),
            date: p.date,
            price: p.price,
        };
        audit::investment::store_price(tx, actor, company, &price, stored_price)?;
        Ok(price)
    })
}

fn check_trade(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    symbol: &str,
    asset: &str,
    date: NaiveDate,
) -> Result<Security, CliError> {
    let security = get_security(
        &crate::db::companies::Company::bind(conn, company.clone())?,
        symbol,
    )?;
    let mut statement = conn.prepare_cached(
        "SELECT acquired_date FROM investment_lots WHERE company_slug=?1 AND symbol=?2 AND asset=?3
         UNION ALL
         SELECT r.date FROM lot_reliefs r JOIN investment_lots l ON l.id=r.lot_id
         WHERE l.company_slug=?1 AND l.symbol=?2 AND l.asset=?3
         UNION ALL
         SELECT r.date FROM lot_restorations r JOIN investment_lots l ON l.id=r.lot_id
         WHERE l.company_slug=?1 AND l.symbol=?2 AND l.asset=?3",
    )?;
    for previous in statement.query_map(params![company, symbol, asset], |row| row.get(0))? {
        let StoredDate(previous) = previous?;
        if date < previous {
            return Err(invalid(
                "trades must be recorded in date order within each security and asset account",
            ));
        }
    }
    Ok(security)
}

fn checked_account(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    code: &str,
    expected: AccountType,
    error: &str,
) -> Result<Account, CliError> {
    let account = super::accounts::row_to_account(&super::accounts::get_account(
        &crate::db::companies::Company::bind(conn, company.clone())?,
        code,
    )?)?;
    if account.account_type() == expected {
        Ok(account)
    } else {
        Err(invalid(error))
    }
}

fn check_assets(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    asset: &str,
    cash: &str,
) -> Result<[Account; 2], CliError> {
    if asset == cash {
        return Err(invalid("asset and cash accounts must be distinct"));
    }
    let error = "investment and cash accounts must have type asset";
    Ok([
        checked_account(conn, company, asset, AccountType::Asset, error)?,
        checked_account(conn, company, cash, AccountType::Asset, error)?,
    ])
}

fn posting_account(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    code: &str,
) -> Result<Account, CliError> {
    super::accounts::row_to_account(&super::accounts::get_account(
        &crate::db::companies::Company::bind(conn, company.clone())?,
        code,
    )?)
}

#[derive(Clone, Copy)]
struct SettlementNeed<'a> {
    asset: &'a str,
    cash: &'a str,
    settlement: &'a TradeSettlement,
    date: NaiveDate,
    amount: NonNegativeMoney,
    cash_direction: DebitOrCredit,
}

fn resolve_settlement_account(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    need: SettlementNeed<'_>,
) -> Result<Account, CliError> {
    match need.settlement {
        TradeSettlement::Cash => {
            let [_asset, cash] = check_assets(conn, company, need.asset, need.cash)?;
            Ok(cash)
        }
        TradeSettlement::Imported(transaction_id) => {
            imported_contra(conn, company, *transaction_id, &need)
        }
        TradeSettlement::NonCash { offset } => {
            if offset == need.asset {
                return Err(invalid("asset and offset accounts must be distinct"));
            }
            posting_account(conn, company, offset)
        }
    }
}

fn imported_contra(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    transaction_id: super::ids::TransactionId,
    need: &SettlementNeed<'_>,
) -> Result<Account, CliError> {
    let scope = crate::db::companies::Company::bind(conn, company.clone())?;
    let (posted, entries) = super::transactions::get_transaction(&scope, transaction_id)?;
    if posted.date != need.date {
        return Err(invalid(
            "imported settlement transaction date must match the trade date",
        ));
    }
    let cash_minor = minor(need.amount)?;
    let cash_line = entries.iter().find(|entry| {
        entry.account_code == need.cash
            && entry.direction == need.cash_direction
            && entry.amount.minor_units() == cash_minor
    });
    if cash_line.is_none() {
        return Err(invalid(
            "imported settlement transaction must move the trade cash amount on the cash account",
        ));
    }
    let contra = entries
        .iter()
        .find(|entry| entry.account_code != need.cash)
        .ok_or_else(|| invalid("imported settlement transaction has no contra account"))?;
    posting_account(conn, company, &contra.account_code)
}

struct TradeEntry<'a> {
    account: &'a Account,
    direction: DebitOrCredit,
    amount: PositiveMoney,
}

fn entry(account: &Account, direction: DebitOrCredit, amount: PositiveMoney) -> TradeEntry<'_> {
    TradeEntry {
        account,
        direction,
        amount,
    }
}

struct TradePosting<'a> {
    company: &'a crate::db::companies::CompanySlug,
    description: &'a str,
    metadata: &'a str,
    currency: Currency,
    date: NaiveDate,
    entries: &'a [TradeEntry<'a>],
    reference: Option<&'a str>,
    actor: &'a Actor,
}

fn post(tx: &AuditedTx<'_>, p: &TradePosting<'_>) -> Result<super::ids::TransactionId, CliError> {
    let mut entries = Vec::with_capacity(p.entries.len());
    for entry in p.entries {
        let money = entry.amount.money();
        require_currency(money, p.currency)?;
        entries.push(PostEntryParams {
            account_code: entry.account.code().as_str().into(),
            direction: entry.direction,
            amount: minor(money)?.try_into()?,
            memo: None,
            tax_category: None,
        });
    }
    match audit::post_in_audited_scope(
        tx,
        &PostTransactionParams {
            company_slug: p.company,
            description: p.description,
            metadata: Some(p.metadata),
            currency: p.currency,
            date: p.date,
            entries: &entries,
            correlate: None,
            reference: p.reference,
            on_conflict: super::ConflictStrategy::Error,
            actor: p.actor,
        },
    )? {
        PostResult::Created(id) => Ok(id),
        PostResult::Skipped(_) => Err(invalid("investment trades cannot skip posting")),
    }
}

/// Buy shares and post investment debit/cash credit in one audited savepoint.
///
/// # Errors
/// Rejects wrong-currency or out-of-range costs, invalid accounts or date order,
/// and duplicate references.
pub fn buy(
    grant: Granted<'_, Post>,
    company: &crate::db::companies::CompanySlug,
    p: &BuyParams,
) -> Result<Trade, CliError> {
    let cost = minor(p.cost)?;
    grant.mutate("sp_investment_buy", |tx, actor| {
        let reader = tx.read();
        let security = check_trade(reader, company, &p.symbol, &p.asset, p.date)?;
        let asset = checked_account(
            reader,
            company,
            &p.asset,
            AccountType::Asset,
            "investment and cash accounts must have type asset",
        )?;
        let cash = resolve_settlement_account(
            reader,
            company,
            SettlementNeed {
                asset: &p.asset,
                cash: &p.cash,
                settlement: &p.settlement,
                date: p.date,
                amount: p.cost.nonnegative(),
                cash_direction: DebitOrCredit::Credit,
            },
        )?;
        let lot_id = LotId::new();
        let metadata = serde_json::json!({
            "investment": "buy", "symbol": p.symbol, "lot_id": lot_id,
            "quantity": p.quantity.to_string(),
            "settlement": match &p.settlement {
                TradeSettlement::Cash => "cash",
                TradeSettlement::Imported(_) => "imported",
                TradeSettlement::NonCash { .. } => "noncash",
            }
        })
        .to_string();
        let entries = [
            entry(&asset, DebitOrCredit::Debit, p.cost),
            entry(&cash, DebitOrCredit::Credit, p.cost),
        ];
        let transaction_id = post(
            tx,
            &TradePosting {
                company,
                description: &format!("Buy {} {}", p.quantity, p.symbol),
                metadata: &metadata,
                currency: security.currency,
                date: p.date,
                entries: &entries,
                reference: p.reference.as_deref(),
                actor,
            },
        )?;
        let lot = Lot {
            currency: security.currency,
            id: lot_id,
            symbol: p.symbol.clone(),
            asset: p.asset.clone(),
            acquired_date: p.date,
            transaction_id,
            quantity: p.quantity,
            cost_basis: p.cost,
            remaining_quantity: p.quantity.quantity(),
            remaining_cost_basis: p.cost.nonnegative(),
        };
        audit::investment::store_lot(tx, actor, company, &lot, cost)?;
        Ok(Trade {
            currency: security.currency,
            transaction_id,
            lot_id: Some(lot.id),
            quantity: p.quantity,
            cost_basis: p.cost.nonnegative(),
            proceeds: NonNegativeMoney::zero(security.currency),
            realized_gain: Money::from_minor(0, security.currency),
            relief: vec![],
        })
    })
}

fn lots_at(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    security: &Security,
    cutoff: Option<NaiveDate>,
) -> Result<Vec<Lot>, CliError> {
    let mut stmt = conn.prepare_cached(
        "SELECT id,asset,quantity,cost_basis,acquired_date,transaction_id
         FROM investment_lots WHERE company_slug=?1 AND symbol=?2",
    )?;
    let mut reliefs = conn.prepare_cached(
        "SELECT quantity,cost_basis,date,transaction_id FROM lot_reliefs WHERE lot_id=?1",
    )?;
    let mut restorations = conn.prepare_cached(
        "SELECT quantity,cost_basis,date,transaction_id FROM lot_restorations WHERE lot_id=?1",
    )?;
    let mut rows = stmt.query(params![company, security.symbol])?;
    let mut lots = Vec::new();
    while let Some(row) = rows.next()? {
        let StoredDate(acquired_date) = row.get(4)?;
        if cutoff.is_some_and(|date| acquired_date > date) {
            continue;
        }
        let id: LotId = row.get(0)?;
        let StoredAtoms(original) = row.get(2)?;
        let original_basis = stored_money(row.get(3)?, security.currency)?
            .positive()
            .ok_or_else(|| {
                CliError::Database("stored investment lot basis must be positive".into())
            })?;
        let mut remaining = original.quantity();
        let mut basis = original_basis.nonnegative();
        let mut events = Vec::new();
        let mut relieved = reliefs.query([&id])?;
        while let Some(relief) = relieved.next()? {
            let StoredDate(relief_date) = relief.get(2)?;
            if cutoff.is_some_and(|cutoff| relief_date > cutoff) {
                continue;
            }
            events.push((
                relief_date,
                relief.get::<_, i64>(3)?,
                false,
                relief.get::<_, StoredAtoms>(0)?.0,
                stored_money(relief.get(1)?, security.currency)?,
            ));
        }
        let mut restored = restorations.query([&id])?;
        while let Some(restoration) = restored.next()? {
            let StoredDate(restoration_date) = restoration.get(2)?;
            if cutoff.is_some_and(|cutoff| restoration_date > cutoff) {
                continue;
            }
            events.push((
                restoration_date,
                restoration.get::<_, i64>(3)?,
                true,
                restoration.get::<_, StoredAtoms>(0)?.0,
                stored_money(restoration.get(1)?, security.currency)?,
            ));
        }
        events.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.cmp(&right.1)));
        for (_, _, restore, quantity, amount) in events {
            if restore {
                remaining = remaining.checked_add(quantity.quantity()).map_err(domain)?;
                basis = basis.checked_add(amount).map_err(|error| {
                    CliError::Database(format!("invalid stored lot basis: {error}"))
                })?;
            } else {
                remaining = remaining.checked_sub(quantity.into()).map_err(domain)?;
                basis = basis.checked_sub(amount).map_err(|error| {
                    CliError::Database(format!("invalid stored lot basis: {error}"))
                })?;
            }
        }
        lots.push(Lot {
            currency: security.currency,
            id,
            symbol: security.symbol.clone(),
            asset: row.get(1)?,
            acquired_date,
            transaction_id: row.get(5)?,
            quantity: original,
            cost_basis: original_basis,
            remaining_quantity: remaining,
            remaining_cost_basis: basis,
        });
    }
    lots.sort_unstable_by(|a, b| {
        a.acquired_date
            .cmp(&b.acquired_date)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(lots)
}

/// List original lots and remaining positions, including exhausted lots.
///
/// # Errors
/// Returns unknown-security, storage or invalid persisted quantity errors.
pub fn list_lots(
    scope: &super::companies::Company<'_>,
    symbol: &str,
) -> Result<Vec<Lot>, CliError> {
    let conn = scope.read();
    let company = scope.slug();
    lots_at(
        conn,
        &company.as_str().parse()?,
        &get_security(scope, symbol)?,
        None,
    )
}

fn select_relief(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    security: &Security,
    p: &SellParams,
) -> Result<Vec<Relief>, CliError> {
    let mut lots = lots_at(conn, company, security, Some(p.date))?;
    if p.selection == LotSelection::Lifo {
        lots.reverse();
    }
    let mut needed = p.quantity;
    let mut relief = Vec::new();
    for lot in lots
        .into_iter()
        .filter(|lot| lot.asset == p.asset && p.selection.includes(&lot.id))
    {
        let Some(available) = lot.remaining_quantity.positive() else {
            continue;
        };
        let taken = needed.min(available);
        let basis = allocate_cost(available, lot.remaining_cost_basis, taken).map_err(domain)?;
        relief.push(Relief {
            lot_id: lot.id,
            quantity: taken,
            cost_basis: basis,
        });
        let remainder = needed
            .quantity()
            .checked_sub(taken.into())
            .map_err(domain)?;
        let Some(outstanding) = remainder.positive() else {
            return Ok(relief);
        };
        needed = outstanding;
    }
    Err(invalid(
        "insufficient shares in the selected lots/account on the sale date",
    ))
}

fn sale_entries<'a>(
    asset: &'a Account,
    cash: &'a Account,
    gain_account: &'a Account,
    proceeds: NonNegativeMoney,
    basis: NonNegativeMoney,
    gain: Money,
) -> Result<Vec<TradeEntry<'a>>, CliError> {
    let mut entries = Vec::with_capacity(3);
    if let Some(amount) = proceeds.positive() {
        entries.push(entry(cash, DebitOrCredit::Debit, amount));
    }
    if let Some(amount) = basis.positive() {
        entries.push(entry(asset, DebitOrCredit::Credit, amount));
    }
    if !gain.is_zero() {
        let direction = if gain.is_negative() {
            DebitOrCredit::Debit
        } else {
            DebitOrCredit::Credit
        };
        let magnitude = gain
            .amount()
            .minor_units()
            .checked_abs()
            .ok_or_else(|| domain(InvestmentError::Overflow))?;
        let amount = PositiveMoney::new(Money::from_minor(magnitude, gain.currency()))
            .map_err(money_error)?;
        entries.push(entry(gain_account, direction, amount));
    }
    if entries.is_empty() {
        return Err(invalid(
            "sale rounds to zero basis and zero proceeds; no monetary posting is possible",
        ));
    }
    Ok(entries)
}

/// Relieve FIFO/LIFO/specific lots and post cash, basis and gain/loss atomically.
///
/// # Errors
/// Rejects overselling, invalid accounts, wrong-currency proceeds, monetary overflow,
/// and out-of-order trades.
pub fn sell(
    grant: Granted<'_, Post>,
    company: &crate::db::companies::CompanySlug,
    p: &SellParams,
) -> Result<Trade, CliError> {
    minor(p.proceeds)?;
    if p.gain == p.asset || p.gain == p.cash {
        return Err(invalid("asset, cash and gain accounts must be distinct"));
    }
    grant.mutate("sp_investment_sell", |tx, actor| {
        let reader = tx.read();
        let security = check_trade(reader, company, &p.symbol, &p.asset, p.date)?;
        require_currency(p.proceeds.money(), security.currency)?;
        let asset = checked_account(
            reader,
            company,
            &p.asset,
            AccountType::Asset,
            "investment and cash accounts must have type asset",
        )?;
        let cash = resolve_settlement_account(
            reader,
            company,
            SettlementNeed {
                asset: &p.asset,
                cash: &p.cash,
                settlement: &p.settlement,
                date: p.date,
                amount: p.proceeds,
                cash_direction: DebitOrCredit::Debit,
            },
        )?;
        let gain_account = checked_account(
            reader,
            company,
            &p.gain,
            AccountType::Revenue,
            "gain account must have type revenue; losses debit that account",
        )?;
        let relief = select_relief(reader, company, &security, p)?;
        let zero = NonNegativeMoney::zero(security.currency);
        let basis = relief
            .iter()
            .try_fold(zero, |total, r| total.checked_add(r.cost_basis))
            .map_err(money_error)?;
        minor(basis)?;
        let gain = p
            .proceeds
            .money()
            .checked_sub(basis.money())
            .map_err(money_error)?;
        let entries = sale_entries(&asset, &cash, &gain_account, p.proceeds, basis, gain)?;
        let metadata = serde_json::json!({
            "investment": "sell", "symbol": p.symbol, "quantity": p.quantity.to_string(),
            "method": p.selection.method().to_string(), "relief": relief
        })
        .to_string();
        let transaction_id = post(
            tx,
            &TradePosting {
                company,
                description: &format!("Sell {} {}", p.quantity, p.symbol),
                metadata: &metadata,
                currency: security.currency,
                date: p.date,
                entries: &entries,
                reference: p.reference.as_deref(),
                actor,
            },
        )?;
        audit::investment::store_reliefs(tx, actor, company, p.date, transaction_id, &relief)?;
        Ok(Trade {
            currency: security.currency,
            transaction_id,
            lot_id: None,
            quantity: p.quantity,
            cost_basis: basis,
            proceeds: p.proceeds,
            realized_gain: gain,
            relief,
        })
    })
}

/// Restore lots after a monetary reversal of an investment trade.
///
/// # Errors
/// Refuses a trade that is not the latest event for its security and account,
/// a buy whose shares have already been sold, or a missing lot history.
pub(in crate::db) fn apply_lot_reversal(
    tx: &AuditedTx<'_>,
    actor: &Actor,
    company: &crate::db::companies::CompanySlug,
    original_id: super::ids::TransactionId,
    reversal_id: super::ids::TransactionId,
    date: NaiveDate,
) -> Result<(), CliError> {
    let reader = tx.read();
    let bought: Option<(LotId, String, String, PositiveQuantity, i64)> = reader
        .query_row(
            "SELECT id, symbol, asset, quantity, cost_basis FROM investment_lots
             WHERE company_slug=?1 AND transaction_id=?2",
            params![company, original_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, StoredAtoms>(3)?.0,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    if let Some((lot_id, symbol, asset, quantity, basis)) = bought {
        require_latest_trade(reader, company, &symbol, &asset, original_id)?;
        let lots = list_lots(
            &crate::db::companies::Company::bind(reader, company.clone())?,
            &symbol,
        )?;
        let lot = lots
            .iter()
            .find(|lot| lot.id == lot_id)
            .ok_or_else(|| invalid("reversed purchase lot is missing"))?;
        if lot.remaining_quantity != quantity.quantity() {
            return Err(invalid(
                "cannot reverse a purchase whose shares have already been sold",
            ));
        }
        let relief = [Relief {
            lot_id,
            quantity,
            cost_basis: stored_money(basis, lot.currency)?,
        }];
        audit::investment::store_reliefs(tx, actor, company, date, reversal_id, &relief)?;
    } else {
        let mut stmt = reader.prepare_cached(
            "SELECT r.lot_id, r.quantity, r.cost_basis, l.symbol, l.asset
             FROM lot_reliefs r JOIN investment_lots l ON l.id=r.lot_id
             WHERE r.company_slug=?1 AND r.transaction_id=?2",
        )?;
        let mut relief = Vec::new();
        let mut position = None;
        let mut rows = stmt.query(params![company, original_id])?;
        while let Some(row) = rows.next()? {
            position = Some((row.get::<_, String>(3)?, row.get::<_, String>(4)?));
            relief.push(Relief {
                lot_id: row.get(0)?,
                quantity: row.get::<_, StoredAtoms>(1)?.0,
                cost_basis: stored_money(row.get(2)?, Currency::USD)?,
            });
        }
        let Some((symbol, asset)) = position else {
            return Ok(());
        };
        require_latest_trade(reader, company, &symbol, &asset, original_id)?;
        let security = get_security(
            &crate::db::companies::Company::bind(reader, company.clone())?,
            &symbol,
        )?;
        for allocation in &mut relief {
            allocation.cost_basis = NonNegativeMoney::new(Money::from_minor(
                i128::from(minor(allocation.cost_basis)?),
                security.currency,
            ))
            .map_err(money_error)?;
        }
        audit::investment::store_restorations(tx, actor, company, date, reversal_id, &relief)?;
    }
    tx.connection().execute(
        "INSERT INTO investment_trade_reversals(original_transaction_id, reversal_transaction_id, company_slug)
         VALUES (?1, ?2, ?3)",
        params![original_id, reversal_id, company],
    )?;
    Ok(())
}

fn require_latest_trade(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    symbol: &str,
    asset: &str,
    original_id: super::ids::TransactionId,
) -> Result<(), CliError> {
    let latest: Option<i64> = conn.query_row(
        "SELECT MAX(transaction_id) FROM (
             SELECT transaction_id FROM investment_lots
              WHERE company_slug=?1 AND symbol=?2 AND asset=?3
                AND transaction_id NOT IN (SELECT original_transaction_id FROM investment_trade_reversals)
             UNION ALL
             SELECT r.transaction_id FROM lot_reliefs r
               JOIN investment_lots l ON l.id=r.lot_id
              WHERE l.company_slug=?1 AND l.symbol=?2 AND l.asset=?3
                AND r.transaction_id NOT IN (SELECT original_transaction_id FROM investment_trade_reversals)
                AND r.transaction_id NOT IN (SELECT reversal_transaction_id FROM investment_trade_reversals)
         )",
        params![company, symbol, asset],
        |row| row.get(0),
    )?;
    if latest != Some(original_id.get()) {
        return Err(invalid(
            "reverse the latest investment trade for this security and account first",
        ));
    }
    Ok(())
}

/// Compute positions and latest price on or before `as_of`. No ledger writes.
/// # Errors
/// Returns storage, invalid persisted data, or valuation/aggregation overflow errors.
pub fn holdings(
    db: &Db,
    company: &crate::db::companies::CompanySlug,
    as_of: NaiveDate,
) -> Result<Vec<Holding>, CliError> {
    db.read_snapshot(|reader| holdings_snapshot(reader, company, as_of))
}

struct DatedPrice {
    date: NaiveDate,
    value: NonNegativeMoney,
}

fn latest_price(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    security: &Security,
    as_of: NaiveDate,
) -> Result<Option<DatedPrice>, CliError> {
    let mut statement = conn.prepare_cached(
        "SELECT date,price FROM security_prices WHERE company_slug=?1 AND symbol=?2",
    )?;
    let mut latest: Option<DatedPrice> = None;
    let mut rows = statement.query(params![company, security.symbol])?;
    while let Some(row) = rows.next()? {
        let StoredDate(date) = row.get(0)?;
        if date <= as_of && latest.as_ref().is_none_or(|previous| previous.date < date) {
            latest = Some(DatedPrice {
                date,
                value: stored_money(row.get(1)?, security.currency)?,
            });
        }
    }
    Ok(latest)
}

struct Position {
    quantity: Quantity,
    basis: NonNegativeMoney,
}

fn holdings_snapshot(
    conn: ReadConn<'_>,
    company: &crate::db::companies::CompanySlug,
    as_of: NaiveDate,
) -> Result<Vec<Holding>, CliError> {
    let mut output = Vec::new();
    for security in list_securities(&crate::db::companies::Company::bind(conn, company.clone())?)? {
        let mut positions = BTreeMap::<String, Position>::new();
        for lot in lots_at(conn, company, &security, Some(as_of))? {
            if lot.remaining_quantity.is_zero() {
                continue;
            }
            let position = positions.entry(lot.asset).or_insert(Position {
                quantity: Quantity::ZERO,
                basis: NonNegativeMoney::zero(security.currency),
            });
            position.quantity = position
                .quantity
                .checked_add(lot.remaining_quantity)
                .map_err(domain)?;
            position.basis = position
                .basis
                .checked_add(lot.remaining_cost_basis)
                .map_err(money_error)?;
        }
        let price = latest_price(conn, company, &security, as_of)?;
        for (asset, position) in positions {
            minor(position.basis)?;
            let value = price
                .as_ref()
                .map(|price| market_value(position.quantity, price.value).map_err(domain))
                .transpose()?;
            let unrealized = value
                .map(|value| {
                    minor(value)?;
                    value
                        .money()
                        .checked_sub(position.basis.money())
                        .map_err(money_error)
                })
                .transpose()?;
            output.push(Holding {
                symbol: security.symbol.clone(),
                asset,
                currency: security.currency,
                quantity: position.quantity,
                cost_basis: position.basis,
                latest_price: price.as_ref().map(|price| price.value),
                price_date: price.as_ref().map(|price| price.date),
                market_value: value,
                unrealized_gain: unrealized,
            });
        }
    }
    Ok(output)
}
