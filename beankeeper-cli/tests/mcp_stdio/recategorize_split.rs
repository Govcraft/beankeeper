//! Split one posted line across several accounts in a single audited correction.

use std::error::Error;

use serde_json::{Value, json};

use super::{Client, Fixture, cli_data, create_recategory, post_partially_cleared_sale};
use crate::{TestResult, payload, posting};

fn create_fee_account(owner: &mut Client) -> TestResult {
    owner.success(
        "account_create",
        &json!({"company":"acme","code":"6100","name":"Processor fees","account_type":"expense"}),
    )?;
    Ok(())
}

/// Gross up the 12.50 deposit: 13.00 of services revenue less a 0.50 fee.
fn gross_up(selector: &Value) -> Value {
    let mut request = json!({
        "company":"acme",
        "split":[
            {"account":"4100","amount":"13.00","tax_category":"services"},
            {"account":"6100","amount":"-0.50","memo":"Processor fee"}
        ],
        "posting_reference":"split-fix",
    });
    for key in ["id", "reference"] {
        if let Some(value) = selector.get(key) {
            request[key] = value.clone();
        }
    }
    request
}

fn assert_split_entries(agent: &mut Client, id: &Value) -> TestResult {
    let shown = agent.success("txn_show", &json!({"company":"acme","id":id}))?;
    let lines = shown[0]["entries"].as_array().ok_or("missing lines")?;
    let summary: Vec<_> = lines
        .iter()
        .map(|line| {
            (
                line["account_code"].clone(),
                line["direction"].clone(),
                line["amount"].clone(),
                line["tax_category"].clone(),
                line["memo"].clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            (
                json!("4000"),
                json!("debit"),
                json!(1250),
                json!("old-tax"),
                Value::Null
            ),
            (
                json!("4100"),
                json!("credit"),
                json!(1300),
                json!("services"),
                Value::Null
            ),
            (
                json!("6100"),
                json!("debit"),
                json!(50),
                Value::Null,
                json!("Processor fee")
            ),
        ]
    );
    Ok(())
}

fn assert_split_result(result: &Value, original: &Value) {
    assert_eq!(result["original_id"], *original);
    assert_eq!(result["from_account"], "4000");
    assert_eq!(result["direction"], "credit");
    assert_eq!(result["amount"], 1250);
    assert_eq!(result["currency"], "USD");
    assert_eq!(result["date"], "2026-03-01");
    assert!(result.get("to_account").is_none());
    assert_eq!(
        result["split"],
        json!([
            {"account":"4100","direction":"credit","amount":1300,"tax_category":"services"},
            {"account":"6100","direction":"debit","amount":50,"memo":"Processor fee"}
        ])
    );
    assert!(
        result["summary"]
            .as_str()
            .is_some_and(|text| text.contains("accounts 4100, 6100"))
    );
    assert!(result["receipt_id"].is_number());
    assert!(result["desktop_path"].is_string());
}

fn count(agent: &mut Client, include_reversed: bool) -> Result<Value, Box<dyn Error>> {
    agent.success(
        "txn_list",
        &json!({"company":"acme","count":true,"include_reversed":include_reversed}),
    )
}

fn message(error: &Value) -> &str {
    error["message"].as_str().unwrap_or_default()
}

#[test]
fn split_recategorization_grosses_up_a_deposit_and_undoes_as_one_receipt() -> TestResult {
    let fixture = Fixture::new(true)?;
    let credential = fixture.issue("splitter", "ledger/read,ledger/post", &[])?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    create_recategory(&mut owner)?;
    create_fee_account(&mut owner)?;
    let original = post_partially_cleared_sale(&mut agent, &mut owner)?;
    let original_selector = json!({"company":"acme","id":original["id"]});
    let before = agent.success("txn_show", &original_selector)?;

    let result = agent.success(
        "txn_recategorize",
        &gross_up(&json!({"reference":"original-category"})),
    )?;
    assert_split_result(&result, &original["id"]);
    assert_eq!(result["skipped"], false);
    assert_split_entries(&mut agent, &result["id"])?;
    // The bank line keeps its clearing and the original keeps its statement reference.
    assert_eq!(agent.success("txn_show", &original_selector)?, before);

    let receipts = agent.success("audit_receipts", &json!({"company":"acme"}))?;
    let receipt = receipts["receipts"]
        .as_array()
        .ok_or("missing receipts")?
        .iter()
        .find(|row| row["id"] == result["receipt_id"])
        .ok_or("missing split receipt")?;
    assert_eq!(receipt["change"]["action"], "recategorize");
    assert_eq!(receipt["change"]["related_posting"], result["id"]);
    assert_eq!(receipt["change"]["source_reference"], "original-category");

    let mut retry = gross_up(&json!({"reference":"original-category"}));
    retry["on_conflict"] = json!("skip");
    let retried = agent.success("txn_recategorize", &retry)?;
    assert_eq!(retried["id"], result["id"]);
    assert_eq!(retried["receipt_id"], result["receipt_id"]);
    assert_eq!(retried["skipped"], true);
    retry["split"][0]["amount"] = json!("12.00");
    retry["split"][1]["amount"] = json!("0.50");
    let conflict = payload(&agent.call("txn_recategorize", &retry)?)?;
    assert_eq!(conflict["code"], "RECATEGORIZE_BLOCKED");
    assert!(message(&conflict).contains("reference is already in use"));
    assert_eq!(count(&mut agent, false)?, json!({"count":2}));

    let undo = agent.success(
        "audit_undo",
        &json!({"company":"acme","receipt":result["receipt_id"]}),
    )?;
    assert_eq!(undo["kind"], "reversed");
    assert_eq!(undo["transaction"], result["id"]);
    let reversal = agent.success("txn_show", &json!({"company":"acme","id":undo["reversal"]}))?;
    assert_eq!(
        reversal[0]["entries"].as_array().map(Vec::len),
        Some(3),
        "the split reverses as one journal"
    );
    assert_eq!(agent.success("txn_show", &original_selector)?, before);
    assert_eq!(count(&mut agent, false)?, json!({"count":1}));
    assert_eq!(count(&mut agent, true)?, json!({"count":3}));
    agent.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn split_recategorization_matches_across_cli_and_mcp() -> TestResult {
    let fixture = Fixture::new(true)?;
    let credential = fixture.issue("split_parity", "ledger/read,ledger/post", &[])?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    create_recategory(&mut owner)?;
    create_fee_account(&mut owner)?;
    let original = post_partially_cleared_sale(&mut agent, &mut owner)?;

    let cli = cli_data(fixture.command(&credential)?.args([
        "txn",
        "recategorize",
        "--reference",
        "original-category",
        "--split",
        "4100:13.00:services",
        "--split",
        "6100:-0.50::Processor fee",
        "--posting-reference",
        "split-fix",
    ]))?;
    assert_split_result(&cli, &original["id"]);
    assert_split_entries(&mut agent, &cli["id"])?;

    let mut same = gross_up(&json!({"reference":"original-category"}));
    same["on_conflict"] = json!("skip");
    let mcp = agent.success("txn_recategorize", &same)?;
    assert_eq!(mcp["id"], cli["id"]);
    assert_eq!(mcp["receipt_id"], cli["receipt_id"]);
    assert_eq!(mcp["skipped"], true);
    let mut unskipped = mcp.clone();
    unskipped["skipped"] = json!(false);
    assert_eq!(unskipped, cli);

    let undo = cli_data(fixture.command(&credential)?.args([
        "audit",
        "undo",
        &cli["receipt_id"].to_string(),
    ]))?;
    assert_eq!(undo["transaction"], cli["id"]);
    assert_eq!(count(&mut agent, false)?, json!({"count":1}));

    let id = original["id"].to_string();
    let split = ["--split", "4100:13.00", "--split", "6100:-0.50"];
    for conflicting in [
        &["--to-account", "4100"][..],
        &["--tax-category", "services"][..],
    ] {
        let output = fixture
            .command(&credential)?
            .args(["txn", "recategorize", "--id", &id])
            .args(split)
            .args(conflicting)
            .output()?;
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("cannot be used with"));
    }
    let output = fixture
        .command(&credential)?
        .args(["txn", "recategorize", "--id", &id, "--split", "4100:12.50"])
        .output()?;
    assert!(!output.status.success());
    let error: Value = serde_json::from_slice(&output.stderr)?;
    let mcp_error = payload(&agent.call(
        "txn_recategorize",
        &json!({"company":"acme","id":original["id"],"split":[{"account":"4100","amount":"12.50"}]}),
    )?)?;
    assert_eq!(error["error"], mcp_error);
    assert_eq!(count(&mut agent, true)?, json!({"count":3}));
    Ok(())
}

#[test]
fn split_recategorization_refuses_unbalanced_malformed_and_closed_requests() -> TestResult {
    let fixture = Fixture::new(true)?;
    let credential = fixture.issue("split_guardrails", "ledger/read,ledger/post", &[])?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    create_recategory(&mut owner)?;
    create_fee_account(&mut owner)?;
    let original = agent.success("txn_post", &posting("split-guardrails"))?;
    let selector = json!({"id":original["id"]});

    let mut request = gross_up(&selector);
    request["split"][1]["amount"] = json!("0.50");
    let unbalanced = payload(&agent.call("txn_recategorize", &request)?)?;
    assert_eq!(unbalanced["code"], "RECATEGORIZE_BLOCKED");
    assert!(message(&unbalanced).contains("split lines total USD 13.50"));
    assert!(message(&unbalanced).contains("source line is USD 12.50"));

    let mut request = gross_up(&selector);
    request["to_account"] = json!("4100");
    let both = payload(&agent.call("txn_recategorize", &request)?)?;
    assert!(message(&both).contains("exactly one of to_account or split"));

    let mut request = gross_up(&selector);
    request["split"] = json!([{"account":"4100","amount":"12.50"}]);
    let short = payload(&agent.call("txn_recategorize", &request)?)?;
    assert!(message(&short).contains("between 2 and"));

    let mut request = gross_up(&selector);
    request["tax_category"] = json!("services");
    let tax = payload(&agent.call("txn_recategorize", &request)?)?;
    assert!(message(&tax).contains("tax_category on each line"));

    let mut request = gross_up(&selector);
    request["split"][1]["amount"] = json!("0");
    let zero = agent.call("txn_recategorize", &request)?;
    assert!(zero.to_string().contains("nonzero"), "{zero}");

    let mut request = gross_up(&selector);
    request["split"][1]["account"] = json!("6999");
    assert_eq!(
        payload(&agent.call("txn_recategorize", &request)?)?["code"],
        "NOT_FOUND"
    );

    let mut request = gross_up(&selector);
    request["split"] = json!([
        {"account":"4000","amount":"20"},
        {"account":"4000","amount":"-7.50"}
    ]);
    assert!(message(&payload(&agent.call("txn_recategorize", &request)?)?).contains("must differ"));

    owner.success(
        "period_close",
        &json!({"company":"acme","through":"2026-03-31"}),
    )?;
    let closed = payload(&agent.call("txn_recategorize", &gross_up(&selector))?)?;
    assert!(
        message(&closed).contains("closed period") && message(&closed).contains("2026-03-31"),
        "{closed}"
    );
    assert_eq!(count(&mut agent, false)?, json!({"count":1}));
    Ok(())
}

#[test]
fn propose_only_splits_wait_for_an_approver_and_undo_as_one_receipt() -> TestResult {
    let fixture = Fixture::new(true)?;
    let credential = fixture.proposer()?;
    let mut proposer = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    create_recategory(&mut owner)?;
    create_fee_account(&mut owner)?;
    let depositor = fixture.issue("split_depositor", "ledger/read,ledger/post", &[])?;
    let original = fixture
        .client(&depositor)?
        .success("txn_post", &posting("proposed-split"))?;

    let args = gross_up(&json!({"id":original["id"]}));
    let proposal = proposer.success("txn_recategorize", &args)?;
    assert_eq!(proposal["status"], "pending");
    let mut retry = args.clone();
    retry["on_conflict"] = json!("skip");
    assert_eq!(proposer.success("txn_recategorize", &retry)?, proposal);
    assert_eq!(count(&mut owner, false)?, json!({"count":1}));

    let approval = json!({"company":"acme","id":proposal["proposal_id"]});
    let applied = owner.success("txn_approve", &approval)?;
    assert_eq!(applied["status"], "approved");
    assert_eq!(applied["effect"], "recategorized");
    assert_eq!(owner.success("txn_approve", &approval)?, applied);
    assert_eq!(count(&mut owner, false)?, json!({"count":2}));
    owner.success(
        "audit_undo",
        &json!({"company":"acme","receipt":applied["receipt_id"]}),
    )?;
    assert_eq!(count(&mut owner, false)?, json!({"count":1}));
    owner.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn split_keeps_an_imported_statement_row_tied_to_its_bank_line() -> TestResult {
    let fixture = Fixture::new(true)?;
    let credential = fixture.issue("split_importer", "ledger/read,ledger/post", &[])?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    create_recategory(&mut owner)?;
    create_fee_account(&mut owner)?;
    owner.success(
        "account_create",
        &json!({"company":"acme","code":"9000","name":"Uncategorized","account_type":"expense"}),
    )?;
    let dir = tempfile::tempdir()?;
    let statement = dir.path().join("statement.csv");
    std::fs::write(
        &statement,
        "date,description,amount\n2026-03-01,Processor payout,12.50\n",
    )?;
    let import = || -> Result<Value, Box<dyn Error>> {
        cli_data(
            fixture
                .command(&credential)?
                .args(["txn", "import", "--file"])
                .arg(&statement)
                .args(["--account", "1000", "--suspense", "9000"]),
        )
    };
    import()?;
    let listed = agent.success("txn_list", &json!({"company":"acme"}))?;
    let original = listed[0]["id"].clone();
    let selector = json!({"company":"acme","id":original});
    let before = agent.success("txn_show", &selector)?;
    let bank = before[0]["entries"]
        .as_array()
        .ok_or("missing lines")?
        .iter()
        .find(|line| line["account_code"] == "1000")
        .ok_or("missing bank line")?
        .clone();
    owner.success(
        "txn_clear",
        &json!({
            "company":"acme","target":"entry","transaction_id":original,
            "entry":bank["id"],"date":"2026-03-02","status":"cleared"
        }),
    )?;
    let cleared = agent.success("txn_show", &selector)?;

    let mut request = gross_up(&json!({"id":original}));
    request["split"][0]["tax_category"] = Value::Null;
    let result = agent.success("txn_recategorize", &request)?;
    assert_eq!(result["from_account"], "9000");
    assert_eq!(agent.success("txn_show", &selector)?, cleared);

    import()?;
    assert_eq!(
        count(&mut agent, false)?,
        json!({"count":2}),
        "re-importing the statement still matches the original bank line"
    );
    Ok(())
}

#[test]
fn recategorize_schema_offers_split_beside_to_account() -> TestResult {
    let fixture = Fixture::new(true)?;
    let credential = fixture.issue("split_schema", "ledger/read,ledger/post", &[])?;
    let mut agent = fixture.client(&credential)?;
    let listed = agent.request("tools/list", &json!({}))?;
    let tool = listed["result"]["tools"]
        .as_array()
        .ok_or("missing tools")?
        .iter()
        .find(|tool| tool["name"] == "txn_recategorize")
        .ok_or("missing txn_recategorize")?;
    let schema = &tool["inputSchema"];
    assert!(schema["properties"]["to_account"].is_object());
    assert!(schema["properties"]["split"].is_object());
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    assert!(!required.contains(&json!("to_account")));
    assert!(!required.contains(&json!("split")));
    Ok(())
}
