//! Account listings and reports show recategorized lines under their current account.

use std::error::Error;

use serde_json::{Value, json};

use super::{Fixture, cli_data, create_recategory};
use crate::{Client, TestResult, payload, posting};

fn sale(agent: &mut Client, reference: &str) -> Result<Value, Box<dyn Error>> {
    Ok(agent.success("txn_post", &posting(reference))?["id"].clone())
}

fn ids(rows: &Value) -> Result<Vec<Value>, Box<dyn Error>> {
    Ok(rows
        .as_array()
        .ok_or("missing transaction rows")?
        .iter()
        .map(|row| row["id"].clone())
        .collect())
}

fn listed(agent: &mut Client, filters: &Value) -> Result<Vec<Value>, Box<dyn Error>> {
    let mut args = json!({"company":"acme"});
    merge(&mut args, filters)?;
    ids(&agent.success("txn_list", &args)?)
}

fn counted(agent: &mut Client, filters: &Value) -> Result<Value, Box<dyn Error>> {
    let mut args = json!({"company":"acme", "count":true});
    merge(&mut args, filters)?;
    Ok(agent.success("txn_list", &args)?["count"].clone())
}

fn merge(target: &mut Value, extra: &Value) -> TestResult {
    let target = target
        .as_object_mut()
        .ok_or("arguments are not an object")?;
    for (key, value) in extra.as_object().ok_or("filters are not an object")? {
        target.insert(key.clone(), value.clone());
    }
    Ok(())
}

fn recategorize(agent: &mut Client, original: &Value, to: &str) -> Result<Value, Box<dyn Error>> {
    agent.success(
        "txn_recategorize",
        &json!({"company":"acme","id":original,"to_account":to}),
    )
}

fn ledger_account(agent: &mut Client, code: &str) -> Result<Value, Box<dyn Error>> {
    let report = agent.success(
        "report",
        &json!({"company":"acme","kind":"ledger","account":[code]}),
    )?;
    Ok(report["accounts"][0].clone())
}

fn assert_net_activity(agent: &mut Client, code: &str, net: (i64, i64)) -> TestResult {
    let balance = agent.success(
        "report",
        &json!({"company":"acme","kind":"balance","account":code}),
    )?;
    assert_eq!(
        (&balance["net_debit_total"], &balance["net_credit_total"]),
        (&json!(net.0), &json!(net.1)),
        "{balance}"
    );
    let ledger = ledger_account(agent, code)?;
    assert_eq!(
        (&ledger["net_total_debits"], &ledger["net_total_credits"]),
        (&json!(net.0), &json!(net.1)),
        "{ledger}"
    );
    assert_eq!(ledger["total_debits"], balance["debit_total"]);
    assert_eq!(ledger["total_credits"], balance["credit_total"]);
    Ok(())
}

fn assert_pages(agent: &mut Client, account: &str, expected: &[&Value]) -> TestResult {
    for offset in 0..=expected.len() {
        let response = agent.call(
            "txn_list",
            &json!({"company":"acme","account":account,"limit":1,"offset":offset}),
        )?;
        let page = ids(&payload(&response)?)?;
        assert_eq!(
            page,
            expected
                .get(offset)
                .map(|id| vec![(*id).clone()])
                .unwrap_or_default()
        );
        assert_eq!(
            response["result"]["_meta"]["pagination"]["total"],
            expected.len()
        );
    }
    Ok(())
}

#[test]
fn recategorized_lines_list_under_their_current_account_across_cli_and_mcp() -> TestResult {
    let fixture = Fixture::new(true)?;
    let credential = fixture.issue("drainer", "ledger/read,ledger/post", &[])?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    create_recategory(&mut owner)?;
    owner.success(
        "account_create",
        &json!({"company":"acme","code":"4200","name":"Consulting","account_type":"revenue"}),
    )?;
    let [a, b, c] = [
        sale(&mut agent, "sale-a")?,
        sale(&mut agent, "sale-b")?,
        sale(&mut agent, "sale-c")?,
    ];
    let before = agent.success("txn_show", &json!({"company":"acme","id":a}))?;

    let moved_a = recategorize(&mut agent, &a, "4100")?;
    let moved_b = cli_data(fixture.command(&credential)?.args([
        "txn",
        "recategorize",
        "--id",
        &b.to_string(),
        "--to-account",
        "4200",
    ]))?;

    let suspense = json!({"account":"4000"});
    assert_eq!(listed(&mut agent, &suspense)?, [c.clone()]);
    assert_eq!(counted(&mut agent, &suspense)?, 1);
    assert_pages(&mut agent, "4000", &[&c])?;
    let full = json!({"account":"4000","include_recategorized":true});
    assert_eq!(
        listed(&mut agent, &full)?,
        [
            a.clone(),
            b.clone(),
            c.clone(),
            moved_a["id"].clone(),
            moved_b["id"].clone()
        ]
    );
    assert_eq!(counted(&mut agent, &full)?, 5);
    assert_eq!(
        listed(&mut agent, &json!({"account":"4100"}))?,
        [moved_a["id"].clone()]
    );
    assert_eq!(
        listed(&mut agent, &json!({"account":"4200"}))?,
        [moved_b["id"].clone()]
    );
    assert_eq!(
        listed(&mut agent, &json!({}))?.len(),
        5,
        "unfiltered lists keep originals and corrections"
    );
    assert_eq!(
        cli_data(
            fixture
                .command(&credential)?
                .args(["txn", "list", "--account", "4000"])
        )?,
        agent.success("txn_list", &json!({"company":"acme","account":"4000"}))?
    );
    assert_eq!(
        cli_data(fixture.command(&credential)?.args([
            "txn",
            "list",
            "--account",
            "4000",
            "--include-recategorized",
            "--count",
        ]))?,
        json!({"count":5})
    );

    let shown = agent.success("txn_show", &json!({"company":"acme","id":a}))?;
    let marks = shown[0]["recategorized"]
        .as_array()
        .ok_or("missing recategorized")?;
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0]["entry_id"], moved_a["entry_id"]);
    assert_eq!(marks[0]["from_account"], "4000");
    assert_eq!(marks[0]["to_account"], "4100");
    assert_eq!(marks[0]["correction_id"], moved_a["id"]);
    assert_eq!(marks[0]["receipt_id"], moved_a["receipt_id"]);
    assert_eq!(marks[0]["date"], moved_a["date"]);
    assert_eq!(shown[0]["entries"], before[0]["entries"]);
    assert_eq!(
        cli_data(
            fixture
                .command(&credential)?
                .args(["txn", "show", &a.to_string()])
        )?,
        shown
    );
    let correction = agent.success("txn_show", &json!({"company":"acme","id":moved_a["id"]}))?;
    assert!(correction[0].get("recategorized").is_none());

    let moved_c = recategorize(&mut agent, &c, "4100")?;
    assert!(listed(&mut agent, &suspense)?.is_empty());
    assert_eq!(counted(&mut agent, &suspense)?, 0);
    assert_pages(&mut agent, "4000", &[])?;
    assert_net_activity(&mut agent, "4000", (0, 0))?;
    let ledger = ledger_account(&mut agent, "4000")?;
    assert_eq!(ledger["total_debits"], 3750);
    assert_eq!(ledger["total_credits"], 3750);
    assert_eq!(ledger["closing_balance"], 0);
    assert_net_activity(&mut agent, "4100", (0, 2500))?;
    let report_args = ["report", "balance", "--account", "4000"];
    assert_eq!(
        cli_data(fixture.command(&credential)?.args(report_args))?,
        agent.success(
            "report",
            &json!({"company":"acme","kind":"balance","account":"4000"})
        )?
    );

    // Undoing a move restores the original listing.
    let undo = agent.success(
        "audit_undo",
        &json!({"company":"acme","receipt":moved_a["receipt_id"]}),
    )?;
    assert_eq!(listed(&mut agent, &suspense)?, [a.clone()]);
    assert_eq!(counted(&mut agent, &suspense)?, 1);
    assert_eq!(
        listed(&mut agent, &json!({"account":"4100"}))?,
        [moved_c["id"].clone()]
    );
    assert_eq!(
        agent.success("txn_show", &json!({"company":"acme","id":a}))?,
        before
    );
    assert_net_activity(&mut agent, "4000", (0, 1250))?;
    assert_eq!(ledger_account(&mut agent, "4000")?["closing_balance"], 1250);

    // A line moved a second time lists only under its latest account.
    let reversal = agent.success("txn_show", &json!({"company":"acme","id":undo["reversal"]}))?;
    let again = agent.success(
        "txn_recategorize",
        &json!({
            "company":"acme","id":a,"to_account":"4200","date":reversal[0]["date"],
        }),
    )?;
    assert!(listed(&mut agent, &suspense)?.is_empty());
    assert_eq!(
        listed(
            &mut agent,
            &json!({"account":"4000","include_reversed":true})
        )?,
        [moved_a["id"].clone(), undo["reversal"].clone()]
    );
    assert_eq!(
        listed(&mut agent, &json!({"account":"4200"}))?,
        [moved_b["id"].clone(), again["id"].clone()]
    );
    assert_eq!(
        listed(&mut agent, &json!({"account":"4100"}))?,
        [moved_c["id"].clone()]
    );
    let shown = agent.success("txn_show", &json!({"company":"acme","id":a}))?;
    let marks = shown[0]["recategorized"]
        .as_array()
        .ok_or("missing recategorized")?;
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0]["to_account"], "4200");
    assert_eq!(marks[0]["correction_id"], again["id"]);
    assert_net_activity(&mut agent, "4000", (0, 0))?;
    assert_eq!(ledger_account(&mut agent, "4000")?["closing_balance"], 0);
    agent.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn net_activity_keeps_moves_that_cross_the_report_window() -> TestResult {
    let fixture = Fixture::new(true)?;
    let credential = fixture.issue("window", "ledger/read,ledger/post", &[])?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    create_recategory(&mut owner)?;
    let original = sale(&mut agent, "window-sale")?;
    agent.success(
        "txn_recategorize",
        &json!({"company":"acme","id":original,"to_account":"4100","date":"2026-03-10"}),
    )?;

    let ledger = agent.success(
        "report",
        &json!({"company":"acme","kind":"ledger","account":["4000"],"from":"2026-03-05"}),
    )?;
    let account = &ledger["accounts"][0];
    assert_eq!(account["opening_balance"], 1250);
    assert_eq!(account["total_debits"], 1250);
    assert_eq!(account["net_total_debits"], 1250);
    assert_eq!(account["net_total_credits"], 0);
    assert_eq!(account["closing_balance"], 0);

    let balance = agent.success(
        "report",
        &json!({"company":"acme","kind":"balance","account":"4000","to":"2026-03-05"}),
    )?;
    assert_eq!(balance["credit_total"], 1250);
    assert_eq!(balance["net_credit_total"], 1250);
    assert_eq!(balance["net_debit_total"], 0);
    Ok(())
}
