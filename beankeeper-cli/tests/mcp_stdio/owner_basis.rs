use std::path::Path;

use assert_cmd::prelude::*;
use serde_json::{Value, json};

use super::{Client, TestResult, bk, tempdir, tool_names};

#[test]
fn an_agent_records_partners_and_reads_their_basis() -> TestResult {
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
    for (code, kind) in [
        ("1000", "asset"),
        ("2100", "liability"),
        ("3110", "equity"),
        ("4000", "revenue"),
    ] {
        client.success(
            "account_create",
            &json!({"company": "acme", "code": code, "name": code, "account_type": kind}),
        )?;
    }
    for (reference, date, debit, credit, amount) in [
        ("sale", "2025-03-01", "1000", "4000", "900.00"),
        ("loan", "2025-04-01", "1000", "2100", "1000.00"),
        ("draw", "2025-05-01", "3110", "1000", "100.00"),
    ] {
        client.success(
            "txn_post",
            &json!({
                "company": "acme", "description": reference, "reference": reference, "date": date,
                "debits": [{"account": debit, "amount": amount}],
                "credits": [{"account": credit, "amount": amount}]
            }),
        )?;
    }

    let setup = json!({
        "entity": {"kind": "partnership"},
        "first_year": 2025,
        "owners": [
            {
                "id": "pat", "name": "Pat", "opening_basis_minor": 0,
                "interests": [{"from": "2025-01-01", "units": 2}],
                "distribution_accounts": ["3110"]
            },
            {
                "id": "quinn", "name": "Quinn", "opening_basis_minor": 0,
                "interests": [{"from": "2025-01-01", "units": 1}]
            }
        ]
    });
    let recorded = client.success(
        "owner_basis_setup",
        &json!({"company": "acme", "setup": setup}),
    )?;
    let year = json!({"company": "acme", "year": 2025});
    let open = client.success("owner_basis_worksheet", &year)?;
    assert_eq!(open["complete"], false);
    assert_eq!(open["unresolved"][0]["kind"], "liability_unclassified");
    assert_eq!(open["unresolved"][0]["account"], "2100");

    // Some clients send structured arguments as JSON text.
    let facts = json!({
        "year": 2025,
        "liabilities": [{"account": "2100", "sharing": {"kind": "nonrecourse"}}]
    });
    client.success(
        "owner_basis_year",
        &json!({"company": "acme", "facts": facts.to_string()}),
    )?;
    let worksheet = client.success("owner_basis_worksheet", &year)?;
    assert_eq!(worksheet["complete"], true, "{worksheet}");
    let basis: Vec<&Value> = worksheet["owners"]
        .as_array()
        .ok_or("missing owners")?
        .iter()
        .map(|owner| &owner["result"]["ending_outside_basis_minor"])
        .collect();
    assert_eq!(basis, [&json!(116_667), &json!(63_333)]);

    require_form_1065(&mut client, &path)?;

    let shown = client.success("owner_basis_show", &json!({"company": "acme"}))?;
    assert_eq!(shown["setup"]["receipt"], recorded["receipt"]);
    let conflict = client.call(
        "owner_basis_year",
        &json!({"company": "acme", "facts": {"year": 2025}}),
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
    assert!(names.contains("owner_basis_worksheet") && names.contains("owner_basis_show"));
    assert!(!names.contains("owner_basis_setup") && !names.contains("owner_basis_year"));
    Ok(())
}

/// Agents and the CLI read the same Form 1065 report.
fn require_form_1065(client: &mut Client, path: &Path) -> TestResult {
    let form = client.success(
        "report",
        &json!({"company": "acme", "kind": "form-1065", "year": 2025}),
    )?;
    assert_eq!(form["complete"], false);
    assert_eq!(form["partners"][0]["boxes"][0]["amount_minor"], 60_000);
    assert_eq!(form["partners"][0]["capital"]["ending_minor"], 50_000);
    let output = bk(path)?
        .args(["--json", "--company", "acme", "report", "form-1065"])
        .args(["--year", "2025"])
        .assert()
        .success();
    let cli: Value = serde_json::from_slice(&output.get_output().stdout)?;
    assert_eq!(form, cli["data"]);
    Ok(())
}
