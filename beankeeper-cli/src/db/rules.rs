//! Persisted, company-scoped bank categorization rules.
//!
//! A rule describes a bank line with one or more conditions and fires when
//! all of them hold. When it fires, it routes the line to an account and can
//! also link a counterparty and attribute a project.

use std::{collections::HashMap, fmt, str::FromStr, sync::Arc};

use beankeeper::types::{AccountCode, AccountType, Currency, DebitOrCredit, Money};
use mti::prelude::{MagicTypeId, MagicTypeIdExt, V7};
use rusqlite::{OptionalExtension, Row, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, ser::SerializeMap};

pub use super::audit::{amend_rule, create_rule};
use super::{
    accounts,
    companies::{Company, CompanySlug},
    connection::ReadConn,
    counterparties::{self, CounterpartyId},
    projects::{self, ProjectId},
    schema::{rules_store_conditions, rules_store_statement_conditions},
    transactions::TransactionValueFilter,
};
use crate::{error::CliError, output::amounts::MoneyField};

/// A categorization rule's globally unique `TypeID`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleId(MagicTypeId);

impl RuleId {
    pub(crate) fn generate() -> Self {
        Self("rule".create_type_id::<V7>())
    }
}

impl Serialize for RuleId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for RuleId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for RuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for RuleId {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let id = MagicTypeId::from_str(value)
            .map_err(|e| CliError::Validation(format!("invalid rule ID: {e}")))?;
        if id.prefix_str().as_deref() != Ok("rule") {
            return Err(CliError::Validation(
                "rule ID must have prefix 'rule'".into(),
            ));
        }
        Ok(Self(id))
    }
}

/// A nonempty, trimmed literal substring, normalized with Unicode lowercase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct DescriptionPattern(String);

impl FromStr for DescriptionPattern {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim();
        if value.is_empty() {
            return Err(CliError::Validation(
                "rule contains pattern must not be empty".into(),
            ));
        }
        Ok(Self(value.to_lowercase()))
    }
}

impl fmt::Display for DescriptionPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A compiled, case-insensitive Rust regular expression for a description.
#[derive(Debug, Clone)]
pub struct DescriptionRegex(Arc<regex::Regex>);

impl DescriptionRegex {
    fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for DescriptionRegex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_str().fmt(f)
    }
}

impl PartialEq for DescriptionRegex {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for DescriptionRegex {}

impl Serialize for DescriptionRegex {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl FromStr for DescriptionRegex {
    type Err = CliError;

    fn from_str(pattern: &str) -> Result<Self, Self::Err> {
        if pattern.trim().is_empty() || pattern.len() > 512 {
            return Err(CliError::Validation(
                "rule description_regex must be nonblank and at most 512 bytes".into(),
            ));
        }
        regex::RegexBuilder::new(pattern)
            .case_insensitive(true)
            .size_limit(256 * 1024)
            .build()
            .map(Arc::new)
            .map(Self)
            .map_err(|error| CliError::Validation(format!("rule description_regex: {error}")))
    }
}

/// Rule precedence as an integer. When several rules match a line, the rule
/// with the highest priority applies; ties go to the earlier rule. Defaults
/// to 0.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(transparent)]
pub struct RulePriority(i32);

impl From<i32> for RulePriority {
    fn from(value: i32) -> Self {
        Self(value)
    }
}

impl From<RulePriority> for i32 {
    fn from(priority: RulePriority) -> Self {
        priority.0
    }
}

impl FromStr for RulePriority {
    type Err = std::num::ParseIntError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value.parse::<i32>().map(Self::from)
    }
}

impl fmt::Display for RulePriority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Which way money moved through the bank or card account.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, clap::ValueEnum,
)]
#[serde(rename_all = "lowercase")]
#[schemars(
    description = "Which way money moved through the bank or card account: `inflow` (money arrived) or `outflow` (money left)."
)]
pub enum Flow {
    /// Money arrived: the bank line is a debit and the categorized line a credit.
    Inflow,
    /// Money left: the bank line is a credit and the categorized line a debit.
    Outflow,
}

impl Flow {
    /// The flow of a bank or card line on the given side.
    #[must_use]
    pub const fn of_bank(direction: DebitOrCredit) -> Self {
        match direction {
            DebitOrCredit::Debit => Self::Inflow,
            DebitOrCredit::Credit => Self::Outflow,
        }
    }

    /// The flow of the line that a rule categorizes, opposite the bank line.
    #[must_use]
    pub const fn of_contra(direction: DebitOrCredit) -> Self {
        match direction {
            DebitOrCredit::Debit => Self::Outflow,
            DebitOrCredit::Credit => Self::Inflow,
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Inflow => "inflow",
            Self::Outflow => "outflow",
        }
    }
}

impl FromStr for Flow {
    type Err = CliError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "inflow" => Ok(Self::Inflow),
            "outflow" => Ok(Self::Outflow),
            other => Err(CliError::Validation(format!(
                "rule direction must be inflow or outflow, not '{other}'"
            ))),
        }
    }
}

/// The amount condition of a rule: one currency with exact or exclusive bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleAmount(TransactionValueFilter);

impl RuleAmount {
    /// Wrap bounds that compare a positive line amount.
    ///
    /// # Errors
    /// Returns a validation error for a currency without a bound, or a negative bound.
    pub fn new(filter: TransactionValueFilter) -> Result<Self, CliError> {
        let (_, gt, lt, eq) = filter.parts();
        if gt.is_none() && lt.is_none() && eq.is_none() {
            return Err(CliError::Validation(
                "a rule currency applies only with an amount condition".into(),
            ));
        }
        if [gt, lt, eq].into_iter().flatten().any(|bound| bound < 0) {
            return Err(CliError::Validation(
                "rule amounts compare the positive line amount; use direction for inflow or outflow"
                    .into(),
            ));
        }
        Ok(Self(filter))
    }

    /// The currency the line must use.
    #[must_use]
    pub fn currency(&self) -> Currency {
        self.0.parts().0
    }

    fn admits(&self, amount: Money) -> bool {
        self.0.admits(amount)
    }
}

impl Serialize for RuleAmount {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (currency, gt, lt, eq) = self.0.parts();
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("currency", currency.code())?;
        for (key, bound) in [("amount_eq", eq), ("amount_gt", gt), ("amount_lt", lt)] {
            if let Some(minor) = bound {
                MoneyField::from_minor(key, minor, currency).write_to(&mut map)?;
            }
        }
        map.end()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct BankAccountCondition {
    #[serde(serialize_with = "serialize_account")]
    bank_account: AccountCode,
}

impl BankAccountCondition {
    fn as_str(&self) -> &str {
        self.bank_account.as_str()
    }
}

/// What a bank line must look like for a rule to fire. All conditions must hold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleConditions {
    #[serde(skip_serializing_if = "Option::is_none")]
    contains: Option<DescriptionPattern>,
    #[serde(skip_serializing_if = "Option::is_none")]
    direction: Option<Flow>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    amount: Option<RuleAmount>,
    #[serde(skip_serializing_if = "Option::is_none")]
    counterparty: Option<CounterpartyId>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    bank_account: Option<BankAccountCondition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description_regex: Option<DescriptionRegex>,
}

impl RuleConditions {
    /// Combine conditions. A rule needs at least one.
    ///
    /// # Errors
    /// Returns a validation error when every condition is absent.
    pub fn new(
        contains: Option<DescriptionPattern>,
        direction: Option<Flow>,
        amount: Option<RuleAmount>,
        counterparty: Option<CounterpartyId>,
    ) -> Result<Self, CliError> {
        Self::with_statement_conditions(contains, direction, amount, counterparty, None, None)
    }

    /// Combine rule conditions, including constraints on the statement account and description.
    ///
    /// # Errors
    /// Returns a validation error when every condition is absent.
    pub fn with_statement_conditions(
        contains: Option<DescriptionPattern>,
        direction: Option<Flow>,
        amount: Option<RuleAmount>,
        counterparty: Option<CounterpartyId>,
        bank_account: Option<AccountCode>,
        description_regex: Option<DescriptionRegex>,
    ) -> Result<Self, CliError> {
        if contains.is_none()
            && direction.is_none()
            && amount.is_none()
            && counterparty.is_none()
            && bank_account.is_none()
            && description_regex.is_none()
        {
            return Err(CliError::Validation(
                "a rule needs at least one condition: contains, direction, amount, counterparty, bank_account or description_regex"
                    .into(),
            ));
        }
        Ok(Self {
            contains,
            direction,
            amount,
            counterparty,
            bank_account: bank_account.map(|bank_account| BankAccountCondition { bank_account }),
            description_regex,
        })
    }

    /// Whether every condition holds for the line. A condition on a fact the
    /// caller did not supply does not hold.
    fn admits(&self, line: &LineFacts<'_>, party_name: Option<&str>) -> bool {
        let description = || line.description.to_lowercase();
        self.bank_account
            .as_ref()
            .is_none_or(|account| line.bank_account == Some(account.as_str()))
            && self
                .contains
                .as_ref()
                .is_none_or(|pattern| description().contains(&pattern.0))
            && self
                .description_regex
                .as_ref()
                .is_none_or(|pattern| pattern.0.is_match(line.description))
            && self
                .direction
                .is_none_or(|direction| line.direction == Some(direction))
            && self
                .amount
                .as_ref()
                .is_none_or(|amount| line.amount.is_some_and(|money| amount.admits(money)))
            && self
                .counterparty
                .as_ref()
                .is_none_or(|party| match line.counterparty {
                    Some(linked) => linked == party,
                    None => {
                        party_name.is_some_and(|name| name_in_description(name, line.description))
                    }
                })
    }
}

/// The fewest letters or digits that at least one word of a counterparty name
/// needs for the name to match by name.
///
/// Names with no such word, such as "BP", "3M" or "AT&T", match only through a
/// counterparty link.
pub const MIN_NAME_MATCH_CHARS: usize = 3;

/// Split text into words: runs of letters and digits, compared without case
/// or accents.
///
/// The text is decomposed (Unicode NFKD), combining marks are dropped and the
/// rest is lowercased, so "Café Ñandú" gives `cafe`, `nandu`.
fn name_tokens(text: &str) -> Vec<String> {
    use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

    let folded: String = text
        .nfkd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase();
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether a counterparty name can ever match a description by name.
///
/// It can when at least one of its words has [`MIN_NAME_MATCH_CHARS`] or more
/// letters or digits.
#[must_use]
pub fn name_can_match(name: &str) -> bool {
    name_tokens(name)
        .iter()
        .any(|token| token.chars().count() >= MIN_NAME_MATCH_CHARS)
}

/// Whether a counterparty name appears in a description as whole words.
///
/// Both sides are split into words of letters and digits and compared without
/// case or accents. Every word of the name must appear as a whole word of the
/// description, together and in the same order, and the name must have at
/// least one word of [`MIN_NAME_MATCH_CHARS`] or more letters or digits. So
/// "Globex" matches "POS GLOBEX CORP" and "globex.com" but not "GLOBEXX",
/// "Café Ñandú" matches "CAFE NANDU MERIDA", and "AT&T" (`at`, `t`) never
/// matches by name.
#[must_use]
pub fn name_in_description(name: &str, description: &str) -> bool {
    if !name_can_match(name) {
        return false;
    }
    let wanted = name_tokens(name);
    let words = name_tokens(description);
    words
        .windows(wanted.len())
        .any(|window| window == wanted.as_slice())
}

/// What a rule does when it fires.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleActions {
    #[serde(rename = "account_code", serialize_with = "serialize_account")]
    account: AccountCode,
    #[serde(skip_serializing_if = "Option::is_none")]
    set_counterparty: Option<CounterpartyId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    set_project: Option<ProjectId>,
}

impl RuleActions {
    /// Route the line to an account, optionally linking a counterparty and a project.
    #[must_use]
    pub const fn new(
        account: AccountCode,
        set_counterparty: Option<CounterpartyId>,
        set_project: Option<ProjectId>,
    ) -> Self {
        Self {
            account,
            set_counterparty,
            set_project,
        }
    }
}

/// The validated terms shared by rule creation and amendment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuleTerms {
    #[serde(flatten)]
    conditions: RuleConditions,
    #[serde(flatten)]
    actions: RuleActions,
    priority: RulePriority,
}

impl RuleTerms {
    /// Combine conditions, actions and an optional priority, which defaults to zero.
    #[must_use]
    pub fn new(
        conditions: RuleConditions,
        actions: RuleActions,
        priority: Option<RulePriority>,
    ) -> Self {
        Self {
            conditions,
            actions,
            priority: priority.unwrap_or_default(),
        }
    }
}

impl From<(DescriptionPattern, AccountCode, Option<RulePriority>)> for RuleTerms {
    fn from(
        (contains, account_code, priority): (DescriptionPattern, AccountCode, Option<RulePriority>),
    ) -> Self {
        Self::new(
            RuleConditions {
                contains: Some(contains),
                direction: None,
                amount: None,
                counterparty: None,
                bank_account: None,
                description_regex: None,
            },
            RuleActions::new(account_code, None, None),
            priority,
        )
    }
}

/// A rule that replaces the suspense side of a bank import's posting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Rule {
    id: RuleId,
    company_slug: CompanySlug,
    #[serde(flatten)]
    terms: RuleTerms,
    #[serde(skip_serializing_if = "Option::is_none")]
    supersedes: Option<RuleId>,
    /// The name of the counterparty condition, matched in unlinked descriptions.
    #[serde(skip)]
    party_name: Option<String>,
}

fn serialize_account<S: serde::Serializer>(
    account: &AccountCode,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(account.as_ref())
}

impl Rule {
    pub(super) fn new(
        company: &Company<'_>,
        terms: RuleTerms,
        supersedes: Option<RuleId>,
    ) -> Result<Self, CliError> {
        let account = accounts::get_active_account(company, terms.actions.account.as_str())?;
        if let Some(source) = &terms.conditions.bank_account {
            if source.bank_account == terms.actions.account {
                return Err(CliError::Validation(
                    "rule bank_account and destination account must differ".into(),
                ));
            }
            let bank = accounts::get_active_account(company, source.as_str())?;
            if !matches!(
                bank.account_type,
                AccountType::Asset | AccountType::Liability
            ) {
                return Err(CliError::Validation(format!(
                    "rule bank_account '{}' must be an asset or liability account",
                    source.as_str()
                )));
            }
        }
        let party_name = terms
            .conditions
            .counterparty
            .as_ref()
            .map(|id| counterparties::find_counterparty(company, id))
            .transpose()?
            .map(|party| party.name().as_str().to_owned());
        if let Some(id) = &terms.actions.set_counterparty {
            counterparties::find_counterparty(company, id)?.require_active()?;
        }
        if let Some(id) = &terms.actions.set_project {
            let project = projects::find_project(company, id)?;
            project.require_active()?;
            if !matches!(
                account.account_type,
                AccountType::Expense | AccountType::Revenue
            ) {
                return Err(CliError::Validation(
                    "a rule can set a project only when its account is a revenue or expense account"
                        .into(),
                ));
            }
            if let Some(amount) = &terms.conditions.amount
                && amount.currency() != project.terms.currency
            {
                return Err(CliError::Validation(
                    "the rule amount currency must match the project currency".into(),
                ));
            }
        }
        Ok(Self {
            id: RuleId::generate(),
            company_slug: company.slug().clone(),
            terms,
            supersedes,
            party_name,
        })
    }

    /// A rule with these terms that is not stored anywhere.
    #[cfg(test)]
    pub(crate) fn fixture(terms: RuleTerms) -> Result<Self, CliError> {
        Ok(Self {
            id: RuleId::generate(),
            company_slug: "acme".parse()?,
            terms,
            supersedes: None,
            party_name: None,
        })
    }

    /// The ID to use for later changes to this active rule.
    #[must_use]
    pub fn id(&self) -> &RuleId {
        &self.id
    }

    /// The literal description condition, if the rule has one.
    #[must_use]
    pub fn contains(&self) -> Option<&DescriptionPattern> {
        self.terms.conditions.contains.as_ref()
    }

    /// The direction condition, if the rule has one.
    #[must_use]
    pub fn direction(&self) -> Option<Flow> {
        self.terms.conditions.direction
    }

    /// The amount condition, if the rule has one.
    #[must_use]
    pub fn amount(&self) -> Option<&RuleAmount> {
        self.terms.conditions.amount.as_ref()
    }

    /// The counterparty condition, if the rule has one.
    #[must_use]
    pub fn counterparty(&self) -> Option<&CounterpartyId> {
        self.terms.conditions.counterparty.as_ref()
    }

    /// The destination account.
    #[must_use]
    pub fn account_code(&self) -> &AccountCode {
        &self.terms.actions.account
    }

    /// The counterparty linked to the categorized transaction, if any.
    #[must_use]
    pub fn set_counterparty(&self) -> Option<&CounterpartyId> {
        self.terms.actions.set_counterparty.as_ref()
    }

    /// The project that receives the categorized line, if any.
    #[must_use]
    pub fn set_project(&self) -> Option<&ProjectId> {
        self.terms.actions.set_project.as_ref()
    }

    /// Whether the rule links a counterparty or attributes a project.
    #[must_use]
    pub fn has_actions(&self) -> bool {
        self.set_counterparty().is_some() || self.set_project().is_some()
    }

    /// Higher priorities win. Equal priorities sort by ascending rule ID.
    #[must_use]
    pub fn priority(&self) -> RulePriority {
        self.terms.priority
    }

    /// The prior version when this rule was created by amendment.
    #[must_use]
    pub fn supersedes(&self) -> Option<&RuleId> {
        self.supersedes.as_ref()
    }

    /// Every condition of the rule in plain words, joined with `; `.
    #[must_use]
    pub fn describe_conditions(&self) -> String {
        let conditions = &self.terms.conditions;
        let mut parts = Vec::new();
        if let Some(pattern) = &conditions.contains {
            parts.push(format!("contains {:?}", pattern.0));
        }
        if let Some(pattern) = &conditions.description_regex {
            parts.push(format!("description matches {:?}", pattern.as_str()));
        }
        if let Some(account) = &conditions.bank_account {
            parts.push(format!("bank account {}", account.as_str()));
        }
        if let Some(direction) = conditions.direction {
            parts.push(direction.as_str().to_owned());
        }
        if let Some(amount) = &conditions.amount {
            let (currency, gt, lt, eq) = amount.0.parts();
            let money = |minor: i64| Money::from_minor(i128::from(minor), currency);
            for (symbol, bound) in [("=", eq), (">", gt), ("<", lt)] {
                if let Some(minor) = bound {
                    parts.push(format!("amount {symbol} {}", money(minor)));
                }
            }
        }
        if let Some(party) = &conditions.counterparty {
            parts.push(match &self.party_name {
                Some(name) => format!("counterparty {name} ({party})"),
                None => format!("counterparty {party}"),
            });
        }
        parts.join("; ")
    }

    /// The rule's link and project actions in plain words, joined with `; `.
    #[must_use]
    pub fn describe_actions(&self) -> String {
        let mut parts = Vec::new();
        if let Some(party) = self.set_counterparty() {
            parts.push(format!("link {party}"));
        }
        if let Some(project) = self.set_project() {
            parts.push(format!("project {project}"));
        }
        parts.join("; ")
    }

    /// A warning when the rule's counterparty condition can hold only through
    /// a counterparty link, because the counterparty's name can never match a
    /// description by name.
    #[must_use]
    pub fn name_warning(&self) -> Option<String> {
        let name = self.party_name.as_deref()?;
        (!name_can_match(name)).then(|| {
            format!(
                "counterparty name {name:?} has no word of {MIN_NAME_MATCH_CHARS} or more letters or digits, so this rule never matches it by name in a description. It fires only for transactions already linked to that counterparty"
            )
        })
    }

    /// Whether every condition of this rule holds for the line.
    #[must_use]
    pub fn admits(&self, line: &LineFacts<'_>) -> bool {
        self.terms
            .conditions
            .admits(line, self.party_name.as_deref())
    }
}

/// The facts about one bank line that rule conditions test.
#[derive(Debug, Clone, Copy)]
pub struct LineFacts<'a> {
    /// The line's description.
    pub description: &'a str,
    /// Which way the money moved, when known.
    pub direction: Option<Flow>,
    /// The positive line amount, when known.
    pub amount: Option<Money>,
    /// The source bank or card account code, when the statement side is known.
    pub bank_account: Option<&'a str>,
    /// The counterparty already linked to the transaction, if any. Without a
    /// link, a counterparty condition looks for the party's name in the description.
    pub counterparty: Option<&'a CounterpartyId>,
}

impl<'a> LineFacts<'a> {
    /// A line known only by its description.
    #[must_use]
    pub const fn description(description: &'a str) -> Self {
        Self {
            description,
            direction: None,
            amount: None,
            counterparty: None,
            bank_account: None,
        }
    }

    /// An imported bank line with its bank side and positive amount.
    #[must_use]
    pub const fn bank_line(description: &'a str, bank: DebitOrCredit, amount: Money) -> Self {
        Self {
            description,
            direction: Some(Flow::of_bank(bank)),
            amount: Some(amount),
            counterparty: None,
            bank_account: None,
        }
    }

    /// Record the known source account for a bank line.
    #[must_use]
    pub const fn with_bank_account(mut self, bank_account: &'a str) -> Self {
        self.bank_account = Some(bank_account);
        self
    }
}

// Only the storage boundary decodes persisted account codes, patterns and IDs.
struct StoredRule {
    id: String,
    company: CompanySlug,
    contains: Option<String>,
    account: String,
    priority: i32,
    supersedes: Option<String>,
    direction: Option<String>,
    currency: Option<Currency>,
    bounds: [Option<i64>; 3],
    counterparty: Option<CounterpartyId>,
    set_counterparty: Option<CounterpartyId>,
    set_project: Option<ProjectId>,
    party_name: Option<String>,
    bank_account: Option<String>,
    description_regex: Option<String>,
}

impl StoredRule {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            company: row.get(1)?,
            contains: row.get(2)?,
            account: row.get(3)?,
            priority: row.get(4)?,
            supersedes: row.get(5)?,
            direction: row.get(6)?,
            currency: row.get(7)?,
            bounds: [row.get(8)?, row.get(9)?, row.get(10)?],
            counterparty: row.get(11)?,
            set_counterparty: row.get(12)?,
            set_project: row.get(13)?,
            party_name: row.get(14)?,
            bank_account: row.get(15)?,
            description_regex: row.get(16)?,
        })
    }
}

impl TryFrom<StoredRule> for Rule {
    type Error = CliError;

    fn try_from(row: StoredRule) -> Result<Self, Self::Error> {
        let account = row.account.parse::<AccountCode>().map_err(|error| {
            CliError::Database(format!(
                "rule {} has an invalid account code: {error}",
                row.id
            ))
        })?;
        let [gt, lt, eq] = row.bounds;
        let amount = row
            .currency
            .and_then(|currency| TransactionValueFilter::from_parts(currency, gt, lt, eq))
            .map(RuleAmount::new)
            .transpose()?;
        let bank_account = row
            .bank_account
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|error| {
                CliError::Database(format!(
                    "rule {} has an invalid bank account code: {error}",
                    row.id
                ))
            })?;
        let description_regex = row
            .description_regex
            .as_deref()
            .map(str::parse)
            .transpose()
            .map_err(|error| {
                CliError::Database(format!(
                    "rule {} has an invalid description regex: {error}",
                    row.id
                ))
            })?;
        let conditions = RuleConditions::with_statement_conditions(
            row.contains.as_deref().map(str::parse).transpose()?,
            row.direction.as_deref().map(str::parse).transpose()?,
            amount,
            row.counterparty,
            bank_account,
            description_regex,
        )?;
        Ok(Self {
            id: row.id.parse()?,
            company_slug: row.company,
            terms: RuleTerms::new(
                conditions,
                RuleActions::new(account, row.set_counterparty, row.set_project),
                Some(row.priority.into()),
            ),
            supersedes: row.supersedes.map(|id| id.parse()).transpose()?,
            party_name: row.party_name,
        })
    }
}

/// The columns a rule version is stored in, in [`StoredRule::read`] order.
pub(super) struct RuleColumns<'a> {
    pub(super) id: String,
    pub(super) contains: Option<String>,
    pub(super) account: &'a str,
    pub(super) priority: i32,
    pub(super) direction: Option<&'static str>,
    pub(super) currency: Option<&'static str>,
    pub(super) bounds: [Option<i64>; 3],
    pub(super) counterparty: Option<&'a CounterpartyId>,
    pub(super) set_counterparty: Option<&'a CounterpartyId>,
    pub(super) set_project: Option<&'a ProjectId>,
    pub(super) bank_account: Option<&'a str>,
    pub(super) description_regex: Option<&'a str>,
}

impl<'a> From<&'a Rule> for RuleColumns<'a> {
    fn from(rule: &'a Rule) -> Self {
        let amount = rule.amount().map(|amount| amount.0.parts());
        Self {
            id: rule.id.to_string(),
            contains: rule.contains().map(ToString::to_string),
            account: rule.account_code().as_str(),
            priority: rule.priority().into(),
            direction: rule.direction().map(Flow::as_str),
            currency: amount.map(|(currency, ..)| currency.code()),
            bounds: amount.map_or([None; 3], |(_, gt, lt, eq)| [gt, lt, eq]),
            counterparty: rule.counterparty(),
            set_counterparty: rule.set_counterparty(),
            set_project: rule.set_project(),
            bank_account: rule
                .terms
                .conditions
                .bank_account
                .as_ref()
                .map(BankAccountCondition::as_str),
            description_regex: rule
                .terms
                .conditions
                .description_regex
                .as_ref()
                .map(DescriptionRegex::as_str),
        }
    }
}

/// A rule's activation state in a creation reversal.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RuleActivation {
    Active,
    Deactivated,
}

// The immutable audit event is the source of truth for deactivation.
fn current_rule(reader: ReadConn<'_>) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM {} event
         WHERE event.company_slug = r.company_slug AND event.entity = 'rule'
           AND event.entity_id = r.id AND event.action = 'rule_deactivate')",
        reader.bookkeeping_audit()
    )
}

const LEGACY_RULE_COLUMNS: &str = "id, company_slug, contains, account_code, priority, supersedes,
    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL";

const RULE_COLUMNS: &str = "id, company_slug, contains, account_code, priority, supersedes,
    direction, amount_currency, amount_gt, amount_lt, amount_eq, counterparty_id,
    set_counterparty, set_project,
    (SELECT party.name FROM counterparties party
      WHERE party.company_slug = r.company_slug AND party.id = r.counterparty_id)";

/// Whether the ledger stores rule conditions beyond the description.
///
/// Reads the table's shape, the same check the migration makes.
pub(super) fn stores_conditions(scope: &Company<'_>) -> Result<bool, CliError> {
    rules_store_conditions(scope.read().connection())
}

pub(super) fn stores_statement_conditions(scope: &Company<'_>) -> Result<bool, CliError> {
    rules_store_statement_conditions(scope.read().connection())
}

fn columns(scope: &Company<'_>) -> Result<String, CliError> {
    let base = if stores_conditions(scope)? {
        RULE_COLUMNS
    } else {
        LEGACY_RULE_COLUMNS
    };
    let statement = if stores_statement_conditions(scope)? {
        "r.bank_account, r.description_regex"
    } else {
        "NULL, NULL"
    };
    Ok(format!("{base}, {statement}"))
}

/// Load a company's rules that have not been deactivated, in evaluation order.
///
/// # Errors
/// Returns a database error if the query or stored rule data is invalid.
pub fn list_rules(scope: &Company<'_>) -> Result<Vec<Rule>, CliError> {
    read_rules(scope, "")
}

/// Load only rules whose destination, counterparty and project accept new activity.
///
/// # Errors
/// Returns a database error if the query or stored rule data is invalid.
pub fn list_active_rules(scope: &Company<'_>) -> Result<Vec<Rule>, CliError> {
    Ok(RuleBook::load(scope)?.into_active())
}

/// The kind of target that keeps a rule from categorizing new activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InactiveTarget {
    /// The rule's destination account is archived or missing.
    Account,
    /// The rule's source bank account is archived or missing.
    BankAccount,
    /// The counterparty the rule links is archived.
    SetCounterparty,
    /// The project the rule attributes is archived.
    SetProject,
}

/// Why a rule cannot categorize new activity: one archived target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InactiveReason {
    /// Which of the rule's targets is archived.
    pub target: InactiveTarget,
    /// The archived account code, counterparty ID or project ID.
    pub id: String,
}

impl InactiveReason {
    fn describe(&self) -> String {
        match self.target {
            InactiveTarget::Account => format!("account {} is archived", self.id),
            InactiveTarget::BankAccount => format!("bank account {} is archived", self.id),
            InactiveTarget::SetCounterparty => format!("counterparty {} is archived", self.id),
            InactiveTarget::SetProject => format!("project {} is archived", self.id),
        }
    }

    /// One phrase naming every archived target.
    #[must_use]
    pub fn describe_all(reasons: &[Self]) -> String {
        reasons
            .iter()
            .map(Self::describe)
            .collect::<Vec<_>>()
            .join(" and ")
    }
}

/// A current rule and, when it cannot categorize new activity, why not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListedRule {
    #[serde(flatten)]
    rule: Rule,
    /// Archived targets that keep the rule from firing. Empty for an active rule.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    inactive: Vec<InactiveReason>,
}

impl ListedRule {
    /// The rule.
    #[must_use]
    pub const fn rule(&self) -> &Rule {
        &self.rule
    }

    /// Archived targets that keep the rule from firing.
    #[must_use]
    pub fn inactive(&self) -> &[InactiveReason] {
        &self.inactive
    }

    /// Whether the rule can categorize new activity.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.inactive.is_empty()
    }
}

/// Every current rule in evaluation order, with the archived targets of inactive ones.
#[derive(Debug, Clone, Default)]
pub struct RuleBook {
    rules: Vec<ListedRule>,
}

/// The rule that fires for a line, and the inactive rules that would have
/// fired before it had their targets not been archived.
#[derive(Debug, Clone)]
pub struct Firing<'a> {
    /// The first active rule whose conditions hold.
    pub rule: Option<&'a Rule>,
    shadowed: Vec<&'a ListedRule>,
}

impl<'a> Firing<'a> {
    /// Inactive rules that hold for the line and precede the firing rule.
    pub fn shadowed(&self) -> impl Iterator<Item = &'a ListedRule> + '_ {
        self.shadowed.iter().copied()
    }
}

impl RuleBook {
    /// Load the company's current rules with their archived targets.
    ///
    /// # Errors
    /// Returns a database error if the query or stored rule data is invalid.
    pub fn load(scope: &Company<'_>) -> Result<Self, CliError> {
        let conditions = stores_conditions(scope)?;
        let rules = list_rules(scope)?
            .into_iter()
            .map(|rule| {
                let inactive = inactive_reasons(scope, &rule, conditions)?;
                Ok(ListedRule { rule, inactive })
            })
            .collect::<Result<_, CliError>>()?;
        Ok(Self { rules })
    }

    /// A book of active rules, in the order given.
    #[must_use]
    pub fn of_active(rules: Vec<Rule>) -> Self {
        Self {
            rules: rules
                .into_iter()
                .map(|rule| ListedRule {
                    rule,
                    inactive: Vec::new(),
                })
                .collect(),
        }
    }

    /// Every current rule in evaluation order.
    #[must_use]
    pub fn listed(&self) -> &[ListedRule] {
        &self.rules
    }

    /// The listed rules, consuming the book.
    #[must_use]
    pub fn into_listed(self) -> Vec<ListedRule> {
        self.rules
    }

    /// The active rules in evaluation order.
    pub fn active(&self) -> impl Iterator<Item = &Rule> {
        self.rules
            .iter()
            .filter(|listed| listed.is_active())
            .map(|listed| &listed.rule)
    }

    fn into_active(self) -> Vec<Rule> {
        self.rules
            .into_iter()
            .filter(ListedRule::is_active)
            .map(|listed| listed.rule)
            .collect()
    }

    /// The first active rule that holds for the line, and the inactive rules
    /// that hold and come before it.
    #[must_use]
    pub fn fire(&self, line: &LineFacts<'_>) -> Firing<'_> {
        let position = self
            .rules
            .iter()
            .position(|listed| listed.is_active() && listed.rule.admits(line));
        Firing {
            rule: position.map(|index| &self.rules[index].rule),
            shadowed: self.rules[..position.unwrap_or(self.rules.len())]
                .iter()
                .filter(|listed| !listed.is_active() && listed.rule.admits(line))
                .collect(),
        }
    }

    /// Resolve the contra account of an imported line, preserving suspense for
    /// unmatched lines.
    ///
    /// # Errors
    /// Rejects self-postings when a matching rule selects the bank account.
    pub fn contra_account<'a>(
        &'a self,
        line: &LineFacts<'_>,
        bank: &str,
        suspense: &'a str,
    ) -> Result<(Categorization<'a>, Firing<'a>), CliError> {
        let firing = self.fire(&(*line).with_bank_account(bank));
        let categorization = categorization(firing.rule, bank, suspense)?;
        Ok((categorization, firing))
    }

    /// Route a statement line using its explicit leading account tag, when
    /// present. Rules and suspense apply to untagged lines.
    ///
    /// # Errors
    /// Returns a validation error for an invalid, unavailable or self-posting
    /// destination.
    pub(crate) fn statement_contra_account<'a>(
        &'a self,
        scope: &Company<'_>,
        line: &LineFacts<'_>,
        bank: &str,
        suspense: &'a str,
        tags: &mut StatementAccountTags,
    ) -> Result<(String, Firing<'a>), CliError> {
        let Some(tag) = tags.validate(scope, line.description, bank)? else {
            let (categorized, firing) = self.contra_account(line, bank, suspense)?;
            return Ok((categorized.account.to_owned(), firing));
        };
        Ok((
            tag.to_owned(),
            Firing {
                rule: None,
                shadowed: Vec::new(),
            },
        ))
    }
}

/// Account status cache for one statement import and its company snapshot.
#[derive(Default)]
pub(crate) struct StatementAccountTags(HashMap<String, Option<accounts::AccountStatus>>);

impl StatementAccountTags {
    pub(crate) fn validate<'a>(
        &mut self,
        scope: &Company<'_>,
        description: &'a str,
        bank: &str,
    ) -> Result<Option<&'a str>, CliError> {
        let Some((tag, rest)) = leading_account_tag(description) else {
            return Ok(None);
        };
        let error = |reason: &str| {
            CliError::Validation(format!(
                "Statement account tag [{tag}] {reason}. Correct the tag or remove it to apply rules."
            ))
        };
        if leading_account_tag(rest).is_some() {
            return Err(error("is followed by a second account tag"));
        }
        if tag == bank {
            return Err(error("names the source bank account"));
        }
        match self.status(scope, tag)? {
            Some(accounts::AccountStatus::Active) => Ok(Some(tag)),
            Some(accounts::AccountStatus::Archived) => Err(error("names an archived account")),
            None => Err(error("names an account that is missing in this book")),
        }
    }

    fn status(
        &mut self,
        scope: &Company<'_>,
        tag: &str,
    ) -> Result<Option<accounts::AccountStatus>, CliError> {
        if let Some(status) = self.0.get(tag) {
            return Ok(*status);
        }
        let code = AccountCode::new(tag).map_err(|error| {
            CliError::Validation(format!("statement account tag [{tag}]: {error}"))
        })?;
        let status = accounts::find_status(scope, code.as_str())?;
        self.0.insert(code.to_string(), status);
        Ok(status)
    }
}

pub(crate) fn statement_tag(description: &str) -> Option<&str> {
    leading_account_tag(description).map(|(code, _)| code)
}

/// Treat a leading bracketed chart code as explicit categorization. Bracketed
/// numbers within the ordinary bank description (for example card suffixes)
/// have no special meaning.
fn leading_account_tag(description: &str) -> Option<(&str, &str)> {
    let (tag, rest) = description
        .trim_start()
        .strip_prefix('[')?
        .split_once(']')?;
    (tag.bytes().any(|char| char.is_ascii_digit())
        && tag
            .bytes()
            .all(|char| matches!(char, b'0'..=b'9' | b'-' | b'.')))
    .then_some((tag, rest))
}

fn inactive_reasons(
    scope: &Company<'_>,
    rule: &Rule,
    conditions: bool,
) -> Result<Vec<InactiveReason>, CliError> {
    let reader = scope.read();
    let archived = |sql: &str, id: &str| -> Result<bool, CliError> {
        Ok(reader.query_row(sql, params![scope.slug(), id], |row| row.get(0))?)
    };
    let mut reasons = Vec::new();
    let source = rule.terms.conditions.bank_account.as_ref();
    for (target, code) in [(InactiveTarget::Account, rule.account_code().as_str())]
        .into_iter()
        .chain(source.map(|source| (InactiveTarget::BankAccount, source.as_str())))
    {
        if accounts::find_status(scope, code)? != Some(accounts::AccountStatus::Active) {
            reasons.push(InactiveReason {
                target,
                id: code.to_owned(),
            });
        }
    }
    if !conditions {
        return Ok(reasons);
    }
    if let Some(party) = rule.set_counterparty()
        && archived(
            "SELECT NOT EXISTS (SELECT 1 FROM counterparties WHERE company_slug = ?1 AND id = ?2
               AND archived = 0)",
            &party.to_string(),
        )?
    {
        reasons.push(InactiveReason {
            target: InactiveTarget::SetCounterparty,
            id: party.to_string(),
        });
    }
    if let Some(project) = rule.set_project()
        && archived(
            "SELECT NOT EXISTS (SELECT 1 FROM projects WHERE company_slug = ?1 AND id = ?2
               AND archived = 0)",
            &project.to_string(),
        )?
    {
        reasons.push(InactiveReason {
            target: InactiveTarget::SetProject,
            id: project.to_string(),
        });
    }
    Ok(reasons)
}

/// An inactive rule that would have categorized lines had its targets not been archived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct InactiveRuleNotice {
    /// The inactive rule.
    pub rule_id: RuleId,
    /// The rule's destination account.
    #[serde(serialize_with = "serialize_account")]
    pub account_code: AccountCode,
    /// The archived targets that keep it from firing.
    pub reasons: Vec<InactiveReason>,
    /// Lines the rule held for that a lower rule or suspense took instead.
    pub lines: usize,
    /// One plain sentence for the owner.
    pub message: String,
}

/// Collects the inactive rules that would have fired, in evaluation order.
#[derive(Debug, Clone, Default)]
pub struct InactiveRuleNotices(Vec<InactiveRuleNotice>);

impl InactiveRuleNotices {
    /// Count each inactive rule that a firing passed over.
    pub fn note(&mut self, firing: &Firing<'_>) {
        for listed in firing.shadowed() {
            if let Some(notice) = self
                .0
                .iter_mut()
                .find(|notice| notice.rule_id == listed.rule.id)
            {
                notice.lines += 1;
            } else {
                self.0.push(InactiveRuleNotice {
                    rule_id: listed.rule.id.clone(),
                    account_code: listed.rule.account_code().clone(),
                    reasons: listed.inactive.clone(),
                    lines: 1,
                    message: String::new(),
                });
            }
        }
    }

    /// The notices, each with its sentence.
    #[must_use]
    pub fn finish(self) -> Vec<InactiveRuleNotice> {
        self.0
            .into_iter()
            .map(|mut notice| {
                notice.message = format!(
                    "Rule {} matched {} line{} but did not fire because {}. Restore the archived target or amend the rule.",
                    notice.rule_id,
                    notice.lines,
                    if notice.lines == 1 { "" } else { "s" },
                    InactiveReason::describe_all(&notice.reasons)
                );
                notice
            })
            .collect()
    }
}

fn read_rules(scope: &Company<'_>, filter: &str) -> Result<Vec<Rule>, CliError> {
    let current_rule = current_rule(scope.read());
    let columns = columns(scope)?;
    let mut stmt = scope.read().prepare(&format!(
        "SELECT {columns} FROM categorization_rules r
         WHERE company_slug = ?1 AND {current_rule}{filter} ORDER BY priority DESC, id ASC"
    ))?;
    let rows = stmt.query_map([scope.slug()], StoredRule::read)?;
    rows.map(|row| row?.try_into()).collect()
}

pub(super) fn get_rule(scope: &Company<'_>, id: &RuleId) -> Result<Rule, CliError> {
    let current_rule = current_rule(scope.read());
    let columns = columns(scope)?;
    scope
        .read()
        .query_row(
            &format!(
                "SELECT {columns} FROM categorization_rules r
                  WHERE company_slug = ?1 AND id = ?2 AND {current_rule}"
            ),
            params![scope.slug(), id.to_string()],
            StoredRule::read,
        )
        .optional()?
        .ok_or_else(|| {
            CliError::NotFound(format!(
                "rule '{id}' not found in company '{}'",
                scope.slug()
            ))
        })?
        .try_into()
}

/// Load one active rule that can categorize new activity.
///
/// # Errors
/// Returns not-found for a missing or deleted rule, or a validation error that
/// names each archived account, counterparty or project.
pub(super) fn get_active_rule(scope: &Company<'_>, id: &RuleId) -> Result<Rule, CliError> {
    let rule = get_rule(scope, id)?;
    let reasons = inactive_reasons(scope, &rule, stores_conditions(scope)?)?;
    if reasons.is_empty() {
        return Ok(rule);
    }
    Err(CliError::Validation(format!(
        "rule {id} cannot categorize new activity because {}. Restore the archived target or amend the rule",
        InactiveReason::describe_all(&reasons)
    )))
}

/// The read-only outcome of checking a candidate transaction description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum RuleMatch {
    /// The first active rule in evaluation order matched.
    Match { rule: Box<Rule> },
    /// No active rule matched.
    NoMatch,
}

impl From<Option<&Rule>> for RuleMatch {
    fn from(rule: Option<&Rule>) -> Self {
        match rule {
            Some(rule) => Self::Match {
                rule: Box::new(rule.clone()),
            },
            None => Self::NoMatch,
        }
    }
}

/// Select the first rule, in evaluation order, whose conditions all hold.
#[must_use]
pub fn matching_rule<'a>(rules: &'a [Rule], line: &LineFacts<'_>) -> Option<&'a Rule> {
    rules.iter().find(|rule| rule.admits(line))
}

/// The contra account chosen for an imported line, and the rule that chose it.
#[derive(Debug, Clone, Copy)]
pub struct Categorization<'a> {
    /// The account that receives the categorized line.
    pub account: &'a str,
    /// The rule that fired, if a rule selected the destination.
    pub rule: Option<&'a Rule>,
}

/// Resolve the contra account, preserving suspense for unmatched lines.
/// # Errors
/// Rejects self-postings when a matching rule selects the bank account.
pub fn contra_account<'a>(
    rules: &'a [Rule],
    line: &LineFacts<'_>,
    bank: &str,
    suspense: &'a str,
) -> Result<Categorization<'a>, CliError> {
    categorization(
        matching_rule(rules, &(*line).with_bank_account(bank)),
        bank,
        suspense,
    )
}

fn categorization<'a>(
    rule: Option<&'a Rule>,
    bank: &str,
    suspense: &'a str,
) -> Result<Categorization<'a>, CliError> {
    let Some(rule) = rule else {
        return Ok(Categorization {
            account: suspense,
            rule: None,
        });
    };
    if rule.account_code().as_str() == bank {
        return Err(CliError::Validation(format!(
            "rule {} selects bank account '{bank}'; select a different contra account",
            rule.id
        )));
    }
    Ok(Categorization {
        account: rule.account_code().as_str(),
        rule: Some(rule),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), CliError>;

    fn code(raw: &str) -> Result<AccountCode, CliError> {
        raw.parse()
            .map_err(|_| CliError::Validation(format!("account {raw}")))
    }

    fn usd(minor: i128) -> Money {
        Money::from_minor(minor, Currency::USD)
    }

    fn amount(
        gt: Option<i128>,
        lt: Option<i128>,
        eq: Option<i128>,
    ) -> Result<RuleAmount, CliError> {
        let filter = TransactionValueFilter::from_bounds(gt.map(usd), lt.map(usd), eq.map(usd))?
            .ok_or_else(|| CliError::Validation("no bounds".into()))?;
        RuleAmount::new(filter)
    }

    fn rule(
        priority: i32,
        conditions: RuleConditions,
        account: &str,
        party_name: Option<&str>,
    ) -> Result<Rule, CliError> {
        Ok(Rule {
            id: RuleId::generate(),
            company_slug: "acme".parse()?,
            terms: RuleTerms::new(
                conditions,
                RuleActions::new(code(account)?, None, None),
                Some(priority.into()),
            ),
            supersedes: None,
            party_name: party_name.map(str::to_owned),
        })
    }

    fn sorted(mut rules: Vec<Rule>) -> Vec<Rule> {
        rules.sort_by(|left, right| {
            right
                .priority()
                .0
                .cmp(&left.priority().0)
                .then_with(|| left.id.to_string().cmp(&right.id.to_string()))
        });
        rules
    }

    fn party() -> Result<CounterpartyId, CliError> {
        Ok("party".create_type_id::<V7>().to_string().parse()?)
    }

    #[test]
    fn a_rule_needs_at_least_one_condition() {
        assert!(matches!(
            RuleConditions::new(None, None, None, None),
            Err(CliError::Validation(_))
        ));
    }

    #[test]
    fn amounts_need_a_bound_and_compare_positive_amounts() -> TestResult {
        let currency_only = RuleAmount::new(TransactionValueFilter::by_currency(Currency::USD));
        assert!(matches!(currency_only, Err(CliError::Validation(_))));
        assert!(amount(None, None, Some(-5)).is_err());
        let between = amount(Some(1_000), Some(5_000), None)?;
        assert!(between.admits(usd(2_500)));
        assert!(!between.admits(usd(1_000)));
        assert!(!between.admits(usd(5_000)));
        assert!(!between.admits(Money::from_minor(2_500, Currency::EUR)));
        assert!(amount(None, None, Some(1_299))?.admits(usd(1_299)));
        Ok(())
    }

    #[test]
    fn direction_splits_charges_and_refunds_with_one_description() -> TestResult {
        let charge =
            RuleConditions::new(Some("acme store".parse()?), Some(Flow::Outflow), None, None)?;
        let refund =
            RuleConditions::new(Some("acme store".parse()?), Some(Flow::Inflow), None, None)?;
        let rules = sorted(vec![
            rule(0, charge, "5000", None)?,
            rule(0, refund, "4900", None)?,
        ]);
        let paid = LineFacts::bank_line("ACME STORE #12", DebitOrCredit::Credit, usd(1_000));
        let refunded = LineFacts::bank_line("ACME STORE #12", DebitOrCredit::Debit, usd(1_000));
        let pick = |line| matching_rule(&rules, line).map(|rule| rule.account_code().to_string());
        assert_eq!(pick(&paid).as_deref(), Some("5000"));
        assert_eq!(pick(&refunded).as_deref(), Some("4900"));
        // A condition on an unknown fact never holds.
        assert_eq!(pick(&LineFacts::description("ACME STORE")), None);
        Ok(())
    }

    #[test]
    fn priority_orders_rules_with_mixed_conditions() -> TestResult {
        let broad = RuleConditions::new(Some("aws".parse()?), None, None, None)?;
        let large = RuleConditions::new(
            Some("aws".parse()?),
            Some(Flow::Outflow),
            Some(amount(Some(50_000), None, None)?),
            None,
        )?;
        let any_outflow = RuleConditions::new(None, Some(Flow::Outflow), None, None)?;
        let rules = sorted(vec![
            rule(1, broad, "6100", None)?,
            rule(5, large, "1500", None)?,
            rule(-10, any_outflow, "6900", None)?,
        ]);
        let pick = |description, cents| {
            matching_rule(
                &rules,
                &LineFacts::bank_line(description, DebitOrCredit::Credit, usd(cents)),
            )
            .map(|rule| rule.account_code().to_string())
        };
        assert_eq!(pick("AWS invoice", 90_000).as_deref(), Some("1500"));
        assert_eq!(pick("AWS invoice", 4_000).as_deref(), Some("6100"));
        assert_eq!(pick("Coffee", 400).as_deref(), Some("6900"));
        Ok(())
    }

    #[test]
    fn counterparty_uses_the_link_then_the_name_in_the_description() -> TestResult {
        let id = party()?;
        let other = party()?;
        let conditions = RuleConditions::new(None, None, None, Some(id.clone()))?;
        let rule = rule(0, conditions, "5000", Some("Globex"))?;
        assert!(rule.admits(&LineFacts::description("POS GLOBEX CORP 0042")));
        assert!(!rule.admits(&LineFacts::description("POS INITECH")));
        let linked = LineFacts {
            counterparty: Some(&id),
            ..LineFacts::description("unrelated text")
        };
        assert!(rule.admits(&linked));
        let elsewhere = LineFacts {
            counterparty: Some(&other),
            ..LineFacts::description("GLOBEX")
        };
        assert!(!rule.admits(&elsewhere));
        Ok(())
    }

    #[test]
    fn counterparty_names_match_whole_words_of_at_least_three_characters() -> TestResult {
        assert!(name_in_description("Globex", "POS GLOBEX CORP 0042"));
        assert!(name_in_description("Globex Corp", "pos globex-corp #12"));
        assert!(name_in_description("Globex", "globex.com charge"));
        assert!(!name_in_description("Globex", "GLOBEXX STORE"));
        assert!(!name_in_description("Globex Corp", "GLOBEX INC CORP"));
        // Short names never match by name, only through a link.
        assert!(!name_in_description("BP", "BP GAS 1123"));
        assert!(!name_in_description("Co", "COSTCO WHOLESALE"));
        assert!(!name_in_description("Co.", "CO OP"));
        assert!(name_in_description("Ace", "ACE HARDWARE"));
        assert!(!name_in_description("Ace", "SPACE RENTAL"));
        // A name needs one word of three or more letters or digits.
        assert!(!name_in_description("AT&T", "LOOK AT T-SHIRTS"));
        assert!(!name_in_description("AT&T", "AT&T WIRELESS"));
        assert!(!name_in_description("3M", "3M COMPANY"));
        assert!(!name_in_description("HP", "HP STORE"));
        assert!(name_in_description("AT&T Mobility", "AT&T MOBILITY BILL"));
        assert!(!name_can_match("AT&T"));
        assert!(!name_can_match("B.P."));
        assert!(name_can_match("3M Co 100"));
        // Accents and case fold on both sides.
        assert!(name_in_description("Café Ñandú", "CAFE NANDU MERIDA"));
        assert!(name_in_description("Cafe Nandu", "café ñandú mérida"));
        assert!(name_in_description(
            "Panadería Peón",
            "POS PANADERIA PEON 22"
        ));
        assert!(name_in_description(
            "Farmacias Guadalajara",
            "FARMACIAS GUADALAJARA SUC 114"
        ));
        assert!(!name_in_description("Café Ñandú", "CAFE MERIDA NANDU"));
        assert!(!name_in_description("Oxxo Peón", "OXXO PEONIA"));
        let id = party()?;
        let conditions = RuleConditions::new(None, None, None, Some(id.clone()))?;
        let short = rule(0, conditions, "5000", Some("Co"))?;
        assert!(!short.admits(&LineFacts::description("COSTCO WHOLESALE")));
        assert!(!short.admits(&LineFacts::description("CO")));
        assert!(
            short
                .name_warning()
                .is_some_and(|warning| warning.contains("never matches it by name"))
        );
        let spanish = rule(
            0,
            RuleConditions::new(None, None, None, Some(id.clone()))?,
            "5000",
            Some("Café Ñandú"),
        )?;
        assert!(spanish.name_warning().is_none());
        assert!(spanish.admits(&LineFacts::description("CAFE NANDU MERIDA")));
        let linked = LineFacts {
            counterparty: Some(&id),
            ..LineFacts::description("COSTCO WHOLESALE")
        };
        assert!(short.admits(&linked));
        Ok(())
    }

    #[test]
    fn contra_account_rejects_a_rule_that_selects_the_bank() -> TestResult {
        let conditions = RuleConditions::new(Some("transfer".parse()?), None, None, None)?;
        let rules = vec![rule(0, conditions, "1000", None)?];
        let line = LineFacts::bank_line("Transfer in", DebitOrCredit::Debit, usd(100));
        assert!(matches!(
            contra_account(&rules, &line, "1000", "9999"),
            Err(CliError::Validation(_))
        ));
        let unmatched = LineFacts::bank_line("Coffee", DebitOrCredit::Credit, usd(100));
        let categorized = contra_account(&rules, &unmatched, "1000", "9999")?;
        assert_eq!(categorized.account, "9999");
        assert!(categorized.rule.is_none());
        Ok(())
    }

    #[test]
    fn description_only_rules_serialize_as_before() -> TestResult {
        let rule = rule(
            3,
            RuleConditions::new(Some("Sale".parse()?), None, None, None)?,
            "4000",
            None,
        )?;
        let json = serde_json::to_value(&rule).map_err(|e| CliError::General(e.to_string()))?;
        let mut keys: Vec<_> = json
            .as_object()
            .map(|object| object.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        assert_eq!(
            keys,
            ["account_code", "company_slug", "contains", "id", "priority"]
        );
        assert_eq!(json["contains"], "sale");
        Ok(())
    }

    #[test]
    fn amount_conditions_serialize_with_display_companions() -> TestResult {
        let rule = rule(
            0,
            RuleConditions::new(
                None,
                Some(Flow::Inflow),
                Some(amount(Some(1_000), None, None)?),
                None,
            )?,
            "4000",
            None,
        )?;
        let json = serde_json::to_value(&rule).map_err(|e| CliError::General(e.to_string()))?;
        assert_eq!(json["direction"], "inflow");
        assert_eq!(json["currency"], "USD");
        assert_eq!(json["amount_gt"], 1_000);
        assert_eq!(json["amount_gt_display"], "10.00");
        assert!(json.get("contains").is_none());
        Ok(())
    }
}
