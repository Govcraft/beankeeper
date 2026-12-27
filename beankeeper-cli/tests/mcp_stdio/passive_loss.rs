use assert_cmd::prelude::*;
use serde_json::json;

use super::{Client, TestResult, bk, tempdir, tool_names};

#[test]
fn an_agent_records_rentals_and_reads_form_8582() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("books.db");
    bk(&path)?.arg("init").assert().success();
    bk(&path)?
        .args(["company", "create", "acme", "Acme"])
        .assert()
        .success();
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    for (code, kind) in [("1000", "asset"), ("4000", "revenue"), ("5000", "expense")] {
        client.success(
            "account_create",
            &json!({"company": "acme", "code": code, "name": code, "account_type": kind}),
        )?;
    }
    for (reference, debit, credit, amount) in [
        ("rent", "1000", "4000", "9000.00"),
        ("roof repair", "5000", "1000", "40000.00"),
    ] {
        client.success(
            "txn_post",
            &json!({
                "company": "acme", "description": reference, "reference": reference,
                "date": "2025-06-01",
                "debits": [{"account": debit, "amount": amount}],
                "credits": [{"account": credit, "amount": amount}]
            }),
        )?;
    }
    let setup = json!({
        "first_year": 2025,
        "activities": [{
            "id": "elm", "name": "12 Elm Street", "kind": "rental_real_estate",
            "accounts": [
                {"account": "4000", "item": "rents"},
                {"account": "5000", "item": "repairs"}
            ]
        }]
    });
    let recorded = client.success(
        "passive_loss_setup",
        &json!({"company": "acme", "setup": setup}),
    )?;
    let year = json!({"company": "acme", "year": 2025});
    let open = client.success("passive_loss_worksheet", &year)?;
    assert_eq!(open["complete"], false);
    assert_eq!(open["unresolved"][0]["kind"], "year_facts_missing");

    // Some clients send structured arguments as JSON text.
    let facts = json!({
        "year": 2025, "filing_status": "married_joint",
        "other_modified_agi_minor": 11_000_000,
        "activities": [{
            "activity": "elm", "participation": "active", "customer_use": {"kind": "long_term"}
        }]
    });
    client.success(
        "passive_loss_year",
        &json!({"company": "acme", "facts": facts.to_string()}),
    )?;
    let worksheet = client.success("passive_loss_worksheet", &year)?;
    assert_eq!(worksheet["complete"], true, "{worksheet}");
    // 110,000 of income leaves a 20,000 allowance for the 31,000 loss.
    let totals = &worksheet["totals"];
    assert_eq!(totals["net_before_limits_minor"], -3_100_000);
    assert_eq!(totals["net_after_limits_minor"], -2_000_000);
    assert_eq!(totals["suspended_minor"], 1_100_000);

    let shown = client.success("passive_loss_show", &json!({"company": "acme"}))?;
    assert_eq!(shown["setup"]["receipt"], recorded["receipt"]);
    let conflict = client.call(
        "passive_loss_year",
        &json!({"company": "acme", "facts": {
            "year": 2025, "filing_status": "single", "activities": []
        }}),
    )?;
    assert_eq!(conflict["result"]["isError"], true, "{conflict}");
    let receipt = &shown["years"][0]["receipt"];
    assert!(conflict.to_string().contains(&receipt.to_string()));

    let mut command = bk(&path)?;
    command.args(["mcp", "serve", "--read-only"]);
    let mut reader = Client::spawn(command)?;
    reader.initialize()?;
    let listed = reader.request("tools/list", &json!({}))?;
    let names = tool_names(&listed)?;
    assert!(names.contains("passive_loss_worksheet") && names.contains("passive_loss_show"));
    assert!(!names.contains("passive_loss_setup") && !names.contains("passive_loss_year"));
    Ok(())
}
