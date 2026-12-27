//! Tables and CSV for the Form 1065 and Schedule K-1 book summary.

use std::fmt::Write;

use beankeeper::types::{Currency, Money};
use comfy_table::{CellAlignment, Table};

use super::{ReportOutput, ReportPresentation, csv_error, finish_csv};
use crate::{
    cli::OutputFormat,
    db::{
        owner_basis::{Form1065, PartnerK1},
        tax_facts::lines::Line,
    },
    error::CliError,
    output::amounts::format_money_grouped,
};

/// One amount with every column the CSV export needs.
#[derive(Default)]
struct Row {
    line: String,
    code: &'static str,
    title: String,
    account: String,
    amount: i64,
}

/// Rows of one schedule, or of one partner's Schedule K-1 part.
struct Section<'a> {
    key: &'static str,
    title: String,
    partner: Option<&'a PartnerK1>,
    rows: Vec<Row>,
}

pub(in crate::commands) fn render(
    context: &ReportPresentation<'_>,
    report: &Form1065,
    output: &mut ReportOutput<'_>,
) -> Result<(), CliError> {
    match output.format {
        OutputFormat::Json => {
            output.write_json(context.meta().with_currency(Currency::USD), report, None)?;
        }
        OutputFormat::Csv => write!(output.writer, "{}", render_csv(report)?)?,
        OutputFormat::Table => write!(output.writer, "{}", render_table(report))?,
    }
    if !context.quiet {
        for finding in &report.unresolved {
            let subject = [
                finding.owner.as_ref().map(ToString::to_string),
                finding.account.as_ref().map(ToString::to_string),
            ];
            let subject: Vec<String> = subject.into_iter().flatten().collect();
            eprintln!(
                "[warn] {} {}: {}",
                finding.year,
                subject.join(" "),
                finding.detail
            );
        }
        eprintln!(
            "[ok] Form 1065 book summary generated ({})",
            if report.complete {
                "complete"
            } else {
                "provisional until the warnings are settled"
            }
        );
    }
    Ok(())
}

fn lines(key: &'static str, title: &str, lines: &[Line]) -> Section<'static> {
    Section {
        key,
        title: title.into(),
        partner: None,
        rows: lines
            .iter()
            .map(|row| Row {
                line: row.line.into(),
                title: row.title.into(),
                amount: row.amount_minor,
                ..Row::default()
            })
            .collect(),
    }
}

fn sections(report: &Form1065) -> Vec<Section<'_>> {
    let mut sections = vec![
        lines("page_1", "Page 1", &report.page_1),
        Section {
            key: "page_1_sources",
            title: "Accounts behind page 1 (deductions are negative)".into(),
            partner: None,
            rows: report
                .page_1_sources
                .iter()
                .map(|row| Row {
                    line: row.line.number().into(),
                    title: row.title.clone(),
                    account: row
                        .account
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                    amount: row.amount_minor,
                    ..Row::default()
                })
                .collect(),
        },
        lines("schedule_k", "Schedule K", &report.schedule_k),
        lines(
            "self_employment",
            "Self-employment worksheet",
            &report.self_employment,
        ),
        lines("schedule_m1", "Schedule M-1", &report.schedule_m1),
        lines("schedule_m2", "Schedule M-2", &report.schedule_m2),
    ];
    for partner in &report.partners {
        sections.push(Section {
            key: "schedule_k1",
            title: format!(
                "Schedule K-1: {} (from {}% to {}%)",
                partner.name, partner.beginning_percent, partner.ending_percent
            ),
            partner: Some(partner),
            rows: partner_rows(partner),
        });
    }
    sections
}

fn partner_rows(partner: &PartnerK1) -> Vec<Row> {
    let row = |line: &str, title: &str, amount| Row {
        line: line.into(),
        title: title.into(),
        amount,
        ..Row::default()
    };
    let mut rows = Vec::new();
    if let Some(shares) = &partner.beginning_liabilities {
        rows.push(row(
            "K1",
            "Beginning nonrecourse liabilities",
            shares.nonrecourse_minor,
        ));
        rows.push(row(
            "K1",
            "Beginning recourse liabilities",
            shares.recourse_minor,
        ));
    }
    if let Some(shares) = &partner.ending_liabilities {
        rows.push(row(
            "K1",
            "Ending nonrecourse liabilities",
            shares.nonrecourse_minor,
        ));
        rows.push(row(
            "K1",
            "Ending recourse liabilities",
            shares.recourse_minor,
        ));
    }
    let capital = &partner.capital;
    rows.extend([
        row("L", "Beginning capital account", capital.beginning_minor),
        row(
            "L",
            "Capital contributed during the year",
            capital.contributed_minor,
        ),
        row(
            "L",
            "Current-year net income (loss)",
            capital.net_income_minor,
        ),
        row("L", "Other increase (decrease)", capital.other_change_minor),
        row(
            "L",
            "Withdrawals and distributions",
            capital.distributions_minor,
        ),
        row("L", "Ending capital account", capital.ending_minor),
    ]);
    rows.extend(partner.boxes.iter().map(|part| Row {
        code: part.code.unwrap_or_default(),
        ..row(part.number, part.title, part.amount_minor)
    }));
    rows
}

fn render_table(report: &Form1065) -> String {
    let mut rendered = format!(
        "Form 1065 book summary, {} ({})\nNot tax advice; not a filed form.\n",
        report.year, report.currency
    );
    for section in sections(report) {
        let mut table = Table::new();
        table.load_preset(comfy_table::presets::UTF8_FULL);
        table.set_header(["Line", "Code", "Title", "Account", "Amount"]);
        if let Some(column) = table.column_mut(4) {
            column.set_cell_alignment(CellAlignment::Right);
        }
        for row in section.rows {
            let amount = Money::from_minor(i128::from(row.amount), Currency::USD);
            table.add_row([
                row.line,
                row.code.into(),
                row.title,
                row.account,
                format_money_grouped(amount),
            ]);
        }
        let _ = write!(rendered, "\n{}\n{table}\n", section.title);
    }
    rendered
}

fn render_csv(report: &Form1065) -> Result<String, CliError> {
    let year = report.year.to_string();
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer
        .write_record([
            "section",
            "partner",
            "line",
            "code",
            "title",
            "account_code",
            "amount",
            "currency",
            "year",
            "complete",
        ])
        .map_err(|error| csv_error(&error))?;
    for section in sections(report) {
        let partner = section
            .partner
            .map(|partner| partner.owner.to_string())
            .unwrap_or_default();
        for row in section.rows {
            writer
                .write_record([
                    section.key,
                    &partner,
                    &row.line,
                    row.code,
                    &row.title,
                    &row.account,
                    &row.amount.to_string(),
                    report.currency,
                    &year,
                    if report.complete { "true" } else { "false" },
                ])
                .map_err(|error| csv_error(&error))?;
        }
    }
    finish_csv(writer)
}
