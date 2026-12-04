//! Bounded staging and review of read-only bank feeds.

mod model;
mod provider;

use std::str::FromStr;

use beankeeper::types::{AccountCode, Currency, Money};
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub(super) use self::model::SignedMinor;
use self::model::SyncCursor;
pub use self::model::{FeedConnectionId, FeedError, FeedItemId, ProviderAccountKey};
pub use self::provider::{PlaidCredentialSource, PlaidCredentials, PlaidEnvironment};
use crate::db::{
    Actor, Db, companies::CompanySlug, connection::ReadConn, ids::TransactionId,
    proposals::ProposalId,
};
use crate::error::CliError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ItemStatus {
    Pending,
    Posted,
    Removed,
}

impl ItemStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Posted => "posted",
            Self::Removed => "removed",
        }
    }
}

impl FromStr for ItemStatus {
    type Err = FeedError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pending" => Ok(Self::Pending),
            "posted" => Ok(Self::Posted),
            "removed" => Ok(Self::Removed),
            _ => Err(FeedError::InvalidResponse),
        }
    }
}

/// Company-scoped configuration for one externally authorized Plaid account.
#[derive(Debug, Clone, clap::Args)]
pub struct ConnectArgs {
    /// Existing ledger asset or liability account code.
    #[arg(long)]
    pub account: AccountCode,
    /// Account identifier obtained via your Plaid Link host.
    #[arg(long)]
    pub provider_account: ProviderAccountKey,
    /// ISO 4217 currency of the connected account.
    #[arg(long)]
    pub currency: Currency,
    /// Plaid endpoint used by its host credentials.
    #[arg(long, value_enum, default_value_t)]
    pub environment: PlaidEnvironment,
}

/// A mapped feed with a redacted serialized representation.
#[derive(Serialize)]
pub struct Connection {
    pub(crate) id: FeedConnectionId,
    pub(crate) account: String,
    #[serde(skip)]
    pub(crate) provider_account: ProviderAccountKey,
    pub(crate) currency: Currency,
    pub(crate) environment: PlaidEnvironment,
    pub(crate) revision: i64,
    pub(crate) connected: bool,
    #[serde(skip)]
    pub(crate) cursor: Option<SyncCursor>,
}

impl Connection {
    /// The ID to use for sync and staging operations.
    #[must_use]
    pub const fn id(&self) -> &FeedConnectionId {
        &self.id
    }
}

/// Map an authorized provider account to a company ledger account as the owner.
///
/// # Errors
/// Returns an authorization, mapping, or persistence error.
pub fn connect(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    args: &ConnectArgs,
) -> Result<Connection, CliError> {
    super::audit::bank_feed::connect(db, actor, company, args)
}

#[derive(Debug, Serialize)]
pub(crate) struct Item {
    pub(crate) id: FeedItemId,
    pub(crate) date: NaiveDate,
    pub(crate) description: String,
    #[serde(skip)]
    pub(crate) amount: SignedMinor,
    pub(crate) amount_minor: i64,
    pub(crate) amount_display: String,
    pub(crate) status: ItemStatus,
    pub(crate) revision: i64,
    pub(crate) correction_required: bool,
    pub(crate) transaction_id: Option<TransactionId>,
    pub(crate) proposal_id: Option<ProposalId>,
    proposal_status: Option<String>,
    #[serde(skip)]
    pub(crate) resolved_revision: Option<i64>,
}

#[derive(Debug, Clone, Default, clap::Args, Deserialize, Serialize, JsonSchema)]
pub struct PageArgs {
    /// Last feed item ID from the previous page.
    #[arg(long)]
    #[schemars(
        description = "Feed item ID (feeditem_...) returned as next_after by the previous bank_feed_list page. Omit for the first page. A page holds up to 50 items."
    )]
    pub after: Option<FeedItemId>,
}

const PAGE_SIZE: usize = 50;

fn decode_parse<T>(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<T>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    row.get::<_, String>(index)?.parse().map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// Cursor for a company feed directory.
#[derive(Debug, Clone, Default, clap::Args, Deserialize, Serialize, JsonSchema)]
pub struct ConnectionPageArgs {
    /// Last feed ID from the previous page.
    #[arg(long)]
    #[schemars(
        description = "Bank feed ID (feed_...) returned as next_after by the previous bank_feed_connections page. Omit for the first page. A page holds up to 50 feeds."
    )]
    pub after: Option<FeedConnectionId>,
}

#[derive(Serialize)]
pub(crate) struct ConnectionPage {
    connections: Vec<Connection>,
    next_after: Option<FeedConnectionId>,
}

fn decode_connection(row: &rusqlite::Row<'_>) -> rusqlite::Result<Connection> {
    let cursor = row
        .get::<_, Option<String>>(6)?
        .map(|value| value.parse())
        .transpose()
        .map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?;
    Ok(Connection {
        id: row.get(7)?,
        account: row.get(0)?,
        provider_account: decode_parse(row, 1)?,
        currency: decode_parse(row, 2)?,
        environment: decode_parse(row, 3)?,
        revision: row.get(4)?,
        connected: row.get(5)?,
        cursor,
    })
}

pub(crate) fn connection(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    id: &FeedConnectionId,
) -> Result<Connection, CliError> {
    reader.connection().query_row(
        "SELECT account_code, provider_account, currency, environment, revision, connected, cursor, id
         FROM bank_feed_connections WHERE company_slug = ?1 AND id = ?2",
        params![company, id], decode_connection,
    ).optional()?.ok_or_else(|| CliError::NotFound(format!("bank feed {id} not found")))
}

pub(crate) fn connections(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    page: &ConnectionPageArgs,
) -> Result<ConnectionPage, CliError> {
    super::companies::Company::bind(reader, company.clone())?;
    let mut statement = reader.connection().prepare(
        "SELECT account_code, provider_account, currency, environment, revision, connected, cursor, id
         FROM bank_feed_connections
         WHERE company_slug = ?1 AND (?2 IS NULL OR id > ?2)
         ORDER BY id LIMIT 51",
    )?;
    let mut connections = statement
        .query_map(params![company, page.after], decode_connection)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_more = connections.len() > PAGE_SIZE;
    connections.truncate(PAGE_SIZE);
    let next_after = has_more
        .then(|| connections.last().map(|feed| feed.id.clone()))
        .flatten();
    Ok(ConnectionPage {
        connections,
        next_after,
    })
}

fn decode_item(row: &rusqlite::Row<'_>, currency: Currency) -> rusqlite::Result<Item> {
    let revision = row.get(5)?;
    let resolved_revision: Option<i64> = row.get(8)?;
    let amount_minor = row.get(3)?;
    let amount = SignedMinor::new(amount_minor).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })?;
    Ok(Item {
        id: row.get(0)?,
        date: row.get(1)?,
        description: row.get(2)?,
        amount,
        amount_minor,
        amount_display: Money::from_minor(i128::from(amount_minor), currency).to_string(),
        status: decode_parse(row, 4)?,
        revision,
        correction_required: resolved_revision.is_some_and(|resolved| resolved != revision),
        transaction_id: row.get(6)?,
        proposal_id: row.get(7)?,
        proposal_status: row.get(9)?,
        resolved_revision,
    })
}

pub(crate) fn item(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    feed: &Connection,
    id: &FeedItemId,
) -> Result<Item, CliError> {
    reader
        .connection()
        .query_row(
            "SELECT i.id, i.date, i.description, i.amount_minor, i.status, i.revision,
        COALESCE(i.transaction_id, p.transaction_id), i.proposal_id, i.resolved_revision, p.status
        FROM bank_feed_items i LEFT JOIN txn_proposals p ON p.id = i.proposal_id
        WHERE i.company_slug = ?1 AND i.connection_id = ?2 AND i.id = ?3",
            params![company, feed.id, id],
            |row| decode_item(row, feed.currency),
        )
        .optional()?
        .ok_or_else(|| CliError::NotFound(format!("bank feed item {id} not found")))
}

#[derive(Serialize)]
pub(crate) struct ItemPage {
    rows: Vec<Item>,
    next_after: Option<FeedItemId>,
}

pub(crate) fn list(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    feed: &Connection,
    page: &PageArgs,
) -> Result<ItemPage, CliError> {
    let mut statement = reader.connection().prepare_cached(
        "SELECT i.id, i.date, i.description, i.amount_minor, i.status, i.revision,
        COALESCE(i.transaction_id, p.transaction_id), i.proposal_id, i.resolved_revision, p.status
        FROM bank_feed_items i LEFT JOIN txn_proposals p ON p.id = i.proposal_id
        WHERE i.company_slug = ?1 AND i.connection_id = ?2 AND i.id > COALESCE(?3, '')
        ORDER BY i.id LIMIT 51",
    )?;
    let mut rows = statement
        .query_map(params![company, feed.id, page.after], |row| {
            decode_item(row, feed.currency)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let has_more = rows.len() > PAGE_SIZE;
    rows.truncate(PAGE_SIZE);
    let next_after = has_more
        .then(|| rows.last().map(|row| row.id.clone()))
        .flatten();
    Ok(ItemPage { rows, next_after })
}

pub(crate) fn poll(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    id: &FeedConnectionId,
) -> Result<Connection, CliError> {
    super::companies::Company::bind(db.read(), company.clone())?;
    let before = connection(db.read(), company, id)?;
    if !before.connected {
        return Err(FeedError::Disconnected.into());
    }
    let credentials = match db.plaid_credentials() {
        Some(source) => source.credentials(company, id)?,
        None => PlaidCredentials::from_environment()?,
    };
    let provider = provider::PlaidProvider::new(
        before.environment,
        before.provider_account.clone(),
        credentials,
    )?;
    let (cursor, delta) = provider::fetch_complete(&provider, before.cursor.as_ref())?;
    super::audit::bank_feed::commit_sync(db, actor, company, &before, &cursor, &delta)
}

pub(super) use model::FeedDelta as SyncDelta;
pub(super) use model::SyncCursor as Cursor;
pub(crate) use model::{FeedTransaction, ProviderTransactionKey};

/// One explicitly reviewed provider revision.
#[derive(Debug, Clone, clap::Args, Deserialize, Serialize, JsonSchema)]
pub struct ItemSelection {
    /// Bank feed connection ID.
    #[schemars(
        description = "Bank feed ID (feed_...) that staged the item, as listed by bank_feed_connections."
    )]
    pub feed: FeedConnectionId,
    /// Staged bank feed item ID.
    #[schemars(description = "Staged feed item ID (feeditem_...), as listed by bank_feed_list.")]
    pub item: FeedItemId,
    /// Exact item revision to post, propose or link.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    #[schemars(
        description = "Current revision of the staged item: the positive integer shown by bank_feed_list and bank_feed_review. The call is refused as stale if the item has changed since."
    )]
    pub revision: i64,
}

#[derive(Debug, Clone, clap::Args, Deserialize, Serialize, JsonSchema)]
pub struct PostArgs {
    #[command(flatten)]
    #[serde(flatten)]
    pub selection: ItemSelection,
    /// Offset account. If omitted, an active categorization rule must match.
    #[arg(long)]
    #[schemars(
        description = "Account code, from account_list, for the side of the posting opposite the bank account. When omitted, the suggested_account of the matching categorization rule is used, and the call fails if no active rule matches."
    )]
    pub contra: Option<String>,
    /// Explicitly create a distinct posting even though similar entries exist.
    #[arg(long)]
    #[serde(default)]
    #[schemars(
        description = "Set true to post even though bank_feed_review lists candidate_transactions that may already record this item. Defaults to false, which refuses the post while such candidates exist."
    )]
    pub confirm_new: bool,
}

#[derive(Debug, Clone, clap::Args, Deserialize, Serialize, JsonSchema)]
pub struct LinkArgs {
    #[command(flatten)]
    #[serde(flatten)]
    pub selection: ItemSelection,
    /// Existing posted transaction shown by review.
    #[arg(long)]
    #[schemars(
        description = "Transaction ID of the posted transaction that already records this item, taken from candidate_transactions in bank_feed_review."
    )]
    pub transaction: TransactionId,
}

#[derive(Debug, Serialize)]
pub(crate) struct Candidate {
    pub(crate) transaction: TransactionId,
    pub(crate) date: NaiveDate,
    pub(crate) description: String,
    pub(crate) already_linked: bool,
}

#[derive(Serialize)]
pub(crate) struct Review {
    pub(crate) item: Item,
    pub(crate) candidate_transactions: Vec<Candidate>,
    pub(crate) suggested_account: Option<String>,
    /// The rule that suggests the account; posting to it applies the rule's actions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) suggested_rule: Option<super::rules::RuleId>,
    /// Inactive rules that would have suggested an account first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) inactive_rules: Vec<super::rules::InactiveRuleNotice>,
    pub(crate) additional_candidates: bool,
    /// The suggesting rule, kept for posting.
    #[serde(skip)]
    pub(crate) rule: Option<super::rules::Rule>,
}

pub(crate) fn direction(amount: SignedMinor) -> beankeeper::types::DebitOrCredit {
    if amount.get() > 0 {
        beankeeper::types::DebitOrCredit::Debit
    } else {
        beankeeper::types::DebitOrCredit::Credit
    }
}

pub(crate) fn review(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    feed: &Connection,
    item: Item,
) -> Result<Review, CliError> {
    let candidates = candidate_transactions(reader, company, feed, &item, None)?;
    let scope = super::companies::Company::bind(reader, company.clone())?;
    let rules = super::rules::RuleBook::load(&scope)?;
    Ok(plan_feed_review(feed, item, candidates, &rules))
}

pub(crate) fn candidate_transactions(
    reader: ReadConn<'_>,
    company: &CompanySlug,
    feed: &Connection,
    item: &Item,
    target: Option<TransactionId>,
) -> Result<Vec<Candidate>, CliError> {
    let mut statement = reader.connection().prepare_cached(
        "SELECT t.id, t.date, t.description,
            EXISTS(SELECT 1 FROM bank_feed_items i LEFT JOIN txn_proposals p ON p.id = i.proposal_id
              WHERE i.connection_id = ?2 AND COALESCE(i.transaction_id, p.transaction_id) = t.id)
         FROM entries e JOIN transactions t ON t.id = e.transaction_id
         WHERE e.company_slug = ?1 AND e.account_code = ?3 AND t.currency = ?4
           AND t.posting_status = 'posted'
           AND (?7 IS NULL OR t.id = ?7)
           AND t.date BETWEEN date(?6, '-3 days') AND date(?6, '+3 days')
           AND NOT EXISTS(SELECT 1 FROM posting_reversals r WHERE r.company_slug = ?1
               AND (r.original_id = CAST(t.id AS TEXT) OR r.reversal_id = t.id))
         GROUP BY t.id, t.date, t.description
         HAVING SUM(CASE e.direction WHEN 'debit' THEN e.amount ELSE -e.amount END) = ?5
         ORDER BY t.date DESC, t.id DESC LIMIT 51",
    )?;
    let candidates = statement
        .query_map(
            params![
                company,
                feed.id,
                feed.account,
                feed.currency.code(),
                item.amount.get(),
                item.date,
                target
            ],
            |row| {
                Ok(Candidate {
                    transaction: row.get(0)?,
                    date: row.get(1)?,
                    description: row.get(2)?,
                    already_linked: row.get(3)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(candidates)
}

fn plan_feed_review(
    feed: &Connection,
    item: Item,
    mut candidates: Vec<Candidate>,
    rules: &super::rules::RuleBook,
) -> Review {
    let additional_candidates = candidates.len() > PAGE_SIZE;
    candidates.truncate(PAGE_SIZE);
    let amount =
        beankeeper::types::Money::from_minor(i128::from(item.amount.get()).abs(), feed.currency);
    let line =
        super::rules::LineFacts::bank_line(&item.description, direction(item.amount), amount)
            .with_bank_account(&feed.account);
    let firing = rules.fire(&line);
    let mut notices = super::rules::InactiveRuleNotices::default();
    notices.note(&firing);
    let rule = firing
        .rule
        .filter(|rule| rule.account_code().as_str() != feed.account)
        .cloned();
    Review {
        item,
        candidate_transactions: candidates,
        suggested_account: rule
            .as_ref()
            .map(|rule| rule.account_code().as_str().into()),
        suggested_rule: rule.as_ref().map(|rule| rule.id().clone()),
        inactive_rules: notices.finish(),
        additional_candidates,
        rule,
    }
}

pub(super) fn verify(reader: ReadConn<'_>) -> Result<(), CliError> {
    let foreign_source: bool = reader.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM bank_feed_items i
            LEFT JOIN transactions t ON t.id = i.transaction_id
            LEFT JOIN txn_proposals p ON p.id = i.proposal_id
            JOIN bank_feed_connections c ON c.id = i.connection_id
            JOIN accounts a ON a.company_slug = c.company_slug AND a.code = c.account_code
            WHERE a.type NOT IN ('asset', 'liability')
               OR (i.transaction_id IS NOT NULL AND (t.company_slug IS NOT i.company_slug
                   OR t.currency IS NOT c.currency OR t.posting_status <> 'posted'))
               OR (i.proposal_id IS NOT NULL AND (p.company_slug IS NOT i.company_slug
                   OR p.currency IS NOT c.currency))
         )",
        [],
        |row| row.get(0),
    )?;
    if foreign_source {
        return Err(CliError::Database(
            "bank feed resolution points outside its ledger scope".into(),
        ));
    }

    let mut statement = reader.prepare("SELECT id, company_slug FROM bank_feed_connections")?;
    let connections = statement.query_map([], |row| {
        Ok((
            row.get::<_, FeedConnectionId>(0)?,
            row.get::<_, CompanySlug>(1)?,
        ))
    })?;
    for entry in connections {
        let (id, company) = entry?;
        connection(reader, &company, &id)?;
    }
    let mut statement =
        reader.prepare("SELECT id, provider_key, pending_key FROM bank_feed_items")?;
    let items = statement.query_map([], |row| {
        let _: FeedItemId = row.get(0)?;
        let _: ProviderTransactionKey = decode_parse(row, 1)?;
        if let Some(key) = row.get::<_, Option<String>>(2)? {
            let _: ProviderTransactionKey = key.parse().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
        }
        Ok(())
    })?;
    for entry in items {
        entry?;
    }
    Ok(())
}
