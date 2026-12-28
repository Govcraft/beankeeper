//! CLI boundary for aggregate payroll exports.

mod gusto;

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fs::File,
    io::Read,
    path::Path,
};

use beankeeper::types::{Amount, Currency, Money, Sha256Hex};
use serde::{Deserialize, Serialize};

use super::posting_output::PostingLineJson;
use crate::{
    cli::{Cli, OutputFormat, PayrollCommand, require_company, resolve_format},
    db::{
        Actor, Db, PostEntryParams,
        accounts::get_active_account,
        audit::payroll::{
            self as store, PayrollRunId, PlannedRun,
            funding::{self, FundingRequest},
        },
        companies::{Company, CompanySlug},
        connection::ReadConn,
        fx,
    },
    error::CliError,
    identity::{authorize_known_operation, authorize_verified_operation},
    operation::Operation,
    output::{amounts::format_money, json},
    payroll::{self, AccountMap, Component, FinalizedRun, PayrollError, RunBatch},
};

const MAX_EXPORT_BYTES: u64 = 64 * 1024;

/// The accepted export document. It holds exactly one payroll source.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportDocument {
    run: Option<FinalizedRun>,
    gusto: Option<gusto::FinalizedTotals>,
    runs: Option<Vec<BatchedRun>>,
    gusto_summary: Option<gusto::summary::AnnualSummary>,
    accounts: Vec<AccountMapping>,
}

/// One run in a batch, in either single-run format.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum BatchedRun {
    Run(Box<FinalizedRun>),
    Gusto(Box<gusto::FinalizedTotals>),
}

impl TryFrom<BatchedRun> for FinalizedRun {
    type Error = CliError;

    fn try_from(source: BatchedRun) -> Result<Self, Self::Error> {
        match source {
            BatchedRun::Run(run) => Ok(*run),
            BatchedRun::Gusto(totals) => (*totals).try_into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountMapping {
    component: Component,
    code: String,
}

struct Export {
    source: ExportSource,
    accounts: Vec<AccountMapping>,
}

enum ExportSource {
    Single(Box<FinalizedRun>),
    Batch(RunBatch),
}

impl ExportSource {
    fn batch(runs: Vec<FinalizedRun>) -> Result<Self, CliError> {
        Ok(Self::Batch(runs.try_into()?))
    }
}

impl TryFrom<ExportDocument> for Export {
    type Error = CliError;

    fn try_from(document: ExportDocument) -> Result<Self, Self::Error> {
        let source = match (
            document.run,
            document.gusto,
            document.runs,
            document.gusto_summary,
        ) {
            (Some(run), None, None, None) => ExportSource::Single(Box::new(run)),
            (None, Some(totals), None, None) => ExportSource::Single(Box::new(totals.try_into()?)),
            (None, None, Some(runs), None) => ExportSource::batch(
                runs.into_iter()
                    .map(TryInto::try_into)
                    .collect::<Result<_, _>>()?,
            )?,
            (None, None, None, Some(summary)) => ExportSource::batch(summary.try_into()?)?,
            _ => {
                return Err(CliError::Validation(
                    "aggregate payroll export needs exactly one of run, gusto, runs or gusto_summary"
                        .into(),
                ));
            }
        };
        Ok(Self {
            source,
            accounts: document.accounts,
        })
    }
}

impl Export {
    fn load(path: &Path) -> Result<Self, CliError> {
        let mut contents = Vec::new();
        File::open(path)?
            .take(MAX_EXPORT_BYTES + 1)
            .read_to_end(&mut contents)?;
        Self::parse(&contents)
    }

    fn parse(contents: &[u8]) -> Result<Self, CliError> {
        if contents.len() as u64 > MAX_EXPORT_BYTES {
            return Err(CliError::Validation(
                "aggregate payroll export exceeds 64 KiB".into(),
            ));
        }
        let document: ExportDocument = serde_json::from_slice(contents).map_err(|error| {
            // Error locations help repair the export without exposing a malformed field.
            CliError::Validation(format!(
                "invalid aggregate payroll export at line {}, column {}",
                error.line(),
                error.column()
            ))
        })?;
        document.try_into()
    }

    fn account_map(&self) -> Result<AccountMap, CliError> {
        let mut accounts = AccountMap::new();
        for mapping in &self.accounts {
            let code = super::txn::account_code(&mapping.code)?;
            if accounts.insert(mapping.component, code).is_some() {
                return Err(PayrollError::DuplicateComponent(mapping.component).into());
            }
        }
        Ok(accounts)
    }
}

/// Plans journals against one book's currency and mapped accounts.
struct Planner<'a> {
    company: Company<'a>,
    functional_currency: Option<Currency>,
    accounts: AccountMap,
}

impl<'a> Planner<'a> {
    fn bind(
        reader: ReadConn<'a>,
        company: &CompanySlug,
        accounts: AccountMap,
    ) -> Result<Self, CliError> {
        Ok(Self {
            company: Company::bind(reader, company.clone())?,
            functional_currency: fx::functional_currency(reader, company)?,
            accounts,
        })
    }

    fn plan(&self, source: FinalizedRun) -> Result<PlannedRun, CliError> {
        if let Some(functional) = self.functional_currency
            && functional != source.currency
        {
            return Err(CliError::Validation(format!(
                "payroll export currency {} differs from book currency {functional}",
                source.currency
            )));
        }
        let entries = payroll::plan(&source, &self.accounts).map_err(|error| {
            CliError::Validation(format!("payroll run {}: {error}", source.key.run))
        })?;
        for row in &source.components {
            let code = self
                .accounts
                .get(&row.component)
                .ok_or(PayrollError::MissingAccount(row.component))?;
            let account = get_active_account(&self.company, code.as_str())?;
            let expected = row.component.account_type();
            if account.account_type != expected {
                return Err(CliError::Validation(format!(
                    "payroll account {code} for {} must have type {expected}",
                    row.component
                )));
            }
        }
        Ok(PlannedRun { source, entries })
    }

    fn plan_batch(&self, batch: RunBatch) -> Result<Vec<PlannedRun>, CliError> {
        batch
            .into_runs()
            .into_iter()
            .map(|run| self.plan(run))
            .collect()
    }
}

#[derive(Serialize)]
struct Preview<'a> {
    digest: &'a str,
    run: &'a FinalizedRun,
    entries: Vec<PostingLineJson<'a>>,
}

#[derive(Serialize)]
struct BatchPreview<'a> {
    digest: &'a str,
    run_count: usize,
    /// Batch totals per account and side, for comparison with provider reports.
    totals: Vec<PostingLineJson<'a>>,
    runs: Vec<Preview<'a>>,
}

pub(super) fn run(cli: &Cli, command: &PayrollCommand) -> Result<(), CliError> {
    match command {
        PayrollCommand::Preview { file } => preview(cli, file),
        PayrollCommand::Import { file, digest } => import(cli, file, digest),
        PayrollCommand::Show { payroll } => show(cli, payroll),
        PayrollCommand::Fund {
            payroll,
            liability_entry,
            payment_transaction,
            payment_entry,
            amount_minor,
        } => fund(
            cli,
            &FundingRequest {
                payroll_id: payroll,
                liability: *liability_entry,
                payment_txn: *payment_transaction,
                payment: *payment_entry,
                amount: *amount_minor,
            },
        ),
    }
}

fn fund(cli: &Cli, request: &FundingRequest<'_>) -> Result<(), CliError> {
    let company = require_company(cli)?;
    let db = cli.command_db()?;
    let result = funding::allocate(&db, &cli.principal(), company, request)?;
    render_data(cli, Operation::PayrollFund, company.as_str(), &result)
}

fn show(cli: &Cli, id: &PayrollRunId) -> Result<(), CliError> {
    let company = require_company(cli)?;
    let db = cli.command_db()?;
    let actor = cli.principal();
    let data = db.read_snapshot(|reader| {
        authorize_read(reader, &actor, Operation::PayrollShow)?;
        funding::show(reader, company, id)
    })?;
    render_data(cli, Operation::PayrollShow, company.as_str(), &data)
}

fn authorize_read(
    reader: ReadConn<'_>,
    actor: &crate::db::Actor,
    operation: Operation,
) -> Result<(), CliError> {
    if let Some(identity) = actor.identity() {
        authorize_verified_operation(reader, identity.clone(), operation)?;
    } else {
        authorize_known_operation(reader, None, operation)?;
    }
    Ok(())
}

fn render_data(
    cli: &Cli,
    operation: Operation,
    company: &str,
    result: &impl Serialize,
) -> Result<(), CliError> {
    if resolve_format(None, cli) == OutputFormat::Json {
        println!(
            "{}",
            json::envelope_ok(cli.meta(operation, Some(company)), result)?
        );
    } else if !cli.verbosity.quiet {
        let value = serde_json::to_string_pretty(result)
            .map_err(|error| CliError::General(error.to_string()))?;
        println!("{value}");
    }
    Ok(())
}

fn import(cli: &Cli, file: &Path, digest: &Sha256Hex) -> Result<(), CliError> {
    let company = require_company(cli)?;
    let db = cli.command_db()?;
    let actor = cli.principal();
    let export = Export::load(file)?;
    let result = apply_export(&db, &actor, company, export, digest)?;
    render_data(cli, Operation::PayrollImport, company.as_str(), &result)
}

fn apply_export(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    export: Export,
    digest: &Sha256Hex,
) -> Result<ImportedPayroll, CliError> {
    let accounts = export.account_map()?;
    match export.source {
        ExportSource::Single(run) => store::apply(db, actor, company, digest, |reader| {
            Planner::bind(reader, company, accounts)?.plan(*run)
        })
        .map(ImportedPayroll::Single),
        ExportSource::Batch(batch) => store::apply_batch(db, actor, company, digest, |reader| {
            Planner::bind(reader, company, accounts)?.plan_batch(batch)
        })
        .map(ImportedPayroll::Batch),
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum ImportedPayroll {
    Single(store::ImportResult),
    Batch(store::BatchImport),
}

fn preview(cli: &Cli, file: &Path) -> Result<(), CliError> {
    let company = require_company(cli)?;
    let db = cli.command_db()?;
    let actor = cli.principal();
    let export = Export::load(file)?;
    let reviewed = preview_export(&db, &actor, company, export)?;
    match resolve_format(None, cli) {
        OutputFormat::Json => {
            println!(
                "{}",
                json::envelope_ok(
                    cli.meta(Operation::PayrollPreview, Some(company.as_str())),
                    &reviewed,
                )?
            );
        }
        OutputFormat::Csv => reviewed.print_csv()?,
        OutputFormat::Table if !cli.verbosity.quiet => reviewed.print_table(),
        OutputFormat::Table => {}
    }
    Ok(())
}

fn preview_export(
    db: &Db,
    actor: &Actor,
    company: &CompanySlug,
    export: Export,
) -> Result<ReviewedPayroll, CliError> {
    let accounts = export.account_map()?;
    db.read_snapshot(|reader| {
        authorize_read(reader, actor, Operation::PayrollPreview)?;
        let planner = Planner::bind(reader, company, accounts)?;
        match export.source {
            ExportSource::Single(run) => {
                ReviewedRun::new(company, planner.plan(*run)?).map(ReviewedPayroll::Single)
            }
            ExportSource::Batch(batch) => {
                let currency = batch.currency();
                ReviewedBatch::new(company, planner.plan_batch(batch)?, currency)
                    .map(ReviewedPayroll::Batch)
            }
        }
    })
}

#[derive(Serialize)]
#[serde(untagged)]
enum ReviewedPayroll {
    Single(ReviewedRun),
    Batch(ReviewedBatch),
}

impl ReviewedPayroll {
    fn print_table(&self) {
        match self {
            Self::Single(run) => {
                println!("Reviewed digest: {}", run.digest);
                print_lines(&run.planned.entries, run.planned.source.currency);
            }
            Self::Batch(batch) => {
                println!("Reviewed digest: {}", batch.digest);
                for PlannedRun { source, .. } in batch.runs.iter().map(|run| &run.planned) {
                    println!(
                        "{} {} {}",
                        source.pay_date,
                        source.key.run,
                        format_money(Money::new(source.total_minor.into(), source.currency)),
                    );
                }
                println!("Totals for {} runs:", batch.runs.len());
                print_lines(&batch.totals, batch.currency);
            }
        }
    }

    fn print_csv(&self) -> Result<(), CliError> {
        match self {
            Self::Single(run) => print_csv(&run.planned.entries, run.planned.source.currency),
            Self::Batch(batch) => print_batch_csv(&batch.runs),
        }
    }
}

struct ReviewedRun {
    digest: Sha256Hex,
    planned: PlannedRun,
}

impl ReviewedRun {
    fn new(company: &CompanySlug, planned: PlannedRun) -> Result<Self, CliError> {
        Ok(Self {
            digest: planned.digest(company)?,
            planned,
        })
    }

    fn preview(&self) -> Preview<'_> {
        Preview {
            digest: self.digest.as_str(),
            run: &self.planned.source,
            entries: PostingLineJson::for_entries(
                &self.planned.entries,
                Some(self.planned.source.currency),
            ),
        }
    }
}

impl Serialize for ReviewedRun {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.preview().serialize(serializer)
    }
}

struct ReviewedBatch {
    digest: Sha256Hex,
    totals: Vec<PostEntryParams>,
    runs: Vec<ReviewedRun>,
    currency: Currency,
}

impl ReviewedBatch {
    fn new(
        company: &CompanySlug,
        plans: Vec<PlannedRun>,
        currency: Currency,
    ) -> Result<Self, CliError> {
        Ok(Self {
            digest: store::batch_digest(company, &plans)?,
            totals: account_totals(&plans)?,
            runs: plans
                .into_iter()
                .map(|plan| ReviewedRun::new(company, plan))
                .collect::<Result<_, _>>()?,
            currency,
        })
    }
}

impl Serialize for ReviewedBatch {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        BatchPreview {
            digest: self.digest.as_str(),
            run_count: self.runs.len(),
            totals: PostingLineJson::for_entries(&self.totals, Some(self.currency)),
            runs: self.runs.iter().map(ReviewedRun::preview).collect(),
        }
        .serialize(serializer)
    }
}

/// Sum a batch by account and side. Reversals stay on their own side.
fn account_totals(plans: &[PlannedRun]) -> Result<Vec<PostEntryParams>, CliError> {
    let mut totals = BTreeMap::<_, PostEntryParams>::new();
    for entry in plans.iter().flat_map(|plan| &plan.entries) {
        match totals.entry((entry.account_code.as_str(), entry.direction.code())) {
            Entry::Vacant(slot) => {
                slot.insert(PostEntryParams {
                    memo: None,
                    ..entry.clone()
                });
            }
            Entry::Occupied(mut slot) => {
                let total = slot.get_mut();
                total.amount = Amount::from(total.amount)
                    .checked_add(entry.amount.into())
                    .ok_or(PayrollError::Overflow)?
                    .try_into()?;
            }
        }
    }
    Ok(totals.into_values().collect())
}

pub(crate) mod wire;

/// A validated payroll request for a single company.
pub struct PayrollRequest {
    company: CompanySlug,
    action: PayrollAction,
}

#[derive(Serialize)]
#[serde(untagged)]
enum PayrollData {
    Preview(ReviewedPayroll),
    Import(ImportedPayroll),
    Fund(funding::Allocation),
    Show(funding::RunFunding),
}

enum PayrollAction {
    Preview(Export),
    Import(Export, Sha256Hex),
    Fund(wire::PayrollFund),
    Show(PayrollRunId),
}

/// An aggregate payroll result.
#[derive(Serialize)]
#[serde(transparent)]
pub struct PayrollResponse {
    #[serde(skip)]
    company: CompanySlug,
    #[serde(skip)]
    operation: Operation,
    data: PayrollData,
}

impl PayrollRequest {
    pub(crate) const fn operation(&self) -> Operation {
        match self.action {
            PayrollAction::Preview(_) => Operation::PayrollPreview,
            PayrollAction::Import(..) => Operation::PayrollImport,
            PayrollAction::Fund(_) => Operation::PayrollFund,
            PayrollAction::Show(_) => Operation::PayrollShow,
        }
    }

    pub(crate) fn execute(self, db: &Db, actor: &Actor) -> Result<PayrollResponse, CliError> {
        let operation = self.operation();
        let data = match self.action {
            PayrollAction::Preview(export) => {
                PayrollData::Preview(preview_export(db, actor, &self.company, export)?)
            }
            PayrollAction::Import(export, digest) => {
                PayrollData::Import(apply_export(db, actor, &self.company, export, &digest)?)
            }
            PayrollAction::Fund(input) => PayrollData::Fund(funding::allocate(
                db,
                actor,
                &self.company,
                &input.request(),
            )?),
            PayrollAction::Show(id) => PayrollData::Show(
                db.read_snapshot(|reader| funding::show(reader, &self.company, &id))?,
            ),
        };
        Ok(PayrollResponse {
            company: self.company,
            operation,
            data,
        })
    }
}

impl PayrollResponse {
    pub(crate) fn render(&self, cli: &Cli) -> Result<(), CliError> {
        render_data(cli, self.operation, self.company.as_str(), &self.data)
    }
}

fn print_lines(entries: &[PostEntryParams], currency: Currency) {
    for entry in entries {
        println!(
            "{} {} {}",
            entry.account_code,
            entry.direction.code(),
            format_money(Money::new(entry.amount.into(), currency)),
        );
    }
}

fn print_csv(entries: &[PostEntryParams], currency: Currency) -> Result<(), CliError> {
    let mut writer = csv::Writer::from_writer(std::io::stdout().lock());
    let csv_error = |error: csv::Error| CliError::General(error.to_string());
    writer
        .write_record(["account_code", "direction", "amount_minor", "currency"])
        .map_err(csv_error)?;
    for entry in entries {
        writer
            .write_record([
                entry.account_code.as_str(),
                entry.direction.code(),
                &entry.amount.to_string(),
                currency.code(),
            ])
            .map_err(csv_error)?;
    }
    writer.flush()?;
    Ok(())
}

fn print_batch_csv(runs: &[ReviewedRun]) -> Result<(), CliError> {
    let mut writer = csv::Writer::from_writer(std::io::stdout().lock());
    let csv_error = |error: csv::Error| CliError::General(error.to_string());
    writer
        .write_record([
            "run",
            "pay_date",
            "account_code",
            "direction",
            "amount_minor",
            "currency",
        ])
        .map_err(csv_error)?;
    for PlannedRun { source, entries } in runs.iter().map(|run| &run.planned) {
        for entry in entries {
            writer
                .write_record([
                    source.key.run.to_string().as_str(),
                    &source.pay_date.to_string(),
                    entry.account_code.as_str(),
                    entry.direction.code(),
                    &entry.amount.to_string(),
                    source.currency.code(),
                ])
                .map_err(csv_error)?;
        }
    }
    writer.flush()?;
    Ok(())
}
