//! Passive activities, yearly facts and the computed Form 8582.

use clap::Subcommand;
use serde::Serialize;

use super::tax_facts::{self, FactInput};
use crate::{
    cli::{Cli, require_company},
    db::{
        Actor, Db,
        audit::passive_loss as audit,
        companies::{Company, CompanySlug},
        ids::ReceiptId,
        passive_loss::{
            self, PassiveRecords, PassiveSetup, PassiveSetupRecord, PassiveWorksheet,
            PassiveYearFacts, PassiveYearRecord,
        },
        tax_facts::FactYear,
    },
    error::CliError,
    operation::Operation,
    request::LedgerRequest,
};

/// Limit losses of rentals and other passive activities (Form 8582).
#[derive(Debug, Clone, Subcommand)]
pub enum PassiveLossCommand {
    /// Record the activities, their accounts and suspended losses.
    Setup(FactInput),
    /// Record one year's filing status, income, participation and use.
    Year(FactInput),
    /// Compute allowed and suspended losses from the posted ledger.
    Worksheet {
        /// Calendar tax year, 2025 or 2026.
        #[arg(long)]
        year: FactYear,
    },
    /// Show the recorded setup and yearly facts with their receipts.
    Show,
}

impl PassiveLossCommand {
    pub(crate) const fn operation(&self) -> Operation {
        match self {
            Self::Setup(_) => Operation::PassiveLossSetup,
            Self::Year(_) => Operation::PassiveLossYear,
            Self::Worksheet { .. } => Operation::PassiveLossWorksheet,
            Self::Show => Operation::PassiveLossShow,
        }
    }
}

pub(crate) enum PassiveLossAction {
    Setup(Box<PassiveSetup>, Option<ReceiptId>),
    Year(Box<PassiveYearFacts>, Option<ReceiptId>),
    Worksheet(FactYear),
    Show,
}

/// One typed passive loss operation.
pub struct PassiveLossRequest {
    company: CompanySlug,
    action: PassiveLossAction,
}

impl PassiveLossRequest {
    pub(crate) const fn new(company: CompanySlug, action: PassiveLossAction) -> Self {
        Self { company, action }
    }

    pub(crate) const fn operation(&self) -> Operation {
        match self.action {
            PassiveLossAction::Setup(..) => Operation::PassiveLossSetup,
            PassiveLossAction::Year(..) => Operation::PassiveLossYear,
            PassiveLossAction::Worksheet(_) => Operation::PassiveLossWorksheet,
            PassiveLossAction::Show => Operation::PassiveLossShow,
        }
    }

    pub(crate) fn execute(self, db: &Db, actor: &Actor) -> Result<PassiveLossResponse, CliError> {
        let operation = self.operation();
        let outcome = match self.action {
            PassiveLossAction::Setup(setup, expected) => PassiveOutcome::Setup(Box::new(
                audit::record_setup(db, actor, &self.company, *setup, expected)?,
            )),
            PassiveLossAction::Year(facts, expected) => PassiveOutcome::Year(Box::new(
                audit::record_year(db, actor, &self.company, *facts, expected)?,
            )),
            PassiveLossAction::Worksheet(year) => db.read_snapshot(|reader| {
                let company = Company::bind(reader, self.company.clone())?;
                passive_loss::worksheet(&company, year)
                    .map(|worksheet| PassiveOutcome::Worksheet(Box::new(worksheet)))
            })?,
            PassiveLossAction::Show => db.read_snapshot(|reader| {
                let company = Company::bind(reader, self.company.clone())?;
                passive_loss::records(&company)
                    .map(|records| PassiveOutcome::Records(Box::new(records)))
            })?,
        };
        Ok(PassiveLossResponse {
            operation,
            company: self.company,
            outcome,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum PassiveOutcome {
    Setup(Box<PassiveSetupRecord>),
    Year(Box<PassiveYearRecord>),
    Worksheet(Box<PassiveWorksheet>),
    Records(Box<PassiveRecords>),
}

/// A stored record or a computed worksheet.
#[derive(Debug)]
pub struct PassiveLossResponse {
    operation: Operation,
    company: CompanySlug,
    outcome: PassiveOutcome,
}

impl PassiveLossResponse {
    pub(crate) const fn outcome(&self) -> &PassiveOutcome {
        &self.outcome
    }

    pub(crate) fn render(&self, cli: &Cli) -> Result<(), CliError> {
        let meta = cli.meta(self.operation, Some(self.company.as_str()));
        tax_facts::print(cli, meta, &self.outcome)
    }
}

pub(crate) fn ledger_request(
    cli: &Cli,
    command: &PassiveLossCommand,
) -> Result<LedgerRequest, CliError> {
    let company = require_company(cli)?.clone();
    let action = match command {
        PassiveLossCommand::Setup(args) => {
            PassiveLossAction::Setup(Box::new(args.read("passive loss")?), args.expected_receipt)
        }
        PassiveLossCommand::Year(args) => {
            PassiveLossAction::Year(Box::new(args.read("passive loss")?), args.expected_receipt)
        }
        PassiveLossCommand::Worksheet { year } => PassiveLossAction::Worksheet(*year),
        PassiveLossCommand::Show => PassiveLossAction::Show,
    };
    Ok(LedgerRequest::PassiveLoss(PassiveLossRequest::new(
        company, action,
    )))
}
