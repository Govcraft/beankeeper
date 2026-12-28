//! Vendor totals: payments grouped by vendor identity.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
};

use beankeeper::types::{Currency, Money};
use comfy_table::Table;
use serde::Serialize;
use serde_json::Value;

use super::left_out::{Evidence, LeftOutDetail, LeftOutReason, LeftOutRow, LeftOutTotal, Posting};
use super::{Period, TaxReport, add, csv_error, finish_csv};
use crate::db::ids::TransactionId;
use crate::error::CliError;
use crate::output::amounts::{MoneyField, format_money};

/// Nonnegative minimum paid to a vendor, in one currency.
#[derive(Debug, Clone, Copy)]
pub struct VendorThreshold {
    minor: i64,
    currency: Currency,
}

impl VendorThreshold {
    /// Validate a vendor report threshold.
    ///
    /// # Errors
    /// Returns [`CliError::Validation`] for a negative amount or for an amount
    /// outside the supported minor-unit range.
    pub fn new(money: Money) -> Result<Self, CliError> {
        let minor = i64::try_from(money.amount().minor_units()).map_err(|_| {
            CliError::Validation("vendor threshold exceeds the minor-unit range".into())
        })?;
        if minor < 0 {
            return Err(CliError::Validation(
                "--threshold must be nonnegative".into(),
            ));
        }
        Ok(Self {
            minor,
            currency: money.currency(),
        })
    }

    /// The validated threshold and its currency.
    #[must_use]
    pub fn money(self) -> Money {
        Money::from_minor(i128::from(self.minor), self.currency)
    }
}

impl TryFrom<(super::VendorMinimum, Currency)> for VendorThreshold {
    type Error = CliError;

    fn try_from((amount, currency): (super::VendorMinimum, Currency)) -> Result<Self, Self::Error> {
        let minor = amount.0.minor_units(currency)?;
        Ok(Self { minor, currency })
    }
}

/// Vendor payments meeting the requested threshold.
#[derive(Serialize)]
pub struct VendorSummary {
    #[serde(flatten)]
    threshold: MoneyField,
    vendors: Vec<VendorRow>,
    left_out_totals: Vec<LeftOutTotal>,
    left_out: Vec<LeftOutRow>,
}

impl VendorSummary {
    /// Minimum included total in the report currency.
    #[must_use]
    pub const fn threshold(&self) -> Money {
        self.threshold.money()
    }

    /// Included vendors, ordered by payee.
    #[must_use]
    pub fn vendors(&self) -> &[VendorRow] {
        &self.vendors
    }

    /// Payments the summary does not count, ordered by payee and reason. The
    /// threshold does not apply to these rows.
    #[must_use]
    pub fn left_out(&self) -> &[LeftOutRow] {
        &self.left_out
    }

    /// Count and total for each reason, covering every payment left out even
    /// when [`Self::left_out`] lists only some of them.
    #[must_use]
    pub fn left_out_totals(&self) -> &[LeftOutTotal] {
        &self.left_out_totals
    }

    /// Keep the left-out rows the caller asked for. The totals stay complete.
    pub(super) fn with_detail(mut self, detail: LeftOutDetail) -> Self {
        if detail == LeftOutDetail::MoneyPaid {
            self.left_out.retain(|row| row.reason.moves_money());
        }
        self
    }

    /// One line per reason with its payment count and total, or none.
    pub(super) fn left_out_note(&self) -> Option<String> {
        if self.left_out_totals.is_empty() {
            return None;
        }
        let mut note = String::from("Left out (--json lists payees and transactions):");
        for row in &self.left_out_totals {
            let _ = write!(
                note,
                "\n- {}: {} for {}",
                row.reason,
                row.payment_count,
                format_money(row.total())
            );
        }
        Some(note)
    }
}

/// Payments attributed to one recorded vendor.
#[derive(Serialize)]
pub struct VendorRow {
    /// Display name: linked counterparty, `vendor_id`, or normalized payee.
    pub payee: String,
    /// Taxpayer identification number, when recorded.
    pub tin: Option<String>,
    /// Mailing address, when recorded.
    pub payee_address: Option<String>,
    /// Number of payments counted for the payee.
    pub payment_count: i64,
    /// Payee text on the payments, which can differ from the display name.
    pub recorded_payees: BTreeSet<String>,
    #[serde(flatten)]
    total: MoneyField,
    meets_threshold: bool,
}

impl VendorRow {
    /// Total paid in the report currency.
    #[must_use]
    pub const fn total(&self) -> Money {
        self.total.money()
    }
}

struct AccumulatedVendor {
    payee: String,
    tin: Option<String>,
    payee_address: Option<String>,
    tally: Tally,
}

/// Payments gathered into one report row.
#[derive(Default)]
pub(super) struct Tally {
    pub(super) payment_count: i64,
    pub(super) total: i64,
    pub(super) recorded_payees: BTreeSet<String>,
    pub(super) transaction_ids: Vec<TransactionId>,
}

impl Tally {
    fn push(&mut self, posting: &Posting<'_>) -> Result<(), CliError> {
        add(&mut self.total, posting.amount()?)?;
        add(&mut self.payment_count, 1)?;
        self.recorded_payees.extend(posting.text("payee"));
        self.transaction_ids.push(posting.id);
        Ok(())
    }
}

pub(super) fn build(
    postings: &[Posting<'_>],
    evidence: &Evidence,
    period: Period,
    threshold: VendorThreshold,
) -> Result<VendorSummary, CliError> {
    let mut vendors = BTreeMap::new();
    let mut skipped = BTreeMap::<_, Tally>::new();
    for posting in postings
        .iter()
        .filter(|posting| (period.from()..=period.to()).contains(&posting.date))
    {
        let name = vendor_name(posting);
        let reason = evidence.reason(posting)?;
        let (Some((key, payee)), None) = (&name, reason) else {
            // Without a payee, only money that was paid out is worth a look.
            let reason = match (&name, reason) {
                (None, Some(reason)) if !reason.moves_money() => continue,
                (_, reason) => reason.unwrap_or(LeftOutReason::NoPayee),
            };
            skipped
                .entry((name.map(|(_, payee)| payee), reason))
                .or_default()
                .push(posting)?;
            continue;
        };
        let row = vendors
            .entry(key.clone())
            .or_insert_with(|| AccumulatedVendor {
                payee: payee.clone(),
                tin: None,
                payee_address: None,
                tally: Tally::default(),
            });
        if let Some(metadata) = &posting.metadata {
            let tin = optional_detail(metadata, "tin", payee)?;
            let address = optional_detail(metadata, "payee_address", payee)?;
            merge_detail(&mut row.tin, tin, "tin", payee)?;
            merge_detail(&mut row.payee_address, address, "payee_address", payee)?;
        }
        row.tally.push(posting)?;
    }
    let (listed, below): (Vec<_>, Vec<_>) = vendors
        .into_values()
        .partition(|row| row.tally.total >= threshold.minor);
    let mut vendors: Vec<_> = listed
        .into_iter()
        .map(|row| VendorRow {
            payee: row.payee,
            tin: row.tin,
            payee_address: row.payee_address,
            payment_count: row.tally.payment_count,
            recorded_payees: row.tally.recorded_payees,
            total: MoneyField::from_minor("total", row.tally.total, threshold.currency),
            meets_threshold: true,
        })
        .collect();
    vendors.sort_by(|left, right| left.payee.cmp(&right.payee));
    let mut left_out: Vec<_> = skipped
        .into_iter()
        .map(|((payee, reason), tally)| LeftOutRow::new(payee, reason, tally, threshold.currency))
        .chain(below.into_iter().map(|row| {
            LeftOutRow::new(
                Some(row.payee),
                LeftOutReason::BelowThreshold,
                row.tally,
                threshold.currency,
            )
        }))
        .collect();
    left_out.sort_by(|left, right| (&left.payee, left.reason).cmp(&(&right.payee, right.reason)));
    Ok(VendorSummary {
        threshold: MoneyField::new("threshold", threshold.money()),
        vendors,
        left_out_totals: LeftOutTotal::sum(&left_out, threshold.currency)?,
        left_out,
    })
}

/// Grouping key and display name: `vendor_id`, then party, then payee.
fn vendor_name(posting: &Posting<'_>) -> Option<(String, String)> {
    let payee = posting.text("payee");
    let party = posting.vendor.map(|(id, name)| {
        (
            id,
            name.map(normalize_payee).filter(|name| !name.is_empty()),
        )
    });
    if let Some(vendor_id) = posting.text("vendor_id") {
        let display = payee
            .or(party.and_then(|(_, name)| name))
            .unwrap_or_else(|| vendor_id.clone());
        Some((format!("vendor_id:{vendor_id}"), display))
    } else if let Some((id, name)) = party {
        let display = name.or(payee).unwrap_or_else(|| id.to_owned());
        Some((format!("party:{id}"), display))
    } else {
        payee.map(|payee| (format!("payee:{payee}"), payee))
    }
}

pub(super) fn normalize_payee(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn optional_detail<'a>(
    metadata: &'a Value,
    key: &str,
    payee: &str,
) -> Result<Option<&'a str>, CliError> {
    match metadata.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok((!value.trim().is_empty()).then_some(value)),
        Some(_) => Err(CliError::Validation(format!(
            "{key} metadata for payee '{payee}' must be a string"
        ))),
    }
}

fn merge_detail(
    stored: &mut Option<String>,
    value: Option<&str>,
    key: &str,
    payee: &str,
) -> Result<(), CliError> {
    if let Some(value) = value {
        match stored {
            Some(existing) if existing != value => {
                return Err(CliError::Validation(format!(
                    "conflicting {key} metadata for payee '{payee}'; correct the payment metadata before exporting"
                )));
            }
            None => *stored = Some(value.into()),
            Some(_) => (),
        }
    }
    Ok(())
}

pub(super) fn render_table(report: &TaxReport<VendorSummary>) -> String {
    let mut table = Table::new();
    table.load_preset(comfy_table::presets::UTF8_FULL);
    table.set_header([
        "Payee",
        "TIN",
        "Address",
        "Payments",
        "Total",
        "Meets threshold",
    ]);
    for row in &report.summary.vendors {
        table.add_row([
            row.payee.clone(),
            row.tin.clone().unwrap_or_default(),
            row.payee_address.clone().unwrap_or_default(),
            row.payment_count.to_string(),
            row.total.decimal(),
            row.meets_threshold.to_string(),
        ]);
    }
    let mut rendered = format!(
        "1099 vendor book summary ({} to {}) ({})\nThreshold: {} {}\nNot tax advice; not a filed form.\n\n{table}",
        report.period().from(),
        report.period().to(),
        report.currency(),
        report.summary.threshold.decimal(),
        report.currency()
    );
    if let Some(note) = report.summary.left_out_note() {
        rendered.push_str("\n\n");
        rendered.push_str(&note);
    }
    rendered
}

/// Export a typed vendor book summary using the CLI's CSV columns.
///
/// # Errors
/// Returns [`CliError`] if CSV serialization fails.
pub fn render_csv(report: &TaxReport<VendorSummary>) -> Result<String, CliError> {
    let from = report.period().from().to_string();
    let to = report.period().to().to_string();
    let currency = report.currency();
    let mut writer = csv::Writer::from_writer(Vec::new());
    writer
        .write_record([
            "payee",
            "tin",
            "payee_address",
            "payment_count",
            "total",
            "meets_threshold",
            "threshold",
            "currency",
            "from",
            "to",
        ])
        .map_err(|error| csv_error(&error))?;
    for row in &report.summary.vendors {
        writer
            .write_record([
                &row.payee,
                row.tin.as_deref().unwrap_or(""),
                row.payee_address.as_deref().unwrap_or(""),
                &row.payment_count.to_string(),
                &row.total.minor_units().to_string(),
                &row.meets_threshold.to_string(),
                &report.summary.threshold.minor_units().to_string(),
                currency.code(),
                &from,
                &to,
            ])
            .map_err(|error| csv_error(&error))?;
    }
    finish_csv(writer)
}
