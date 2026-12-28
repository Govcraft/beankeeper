//! Vendor totals: reportable asset outflows grouped by vendor identity.

use std::collections::BTreeMap;

use beankeeper::types::{AccountType, Currency, DebitOrCredit, Money};
use comfy_table::Table;
use serde::Serialize;
use serde_json::Value;

use super::{TaxEntry, TaxReport, add, csv_error, finish_csv};
use crate::db::ids::TransactionId;
use crate::error::CliError;
use crate::output::amounts::MoneyField;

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
    payment_count: i64,
    total: i64,
}

pub(super) fn build(
    entries: &[TaxEntry],
    threshold: VendorThreshold,
) -> Result<VendorSummary, CliError> {
    let mut vendors = BTreeMap::new();
    let mut grouped = BTreeMap::<TransactionId, Vec<&TaxEntry>>::new();
    for entry in entries {
        grouped.entry(entry.transaction_id).or_default().push(entry);
    }
    for lines in grouped.into_values() {
        if !reportable_vendor_outflow(&lines)? {
            continue;
        }
        let Some(identity) = vendor_identity(&lines)? else {
            continue;
        };
        let amount = lines
            .iter()
            .filter(|entry| entry.direction.is_debit())
            .try_fold(0_i64, |total, entry| {
                let mut next = total;
                add(&mut next, entry.amount)?;
                Ok::<_, CliError>(next)
            })?;
        if amount == 0 {
            continue;
        }
        let row = vendors
            .entry(identity.key.clone())
            .or_insert_with(|| AccumulatedVendor {
                payee: identity.payee.clone(),
                tin: None,
                payee_address: None,
                payment_count: 0,
                total: 0,
            });
        merge_detail(
            &mut row.tin,
            identity.tin.as_deref(),
            "tin",
            &identity.payee,
        )?;
        merge_detail(
            &mut row.payee_address,
            identity.address.as_deref(),
            "payee_address",
            &identity.payee,
        )?;
        add(&mut row.total, amount)?;
        add(&mut row.payment_count, 1)?;
    }
    Ok(VendorSummary {
        threshold: MoneyField::new("threshold", threshold.money()),
        vendors: {
            let mut rows: Vec<_> = vendors
                .into_values()
                .filter(|row| row.total >= threshold.minor)
                .map(|row| VendorRow {
                    payee: row.payee,
                    tin: row.tin,
                    payee_address: row.payee_address,
                    payment_count: row.payment_count,
                    total: MoneyField::new(
                        "total",
                        Money::from_minor(i128::from(row.total), threshold.currency),
                    ),
                    meets_threshold: true,
                })
                .collect();
            rows.sort_by(|left, right| left.payee.cmp(&right.payee));
            rows
        },
    })
}

struct VendorIdentity {
    key: String,
    payee: String,
    tin: Option<String>,
    address: Option<String>,
}

fn reportable_vendor_outflow(lines: &[&TaxEntry]) -> Result<bool, CliError> {
    if processor_settled(lines) {
        return Ok(false);
    }
    // Classified cash settles the direction. Without it, a customer paying an
    // invoice and a vendor being paid for equipment have the same shape.
    if lines.iter().any(|entry| entry.is_cash) {
        let mut paid = 0;
        let mut received = 0;
        for entry in lines.iter().filter(|entry| entry.is_cash) {
            let side = if entry.direction.is_debit() {
                &mut received
            } else {
                &mut paid
            };
            add(side, entry.amount)?;
        }
        return Ok(paid > received);
    }
    let credits_asset = lines.iter().any(|entry| {
        entry.direction == DebitOrCredit::Credit && entry.account_type == AccountType::Asset
    });
    let credits_revenue = lines.iter().any(|entry| {
        entry.direction == DebitOrCredit::Credit && entry.account_type == AccountType::Revenue
    });
    let debits_asset = lines
        .iter()
        .any(|entry| entry.direction.is_debit() && entry.account_type == AccountType::Asset);
    Ok(credits_asset && !(credits_revenue && debits_asset))
}

fn processor_settled(lines: &[&TaxEntry]) -> bool {
    let Some(metadata) = lines.first().and_then(|entry| {
        entry
            .metadata
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    }) else {
        return false;
    };
    matches!(
        metadata
            .get("payment_method")
            .or_else(|| metadata.get("method"))
            .and_then(Value::as_str),
        Some("payment_card" | "third_party_network" | "card" | "tpso")
    )
}

fn vendor_identity(lines: &[&TaxEntry]) -> Result<Option<VendorIdentity>, CliError> {
    let first = lines.first().copied().ok_or_else(|| {
        CliError::Validation("vendor report encountered a transaction with no entries".into())
    })?;
    let metadata = first
        .metadata
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let vendor_id = metadata
        .as_ref()
        .and_then(|value| optional_text(value, "vendor_id"))
        .map(normalize_payee)
        .filter(|value| !value.is_empty());
    let payee = metadata
        .as_ref()
        .and_then(|value| optional_text(value, "payee"))
        .map(normalize_payee)
        .filter(|value| !value.is_empty());
    let counterparty_id = first
        .vendor_party_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let counterparty_name = first
        .vendor_party_name
        .as_deref()
        .map(normalize_payee)
        .filter(|value| !value.is_empty());
    let (key, display) = if let Some(vendor_id) = vendor_id {
        let display = payee
            .clone()
            .or(counterparty_name.clone())
            .unwrap_or_else(|| vendor_id.clone());
        (format!("vendor_id:{vendor_id}"), display)
    } else if let Some(counterparty_id) = counterparty_id {
        let display = counterparty_name
            .clone()
            .or(payee.clone())
            .unwrap_or(counterparty_id.clone());
        (format!("party:{counterparty_id}"), display)
    } else if let Some(payee) = payee.clone() {
        (format!("payee:{payee}"), payee)
    } else {
        return Ok(None);
    };
    let tin = metadata
        .as_ref()
        .map(|value| optional_detail(value, "tin", &display))
        .transpose()?
        .flatten()
        .map(ToOwned::to_owned);
    let address = metadata
        .as_ref()
        .map(|value| optional_detail(value, "payee_address", &display))
        .transpose()?
        .flatten()
        .map(ToOwned::to_owned);
    Ok(Some(VendorIdentity {
        key,
        payee: display,
        tin,
        address,
    }))
}

fn optional_text<'a>(metadata: &'a Value, key: &str) -> Option<&'a str> {
    metadata
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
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
    format!(
        "1099 vendor book summary ({} to {}) ({})\nThreshold: {} {}\nNot tax advice; not a filed form.\n\n{table}",
        report.period().from(),
        report.period().to(),
        report.currency(),
        report.summary.threshold.decimal(),
        report.currency()
    )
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
