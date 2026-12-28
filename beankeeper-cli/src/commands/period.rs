//! CLI and MCP operations for company posting cutoffs.

use serde::{Serialize, Serializer};

use crate::cli::{Cli, OutputFormat, PeriodCommand, resolve_format};
use crate::db::{
    Actor, Db,
    audit::{self, period_certificate::CloseDiff},
    companies::CompanySlug,
    periods,
};
use crate::error::CliError;
use crate::identity::{Admin, Granted};
use crate::operation::Operation;
use crate::output::json;

/// Canonical command name used for authorization and JSON envelopes.
#[must_use]
pub fn command_name(command: &PeriodCommand) -> &'static str {
    operation(command).name()
}

pub(crate) const fn operation(command: &PeriodCommand) -> Operation {
    match command {
        PeriodCommand::Close { .. } => Operation::PeriodClose,
        PeriodCommand::Reopen { .. } => Operation::PeriodReopen,
        PeriodCommand::List => Operation::PeriodList,
    }
}

/// A company-scoped operation on the posting cutoff.
pub enum PeriodRequest {
    /// Reject postings through an inclusive, canonical cutoff date.
    Close(CompanySlug, periods::PeriodDate),
    /// Reject postings through a cutoff explicitly allowed to be after today.
    CloseAhead(CompanySlug, periods::PeriodDate),
    /// Unlock the posting period and record a nonblank explanation.
    Reopen(CompanySlug, periods::ReopenReason),
    /// Read the cutoff and its last change.
    List(CompanySlug),
}

impl TryFrom<(CompanySlug, &PeriodCommand)> for PeriodRequest {
    type Error = CliError;

    fn try_from((company, command): (CompanySlug, &PeriodCommand)) -> Result<Self, Self::Error> {
        Ok(match command {
            PeriodCommand::Close {
                through,
                allow_future: false,
            } => Self::Close(company, through.parse()?),
            PeriodCommand::Close {
                through,
                allow_future: true,
            } => Self::CloseAhead(company, through.parse()?),
            PeriodCommand::Reopen { reason } => Self::Reopen(company, reason.parse()?),
            PeriodCommand::List => Self::List(company),
        })
    }
}

impl PeriodRequest {
    /// Operation used for authorization and output metadata.
    #[must_use]
    pub const fn operation(&self) -> Operation {
        match self {
            Self::Close(..) | Self::CloseAhead(..) => Operation::PeriodClose,
            Self::Reopen(..) => Operation::PeriodReopen,
            Self::List(_) => Operation::PeriodList,
        }
    }

    /// Company whose posting period the operation addresses.
    #[must_use]
    pub const fn company(&self) -> &CompanySlug {
        match self {
            Self::Close(company, _)
            | Self::CloseAhead(company, _)
            | Self::Reopen(company, _)
            | Self::List(company) => company,
        }
    }

    /// Execute a period request.
    ///
    /// # Errors
    /// Returns authorization or storage errors, or rejects a cutoff change that conflicts with the ledger.
    pub(crate) fn execute(self, db: &Db, actor: &Actor) -> Result<PeriodResponse, CliError> {
        let (company, change) = match self {
            Self::Close(company, through) => (company, periods::PeriodChange::Close(through)),
            Self::CloseAhead(company, through) => {
                (company, periods::PeriodChange::CloseAhead(through))
            }
            Self::Reopen(company, reason) => (company, periods::PeriodChange::Reopen(reason)),
            Self::List(company) => {
                let scoped = crate::db::companies::Company::bind(db.read(), company)?;
                return Ok(PeriodResponse {
                    rows: periods::list(&scoped)?,
                    close_diff: None,
                });
            }
        };
        let mutation = Granted::<Admin>::with_db(db, actor, |grant| {
            audit::change_period_with_diff(grant, &company, change)
        })?;
        Ok(PeriodResponse {
            rows: vec![mutation.lock],
            close_diff: mutation
                .close_diff
                .map(|diff| CloseDiffOutput::from((&company, diff))),
        })
    }
}

/// Persisted posting cutoff rows.
pub struct PeriodResponse {
    rows: Vec<periods::PeriodLock>,
    close_diff: Option<CloseDiffOutput>,
}

impl Serialize for PeriodResponse {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Row<'a> {
            #[serde(flatten)]
            lock: &'a periods::PeriodLock,
            #[serde(skip_serializing_if = "Option::is_none")]
            close_diff: Option<&'a CloseDiffOutput>,
        }
        serializer.collect_seq(self.rows.iter().map(|lock| Row {
            lock,
            close_diff: self.close_diff.as_ref(),
        }))
    }
}

#[derive(Serialize)]
struct CloseDiffOutput {
    comparison_through: periods::PeriodDate,
    summary: String,
    changes: Vec<BalanceChangeOutput>,
}

#[derive(Serialize)]
struct BalanceChangeOutput {
    account: beankeeper::types::AccountCode,
    currency: beankeeper::types::Currency,
    before_minor_units: i128,
    after_minor_units: i128,
    change_minor_units: i128,
    before_display: String,
    after_display: String,
    change_display: String,
    message: String,
    desktop_view: DesktopView,
}

#[derive(Serialize)]
struct DesktopView {
    view_id: &'static str,
    url: String,
}

impl From<(&CompanySlug, CloseDiff)> for CloseDiffOutput {
    fn from((company, diff): (&CompanySlug, CloseDiff)) -> Self {
        use super::report_compare::encode;
        let cutoff = diff.through();
        let changes = diff.changes().iter().map(|change| {
            let account = change.account().clone();
            let currency = change.currency();
            let [before_minor_units, after_minor_units, change_minor_units] = change.figures();
            let [before_display, after_display, change_display] = change.displays();
            let message = format!(
                "Reopening changed account {account} by {currency} {change_display}, from {before_display} to {after_display}."
            );
            let url = format!(
                "/transactions?company={}&account={}&currency={currency}&to={cutoff}",
                encode(company.as_str()), encode(account.as_str()),
            );
            BalanceChangeOutput {
                account,
                currency,
                before_minor_units,
                after_minor_units,
                change_minor_units,
                before_display,
                after_display,
                change_display,
                message,
                desktop_view: DesktopView { view_id: "transactions", url },
            }
        }).collect::<Vec<_>>();
        let summary = if changes.is_empty() {
            format!("Reopening left balances through {cutoff} unchanged.")
        } else {
            format!("Reopening changed the balances through {cutoff}.")
        };
        Self {
            comparison_through: cutoff,
            summary,
            changes,
        }
    }
}

impl PeriodResponse {
    /// The state and last change of any matching posting cutoff.
    #[must_use]
    pub fn rows(&self) -> &[periods::PeriodLock] {
        &self.rows
    }

    pub(crate) fn render(
        &self,
        cli: &Cli,
        operation: Operation,
        company: &str,
    ) -> Result<(), CliError> {
        let format = resolve_format(None, cli);
        if cli.verbosity.quiet && format != OutputFormat::Json {
            return Ok(());
        }
        match format {
            OutputFormat::Json => println!(
                "{}",
                json::envelope_ok(cli.meta(operation, Some(company)), self)?
            ),
            OutputFormat::Table => {
                let mut table = comfy_table::Table::new();
                table.set_header(["Company", "Closed through", "Changed at", "Actor", "Reason"]);
                for row in self.rows() {
                    let through = row.closed_through().map(|date| date.to_string());
                    table.add_row([
                        row.company_slug.as_str(),
                        through.as_deref().unwrap_or("open"),
                        &row.changed_at,
                        &row.actor,
                        row.reason().unwrap_or(""),
                    ]);
                }
                println!("{table}");
                if let Some(diff) = &self.close_diff {
                    println!("{}", diff.summary);
                    for change in &diff.changes {
                        println!("{}", change.message);
                    }
                }
            }
            OutputFormat::Csv => {
                let mut writer = csv::WriterBuilder::new()
                    .has_headers(false)
                    .from_writer(std::io::stdout());
                let diff = self
                    .close_diff
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()
                    .map_err(|error| CliError::General(error.to_string()))?;
                let mut headers = vec![
                    "company_slug",
                    "closed_through",
                    "changed_at",
                    "actor",
                    "reason",
                ];
                if diff.is_some() {
                    headers.push("close_diff");
                }
                writer
                    .write_record(headers)
                    .map_err(|error| CliError::General(error.to_string()))?;
                for row in self.rows() {
                    let cutoff = row.closed_through().map(|date| date.to_string());
                    let record = [
                        row.company_slug.as_str(),
                        cutoff.as_deref().unwrap_or_default(),
                        &row.changed_at,
                        &row.actor,
                        row.reason().unwrap_or_default(),
                    ];
                    writer
                        .write_record(record.into_iter().chain(diff.as_deref()))
                        .map_err(|error| CliError::General(error.to_string()))?;
                }
                writer.flush()?;
            }
        }
        Ok(())
    }
}
