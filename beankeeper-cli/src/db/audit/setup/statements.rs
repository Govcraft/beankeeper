//! Read-only preparation of one bank statement in a live setup generation.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Take};

use base64::{Engine as _, prelude::BASE64_STANDARD};
use beankeeper::core::{JournalEntry, Transaction};
use beankeeper::types::{
    Account, AccountCode, AccountType, Currency, DebitOrCredit, Entry, PositiveMoney, Sha256Hex,
};
use rusqlite::{OptionalExtension, params};
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

use super::{ActiveSession, Generation};
use crate::commands::{
    pdf_statement,
    reference::TransactionReference,
    statement_source::{self, SourceRow},
    txn_import::{CsvMapping, read_csv_statement, read_pdf_statement},
};
use crate::db::{
    accounts,
    amounts::PositiveMinorUnits,
    companies::CompanySlug,
    holds::{
        HoldMatchOptions,
        matching::{BankLine, PayeeKey},
    },
    ids::TransactionId,
    periods, rules,
};
use crate::error::CliError;

pub(crate) const MAX_CONTENT_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_ROWS: usize = 5_000;

pub(crate) struct StatementContent {
    body: StatementBody,
    hash: Sha256Hex,
}

enum StatementBody {
    Text(Box<str>),
    Pdf(Box<[u8]>),
}

impl StatementContent {
    pub(crate) fn read(reader: impl Read) -> Result<Self, CliError> {
        let mut reader: Take<_> = reader.take((MAX_CONTENT_BYTES + 1) as u64);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        if bytes.starts_with(pdf_statement::SIGNATURE) {
            return Self::pdf(bytes);
        }
        String::from_utf8(bytes)
            .map_err(|_| CliError::Validation("statement content must be UTF-8".into()))?
            .try_into()
    }

    fn pdf(bytes: Vec<u8>) -> Result<Self, CliError> {
        require_bounded_content(bytes.len())?;
        Ok(Self {
            hash: Sha256Hex::from_digest(Sha256::digest(&bytes).into()),
            body: StatementBody::Pdf(bytes.into_boxed_slice()),
        })
    }

    /// The PDF itself, decoding inline content sent as Base64.
    fn into_pdf(self) -> Result<Self, CliError> {
        match &self.body {
            StatementBody::Pdf(_) => Ok(self),
            StatementBody::Text(text) => BASE64_STANDARD
                .decode(text.split_whitespace().collect::<String>())
                .ok()
                .filter(|bytes| bytes.starts_with(pdf_statement::SIGNATURE))
                .ok_or_else(|| {
                    CliError::Validation(
                        "PDF statement content must be a PDF file, encoded as Base64 when sent inline"
                            .into(),
                    )
                })
                .and_then(Self::pdf),
        }
    }

    fn text(&self) -> Result<&str, CliError> {
        match &self.body {
            StatementBody::Text(text) => Ok(text),
            StatementBody::Pdf(_) => Err(CliError::Validation(
                "the statement is a PDF; set its format to pdf".into(),
            )),
        }
    }

    #[cfg(test)]
    pub(crate) const fn hash(&self) -> &Sha256Hex {
        &self.hash
    }
}

impl TryFrom<String> for StatementContent {
    type Error = CliError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        require_bounded_content(text.len())?;
        if text.trim().is_empty() {
            return Err(CliError::Validation("statement content is empty".into()));
        }
        Ok(Self {
            hash: Sha256Hex::from_digest(Sha256::digest(text.as_bytes()).into()),
            body: StatementBody::Text(text.into_boxed_str()),
        })
    }
}

impl<'de> Deserialize<'de> for StatementContent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .try_into()
            .map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for StatementContent {
    fn schema_name() -> Cow<'static, str> {
        "StatementContent".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_CONTENT_BYTES,
            "description": "Full text of the CSV or OFX statement file as a UTF-8 string, or a PDF statement encoded as Base64, at most 1048576 bytes."
        })
    }
}

fn require_bounded_content(len: usize) -> Result<(), CliError> {
    if len > MAX_CONTENT_BYTES {
        return Err(CliError::Validation(format!(
            "statement content exceeds {MAX_CONTENT_BYTES} bytes"
        )));
    }
    Ok(())
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
#[schemars(
    description = "Format of the statement: `csv`, `ofx`, or `pdf`. Send `ofx` for a QFX file."
)]
/// Format of the bank statement approved for import.
pub enum StatementFormat {
    Csv,
    #[value(alias = "qfx")]
    #[serde(alias = "qfx")]
    Ofx,
    Pdf,
}

pub(crate) enum StatementSource {
    Csv {
        content: StatementContent,
        mapping: CsvMapping,
    },
    Ofx(StatementContent),
    Pdf {
        content: StatementContent,
        mapping: CsvMapping,
    },
}

impl TryFrom<(StatementFormat, StatementContent, Option<CsvMapping>)> for StatementSource {
    type Error = CliError;

    fn try_from(
        (format, content, csv): (StatementFormat, StatementContent, Option<CsvMapping>),
    ) -> Result<Self, Self::Error> {
        match (format, csv) {
            (StatementFormat::Ofx, Some(_)) => Err(CliError::Validation(
                "CSV field mapping is only valid for CSV and PDF statements".into(),
            )),
            (format, csv) => (format, content, csv.unwrap_or_default()).try_into(),
        }
    }
}

impl TryFrom<(StatementFormat, StatementContent, CsvMapping)> for StatementSource {
    type Error = CliError;

    fn try_from(
        (format, content, mapping): (StatementFormat, StatementContent, CsvMapping),
    ) -> Result<Self, Self::Error> {
        Ok(match format {
            StatementFormat::Csv => Self::Csv { content, mapping },
            StatementFormat::Ofx => Self::Ofx(content),
            StatementFormat::Pdf => Self::Pdf {
                content: content.into_pdf()?,
                mapping,
            },
        })
    }
}

impl StatementSource {
    fn format(&self) -> StatementFormat {
        match self {
            Self::Csv { .. } => StatementFormat::Csv,
            Self::Ofx(_) => StatementFormat::Ofx,
            Self::Pdf { .. } => StatementFormat::Pdf,
        }
    }

    fn content(&self) -> &StatementContent {
        match self {
            Self::Csv { content, .. } | Self::Ofx(content) | Self::Pdf { content, .. } => content,
        }
    }

    fn decode(
        &self,
        request: &StatementInput,
        bank: AccountType,
    ) -> Result<Vec<SourceRow>, CliError> {
        match self {
            Self::Csv { content, mapping } => read_csv_statement(
                content.text()?,
                mapping,
                request.currency,
                request.accounts.bank.as_str(),
                request.accounts.suspense.as_str(),
                MAX_ROWS,
            ),
            Self::Ofx(content) => {
                statement_source::read_ofx(content.text()?, request.currency, MAX_ROWS)
            }
            Self::Pdf { content, mapping } => {
                let StatementBody::Pdf(bytes) = &content.body else {
                    return Err(CliError::Validation("the statement is not a PDF".into()));
                };
                read_pdf_statement(
                    bytes,
                    mapping,
                    request.currency,
                    (request.accounts.bank.as_str(), bank),
                    request.accounts.suspense.as_str(),
                    MAX_ROWS,
                )
            }
        }
    }
}

/// Distinct bank and suspense account codes for a statement.
pub(crate) struct StatementAccounts {
    bank: AccountCode,
    suspense: AccountCode,
}

impl TryFrom<(AccountCode, AccountCode)> for StatementAccounts {
    type Error = CliError;

    fn try_from((bank, suspense): (AccountCode, AccountCode)) -> Result<Self, Self::Error> {
        if bank == suspense {
            return Err(CliError::Validation(
                "statement bank and suspense accounts must differ".into(),
            ));
        }
        Ok(Self { bank, suspense })
    }
}

/// A statement and its independent bank and suspense accounts in one book.
pub struct StatementRequest {
    pub(crate) generation: Generation,
    pub(crate) input: StatementInput,
}

/// In-memory statement content with distinct, typed account codes.
pub struct StatementInput {
    pub(crate) company: CompanySlug,
    pub(crate) accounts: StatementAccounts,
    pub(crate) currency: Currency,
    pub(crate) source: StatementSource,
}

impl StatementRequest {
    /// Company identified by the statement.
    #[must_use]
    pub const fn company(&self) -> &CompanySlug {
        self.input.company()
    }
}

impl StatementInput {
    /// The book to which the statement belongs.
    #[must_use]
    pub const fn company(&self) -> &CompanySlug {
        &self.company
    }

    /// Hash only caller-controlled inputs, independent of mutable ledger rules and defaults.
    pub(crate) fn fingerprint(&self) -> Result<Sha256Hex, CliError> {
        #[derive(Serialize)]
        struct Input<'a> {
            company: &'a str,
            bank: &'a str,
            suspense: &'a str,
            currency: &'static str,
            format: StatementFormat,
            content_hash: &'a str,
            mapping: Option<&'a CsvMapping>,
        }
        let input = Input {
            company: self.company.as_str(),
            bank: self.accounts.bank.as_str(),
            suspense: self.accounts.suspense.as_str(),
            currency: self.currency.code(),
            format: self.source.format(),
            content_hash: self.source.content().hash.as_str(),
            mapping: match &self.source {
                StatementSource::Csv { mapping, .. } | StatementSource::Pdf { mapping, .. } => {
                    Some(mapping)
                }
                StatementSource::Ofx(_) => None,
            },
        };
        let bytes = serde_json::to_vec(&input)
            .map_err(|error| CliError::General(format!("statement fingerprint failed: {error}")))?;
        Ok(Sha256Hex::from_digest(Sha256::digest(bytes).into()))
    }
}

/// A live statement import and its typed pending-hold matching policy.
pub struct StatementImport {
    pub(crate) input: StatementInput,
    pub(crate) matching: HoldMatchOptions,
}

impl StatementImport {
    /// The book to which the statement belongs.
    #[must_use]
    pub const fn company(&self) -> &CompanySlug {
        self.input.company()
    }
}

pub(super) struct StatementPreview {
    pub(super) company: CompanySlug,
    pub(super) bank: AccountCode,
    pub(super) suspense: AccountCode,
    pub(super) currency: Currency,
    pub(super) format: StatementFormat,
    pub(super) content_hash: Sha256Hex,
    pub(super) rows: Vec<PreparedRow>,
    /// Inactive rules that would have categorized rows first.
    pub(super) inactive_rules: Vec<rules::InactiveRuleNotice>,
}

pub(super) struct PreparedRow {
    pub(super) reference: TransactionReference,
    pub(super) journal: Transaction,
    pub(super) existing_transaction: Option<TransactionId>,
    payee: Option<PayeeKey>,
    bank_direction: DebitOrCredit,
    bank_amount: PositiveMinorUnits,
    /// The rule that chose the contra account.
    pub(super) rule: Option<rules::Rule>,
}

impl PreparedRow {
    /// The side of the contra line, opposite the bank line.
    pub(super) const fn contra_direction(&self) -> DebitOrCredit {
        match self.bank_direction {
            DebitOrCredit::Debit => DebitOrCredit::Credit,
            DebitOrCredit::Credit => DebitOrCredit::Debit,
        }
    }
}

impl PreparedRow {
    pub(super) fn bank_line<'a>(&'a self, bank: &'a AccountCode) -> BankLine<'a> {
        BankLine {
            reference: &self.reference,
            description: self.journal.description(),
            payee: self.payee.as_ref(),
            date: self.journal.date(),
            currency: self.journal.currency(),
            bank: bank.as_str(),
            tagged_account: rules::statement_tag(self.journal.description()),
            direction: self.bank_direction,
            amount: self.bank_amount,
            metadata: self.journal.metadata(),
        }
    }
}

pub(super) fn prepare_in_session(
    session: &ActiveSession<'_>,
    request: &StatementRequest,
) -> Result<StatementPreview, CliError> {
    if session.session().generation != request.generation {
        return Err(CliError::Forbidden(
            "setup credential is not active for this generation".into(),
        ));
    }
    prepare(session.read(), &request.input)
}

pub(super) fn prepare(
    conn: crate::db::connection::ReadConn<'_>,
    request: &StatementInput,
) -> Result<StatementPreview, CliError> {
    let company = &request.company;
    let scope = crate::db::companies::Company::bind(conn, company.clone())?;
    let bank_code = request.accounts.bank.as_str();
    let suspense_code = request.accounts.suspense.as_str();
    let bank = StatementAccount::load(&scope, bank_code)?;
    if !matches!(
        bank.account.account_type(),
        AccountType::Asset | AccountType::Liability
    ) {
        return Err(CliError::Validation(
            "statement bank account must be an asset or liability".into(),
        ));
    }
    let suspense = StatementAccount::load(&scope, suspense_code)?;
    let rules = rules::RuleBook::load(&scope)?;
    let mut notices = rules::InactiveRuleNotices::default();
    let mut tags = rules::StatementAccountTags::default();
    let sources = request
        .source
        .decode(request, bank.account.account_type())?;
    if sources.is_empty() {
        return Err(CliError::Validation(
            "statement contains no nonzero transactions".into(),
        ));
    }

    let mut refs = HashSet::with_capacity(sources.len());
    let mut contra_accounts = HashMap::from([(suspense_code.to_owned(), suspense)]);
    let mut rows = Vec::with_capacity(sources.len());
    let mut prior_posting = conn
        .prepare_cached("SELECT id FROM transactions WHERE company_slug = ?1 AND reference = ?2")?;
    for source in sources {
        if !refs.insert(source.reference.clone()) {
            return Err(CliError::Validation(format!(
                "duplicate statement reference '{}'",
                source.reference
            )));
        }
        if source.description.trim().is_empty() {
            return Err(CliError::Validation(format!(
                "statement row '{}' has an empty description",
                source.reference
            )));
        }
        let line = rules::LineFacts::bank_line(
            &source.description,
            source.bank_direction,
            source.amount.money(),
        );
        let (contra_code, firing) = rules
            .statement_contra_account(&scope, &line, bank_code, suspense_code, &mut tags)
            .map_err(|error| match error {
                CliError::Validation(message) => {
                    CliError::Validation(format!("statement row '{}': {message}", source.reference))
                }
                other => other,
            })?;
        notices.note(&firing);
        let rule = firing.rule.cloned();
        let contra = match contra_accounts.entry(contra_code) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let account = StatementAccount::load(&scope, entry.key())?;
                entry.insert(account)
            }
        };
        let existing_transaction = prior_posting
            .query_row(params![company, source.reference.as_str()], |row| {
                row.get(0)
            })
            .optional()?;
        let mut row = prepare_row(&bank, contra, source, existing_transaction)?;
        row.rule = rule;
        rows.push(row);
    }
    if let Some(first_new_date) = rows
        .iter()
        .filter(|row| row.existing_transaction.is_none())
        .map(|row| row.journal.date())
        .min()
    {
        periods::ensure_open(conn, company, first_new_date)?;
    }

    Ok(StatementPreview {
        company: request.company.clone(),
        bank: request.accounts.bank.clone(),
        suspense: request.accounts.suspense.clone(),
        currency: request.currency,
        format: request.source.format(),
        content_hash: request.source.content().hash.clone(),
        rows,
        inactive_rules: notices.finish(),
    })
}

struct StatementAccount {
    account: Account,
    tax_category: Option<String>,
}

impl StatementAccount {
    fn load(company: &crate::db::companies::Company<'_>, code: &str) -> Result<Self, CliError> {
        let row = accounts::get_active_account(company, code)?;
        Ok(Self {
            account: accounts::row_to_account(&row)?,
            tax_category: row.default_tax_category,
        })
    }

    fn entry(&self, amount: PositiveMoney, direction: DebitOrCredit) -> Result<Entry, CliError> {
        let entry = Entry::new(self.account.clone(), amount.money(), direction)?;
        Ok(match &self.tax_category {
            Some(category) => entry.with_tax_category(category),
            None => entry,
        })
    }
}

fn prepare_row(
    bank: &StatementAccount,
    contra: &StatementAccount,
    row: SourceRow,
    existing_transaction: Option<TransactionId>,
) -> Result<PreparedRow, CliError> {
    let mut journal = JournalEntry::new(row.date, row.description, row.amount.money().currency());
    if let Some(metadata) = row.metadata {
        journal = journal.with_metadata(metadata);
    }
    let mut entries = [
        bank.entry(row.amount, row.bank_direction)?,
        contra.entry(row.amount, row.bank_direction.opposite())?,
    ];
    if row.bank_direction.is_credit() {
        entries.swap(0, 1);
    }
    for entry in entries {
        journal = journal.entry(entry)?;
    }
    Ok(PreparedRow {
        reference: row.reference,
        journal: journal.post()?,
        existing_transaction,
        payee: row.payee,
        bank_direction: row.bank_direction,
        bank_amount: row.amount.money().amount().try_into()?,
        rule: None,
    })
}
