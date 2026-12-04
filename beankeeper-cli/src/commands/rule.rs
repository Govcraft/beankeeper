//! Shared ledger operations for bank import categorization rules.

use beankeeper::types::{AccountCode, Currency, Money};
use chrono::NaiveDate;
use serde::Serialize;

use super::reference::TransactionReference;
use super::txn::MajorAmount;
use crate::cli::{Cli, OutputFormat, RuleApplyArgs, RuleCommand, RuleTermsArgs, resolve_format};
use crate::confirmation::{CliDeletion, Confirmed};
use crate::db::{
    Actor, Db,
    audit::{
        self,
        bulk::{BulkChange, BulkOutcome, BulkRequest, LineSelector},
        corrections::{self, BulkSubmission, PendingCorrection},
        receipts::{RuleUndoOutcome, desktop_receipt_path},
    },
    companies::{Company, CompanySlug},
    counterparties::CounterpartyId,
    projects::ProjectId,
    rules::{
        self, DescriptionPattern, DescriptionRegex, Flow, LineFacts, Rule, RuleActions, RuleAmount,
        RuleConditions, RuleId, RuleMatch, RulePriority, RuleTerms,
    },
    transactions::{ConflictStrategy, TransactionValueFilter},
};
use crate::error::CliError;
use crate::identity::{Granted, OwnerUndo, Post};
use crate::operation::Operation;
use crate::output::json;

impl RuleCommand {
    pub(crate) const fn operation(&self) -> Operation {
        match self {
            Self::Create(_) => Operation::RuleCreate,
            Self::Amend { .. } => Operation::RuleAmend,
            Self::List => Operation::RuleList,
            Self::Match { .. } => Operation::RuleMatch,
            Self::Apply(_) => Operation::RuleApply,
            Self::Undo { .. } => Operation::RuleUndo,
            Self::Delete { .. } => Operation::RuleDelete,
        }
    }
}

/// Rule terms after transport decoding, before amounts use the book's currency.
pub struct RuleSpec {
    pub(crate) contains: Option<DescriptionPattern>,
    pub(crate) description_regex: Option<DescriptionRegex>,
    pub(crate) bank_account: Option<AccountCode>,
    pub(crate) direction: Option<Flow>,
    /// Exclusive minimum, exclusive maximum and exact line amounts in major units.
    pub(crate) amounts: [Option<MajorAmount>; 3],
    pub(crate) currency: Option<Currency>,
    pub(crate) counterparty: Option<CounterpartyId>,
    pub(crate) account: AccountCode,
    pub(crate) set_counterparty: Option<CounterpartyId>,
    pub(crate) set_project: Option<ProjectId>,
    pub(crate) priority: Option<RulePriority>,
}

impl RuleSpec {
    fn resolve(self, db: &Db, company: &CompanySlug) -> Result<RuleTerms, CliError> {
        let amount = resolve_amount(db, company, self.amounts, self.currency)?;
        Ok(RuleTerms::new(
            RuleConditions::with_statement_conditions(
                self.contains,
                self.direction,
                amount,
                self.counterparty,
                self.bank_account,
                self.description_regex,
            )?,
            RuleActions::new(self.account, self.set_counterparty, self.set_project),
            self.priority,
        ))
    }
}

impl TryFrom<&RuleTermsArgs> for RuleSpec {
    type Error = CliError;

    fn try_from(args: &RuleTermsArgs) -> Result<Self, Self::Error> {
        let amount = |raw: &Option<String>| raw.as_deref().map(str::parse).transpose();
        Ok(Self {
            contains: args.contains.clone(),
            description_regex: args.description_regex.clone(),
            bank_account: args.bank_account.clone(),
            direction: args.direction,
            amounts: [
                amount(&args.amount_gt)?,
                amount(&args.amount_lt)?,
                amount(&args.amount_eq)?,
            ],
            currency: args.currency,
            counterparty: args.counterparty.clone(),
            account: args.account.clone(),
            set_counterparty: args.set_counterparty.clone(),
            set_project: args.set_project.clone(),
            priority: args.priority,
        })
    }
}

/// The currency of an amount condition: the one given, or the book's only currency.
fn amount_currency(
    db: &Db,
    company: &CompanySlug,
    currency: Option<Currency>,
) -> Result<Currency, CliError> {
    match currency {
        Some(currency) => Ok(currency),
        None => db.read_snapshot(|reader| {
            super::report_currency::infer_company_currency(
                reader,
                company.as_str(),
                CliError::Usage,
            )
        }),
    }
}

fn resolve_amount(
    db: &Db,
    company: &CompanySlug,
    amounts: [Option<MajorAmount>; 3],
    currency: Option<Currency>,
) -> Result<Option<RuleAmount>, CliError> {
    if amounts.iter().all(Option::is_none) {
        if currency.is_some() {
            return Err(CliError::Validation(
                "a rule currency applies only with an amount condition".into(),
            ));
        }
        return Ok(None);
    }
    let currency = amount_currency(db, company, currency)?;
    let money = |amount: Option<MajorAmount>| {
        amount
            .map(|amount| {
                amount
                    .minor_units(currency)
                    .map(|minor| Money::from_minor(i128::from(minor), currency))
            })
            .transpose()
    };
    let [gt, lt, eq] = amounts;
    TransactionValueFilter::from_bounds(money(gt)?, money(lt)?, money(eq)?)?
        .map(RuleAmount::new)
        .transpose()
}

/// A candidate bank line to check against the active rules without posting.
pub struct RuleProbe {
    pub(crate) description: String,
    pub(crate) bank_account: Option<AccountCode>,
    pub(crate) direction: Option<Flow>,
    pub(crate) amount: Option<MajorAmount>,
    pub(crate) currency: Option<Currency>,
    pub(crate) counterparty: Option<CounterpartyId>,
}

impl RuleProbe {
    fn evaluate(self, db: &Db, company: CompanySlug) -> Result<RuleMatch, CliError> {
        if self.amount.is_none() && self.currency.is_some() {
            return Err(CliError::Validation(
                "currency applies only with an amount".into(),
            ));
        }
        let amount = match self.amount {
            Some(amount) => {
                let currency = amount_currency(db, &company, self.currency)?;
                let minor = amount.minor_units(currency)?;
                if minor < 0 {
                    return Err(CliError::Validation(
                        "give the positive line amount and use direction for inflow or outflow"
                            .into(),
                    ));
                }
                Some(Money::from_minor(i128::from(minor), currency))
            }
            None => None,
        };
        let active = rules::list_active_rules(&Company::bind(db.read(), company)?)?;
        let line = LineFacts {
            description: &self.description,
            bank_account: self.bank_account.as_ref().map(AccountCode::as_str),
            direction: self.direction,
            amount,
            counterparty: self.counterparty.as_ref(),
        };
        Ok(rules::matching_rule(&active, &line).into())
    }
}

/// Apply one rule, or every active rule, to lines already posted on an account.
pub struct RuleApplication {
    pub(crate) account: AccountCode,
    pub(crate) from: Option<NaiveDate>,
    pub(crate) to: Option<NaiveDate>,
    pub(crate) rule: Option<RuleId>,
    pub(crate) reference: Option<TransactionReference>,
    pub(crate) conflict: Option<ConflictStrategy>,
    pub(crate) dry_run: bool,
    pub(crate) selection_token: Option<crate::db::audit::bulk::SelectionToken>,
}

impl From<&RuleApplyArgs> for RuleApplication {
    fn from(args: &RuleApplyArgs) -> Self {
        Self {
            account: args.account.clone(),
            from: args.from,
            to: args.to,
            rule: args.rule.clone(),
            reference: args.posting_reference.clone(),
            conflict: args.on_conflict.map(Into::into),
            dry_run: args.dry_run,
            selection_token: args.selection_token,
        }
    }
}

impl RuleApplication {
    fn execute(
        self,
        db: &Db,
        actor: &Actor,
        company: &CompanySlug,
    ) -> Result<RuleResponse, CliError> {
        let selector = LineSelector {
            account: Some(self.account),
            from: self.from,
            to: self.to,
            ..LineSelector::default()
        };
        let change = BulkChange::ApplyRules { rule: self.rule };
        let request = BulkRequest::new(selector, change, self.reference, self.conflict)?
            .expect_selection(self.selection_token);
        let applied = match corrections::bulk(db, actor, company, &request, self.dry_run)? {
            BulkSubmission::Applied(outcome) => Applied::Batch {
                desktop_path: outcome
                    .receipt()
                    .map(|receipt| desktop_receipt_path(company, receipt)),
                outcome,
            },
            BulkSubmission::Proposed(proposal) => Applied::Proposed(proposal),
        };
        Ok(RuleResponse::Applied(RuleApplied(applied)))
    }
}

/// A validated, company-scoped rule operation.
pub enum RuleRequest {
    Create(CompanySlug, RuleSpec),
    Amend(CompanySlug, RuleId, RuleSpec),
    List(CompanySlug),
    Match(CompanySlug, RuleProbe),
    Apply(CompanySlug, RuleApplication),
    Undo(CompanySlug, RuleId),
    Delete(CompanySlug, RuleId, Confirmed),
}

pub(super) struct RuleCliInput<'a>(pub &'a CompanySlug, pub &'a RuleCommand);

impl TryFrom<RuleCliInput<'_>> for Option<RuleRequest> {
    type Error = CliError;

    fn try_from(RuleCliInput(company, command): RuleCliInput<'_>) -> Result<Self, Self::Error> {
        let company = company.clone();
        Ok(match command {
            RuleCommand::Create(terms) => Some(RuleRequest::Create(company, terms.try_into()?)),
            RuleCommand::Amend { id, terms } => {
                Some(RuleRequest::Amend(company, id.clone(), terms.try_into()?))
            }
            RuleCommand::List => Some(RuleRequest::List(company)),
            RuleCommand::Match {
                description,
                bank_account,
                direction,
                amount,
                currency,
                counterparty,
            } => Some(RuleRequest::Match(
                company,
                RuleProbe {
                    description: description.clone(),
                    bank_account: bank_account.clone(),
                    direction: *direction,
                    amount: amount.as_deref().map(str::parse).transpose()?,
                    currency: *currency,
                    counterparty: counterparty.clone(),
                },
            )),
            RuleCommand::Apply(args) => Some(RuleRequest::Apply(company, args.into())),
            RuleCommand::Undo { id } => Some(RuleRequest::Undo(company, id.clone())),
            RuleCommand::Delete { id, force } => Option::<Confirmed>::try_from(CliDeletion {
                force: *force,
                target: &format!("rule {id}"),
            })?
            .map(|confirmed| RuleRequest::Delete(company, id.clone(), confirmed)),
        })
    }
}

impl RuleRequest {
    /// The operation used by the capability policy.
    #[must_use]
    pub fn operation(&self) -> Operation {
        match self {
            Self::Create(..) => Operation::RuleCreate,
            Self::Amend(..) => Operation::RuleAmend,
            Self::List(_) => Operation::RuleList,
            Self::Match(..) => Operation::RuleMatch,
            Self::Apply(..) => Operation::RuleApply,
            Self::Undo(..) => Operation::RuleUndo,
            Self::Delete(..) => Operation::RuleDelete,
        }
    }

    pub(crate) fn company(&self) -> &CompanySlug {
        match self {
            Self::Create(company, _)
            | Self::Amend(company, ..)
            | Self::List(company)
            | Self::Match(company, _)
            | Self::Apply(company, _)
            | Self::Undo(company, _)
            | Self::Delete(company, ..) => company,
        }
    }

    pub(crate) fn execute(self, db: &Db, actor: &Actor) -> Result<RuleResponse, CliError> {
        match self {
            Self::Create(company, spec) => {
                let terms = spec.resolve(db, &company)?;
                let rule = Granted::<Post>::with_db(db, actor, |grant| {
                    rules::create_rule(grant, &company, terms)
                })?;
                Ok(RuleResponse::Rules(vec![WrittenRule::from(rule)]))
            }
            Self::Amend(company, id, spec) => {
                let terms = spec.resolve(db, &company)?;
                let rule = Granted::<Post>::with_db(db, actor, |grant| {
                    rules::amend_rule(grant, &company, &id, terms)
                })?;
                Ok(RuleResponse::Rules(vec![WrittenRule::from(rule)]))
            }
            Self::List(company) => Ok(RuleResponse::Listed(
                rules::RuleBook::load(&Company::bind(db.read(), company)?)?.into_listed(),
            )),
            Self::Match(company, probe) => Ok(RuleResponse::Match(probe.evaluate(db, company)?)),
            Self::Apply(company, application) => application.execute(db, actor, &company),
            Self::Undo(company, id) => {
                let outcome = Granted::<OwnerUndo>::with_db(db, actor, |grant| {
                    audit::receipts::undo_rule_creation(grant, &company, id)
                })?;
                Ok(RuleResponse::Undone(outcome))
            }
            Self::Delete(company, id, confirmed) => {
                Granted::<Post>::with_db(db, actor, |grant| {
                    audit::delete_rule(grant, &company, &id, confirmed)
                })?;
                Ok(RuleResponse::Deleted { deleted: id })
            }
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Applied {
    Batch {
        #[serde(flatten)]
        outcome: BulkOutcome,
        desktop_path: Option<String>,
    },
    Proposed(PendingCorrection),
}

/// The result of applying rules to posted lines: one batch, or one pending proposal.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct RuleApplied(Applied);

/// A created or amended rule, with any warning about how it can match.
#[derive(Debug, Serialize)]
pub struct WrittenRule {
    #[serde(flatten)]
    rule: Rule,
    /// Plain-words warnings, such as a counterparty name that can never
    /// match a description by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

impl From<Rule> for WrittenRule {
    fn from(rule: Rule) -> Self {
        let warnings = rule.name_warning().into_iter().collect();
        Self { rule, warnings }
    }
}

impl WrittenRule {
    /// The stored rule.
    #[must_use]
    pub const fn rule(&self) -> &Rule {
        &self.rule
    }

    /// Warnings about how the rule can match.
    #[must_use]
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// Rule data returned to the CLI, MCP, and embedded hosts.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum RuleResponse {
    Rules(Vec<WrittenRule>),
    /// Every current rule; an inactive one names its archived targets.
    Listed(Vec<rules::ListedRule>),
    Match(RuleMatch),
    Applied(RuleApplied),
    Undone(RuleUndoOutcome),
    Deleted {
        deleted: RuleId,
    },
}

impl RuleResponse {
    pub(crate) fn render(
        &self,
        cli: &Cli,
        operation: Operation,
        company: &CompanySlug,
    ) -> Result<(), CliError> {
        let format = resolve_format(None, cli);
        if format == OutputFormat::Json {
            println!(
                "{}",
                json::envelope_ok(cli.meta(operation, Some(company.as_str())), self)?
            );
            return Ok(());
        }
        if cli.verbosity.quiet {
            return Ok(());
        }
        match self {
            Self::Rules(rules) => render_written(format, rules),
            Self::Listed(listed) => render_listed(format, listed),
            Self::Match(RuleMatch::Match { rule }) if format == OutputFormat::Table => {
                println!(
                    "Matched rule {}. Use account {}.",
                    rule.id(),
                    rule.account_code()
                );
                Ok(())
            }
            Self::Match(RuleMatch::NoMatch) if format == OutputFormat::Table => {
                println!("No active rule matched this line.");
                Ok(())
            }
            Self::Match(outcome) => render_match(format, outcome),
            Self::Applied(RuleApplied(Applied::Batch { outcome, .. })) => {
                println!("{}", outcome.summary());
                Ok(())
            }
            Self::Applied(RuleApplied(Applied::Proposed(proposal))) => {
                let data = serde_json::to_string_pretty(proposal)
                    .map_err(|error| CliError::General(error.to_string()))?;
                println!("{data}");
                Ok(())
            }
            Self::Undone(outcome) if format == OutputFormat::Table => {
                println!(
                    "Rule {} will no longer categorize future imports. Undo receipt #{}.",
                    outcome.rule(),
                    outcome.undo_receipt()
                );
                Ok(())
            }
            Self::Undone(outcome) => render_rows(
                format,
                &["rule", "undo_receipt"],
                [[
                    outcome.rule().to_string(),
                    outcome.undo_receipt().to_string(),
                ]],
            ),
            Self::Deleted { deleted } if format == OutputFormat::Table => {
                println!("Deleted rule {deleted}");
                Ok(())
            }
            Self::Deleted { deleted } => render_rows(format, &["deleted"], [[deleted.to_string()]]),
        }
    }
}

/// Created or amended rules, then each warning on stderr.
fn render_written(format: OutputFormat, rules: &[WrittenRule]) -> Result<(), CliError> {
    render_rows(
        format,
        &RULE_COLUMNS,
        rules.iter().map(|written| rule_row(written.rule())),
    )?;
    for warning in rules.iter().flat_map(WrittenRule::warnings) {
        eprintln!("warning: {warning}");
    }
    Ok(())
}

/// Every current rule, with the archived targets that keep it from firing.
fn render_listed(format: OutputFormat, listed: &[rules::ListedRule]) -> Result<(), CliError> {
    let [id, contains, account, priority, conditions, actions] = RULE_COLUMNS;
    render_rows(
        format,
        &[
            id, contains, account, priority, conditions, actions, "inactive",
        ],
        listed.iter().map(|listed| {
            let [id, contains, account, priority, conditions, actions] = rule_row(listed.rule());
            let inactive = rules::InactiveReason::describe_all(listed.inactive());
            [
                id, contains, account, priority, conditions, actions, inactive,
            ]
        }),
    )
}

/// A `rule match` outcome as one CSV or table row.
fn render_match(format: OutputFormat, outcome: &RuleMatch) -> Result<(), CliError> {
    let row = match outcome {
        RuleMatch::Match { rule } => {
            let [id, contains, account, priority, conditions, actions] = rule_row(rule);
            [
                "match".into(),
                id,
                contains,
                account,
                priority,
                conditions,
                actions,
            ]
        }
        RuleMatch::NoMatch => {
            let mut row: [String; 7] = Default::default();
            row[0] = "no_match".into();
            row
        }
    };
    let [id, contains, account, priority, conditions, actions] = RULE_COLUMNS;
    render_rows(
        format,
        &[
            "outcome", id, contains, account, priority, conditions, actions,
        ],
        [row],
    )
}

/// Table and CSV columns for one rule. `conditions` lists every condition,
/// so a rule without a description pattern still shows what it matches.
const RULE_COLUMNS: [&str; 6] = [
    "id",
    "contains",
    "account_code",
    "priority",
    "conditions",
    "actions",
];

fn rule_row(rule: &Rule) -> [String; 6] {
    [
        rule.id().to_string(),
        rule.contains().map(ToString::to_string).unwrap_or_default(),
        rule.account_code().to_string(),
        rule.priority().to_string(),
        rule.describe_conditions(),
        rule.describe_actions(),
    ]
}

pub(super) fn render_rows<const N: usize>(
    format: OutputFormat,
    columns: &[&str; N],
    rows: impl IntoIterator<Item = [String; N]>,
) -> Result<(), CliError> {
    if format == OutputFormat::Csv {
        let mut writer = csv::Writer::from_writer(std::io::stdout());
        writer
            .write_record(columns)
            .map_err(|error| csv_error(&error))?;
        for row in rows {
            writer
                .write_record(row)
                .map_err(|error| csv_error(&error))?;
        }
        writer.flush()?;
    } else {
        let mut table = comfy_table::Table::new();
        table.set_header(columns);
        for row in rows {
            table.add_row(row);
        }
        println!("{table}");
    }
    Ok(())
}

fn csv_error(error: &csv::Error) -> CliError {
    CliError::General(error.to_string())
}
