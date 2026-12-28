//! Local input adapters for bounded statement content.

use std::{fs::File, io};

use beankeeper::types::{AccountCode, Currency};
use clap::Args;

use super::txn_import::CsvMapping;
use crate::cli::InputSource;
use crate::db::{
    audit::setup::{
        Generation,
        books::SetupReference,
        statements::{
            StatementContent, StatementFormat, StatementImport, StatementInput, StatementRequest,
            StatementSource,
        },
    },
    companies::CompanySlug,
    holds::HoldMatchOptions,
    skipped_rows::ImportKey,
};
use crate::error::CliError;

#[derive(Debug, Args)]
struct StatementArgs {
    /// Company slug of the selected book.
    company: CompanySlug,
    /// Stable reference for exact retries.
    #[arg(long)]
    reference: SetupReference,
    /// Account represented by the source statement.
    #[arg(long)]
    bank: AccountCode,
    /// Contra account to use when no categorization rule matches.
    #[arg(long)]
    suspense: AccountCode,
    /// Currency of the statement.
    #[arg(long)]
    currency: Currency,
    /// Source statement format. Use ofx for OFX or QFX files.
    #[arg(long, value_enum)]
    statement_format: StatementFormat,
    #[command(flatten)]
    csv: CsvMapping,
    /// Import a row that an earlier import listed under `skipped_rows`,
    /// because it is a separate transaction. Pass its `import_key` with a new
    /// `--reference`. Repeat the option for more rows.
    #[arg(long, value_name = "KEY")]
    import_skipped: Vec<ImportKey>,
}

impl TryFrom<(&StatementArgs, StatementContent)> for StatementInput {
    type Error = CliError;

    fn try_from((args, content): (&StatementArgs, StatementContent)) -> Result<Self, Self::Error> {
        Ok(Self {
            company: args.company.clone(),
            accounts: (args.bank.clone(), args.suspense.clone()).try_into()?,
            currency: args.currency,
            source: StatementSource::from((args.statement_format, content, args.csv.clone())),
            import_skipped: args.import_skipped.clone(),
        })
    }
}

/// Preview a statement from a local file or standard input.
#[derive(Debug, Args)]
pub struct StatementPreviewArgs {
    #[command(flatten)]
    statement: StatementArgs,
    /// Statement file or '-' for standard input.
    file: InputSource,
    /// Active setup generation returned by setup begin.
    #[arg(long)]
    generation: Generation,
}

impl StatementPreviewArgs {
    pub(super) const fn reference(&self) -> &SetupReference {
        &self.statement.reference
    }
}

fn read_statement(source: &InputSource) -> Result<StatementContent, CliError> {
    match source {
        InputSource::Stdin => StatementContent::read(io::stdin().lock()),
        InputSource::Path(path) => StatementContent::read(File::open(path)?),
    }
}

impl TryFrom<&StatementPreviewArgs> for StatementRequest {
    type Error = CliError;

    fn try_from(args: &StatementPreviewArgs) -> Result<Self, Self::Error> {
        Ok(Self {
            generation: args.generation,
            input: (&args.statement, read_statement(&args.file)?).try_into()?,
        })
    }
}

/// Import a bounded CSV or OFX statement from a local file or standard input.
#[derive(Debug, Args)]
pub struct StatementImportArgs {
    #[command(flatten)]
    statement: StatementArgs,
    /// Statement file, or '-' or omitted for standard input.
    file: Option<InputSource>,
    #[command(flatten)]
    matching: HoldMatchOptions,
}

impl StatementImportArgs {
    pub(super) const fn reference(&self) -> &SetupReference {
        &self.statement.reference
    }
}

impl TryFrom<&StatementImportArgs> for StatementImport {
    type Error = CliError;

    fn try_from(args: &StatementImportArgs) -> Result<Self, Self::Error> {
        Ok(Self {
            input: (
                &args.statement,
                read_statement(args.file.as_ref().unwrap_or(&InputSource::Stdin))?,
            )
                .try_into()?,
            matching: args.matching,
        })
    }
}
