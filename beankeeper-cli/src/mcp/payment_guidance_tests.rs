//! Pins the aging and payment-routing guidance that agents read at discovery.
//!
//! An agent that never loads the skill must still learn from the published
//! catalog what aging `method` and `link_key` mean and which tool records that
//! a payment paid an invoice.

use super::{LedgerAccess, SERVER_INSTRUCTIONS};
use serde_json::Value;

type TestResult = Result<(), String>;

fn tool(name: &str) -> Result<rmcp::model::Tool, String> {
    LedgerAccess::ReadWrite
        .tools()
        .into_iter()
        .find(|tool| tool.name == name)
        .ok_or_else(|| format!("{name} is not published"))
}

fn description(name: &str) -> Result<String, String> {
    tool(name)?
        .description
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| format!("{name} has no description"))
}

/// The published description of one field of one `report` kind.
fn report_field(kind: &str, field: &str) -> Result<String, String> {
    let schema = Value::Object(tool("report")?.input_schema.as_ref().clone());
    schema["oneOf"]
        .as_array()
        .ok_or("report schema has no variants")?
        .iter()
        .find(|variant| variant["properties"]["kind"]["const"] == kind)
        .and_then(|variant| variant["properties"][field]["description"].as_str())
        .map(str::to_owned)
        .ok_or_else(|| format!("report {kind} does not describe {field}: {schema}"))
}

fn assert_mentions(subject: &str, text: &str, phrases: &[&str]) {
    for phrase in phrases {
        assert!(text.contains(phrase), "{subject} omits {phrase:?}: {text}");
    }
}

#[test]
fn report_description_explains_aging_fields_and_points_to_document_aging() -> TestResult {
    assert_mentions(
        "report",
        &description("report")?,
        &[
            "method, link_key",
            "by posting date",
            "use document_aging",
            "method specific (default)",
            "fifo applies all payments oldest-first",
            "link_key (default applies_to) is the payment's metadata key pointing at its charge",
            "txn:<id>",
            "Settlement mode matches payments to charges by link_key",
        ],
    );
    Ok(())
}

#[test]
fn aging_and_reconciliation_schemas_describe_method_and_link_key() -> TestResult {
    assert_mentions(
        "aging method",
        &report_field("aging", "method")?,
        &["`specific` (default)", "`fifo`", "oldest-first"],
    );
    assert_mentions(
        "aging link_key",
        &report_field("aging", "link_key")?,
        &[
            "pointing at the charge it paid",
            "`applies_to`",
            "reference",
            "`\"#122\"` is a reference",
            "`\"txn:<id>\"`",
            "array",
            "digits-only",
        ],
    );
    assert_mentions(
        "reconciliation link_key",
        &report_field("reconciliation", "link_key")?,
        &[
            "pointing at the charge it paid",
            "`applies_to`",
            "`\"txn:<id>\"`",
        ],
    );
    Ok(())
}

#[test]
fn payment_tools_state_which_one_records_an_invoice_payment() -> TestResult {
    for (name, phrases) in [
        (
            "document_allocate",
            &["payment paid typed invoices or bills", "applies_to"][..],
        ),
        (
            "document_aging",
            &["due-date aging", "by posting date", "report kind aging"][..],
        ),
        (
            "txn_link",
            &[
                "source_id is the payment and target_id the charge it paid",
                "typed invoices and bills use document_allocate",
            ][..],
        ),
        (
            "txn_meta_set",
            &[
                "applies_to is set only when posting a payment",
                "points at the charge it paid",
                "a tag shared by payment and invoice links nothing",
                "document_allocate for typed invoices and bills",
                "txn_link with kind payment",
            ][..],
        ),
        (
            "txn_meta_unset",
            &["applies_to is a payment's link to the charge it paid"][..],
        ),
    ] {
        assert_mentions(name, &description(name)?, phrases);
    }
    Ok(())
}

#[test]
fn server_instructions_route_payments_without_naming_write_tools() {
    assert_mentions(
        "server instructions",
        SERVER_INSTRUCTIONS,
        &[
            "ask which invoice it covers",
            "record the link as you post",
            "typed invoice or bill",
            "applies_to",
            "txn:<id>",
        ],
    );
    // Read-only connections see these instructions too, so they never name a
    // write tool the connection may not list.
    for write in ["document_allocate", "txn_link", "txn_meta_set", "txn_post"] {
        assert!(!SERVER_INSTRUCTIONS.contains(write), "{write}");
    }
}
