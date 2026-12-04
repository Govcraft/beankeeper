//! Move one immutable posting line with an audited, balanced journal.

use std::{fmt, str::FromStr};

use beankeeper::{
    core::{JournalEntry, Transaction},
    types::{Account, AccountCode, Currency, DebitOrCredit, Entry, Money},
};
use chrono::NaiveDate;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{
    AuditAction, AuditChange, AuditEntity, AuditLinks, ReversalBlock, has_reconciled_entries,
    is_investment_trade,
    receipts::{ReceiptId, desktop_receipt_path},
    record_with_links,
    savepoint::AuditedTx,
    snapshot,
};
use crate::{
    commands::{
        reference::TransactionReference,
        txn::{MajorAmount, PostingDate},
    },
    db::{
        Actor, TransactionRow,
        amounts::PositiveMinorUnits,
        companies::{Company, CompanySlug},
        holds::EntryStatus,
        ids::{EntryId, TransactionId},
        periods,
        transactions::{
            self, ConflictStrategy, PostEntryParams, PostResult, PostTransactionParams,
        },
    },
    error::CliError,
};

/// A condition that prevents a posting line from being moved.
#[derive(Debug)]
pub enum RecategorizeBlock {
    /// A request must select the transaction by ID or by reference.
    TransactionSelector,
    /// The source transaction does not exist in this book.
    TransactionMissing,
    /// No source line matches the explicit entry or account selector.
    EntryMissing,
    /// A single source line could not be inferred.
    AmbiguousEntry,
    /// Any line or partial clearing on the transaction is reconciled.
    Reconciled,
    /// The transaction was reversed, is a reversal, or the selected line is an offset.
    ReversedOrCorrection,
    /// Pending holds and settlements carry separate lifecycle links.
    HoldOrSettlement,
    /// Investment entries require lot-aware corrections.
    InvestmentTrade,
    /// Source and destination must identify different accounts.
    SameAccount,
    /// The destination account does not exist in this book.
    DestinationMissing(AccountCode),
    /// The destination account is archived.
    DestinationArchived(AccountCode),
    /// A date earlier than the original would distort historical balances.
    BeforeOriginal(NaiveDate),
    /// An active move already offsets the selected source line.
    AlreadyMoved,
    /// A previous move was undone after the requested posting date.
    BeforePriorUndo(NaiveDate),
    /// The idempotency reference belongs to a different change.
    ReferenceConflict,
    /// A request must name exactly one of a destination account or a split.
    DestinationSelector,
    /// A split needs between two and [`MAX_SPLIT_LINES`] destination lines.
    SplitSize,
    /// A split line amount must be a nonzero decimal.
    SplitZeroAmount,
    /// A split sets tax categories per line instead of for the whole request.
    SplitTaxCategory,
    /// The split lines must net exactly to the source line.
    SplitUnbalanced {
        /// The source line amount, on its own side.
        expected: Money,
        /// The signed total of the split lines.
        actual: Money,
    },
}

impl fmt::Display for RecategorizeBlock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TransactionSelector => f.write_str("provide exactly one of id or reference"),
            Self::TransactionMissing => f.write_str("source transaction not found in this company"),
            Self::EntryMissing => f.write_str("source entry not found on the selected transaction and account"),
            Self::AmbiguousEntry => f.write_str("could not identify one source entry. Specify its entry ID, or an account with exactly one line on the transaction"),
            Self::Reconciled => f.write_str("the source transaction has a reconciled entry or clearing"),
            Self::ReversedOrCorrection => f.write_str("a reversed transaction, reversal, or recategorization offset cannot be moved. Choose a live destination entry instead"),
            Self::HoldOrSettlement => f.write_str("pending holds and hold settlements cannot be recategorized"),
            Self::InvestmentTrade => f.write_str("investment trades require a lot-aware correction"),
            Self::SameAccount => f.write_str("source and destination accounts must differ"),
            Self::DestinationMissing(code) => write!(f, "destination account '{code}' not found in this company"),
            Self::DestinationArchived(code) => write!(f, "destination account '{code}' is archived"),
            Self::BeforeOriginal(date) => write!(f, "recategorization date must be on or after the original date {date}"),
            Self::AlreadyMoved => f.write_str("this entry has an active recategorization. Move the correction's live destination entry, or undo its receipt before moving this entry again"),
            Self::BeforePriorUndo(date) => write!(f, "this entry was recategorized before. Choose a date on or after its last undo on {date}"),
            Self::ReferenceConflict => f.write_str("recategorization reference is already in use. For an exact retry, use the same request and conflict strategy 'skip'"),
            Self::DestinationSelector => f.write_str("provide exactly one of to_account or split"),
            Self::SplitSize => write!(f, "a split needs between 2 and {MAX_SPLIT_LINES} lines. Use to_account to move the whole line to one account"),
            Self::SplitZeroAmount => f.write_str("split line amounts must be nonzero"),
            Self::SplitTaxCategory => f.write_str("with split, set tax_category on each line instead of on the request"),
            Self::SplitUnbalanced { expected, actual } => write!(f, "split lines total {actual} but the source line is {expected}. Amounts are on the source line's side; use a negative amount for the opposite side"),
        }
    }
}

impl std::error::Error for RecategorizeBlock {}

impl From<RecategorizeBlock> for CliError {
    fn from(block: RecategorizeBlock) -> Self {
        Self::RecategorizeBlocked(block)
    }
}

/// Typed transport values before the cross-field selector is validated.
pub(crate) struct Input {
    pub id: Option<TransactionId>,
    pub reference: Option<TransactionReference>,
    pub from_account: Option<AccountCode>,
    pub entry_id: Option<EntryId>,
    pub to_account: Option<AccountCode>,
    pub split: Vec<SplitLine>,
    pub date: Option<PostingDate>,
    pub tax_category: Option<String>,
    pub description: Option<String>,
    pub posting_reference: Option<TransactionReference>,
    pub on_conflict: Option<ConflictStrategy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TransactionSelector {
    Id(TransactionId),
    Reference(TransactionReference),
}

impl TryFrom<(Option<TransactionId>, Option<TransactionReference>)> for TransactionSelector {
    type Error = RecategorizeBlock;

    fn try_from(
        selectors: (Option<TransactionId>, Option<TransactionReference>),
    ) -> Result<Self, Self::Error> {
        match selectors {
            (Some(id), None) => Ok(Self::Id(id)),
            (None, Some(reference)) => Ok(Self::Reference(reference)),
            _ => Err(RecategorizeBlock::TransactionSelector),
        }
    }
}

impl TransactionSelector {
    fn load(&self, company: &Company<'_>) -> Result<TransactionRow, CliError> {
        let id = match self {
            Self::Id(id) => *id,
            Self::Reference(reference) => {
                transactions::find_reference(company.read(), company.slug(), reference.as_str())?
                    .ok_or(RecategorizeBlock::TransactionMissing)?
            }
        };
        let row = transactions::find_transaction_row(company, id)?
            .ok_or(RecategorizeBlock::TransactionMissing)?;
        super::documents::guard_linked_posting(company, id)?;
        crate::db::inventory::protect_posting(company, id)?;
        super::disbursements::guard_posting(company.read(), id)?;
        Ok(row)
    }
}

/// The most destination lines one split may post.
pub const MAX_SPLIT_LINES: usize = 100;

/// A nonzero decimal in major units, signed relative to the source line's side.
///
/// A positive amount posts on the same side as the source line and a negative
/// amount posts on the opposite side, so a net deposit can be grossed up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitAmount(MajorAmount);

impl FromStr for SplitAmount {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let amount = value.parse::<MajorAmount>()?;
        if amount.sign() == std::cmp::Ordering::Equal {
            return Err(RecategorizeBlock::SplitZeroAmount.into());
        }
        Ok(Self(amount))
    }
}

impl fmt::Display for SplitAmount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for SplitAmount {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SplitAmount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl SplitAmount {
    fn signed_minor_units(&self, currency: Currency) -> Result<i64, CliError> {
        self.0.minor_units(currency)
    }
}

/// One requested destination line of a split.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitLine {
    account: AccountCode,
    amount: SplitAmount,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tax_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memo: Option<String>,
}

impl From<(AccountCode, SplitAmount, Option<String>, Option<String>)> for SplitLine {
    fn from(
        (account, amount, tax_category, memo): (
            AccountCode,
            SplitAmount,
            Option<String>,
            Option<String>,
        ),
    ) -> Self {
        let present = |text: Option<String>| text.filter(|text| !text.trim().is_empty());
        Self {
            account,
            amount,
            tax_category: present(tax_category),
            memo: present(memo),
        }
    }
}

/// Parse the CLI form `ACCOUNT:AMOUNT[:MEMO]`, the same shape `bk txn post` uses.
///
/// Everything after the second colon is the memo, verbatim, so a memo may
/// contain colons. Tax categories travel separately as [`SplitTax`] so that a
/// category such as `sched-c:1` round-trips exactly.
impl FromStr for SplitLine {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = |reason: String| {
            CliError::Usage(format!(
                "invalid split '{value}': {reason}. Expected ACCOUNT:AMOUNT[:MEMO]"
            ))
        };
        let (account, rest) = value
            .split_once(':')
            .ok_or_else(|| invalid("missing amount".into()))?;
        let (amount, memo) = rest.split_once(':').map_or((rest, None), |(amount, memo)| {
            (amount, Some(memo.to_owned()))
        });
        let account = account
            .parse::<AccountCode>()
            .map_err(|error| invalid(error.to_string()))?;
        Ok((account, amount.trim().parse()?, None, memo).into())
    }
}

/// A CLI tax category for every split line on one account, as `ACCOUNT=CATEGORY`.
///
/// This mirrors `bk txn post --tax`. Everything after the first `=` is the
/// category, verbatim, so canonical tags such as `sched-c:1` keep their colon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitTax {
    account: AccountCode,
    category: String,
}

impl FromStr for SplitTax {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = |reason: &str| {
            CliError::Usage(format!(
                "invalid --tax '{value}': {reason}. Expected ACCOUNT=CATEGORY"
            ))
        };
        let (account, category) = value
            .split_once('=')
            .ok_or_else(|| invalid("missing '='"))?;
        if category.trim().is_empty() {
            return Err(invalid("the category is empty"));
        }
        let account = account
            .parse::<AccountCode>()
            .map_err(|error| invalid(&error.to_string()))?;
        Ok(Self {
            account,
            category: category.to_owned(),
        })
    }
}

/// Apply CLI `--tax ACCOUNT=CATEGORY` values to the split lines they name.
///
/// A category tags every split line on its account, as `bk txn post --tax`
/// does. Naming an account twice, or an account with no split line, is refused
/// rather than guessed.
pub(crate) fn tag_split_lines(
    mut lines: Vec<SplitLine>,
    taxes: &[SplitTax],
) -> Result<Vec<SplitLine>, CliError> {
    for (index, tax) in taxes.iter().enumerate() {
        if taxes[..index]
            .iter()
            .any(|seen| seen.account == tax.account)
        {
            return Err(CliError::Usage(format!(
                "--tax names account {} more than once",
                tax.account
            )));
        }
        let mut tagged = false;
        for line in lines.iter_mut().filter(|line| line.account == tax.account) {
            line.tax_category = Some(tax.category.clone());
            tagged = true;
        }
        if !tagged {
            return Err(CliError::Usage(format!(
                "--tax names account {}, which has no --split line",
                tax.account
            )));
        }
    }
    Ok(lines)
}

/// Between two and [`MAX_SPLIT_LINES`] destination lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<SplitLine>", into = "Vec<SplitLine>")]
pub struct SplitLines(Vec<SplitLine>);

impl TryFrom<Vec<SplitLine>> for SplitLines {
    type Error = RecategorizeBlock;

    fn try_from(lines: Vec<SplitLine>) -> Result<Self, Self::Error> {
        if (2..=MAX_SPLIT_LINES).contains(&lines.len()) {
            Ok(Self(lines))
        } else {
            Err(RecategorizeBlock::SplitSize)
        }
    }
}

impl From<SplitLines> for Vec<SplitLine> {
    fn from(lines: SplitLines) -> Self {
        lines.0
    }
}

/// Where the source line goes: one account, or a split across several lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum Destination {
    Account { to_account: AccountCode },
    Split { split: SplitLines },
}

impl TryFrom<(Option<AccountCode>, Vec<SplitLine>)> for Destination {
    type Error = RecategorizeBlock;

    fn try_from(
        (to_account, split): (Option<AccountCode>, Vec<SplitLine>),
    ) -> Result<Self, Self::Error> {
        match (to_account, split.is_empty()) {
            (Some(to_account), true) => Ok(Self::Account { to_account }),
            (None, false) => Ok(Self::Split {
                split: split.try_into()?,
            }),
            _ => Err(RecategorizeBlock::DestinationSelector),
        }
    }
}

impl Destination {
    const fn account(&self) -> Option<&AccountCode> {
        match self {
            Self::Account { to_account } => Some(to_account),
            Self::Split { .. } => None,
        }
    }
}

/// Resolve each signed split amount to a side and a positive amount.
///
/// Positive amounts keep the source line's side. The signed total must equal
/// the source amount so the correcting journal balances against the offset.
fn split_sides(
    source: (DebitOrCredit, PositiveMinorUnits),
    signed: &[i64],
    currency: Currency,
) -> Result<Vec<(DebitOrCredit, PositiveMinorUnits)>, CliError> {
    let (direction, amount) = source;
    let total: i128 = signed.iter().copied().map(i128::from).sum();
    if total != i128::from(amount) {
        return Err(RecategorizeBlock::SplitUnbalanced {
            expected: Money::new(amount.into(), currency),
            actual: Money::from_minor(total, currency),
        }
        .into());
    }
    signed
        .iter()
        .map(|&value| {
            let side = if value > 0 {
                direction
            } else {
                direction.opposite()
            };
            let magnitude = value
                .checked_abs()
                .ok_or_else(|| CliError::Validation("split amount is too large".into()))?;
            Ok((side, PositiveMinorUnits::try_from(magnitude)?))
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Details {
    transaction: TransactionSelector,
    from_account: Option<AccountCode>,
    entry_id: Option<EntryId>,
    #[serde(flatten)]
    destination: Destination,
    date: Option<NaiveDate>,
    tax_category: Option<String>,
    description: Option<String>,
    reference: Option<TransactionReference>,
}

/// A validated request to recategorize one immutable posting line.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recategorization {
    details: Details,
    conflict: ConflictStrategy,
}

impl TryFrom<Input> for Recategorization {
    type Error = CliError;

    fn try_from(input: Input) -> Result<Self, Self::Error> {
        let destination = Destination::try_from((input.to_account, input.split))?;
        if matches!(destination, Destination::Split { .. }) && input.tax_category.is_some() {
            return Err(RecategorizeBlock::SplitTaxCategory.into());
        }
        Ok(Self {
            details: Details {
                transaction: (input.id, input.reference).try_into()?,
                from_account: input.from_account,
                entry_id: input.entry_id,
                destination,
                date: input.date.map(Into::into),
                tax_category: input.tax_category,
                description: input.description,
                reference: input.posting_reference,
            },
            conflict: input.on_conflict.unwrap_or_default(),
        })
    }
}

struct EffectiveDate(NaiveDate);

impl From<EffectiveDate> for NaiveDate {
    fn from(date: EffectiveDate) -> Self {
        date.0
    }
}

impl TryFrom<(Option<NaiveDate>, NaiveDate, MoveHistory)> for EffectiveDate {
    type Error = RecategorizeBlock;

    fn try_from(
        (requested, original, history): (Option<NaiveDate>, NaiveDate, MoveHistory),
    ) -> Result<Self, Self::Error> {
        let date = requested.unwrap_or(original);
        if date < original {
            return Err(RecategorizeBlock::BeforeOriginal(original));
        }
        match history {
            MoveHistory::Active => Err(RecategorizeBlock::AlreadyMoved),
            MoveHistory::UndoneOn(undo) if date < undo => {
                Err(RecategorizeBlock::BeforePriorUndo(undo))
            }
            _ => Ok(Self(date)),
        }
    }
}

struct SourceLine {
    id: EntryId,
    account: Account,
    direction: DebitOrCredit,
    amount: PositiveMinorUnits,
    memo: Option<String>,
    tax_category: Option<String>,
}

impl SourceLine {
    fn load(
        company: &Company<'_>,
        original: TransactionId,
        request: &Details,
    ) -> Result<Self, CliError> {
        let explicit = request.from_account.is_some() || request.entry_id.is_some();
        let offset = crate::db::recategorized::recategorization_offset(company, original)?;
        if offset.is_some() && request.entry_id == offset {
            return Err(RecategorizeBlock::ReversedOrCorrection.into());
        }
        let mut statement = company.read().prepare(
            "SELECT e.id, a.code, a.name, a.type, e.direction, e.amount, e.memo, e.tax_category
             FROM entries e JOIN accounts a ON a.company_slug = e.company_slug AND a.code = e.account_code
             WHERE e.company_slug = ?1 AND e.transaction_id = ?2
               AND (?3 IS NULL OR e.id = ?3) AND (?4 IS NULL OR a.code = ?4)
               AND (?5 OR (a.type NOT IN ('asset', 'liability') AND (?6 IS NULL OR a.code <> ?6)))
               AND (?7 IS NULL OR e.id <> ?7)
             ORDER BY e.id LIMIT 2",
        )?;
        let mut rows = statement.query(params![
            company.slug(),
            original,
            request.entry_id,
            request.from_account,
            explicit,
            request.destination.account(),
            offset,
        ])?;
        let Some(row) = rows.next()? else {
            return Err(if explicit {
                RecategorizeBlock::EntryMissing
            } else {
                RecategorizeBlock::AmbiguousEntry
            }
            .into());
        };
        let source = Self {
            id: row.get(0)?,
            account: Account::new(row.get(1)?, row.get::<_, String>(2)?, row.get(3)?),
            direction: row.get(4)?,
            amount: row.get(5)?,
            memo: row.get(6)?,
            tax_category: row.get(7)?,
        };
        if rows.next()?.is_some() {
            return Err(RecategorizeBlock::AmbiguousEntry.into());
        }
        Ok(source)
    }
}

/// The immutable line movement recorded on the receipt and available to agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Movement {
    entry_id: EntryId,
    from_account: AccountCode,
    #[serde(flatten)]
    destination: MovedTo,
    direction: DebitOrCredit,
    amount: PositiveMinorUnits,
    currency: Currency,
    date: NaiveDate,
}

/// The posted destination of a movement: one account, or the split lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum MovedTo {
    Account { to_account: AccountCode },
    Split { split: Vec<MovedLine> },
}

/// One posted split line with its resolved side and positive amount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct MovedLine {
    account: AccountCode,
    direction: DebitOrCredit,
    amount: PositiveMinorUnits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tax_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memo: Option<String>,
}

impl From<&Target> for MovedLine {
    fn from(target: &Target) -> Self {
        Self {
            account: target.account.code().clone(),
            direction: target.direction,
            amount: target.amount,
            tax_category: target.tax_category.clone(),
            memo: target.memo.clone(),
        }
    }
}

impl MovedTo {
    /// Destination account codes in request order, without repeats.
    fn accounts(&self) -> String {
        match self {
            Self::Account { to_account } => to_account.to_string(),
            Self::Split { split } => {
                let mut codes: Vec<&AccountCode> = Vec::with_capacity(split.len());
                for line in split {
                    if !codes.contains(&&line.account) {
                        codes.push(&line.account);
                    }
                }
                codes
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
    }
}

impl Movement {
    fn summary(&self, original: TransactionId) -> String {
        let amount = Money::new(self.amount.into(), self.currency);
        match &self.destination {
            MovedTo::Account { to_account } => format!(
                "Moved {amount} on transaction #{original} from account {} to account {to_account}.",
                self.from_account
            ),
            MovedTo::Split { split } => format!(
                "Split {amount} on transaction #{original} from account {} into {} lines on accounts {}.",
                self.from_account,
                split.len(),
                self.destination.accounts()
            ),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RecordedMove {
    movement: Movement,
    request: Details,
    source_reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    batch: Option<BatchTag>,
}

/// Membership of one move in a bulk recategorization undone as a unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct BatchTag {
    /// Shared by every move in the batch.
    pub(super) key: String,
    /// Zero-based position. The first move's receipt identifies the batch.
    pub(super) position: usize,
    /// Number of moves in the batch.
    pub(super) size: usize,
    /// The bulk request, recorded on the first move for exact retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) intent: Option<String>,
    /// The rule that chose this move and its planned actions, for `rule apply`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) rule: Option<super::rule_actions::RecordedRule>,
}

impl RecordedMove {
    pub(super) fn into_receipt(self) -> (Movement, Option<String>) {
        (self.movement, self.source_reference)
    }
}

struct ReadyMove {
    original: TransactionId,
    source_reference: Option<String>,
    movement: Movement,
    entries: Vec<PostEntryParams>,
    journal: Transaction,
}

impl ReadyMove {
    fn load(
        tx: &AuditedTx<'_>,
        company: &Company<'_>,
        request: &Details,
    ) -> Result<Self, CliError> {
        let original = request.transaction.load(company)?;
        if crate::db::fixed_assets::protects(tx.read(), company.slug(), original.id)? {
            return Err(CliError::Validation(
                "fixed asset movements cannot be recategorized as standalone transactions".into(),
            ));
        }
        if crate::db::expense_claims::protects(tx.read(), company.slug(), original.id)? {
            return Err(CliError::Validation(
                "expense claim journals require a claim correction".into(),
            ));
        }
        if super::payment_collection::protects(tx.read(), company.slug(), original.id)? {
            return Err(CliError::Validation(
                "Stripe collection journals require a verified provider correction".into(),
            ));
        }
        check_original(tx, company, &original)?;
        let source = SourceLine::load(company, original.id, request)?;
        super::projects::guard_project_entry(company, source.id)?;
        let accounts = MoveAccounts::load(company, source, request, original.currency)?;
        let history = MoveHistory::load(company, original.id, Some(accounts.source.id))?;
        let date = EffectiveDate::try_from((request.date, original.date, history))?;
        Self::build(original, accounts, date, request)
    }

    fn build(
        original: TransactionRow,
        accounts: MoveAccounts,
        date: EffectiveDate,
        request: &Details,
    ) -> Result<Self, CliError> {
        let MoveAccounts {
            source,
            destination,
            targets,
        } = accounts;
        let date = NaiveDate::from(date);
        let movement = Movement {
            entry_id: source.id,
            from_account: source.account.code().clone(),
            destination,
            direction: source.direction,
            amount: source.amount,
            currency: original.currency,
            date,
        };
        let description =
            MoveDescription::from((request.description.as_deref(), original.id, &movement));
        let offset = Target {
            account: source.account,
            direction: source.direction.opposite(),
            amount: source.amount,
            memo: source.memo,
            tax_category: source.tax_category,
        };
        let mut journal = JournalEntry::new(date, description.0, original.currency);
        let mut entries = Vec::with_capacity(targets.len() + 1);
        for target in std::iter::once(offset).chain(targets) {
            entries.push(PostEntryParams {
                account_code: target.account.code().to_string(),
                direction: target.direction,
                amount: target.amount,
                memo: target.memo.clone(),
                tax_category: target.tax_category.clone(),
            });
            journal = journal.entry(target.into_entry(original.currency)?)?;
        }
        let journal = journal.post()?;
        Ok(Self {
            original: original.id,
            source_reference: original.reference,
            movement,
            entries,
            journal,
        })
    }

    fn post(
        self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &CompanySlug,
        request: &Recategorization,
        batch: Option<BatchTag>,
    ) -> Result<Applied, CliError> {
        let reference = request
            .details
            .reference
            .as_ref()
            .map(TransactionReference::as_str);
        let params = PostTransactionParams {
            company_slug: company,
            description: self.journal.description(),
            metadata: None,
            currency: self.movement.currency,
            date: self.movement.date,
            entries: &self.entries,
            correlate: None,
            reference,
            on_conflict: ConflictStrategy::Error,
            actor,
        };
        let posting = RecategorizationPosting {
            tx,
            params,
            journal: &self.journal,
        };
        let PostResult::Created(id) = transactions::post_recategorization(&posting)? else {
            return Err(CliError::Database(
                "recategorization posting unexpectedly skipped".into(),
            ));
        };
        let recorded = RecordedMove {
            movement: self.movement,
            request: request.details.clone(),
            source_reference: self.source_reference,
            batch,
        };
        record_with_links(
            tx.connection(),
            actor,
            AuditChange {
                company_slug: Some(company),
                entity: AuditEntity::Transaction,
                entity_id: &self.original.to_string(),
                action: AuditAction::Recategorize,
                snapshots: (None, Some(&snapshot(&recorded))),
            },
            AuditLinks::Posting(id),
        )?;
        let receipt_id = tx.connection().last_insert_rowid().try_into()?;
        Ok(Applied::new(
            self.original,
            id,
            receipt_id,
            recorded.movement,
        ))
    }
}

struct MoveDescription(String);

impl From<(Option<&str>, TransactionId, &Movement)> for MoveDescription {
    fn from((override_text, original, movement): (Option<&str>, TransactionId, &Movement)) -> Self {
        Self(override_text.map_or_else(
            || {
                format!(
                    "Recategorize #{original}: {} -> {}",
                    movement.from_account,
                    movement.destination.accounts()
                )
            },
            str::to_owned,
        ))
    }
}

fn make_entry(
    account: Account,
    amount: Money,
    direction: DebitOrCredit,
    memo: Option<&str>,
    tax: Option<&str>,
) -> Result<Entry, CliError> {
    let entry = match memo {
        Some(memo) => Entry::with_memo(account, amount, direction, memo)?,
        None => Entry::new(account, amount, direction)?,
    };
    Ok(match tax {
        Some(tax) => entry.with_tax_category(tax),
        None => entry,
    })
}

/// One line of the correcting journal.
struct Target {
    account: Account,
    direction: DebitOrCredit,
    amount: PositiveMinorUnits,
    memo: Option<String>,
    tax_category: Option<String>,
}

impl Target {
    fn into_entry(self, currency: Currency) -> Result<Entry, CliError> {
        make_entry(
            self.account,
            Money::new(self.amount.into(), currency),
            self.direction,
            self.memo.as_deref(),
            self.tax_category.as_deref(),
        )
    }
}

struct MoveAccounts {
    source: SourceLine,
    destination: MovedTo,
    targets: Vec<Target>,
}

impl MoveAccounts {
    fn load(
        company: &Company<'_>,
        source: SourceLine,
        request: &Details,
        currency: Currency,
    ) -> Result<Self, CliError> {
        match &request.destination {
            Destination::Account { to_account } => {
                if source.account.code() == to_account {
                    return Err(RecategorizeBlock::SameAccount.into());
                }
                let (account, _) = active_destination(company, to_account)?;
                let target = Target {
                    account,
                    direction: source.direction,
                    amount: source.amount,
                    memo: source.memo.clone(),
                    tax_category: request
                        .tax_category
                        .clone()
                        .or_else(|| source.tax_category.clone()),
                };
                Ok(Self {
                    source,
                    destination: MovedTo::Account {
                        to_account: to_account.clone(),
                    },
                    targets: vec![target],
                })
            }
            Destination::Split { split } => {
                let lines = &split.0;
                if lines
                    .iter()
                    .all(|line| &line.account == source.account.code())
                {
                    return Err(RecategorizeBlock::SameAccount.into());
                }
                let signed = lines
                    .iter()
                    .map(|line| line.amount.signed_minor_units(currency))
                    .collect::<Result<Vec<_>, _>>()?;
                let sides = split_sides((source.direction, source.amount), &signed, currency)?;
                let targets = lines
                    .iter()
                    .zip(sides)
                    .map(|(line, (direction, amount))| {
                        let (account, default_tax) = active_destination(company, &line.account)?;
                        Ok(Target {
                            account,
                            direction,
                            amount,
                            memo: line.memo.clone().or_else(|| source.memo.clone()),
                            tax_category: split_line_tax(line, &source, default_tax),
                        })
                    })
                    .collect::<Result<Vec<_>, CliError>>()?;
                Ok(Self {
                    source,
                    destination: MovedTo::Split {
                        split: targets.iter().map(MovedLine::from).collect(),
                    },
                    targets,
                })
            }
        }
    }
}

/// The tax category a split line posts with when the request names none.
///
/// A line kept on the source account inherits the source line's category, as a
/// single-destination move does, so the offset and the retained amount net in
/// the same category. Lines on other accounts fall back to the account default.
fn split_line_tax(
    line: &SplitLine,
    source: &SourceLine,
    default_tax: Option<String>,
) -> Option<String> {
    line.tax_category.clone().or_else(|| {
        if &line.account == source.account.code() {
            source.tax_category.clone()
        } else {
            default_tax
        }
    })
}

/// Load an active destination account and its default tax category.
fn active_destination(
    company: &Company<'_>,
    code: &AccountCode,
) -> Result<(Account, Option<String>), CliError> {
    let (name, account_type, archived, default_tax) = company
        .read()
        .query_row(
            "SELECT name, type, archived, default_tax_category
             FROM accounts WHERE company_slug = ?1 AND code = ?2",
            params![company.slug(), code],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| RecategorizeBlock::DestinationMissing(code.clone()))?;
    if archived {
        return Err(RecategorizeBlock::DestinationArchived(code.clone()).into());
    }
    Ok((Account::new(code.clone(), name, account_type), default_tax))
}

/// A balanced move and its posting metadata sealed inside the authorized write scope.
pub(in crate::db) struct RecategorizationPosting<'a> {
    tx: &'a AuditedTx<'a>,
    params: PostTransactionParams<'a>,
    journal: &'a Transaction,
}

impl RecategorizationPosting<'_> {
    pub(in crate::db) fn parts(
        &self,
    ) -> (&AuditedTx<'_>, &PostTransactionParams<'_>, &Transaction) {
        (self.tx, &self.params, self.journal)
    }
}

fn check_original(
    tx: &AuditedTx<'_>,
    company: &Company<'_>,
    original: &TransactionRow,
) -> Result<(), CliError> {
    let id = original.id;
    if original.status() == EntryStatus::Pending || original.settlement().is_some() {
        return Err(RecategorizeBlock::HoldOrSettlement.into());
    }
    if is_investment_trade(tx.connection(), id)? {
        return Err(RecategorizeBlock::InvestmentTrade.into());
    }
    if has_reconciled_entries(tx.connection(), id)? {
        return Err(RecategorizeBlock::Reconciled.into());
    }
    let reversed: bool = company.read().query_row(
        "SELECT EXISTS(SELECT 1 FROM posting_reversals
         WHERE company_slug = ?1 AND (original_id = CAST(?2 AS TEXT) OR reversal_id = ?2))",
        params![company.slug(), id],
        |row| row.get(0),
    )?;
    if reversed {
        return Err(RecategorizeBlock::ReversedOrCorrection.into());
    }
    Ok(())
}

pub(super) enum MoveHistory {
    None,
    Active,
    UndoneOn(NaiveDate),
}

impl MoveHistory {
    pub(super) fn check_reversal(
        self,
        original: TransactionId,
        date: NaiveDate,
    ) -> Result<(), CliError> {
        let block = match self {
            Self::Active => ReversalBlock::HasRecategorization(original),
            Self::UndoneOn(undo) if date < undo => ReversalBlock::BeforeRecategorizationUndo(undo),
            _ => return Ok(()),
        };
        Err(CliError::ReversalBlocked(block))
    }

    pub(super) fn load(
        company: &Company<'_>,
        original: TransactionId,
        entry: Option<EntryId>,
    ) -> Result<Self, CliError> {
        let latest = company
            .read()
            .query_row(
                &format!(
                    "SELECT reversal.date FROM {audit} event
             LEFT JOIN posting_reversals r ON r.company_slug = event.company_slug
                AND r.original_id = CAST(event.related_posting AS TEXT)
             LEFT JOIN transactions reversal ON reversal.id = r.reversal_id
             WHERE event.company_slug = ?1 AND event.entity_id = CAST(?2 AS TEXT)
               AND event.action = 'recategorize'
               AND (?3 IS NULL OR json_extract(event.after, '$.movement.entry_id') = ?3)
             ORDER BY reversal.date IS NOT NULL, reversal.date DESC LIMIT 1",
                    audit = company.read().bookkeeping_audit()
                ),
                params![company.slug(), original, entry],
                |row| row.get::<_, Option<NaiveDate>>(0),
            )
            .optional()?;
        Ok(match latest {
            None => Self::None,
            Some(None) => Self::Active,
            Some(Some(date)) => Self::UndoneOn(date),
        })
    }
}

/// The posted movement, its audit receipt, and the Desktop receipt path.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Applied {
    original_id: TransactionId,
    id: TransactionId,
    receipt_id: ReceiptId,
    skipped: bool,
    #[serde(flatten)]
    movement: Movement,
    summary: String,
}

/// The requested destination and posting details shared by each line of a batch.
#[derive(Clone)]
pub(super) struct LineMove {
    pub(super) to_account: AccountCode,
    pub(super) date: Option<NaiveDate>,
    pub(super) tax_category: Option<String>,
    pub(super) description: Option<String>,
    pub(super) reference: Option<TransactionReference>,
}

/// A recorded move in a bulk recategorization.
pub(super) struct BatchMember {
    pub(super) applied: Applied,
    pub(super) tag: BatchTag,
}

/// Load the batch member recorded for a recategorization posting, if any.
pub(super) fn batch_member_at(
    company: &Company<'_>,
    posting: TransactionId,
) -> Result<Option<BatchMember>, CliError> {
    let reader = company.read();
    reader
        .query_row(
            &format!(
                "SELECT id, CAST(entity_id AS INTEGER), after FROM {audit}
                 WHERE company_slug = ?1 AND action = 'recategorize' AND related_posting = ?2",
                audit = reader.bookkeeping_audit()
            ),
            params![company.slug(), posting],
            |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, String>(2)?)),
        )
        .optional()?
        .map(|(receipt, original, raw)| decode_member(receipt, original, posting, &raw))
        .transpose()
        .map(Option::flatten)
}

/// Load every move of a batch in posting order.
pub(super) fn batch_members(
    company: &Company<'_>,
    key: &str,
) -> Result<Vec<BatchMember>, CliError> {
    let reader = company.read();
    let mut statement = reader.prepare(&format!(
        "SELECT id, CAST(entity_id AS INTEGER), related_posting, after FROM {audit}
         WHERE company_slug = ?1 AND action = 'recategorize'
           AND json_extract(after, '$.batch.key') = ?2
         ORDER BY id",
        audit = reader.bookkeeping_audit()
    ))?;
    let rows = statement.query_map(params![company.slug(), key], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })?;
    let mut members = Vec::new();
    for row in rows {
        let (receipt, original, posting, raw): (ReceiptId, TransactionId, TransactionId, String) =
            row?;
        if let Some(member) = decode_member(receipt, original, posting, &raw)? {
            members.push(member);
        }
    }
    Ok(members)
}

/// The first receipt of a batch and the receipt and posting of each move.
pub(super) struct BatchPostings {
    pub(super) lead: ReceiptId,
    pub(super) members: Vec<(ReceiptId, TransactionId)>,
    /// Counterparty links a `rule apply` batch planned, with the receipt of
    /// the move each belongs to.
    pub(super) rule_links: Vec<(
        TransactionId,
        crate::db::counterparties::CounterpartyId,
        ReceiptId,
    )>,
}

/// The receipts and postings of the batch that contains a recategorization receipt.
pub(super) fn batch_postings(
    company: &Company<'_>,
    receipt: ReceiptId,
) -> Result<Option<BatchPostings>, CliError> {
    let reader = company.read();
    let key: Option<String> = reader
        .query_row(
            &format!(
                "SELECT json_extract(after, '$.batch.key') FROM {audit}
                 WHERE company_slug = ?1 AND id = ?2 AND action = 'recategorize'",
                audit = reader.bookkeeping_audit()
            ),
            params![company.slug(), receipt],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(key) = key else {
        return Ok(None);
    };
    let members = batch_members(company, &key)?;
    let Some(lead) = members.first().map(|member| member.applied.receipt_id) else {
        return Ok(None);
    };
    Ok(Some(BatchPostings {
        lead,
        members: members
            .iter()
            .map(|member| (member.applied.receipt_id, member.applied.id))
            .collect(),
        rule_links: members
            .iter()
            .filter_map(|member| {
                let party = member.tag.rule.as_ref()?.set_counterparty.clone()?;
                Some((member.applied.original_id, party, member.applied.receipt_id))
            })
            .collect(),
    }))
}

fn decode_member(
    receipt: ReceiptId,
    original: TransactionId,
    posting: TransactionId,
    raw: &str,
) -> Result<Option<BatchMember>, CliError> {
    let recorded: RecordedMove = serde_json::from_str(raw).map_err(|error| {
        CliError::Database(format!(
            "invalid recategorization receipt #{receipt}: {error}"
        ))
    })?;
    Ok(recorded.batch.map(|tag| BatchMember {
        applied: Applied::new(original, posting, receipt, recorded.movement),
        tag,
    }))
}

impl Applied {
    /// The new posting that moved the line.
    pub(super) const fn posting(&self) -> TransactionId {
        self.id
    }

    /// The transaction whose line moved.
    pub(super) const fn original(&self) -> TransactionId {
        self.original_id
    }

    /// The moved line's entry, source account, side, amount and currency.
    pub(super) const fn moved_line(
        &self,
    ) -> (
        EntryId,
        &AccountCode,
        DebitOrCredit,
        PositiveMinorUnits,
        Currency,
    ) {
        (
            self.movement.entry_id,
            &self.movement.from_account,
            self.movement.direction,
            self.movement.amount,
            self.movement.currency,
        )
    }

    pub(super) fn into_retry(self) -> Self {
        self.retry()
    }

    fn new(
        original: TransactionId,
        posting: TransactionId,
        receipt: ReceiptId,
        movement: Movement,
    ) -> Self {
        Self {
            original_id: original,
            id: posting,
            receipt_id: receipt,
            skipped: false,
            summary: movement.summary(original),
            movement,
        }
    }

    pub(crate) fn summary(&self) -> &str {
        &self.summary
    }

    pub(crate) const fn receipt(&self) -> ReceiptId {
        self.receipt_id
    }

    pub(crate) fn desktop_path(&self, company: &CompanySlug) -> String {
        desktop_receipt_path(company, self.receipt_id)
    }

    fn retry(mut self) -> Self {
        self.skipped = true;
        self
    }
}

impl Recategorization {
    pub(super) fn same_intent(&self, other: &Self) -> bool {
        self.details == other.details
    }

    fn existing(&self, company: &Company<'_>) -> Result<Option<Applied>, CliError> {
        let Some(reference) = &self.details.reference else {
            return Ok(None);
        };
        let Some(posting) =
            transactions::find_reference(company.read(), company.slug(), reference.as_str())?
        else {
            return Ok(None);
        };
        if self.conflict == ConflictStrategy::Error {
            return Err(RecategorizeBlock::ReferenceConflict.into());
        }
        let (receipt, original, raw): (ReceiptId, TransactionId, String) = company
            .read()
            .query_row(
                &format!(
                    "SELECT id, CAST(entity_id AS INTEGER), after FROM {audit}
             WHERE company_slug = ?1 AND action = 'recategorize' AND related_posting = ?2",
                    audit = company.read().bookkeeping_audit()
                ),
                params![company.slug(), posting],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or(RecategorizeBlock::ReferenceConflict)?;
        let recorded: RecordedMove = serde_json::from_str(&raw).map_err(|error| {
            CliError::Database(format!(
                "invalid recategorization receipt #{receipt}: {error}"
            ))
        })?;
        if recorded.request != self.details {
            return Err(RecategorizeBlock::ReferenceConflict.into());
        }
        Ok(Some(
            Applied::new(original, posting, receipt, recorded.movement).retry(),
        ))
    }

    pub(super) fn apply(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
    ) -> Result<Applied, CliError> {
        if let Some(applied) = self.existing(company)? {
            return Ok(applied);
        }
        ReadyMove::load(tx, company, &self.details)?.post(tx, actor, company.slug(), self, None)
    }

    /// One line of a bulk recategorization, selected by transaction and entry ID.
    pub(super) fn line(
        transaction: TransactionId,
        entry: EntryId,
        from_account: AccountCode,
        change: LineMove,
    ) -> Self {
        Self {
            details: Details {
                transaction: TransactionSelector::Id(transaction),
                from_account: Some(from_account),
                entry_id: Some(entry),
                destination: Destination::Account {
                    to_account: change.to_account,
                },
                date: change.date,
                tax_category: change.tax_category,
                description: change.description,
                reference: change.reference,
            },
            conflict: ConflictStrategy::Error,
        }
    }

    /// Post this move exactly as the single form does, tagged as a batch member.
    pub(super) fn apply_in_batch(
        &self,
        tx: &AuditedTx<'_>,
        actor: &Actor,
        company: &Company<'_>,
        batch: BatchTag,
    ) -> Result<Applied, CliError> {
        ReadyMove::load(tx, company, &self.details)?.post(
            tx,
            actor,
            company.slug(),
            self,
            Some(batch),
        )
    }

    pub(super) fn preview(
        &self,
        tx: &AuditedTx<'_>,
        company: &Company<'_>,
    ) -> Result<Option<Applied>, CliError> {
        if let Some(applied) = self.existing(company)? {
            return Ok(Some(applied));
        }
        let ready = ReadyMove::load(tx, company, &self.details)?;
        periods::check_open_date(tx.read(), company.slug(), ready.movement.date)?;
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn line(value: &str) -> Result<SplitLine, CliError> {
        value.parse()
    }

    fn minor(value: i64) -> Result<PositiveMinorUnits, CliError> {
        value.try_into()
    }

    #[test]
    fn single_destination_receipts_keep_their_stored_shape() -> TestResult {
        // Byte-for-byte the text a single-destination move stored before splits existed.
        let text = concat!(
            r#"{"movement":{"entry_id":5,"from_account":"4000","to_account":"4100","#,
            r#""direction":"credit","amount":1250,"currency":"USD","date":"2026-03-01"},"#,
            r#""request":{"transaction":{"id":1},"from_account":null,"entry_id":null,"#,
            r#""to_account":"4100","date":null,"tax_category":"new-tax","description":null,"#,
            r#""reference":"category-fix"},"source_reference":"original-category"}"#
        );
        let recorded: RecordedMove = serde_json::from_str(text)?;
        assert_eq!(
            recorded.request.destination,
            Destination::Account {
                to_account: "4100".parse()?
            }
        );
        assert_eq!(serde_json::to_string(&recorded)?, text);
        Ok(())
    }

    #[test]
    fn split_receipts_round_trip_with_resolved_lines() -> TestResult {
        let lines = vec![line("4100:100")?, line("6100:-5:Processor fee")?];
        let split: SplitLines = tag_split_lines(lines, &["6100=fees".parse()?])?.try_into()?;
        let details = Details {
            transaction: TransactionSelector::Reference("payout-1".parse()?),
            from_account: None,
            entry_id: None,
            destination: Destination::Split { split },
            date: None,
            tax_category: None,
            description: None,
            reference: Some("split-1".parse()?),
        };
        let movement = Movement {
            entry_id: 9.try_into()?,
            from_account: "4000".parse()?,
            destination: MovedTo::Split {
                split: vec![
                    MovedLine {
                        account: "4100".parse()?,
                        direction: DebitOrCredit::Credit,
                        amount: minor(10_000)?,
                        tax_category: None,
                        memo: None,
                    },
                    MovedLine {
                        account: "6100".parse()?,
                        direction: DebitOrCredit::Debit,
                        amount: minor(500)?,
                        tax_category: Some("fees".into()),
                        memo: Some("Processor fee".into()),
                    },
                ],
            },
            direction: DebitOrCredit::Credit,
            amount: minor(9_500)?,
            currency: Currency::USD,
            date: NaiveDate::from_ymd_opt(2026, 3, 1).ok_or("date")?,
        };
        let recorded = RecordedMove {
            movement,
            request: details,
            source_reference: None,
            batch: None,
        };
        let value = serde_json::to_value(&recorded)?;
        assert_eq!(
            value["request"]["split"],
            json!([
                {"account": "4100", "amount": "100"},
                {"account": "6100", "amount": "-5", "tax_category": "fees", "memo": "Processor fee"}
            ])
        );
        assert!(value["request"].get("to_account").is_none());
        assert_eq!(value["movement"]["split"][1]["direction"], "debit");
        assert_eq!(value["movement"]["split"][1]["amount"], 500);
        let decoded: RecordedMove = serde_json::from_value(value)?;
        assert_eq!(decoded, recorded);
        assert_eq!(
            decoded.movement.summary(7.try_into()?),
            "Split USD 95.00 on transaction #7 from account 4000 into 2 lines on accounts 4100, 6100."
        );
        Ok(())
    }

    #[test]
    fn split_lines_parse_the_cli_form() -> TestResult {
        let parsed = line("6100:-2.90:Fees: card:visa")?;
        assert_eq!(parsed.account, "6100".parse()?);
        assert_eq!(parsed.amount.to_string(), "-2.90");
        assert_eq!(parsed.tax_category, None);
        assert_eq!(parsed.memo.as_deref(), Some("Fees: card:visa"));
        assert_eq!(line("6100:-2.90:")?.memo, None);
        assert_eq!(
            line("4100:+1")?.amount.signed_minor_units(Currency::USD)?,
            100
        );
        assert!(matches!(
            line("4100:0.00"),
            Err(CliError::RecategorizeBlocked(
                RecategorizeBlock::SplitZeroAmount
            ))
        ));
        assert!(line("4100").is_err());
        assert!(line("4100:abc").is_err());
        assert!(line(":12.50").is_err());
        Ok(())
    }

    #[test]
    fn split_tax_categories_keep_colons_and_tag_every_line_on_their_account() -> TestResult {
        let tax: SplitTax = "4000=sched-c:1".parse()?;
        assert_eq!(tax.category, "sched-c:1");
        let equals: SplitTax = "6100=a=b: c".parse()?;
        assert_eq!(equals.category, "a=b: c");
        let lines = vec![
            line("4000:60:Kept: retained")?,
            line("6100:30")?,
            line("6100:10:Second: fee")?,
        ];
        let tagged = tag_split_lines(lines, &[tax, "6100=sched-c:24b".parse()?])?;
        let summary: Vec<_> = tagged
            .iter()
            .map(|line| (line.tax_category.as_deref(), line.memo.as_deref()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (Some("sched-c:1"), Some("Kept: retained")),
                (Some("sched-c:24b"), None),
                (Some("sched-c:24b"), Some("Second: fee")),
            ]
        );
        for malformed in ["4000", "4000=", "4000=  ", "=sched-c:1"] {
            assert!(
                malformed.parse::<SplitTax>().is_err(),
                "{malformed} was accepted"
            );
        }
        let twice = tag_split_lines(
            vec![line("4000:1")?, line("6100:1")?],
            &["4000=a".parse()?, "4000=b".parse()?],
        );
        assert!(twice.is_err_and(|error| error.to_string().contains("more than once")));
        let stray = tag_split_lines(vec![line("4000:1")?, line("6100:1")?], &["4100=a".parse()?]);
        assert!(stray.is_err_and(|error| error.to_string().contains("no --split line")));
        Ok(())
    }

    #[test]
    fn a_request_names_exactly_one_destination_form() -> TestResult {
        let lines =
            || -> Result<Vec<SplitLine>, CliError> { Ok(vec![line("4100:1")?, line("4200:1")?]) };
        let account: AccountCode = "4100".parse()?;
        assert!(matches!(
            Destination::try_from((Some(account.clone()), Vec::new())),
            Ok(Destination::Account { .. })
        ));
        assert!(matches!(
            Destination::try_from((None, lines()?)),
            Ok(Destination::Split { .. })
        ));
        for selector in [(Some(account), lines()?), (None, Vec::new())] {
            assert!(matches!(
                Destination::try_from(selector),
                Err(RecategorizeBlock::DestinationSelector)
            ));
        }
        assert!(matches!(
            Destination::try_from((None, vec![line("4100:1")?])),
            Err(RecategorizeBlock::SplitSize)
        ));
        let too_many = vec![line("4100:1")?; MAX_SPLIT_LINES + 1];
        assert!(matches!(
            Destination::try_from((None, too_many)),
            Err(RecategorizeBlock::SplitSize)
        ));
        Ok(())
    }

    #[test]
    fn split_sides_follow_the_source_and_must_net_to_it() -> TestResult {
        let source = (DebitOrCredit::Credit, minor(8_500)?);
        let sides = split_sides(source, &[10_000, -500, -1_000], Currency::USD)?;
        assert_eq!(
            sides,
            vec![
                (DebitOrCredit::Credit, minor(10_000)?),
                (DebitOrCredit::Debit, minor(500)?),
                (DebitOrCredit::Debit, minor(1_000)?),
            ]
        );
        let Err(CliError::RecategorizeBlocked(block)) =
            split_sides(source, &[10_000, -500], Currency::USD)
        else {
            return Err("unbalanced split was accepted".into());
        };
        assert_eq!(
            block.to_string(),
            "split lines total USD 95.00 but the source line is USD 85.00. Amounts are on the source line's side; use a negative amount for the opposite side"
        );
        Ok(())
    }
}
