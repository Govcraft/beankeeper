//! Owner basis setup, yearly facts and the computed worksheet.

use clap::Subcommand;
use serde::Serialize;

use super::tax_facts::{self, FactInput};
use crate::{
    cli::{Cli, require_company},
    db::{
        Actor, Db,
        audit::owner_basis as audit,
        companies::{Company, CompanySlug},
        ids::ReceiptId,
        owner_basis::{
            self, BasisRecords, BasisSetup, BasisWorksheet, BasisYearFacts, SetupRecord, YearRecord,
        },
        tax_facts::FactYear,
    },
    error::CliError,
    operation::Operation,
    request::LedgerRequest,
};

/// Track the tax basis of S corporation shareholders and partners.
#[derive(Debug, Clone, Subcommand)]
pub enum OwnerBasisCommand {
    /// Record the owners, opening figures and account treatments.
    Setup(FactInput),
    /// Record one year's tax facts that the ledger does not hold.
    Year(FactInput),
    /// Compute each owner's basis for a year from the posted ledger.
    Worksheet {
        /// Calendar tax year, 2025 or 2026.
        #[arg(long)]
        year: FactYear,
    },
    /// Show the recorded setup and yearly facts with their receipts.
    Show,
}

impl OwnerBasisCommand {
    pub(crate) const fn operation(&self) -> Operation {
        match self {
            Self::Setup(_) => Operation::OwnerBasisSetup,
            Self::Year(_) => Operation::OwnerBasisYear,
            Self::Worksheet { .. } => Operation::OwnerBasisWorksheet,
            Self::Show => Operation::OwnerBasisShow,
        }
    }
}

pub(crate) enum OwnerBasisAction {
    Setup(Box<BasisSetup>, Option<ReceiptId>),
    Year(Box<BasisYearFacts>, Option<ReceiptId>),
    Worksheet(FactYear),
    Show,
}

/// One typed owner basis operation.
pub struct OwnerBasisRequest {
    company: CompanySlug,
    action: OwnerBasisAction,
}

impl OwnerBasisRequest {
    pub(crate) const fn new(company: CompanySlug, action: OwnerBasisAction) -> Self {
        Self { company, action }
    }

    pub(crate) const fn operation(&self) -> Operation {
        match self.action {
            OwnerBasisAction::Setup(..) => Operation::OwnerBasisSetup,
            OwnerBasisAction::Year(..) => Operation::OwnerBasisYear,
            OwnerBasisAction::Worksheet(_) => Operation::OwnerBasisWorksheet,
            OwnerBasisAction::Show => Operation::OwnerBasisShow,
        }
    }

    pub(crate) fn execute(self, db: &Db, actor: &Actor) -> Result<OwnerBasisResponse, CliError> {
        let operation = self.operation();
        let outcome = match self.action {
            OwnerBasisAction::Setup(setup, expected) => BasisOutcome::Setup(Box::new(
                audit::record_setup(db, actor, &self.company, *setup, expected)?,
            )),
            OwnerBasisAction::Year(facts, expected) => BasisOutcome::Year(Box::new(
                audit::record_year(db, actor, &self.company, *facts, expected)?,
            )),
            OwnerBasisAction::Worksheet(year) => db.read_snapshot(|reader| {
                let company = Company::bind(reader, self.company.clone())?;
                owner_basis::worksheet(&company, year)
                    .map(|worksheet| BasisOutcome::Worksheet(Box::new(worksheet)))
            })?,
            OwnerBasisAction::Show => db.read_snapshot(|reader| {
                let company = Company::bind(reader, self.company.clone())?;
                owner_basis::records(&company)
                    .map(|records| BasisOutcome::Records(Box::new(records)))
            })?,
        };
        Ok(OwnerBasisResponse {
            operation,
            company: self.company,
            outcome,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum BasisOutcome {
    Setup(Box<SetupRecord>),
    Year(Box<YearRecord>),
    Worksheet(Box<BasisWorksheet>),
    Records(Box<BasisRecords>),
}

/// A stored record or a computed worksheet.
#[derive(Debug)]
pub struct OwnerBasisResponse {
    operation: Operation,
    company: CompanySlug,
    outcome: BasisOutcome,
}

impl OwnerBasisResponse {
    pub(crate) const fn outcome(&self) -> &BasisOutcome {
        &self.outcome
    }

    pub(crate) fn render(&self, cli: &Cli) -> Result<(), CliError> {
        let meta = cli.meta(self.operation, Some(self.company.as_str()));
        tax_facts::print(cli, meta, &self.outcome)
    }
}

pub(crate) fn ledger_request(
    cli: &Cli,
    command: &OwnerBasisCommand,
) -> Result<LedgerRequest, CliError> {
    let company = require_company(cli)?.clone();
    let action = match command {
        OwnerBasisCommand::Setup(args) => {
            OwnerBasisAction::Setup(Box::new(args.read("owner basis")?), args.expected_receipt)
        }
        OwnerBasisCommand::Year(args) => {
            OwnerBasisAction::Year(Box::new(args.read("owner basis")?), args.expected_receipt)
        }
        OwnerBasisCommand::Worksheet { year } => OwnerBasisAction::Worksheet(*year),
        OwnerBasisCommand::Show => OwnerBasisAction::Show,
    };
    Ok(LedgerRequest::OwnerBasis(OwnerBasisRequest::new(
        company, action,
    )))
}
