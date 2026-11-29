//! Follow-up guarantees from the bulk corrections review: per-member undo
//! state, tokens that cover each line's effect, attribution replacement and
//! per-line refusals that name the blocking lines.

use std::error::Error;

use serde_json::{Value, json};

use super::{Fixture, count, post_sales, recategorize_args, review::error, review::with};
use crate::{Client, TestResult};

fn party(owner: &mut Client, name: &str) -> Result<Value, Box<dyn Error>> {
    let created = owner.success(
        "counterparty_create",
        &json!({"company":"acme","name":name,"role":"customer"}),
    )?;
    Ok(created["party"]["id"].clone())
}

fn project(owner: &mut Client, code: &str, customer: &Value) -> Result<Value, Box<dyn Error>> {
    let created = owner.success(
        "project_create",
        &json!({"company":"acme","terms":{"code":code,"name":code,"customer":customer,"currency":"USD"}}),
    )?;
    Ok(created["project"]["id"].clone())
}

fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().unwrap_or_default()
}

#[test]
fn a_partly_undone_batch_reports_how_many_moves_are_still_in_effect() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    post_sales(&mut agent, "partly", 3)?;
    let request = with(
        &recategorize_args(),
        &json!({"posting_reference":"partly-fix","on_conflict":"skip"}),
    );
    let applied = agent.success("txn_bulk_recategorize", &request)?;
    let lines = applied["lines"].as_array().ok_or("missing lines")?.clone();
    agent.success(
        "txn_reverse",
        &json!({"company":"acme","id":lines[1]["posting_id"]}),
    )?;

    let partly = agent.success("txn_bulk_recategorize", &request)?;
    assert_eq!(partly["skipped"], true, "{partly}");
    assert_eq!(partly["members_in_effect"], 2, "{partly}");
    assert_eq!(partly["members_reversed"], 1, "{partly}");
    assert!(partly.get("batch_undone").is_none(), "{partly}");
    assert!(
        text(&partly, "summary").contains("2 of 3 moves are still in effect"),
        "{partly}"
    );

    for line in [&lines[0], &lines[2]] {
        agent.success(
            "txn_reverse",
            &json!({"company":"acme","id":line["posting_id"]}),
        )?;
    }
    let undone = agent.success("txn_bulk_recategorize", &request)?;
    assert_eq!(undone["batch_undone"], true, "{undone}");
    assert_eq!(undone["members_in_effect"], 0);
    assert_eq!(undone["members_reversed"], 3);
    Ok(())
}

#[test]
fn tokens_and_proposals_cover_the_link_each_line_had_when_previewed() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let sales = post_sales(&mut fixture.client(&fixture.bookkeeper()?)?, "effect", 2)?;
    let target = party(&mut owner, "Target")?;
    let other = party(&mut owner, "Other")?;
    let request = json!({"company":"acme","counterparty":target,"description":"MCP sale"});
    let preview = owner.success(
        "txn_bulk_associate",
        &with(&request, &json!({"dry_run":true})),
    )?;
    assert_eq!(preview["matched"], 2);

    // Same lines, but one is now linked elsewhere: the previewed effect changed.
    owner.success(
        "counterparty_associate",
        &json!({"company":"acme","id":other,"transaction_id":sales[0]}),
    )?;
    let before = count(&mut owner)?;
    let changed = error(
        &mut owner,
        "txn_bulk_associate",
        &with(
            &request,
            &json!({"selection_token":preview["selection_token"]}),
        ),
    )?;
    assert_eq!(changed["code"], "SELECTION_CHANGED", "{changed}");
    assert_eq!(count(&mut owner)?, before);

    // A proposal freezes the links it showed and states the counts.
    let credential = fixture.issue(
        "effect_proposer",
        "ledger/read,ledger/post,ledger/propose",
        &["--write-mode", "propose-only"],
    )?;
    let mut proposer = fixture.client(&credential)?;
    let proposal = proposer.success("txn_bulk_associate", &request)?;
    assert_eq!(proposal["status"], "pending", "{proposal}");
    let pending = owner.success("txn_proposals", &json!({"company":"acme"}))?;
    let summary = pending[0]["payload"]["correction"]["selection"]["summary"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(
        summary.contains(
            "Links: 1 new, 0 already linked, 0 replaced, 1 linked to another customer or vendor and kept."
        ),
        "{summary}"
    );
    owner.success(
        "counterparty_associate",
        &json!({"company":"acme","id":other,"transaction_id":sales[1]}),
    )?;
    let refused = error(
        &mut owner,
        "txn_approve",
        &json!({"company":"acme","id":proposal["proposal_id"]}),
    )?;
    assert_eq!(refused["code"], "SELECTION_CHANGED", "{refused}");
    assert_eq!(count(&mut owner)?, before);
    Ok(())
}

#[test]
fn attribution_tokens_cover_the_current_project_and_replacement_is_counted() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    post_sales(&mut fixture.client(&fixture.bookkeeper()?)?, "attr", 2)?;
    let customer = party(&mut owner, "Bayside")?;
    let oak = project(&mut owner, "oak", &customer)?;
    let elm = project(&mut owner, "elm", &customer)?;
    let to_oak = json!({"company":"acme","account":"4000","project":oak,"description":"MCP sale"});
    let to_elm = with(&to_oak, &json!({"project":elm}));

    let preview = owner.success(
        "txn_bulk_attribute",
        &with(&to_oak, &json!({"dry_run":true})),
    )?;
    assert_eq!(
        preview["attribution"],
        json!({"newly_attributed":2,"already_attributed":0,"replaced":0,"skipped_attributed_elsewhere":0})
    );
    // One line is attributed to another project after the preview.
    owner.success(
        "txn_bulk_attribute",
        &with(&to_elm, &json!({"reference":"attr-0"})),
    )?;
    let changed = error(
        &mut owner,
        "txn_bulk_attribute",
        &with(
            &to_oak,
            &json!({"selection_token":preview["selection_token"]}),
        ),
    )?;
    assert_eq!(changed["code"], "SELECTION_CHANGED", "{changed}");

    // By default, entries attributed elsewhere are kept and counted.
    let kept = owner.success("txn_bulk_attribute", &to_oak)?;
    assert_eq!(
        kept["attribution"],
        json!({"newly_attributed":1,"already_attributed":0,"replaced":0,"skipped_attributed_elsewhere":1})
    );
    assert_eq!(kept["changed"], 1);
    assert_eq!(
        kept["lines"][0]["attribution"],
        "skipped_attributed_elsewhere"
    );

    // Replacing on the same date is refused per line, naming each line.
    let replace = with(&to_elm, &json!({"replace_existing":true}));
    let blocked = error(&mut owner, "txn_bulk_attribute", &replace)?;
    assert_eq!(blocked["code"], "VALIDATION", "{blocked}");
    assert_eq!(blocked["details"]["blocked_count"], 1, "{blocked}");
    let line = &blocked["details"]["blocked_lines"][0];
    assert_eq!(line["date"], "2026-03-01");
    assert!(line["transaction_id"].is_number() && line["entry_id"].is_number());
    assert!(
        text(line, "reason").contains("later effective date"),
        "{line}"
    );
    assert!(
        text(&blocked, "message").contains("1 line cannot be changed, so nothing was attributed"),
        "{blocked}"
    );

    // With a later date the replacement goes through and is counted.
    let replaced = owner.success(
        "txn_bulk_attribute",
        &with(&replace, &json!({"date":"2026-03-02"})),
    )?;
    assert_eq!(
        replaced["attribution"],
        json!({"newly_attributed":0,"already_attributed":1,"replaced":1,"skipped_attributed_elsewhere":0})
    );
    assert_eq!(replaced["changed"], 1);
    let report = owner.success(
        "project_report",
        &json!({"company":"acme","month":"2026-03","currency":"USD"}),
    )?;
    let elm_row = report["projects"]
        .as_array()
        .ok_or("missing projects")?
        .iter()
        .find(|row| row["project"]["id"] == elm)
        .cloned()
        .unwrap_or_default();
    assert_eq!(elm_row["revenue_minor"], 2500, "{report}");
    owner.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn recategorize_refusals_name_each_blocking_line() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    let sales = post_sales(&mut agent, "named", 3)?;
    let last = owner.success("txn_show", &json!({"company":"acme","id":sales[2]}))?;
    let entry = last[0]["entries"][1]["id"].clone();
    owner.success(
        "txn_clear",
        &json!({
            "company":"acme","target":"entry","transaction_id":sales[2],
            "entry":entry,"date":"2026-03-02","status":"reconciled"
        }),
    )?;
    let before = count(&mut agent)?;
    let blocked = error(&mut agent, "txn_bulk_recategorize", &recategorize_args())?;
    assert_eq!(blocked["code"], "RECATEGORIZE_BLOCKED", "{blocked}");
    assert_eq!(blocked["details"]["blocked_count"], 1, "{blocked}");
    assert_eq!(blocked["details"]["blocked_truncated"], false);
    let line = &blocked["details"]["blocked_lines"][0];
    assert_eq!(line["transaction_id"], sales[2]);
    assert_eq!(line["entry_id"], entry);
    assert_eq!(line["date"], "2026-03-01");
    assert!(text(line, "reason").contains("reconciled"), "{line}");
    assert!(
        text(&blocked, "message").contains(&format!("transaction #{}", sales[2])),
        "{blocked}"
    );
    assert_eq!(count(&mut agent)?, before);
    Ok(())
}

#[test]
fn associate_refusals_name_each_blocking_line() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    owner.success(
        "account_create",
        &json!({"company":"acme","code":"1100","name":"Receivable","account_type":"asset"}),
    )?;
    let customer = party(&mut owner, "Invoiced")?;
    let other = party(&mut owner, "Other")?;
    let mut clerk = fixture.client(&fixture.bookkeeper()?)?;
    let document = clerk.success(
        "document_draft",
        &json!({
            "company":"acme",
            "terms":{"kind":"invoice","number":"INV-1","counterparty_id":customer,
                "control_account":"1100","due_date":"2026-03-31",
                "lines":[{"description":"Work","quantity":"1","unit_price_minor":5000,"account":"4000"}]},
        }),
    )?;
    let issued = clerk.success(
        "document_issue",
        &json!({"company":"acme","id":document["record"]["id"],"date":"2026-03-01"}),
    )?;
    let posting = issued["record"]["issued"]["posting_id"].clone();
    assert!(posting.is_number(), "{issued}");
    let request = json!({
        "company":"acme","counterparty":other,"account":"4000",
        "from":"2026-03-01","to":"2026-03-01","replace_existing":true,
    });
    let blocked = error(&mut owner, "txn_bulk_associate", &request)?;
    assert_eq!(blocked["details"]["blocked_count"], 1, "{blocked}");
    let line = &blocked["details"]["blocked_lines"][0];
    assert_eq!(line["transaction_id"], posting);
    assert_eq!(line["date"], "2026-03-01");
    assert!(!text(line, "reason").is_empty(), "{line}");
    assert!(
        text(&blocked, "message").contains("so nothing was linked"),
        "{blocked}"
    );
    Ok(())
}

fn token(credential: &Value) -> &str {
    credential["token"].as_str().unwrap_or_default()
}

fn sale_on(
    clerk: &mut Client,
    reference: &str,
    description: &str,
) -> Result<Value, Box<dyn Error>> {
    let posted = clerk.success(
        "txn_post",
        &json!({"company":"acme","description":description,"date":"2026-03-01",
            "currency":"USD","reference":reference,
            "debits":[{"account":"1000","amount":"10.00"}],
            "credits":[{"account":"4100","amount":"10.00"}]}),
    )?;
    Ok(posted["id"].clone())
}

fn create_rule(fixture: &Fixture, writer: &Value, args: &[&str]) -> Result<Value, Box<dyn Error>> {
    let created = super::cli_data(fixture.command(writer)?.args(["rule", "create"]).args(args))?;
    Ok(created[0]["id"].clone())
}

#[test]
fn rule_apply_undo_lists_the_counterparty_links_it_leaves() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let clerk_credential = fixture.bookkeeper()?;
    let mut clerk = fixture.client(&clerk_credential)?;
    let target = party(&mut owner, "Clearwater")?;
    for index in 0..2 {
        sale_on(
            &mut clerk,
            &format!("cw-{index}"),
            &format!("Clearwater invoice {index}"),
        )?;
    }
    create_rule(
        &fixture,
        &clerk_credential,
        &[
            "--contains",
            "clearwater",
            "--account",
            "4000",
            "--set-counterparty",
            target.as_str().ok_or("missing party")?,
        ],
    )?;
    let applied = clerk.success("rule_apply", &json!({"company":"acme","account":"4100"}))?;
    assert_eq!(applied["changed"], 2, "{applied}");

    let receipt = applied["receipt_id"].clone();
    let undone = owner.success("audit_undo", &json!({"company":"acme","receipt":receipt}))?;
    assert_eq!(undone["kind"], "batch_reversed", "{undone}");
    let links = undone["remaining_counterparty_links"]
        .as_array()
        .ok_or("missing remaining links")?;
    assert_eq!(links.len(), 2, "{undone}");
    assert_eq!(links[0]["counterparty"], target);
    assert_eq!(
        links[0]["receipt"],
        applied["lines"][0]["counterparty_receipt_id"]
    );
    assert_eq!(
        links[0]["transaction"],
        applied["lines"][0]["transaction_id"]
    );
    // A link receipt cannot be undone, which is why the message says so.
    let unsupported = error(
        &mut owner,
        "audit_undo",
        &json!({"company":"acme","receipt":links[0]["receipt"]}),
    )?;
    assert_eq!(unsupported["code"], "UNDO_UNSUPPORTED", "{unsupported}");

    // The human message names the links that stay, and a retry repeats it.
    let output = crate::bk(&fixture.path)?
        .arg("--passphrase-file")
        .arg(&fixture.passphrase)
        .env("BK_AGENT_TOKEN", token(&fixture.owner))
        .args(["--company", "acme", "audit", "undo", &receipt.to_string()])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let message = String::from_utf8_lossy(&output.stdout);
    assert!(
        message.contains("2 counterparty links the rules made on moved lines are still in place"),
        "{message}"
    );
    assert!(
        message.contains("Undo does not remove counterparty links"),
        "{message}"
    );
    assert!(message.contains("counterparty_associate"), "{message}");
    assert!(!message.contains("Undo each link's receipt"), "{message}");
    Ok(())
}

#[test]
fn rule_actions_need_bookkeeping_access_at_import_and_apply() -> TestResult {
    let fixture = Fixture::new()?;
    // Without ledger enforcement, a read-only credential may still import.
    super::require_exit(
        fixture
            .command(&fixture.owner)?
            .args(["policy", "set", "--enforce", "off"]),
        0,
    )?;
    let mut owner = fixture.client(&fixture.owner)?;
    let target = party(&mut owner, "Clearwater")?;
    let reader = fixture.issue("rule_reader", "ledger/read", &[])?;
    let import = |name: &str, csv: &str| -> Result<Value, Box<dyn Error>> {
        let file = fixture.path.with_file_name(name);
        std::fs::write(&file, csv)?;
        super::cli_data(
            fixture
                .command(&reader)?
                .args(["txn", "import", "--file"])
                .arg(&file)
                .args(["--account", "1000", "--suspense", "4100"]),
        )
    };
    import(
        "early.csv",
        "date,description,amount\n2026-03-10,Clearwater early,100\n",
    )?;
    let writer = fixture.bookkeeper()?;
    let rule = create_rule(
        &fixture,
        &writer,
        &[
            "--contains",
            "clearwater",
            "--account",
            "4000",
            "--set-counterparty",
            target.as_str().ok_or("missing party")?,
        ],
    )?;

    // At import the line is categorized and the action is reported skipped.
    let imported = import(
        "bank.csv",
        "date,description,amount\n2026-03-15,Clearwater invoice,250\n",
    )?;
    let line = &imported["transactions"][0];
    assert_eq!(line["rule"], rule, "{imported}");
    assert!(line.get("set_counterparty").is_none(), "{line}");
    assert_eq!(line["skipped_actions"][0]["action"], "set_counterparty");
    assert_eq!(line["skipped_actions"][0]["reason"], "permission");

    // Applying a rule with actions is refused outright.
    let output = super::require_exit(
        fixture
            .command(&reader)?
            .args(["rule", "apply", "--account", "4100"]),
        7,
    )?;
    let wire: Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(wire["error"]["code"], "FORBIDDEN", "{wire}");
    assert!(
        text(&wire["error"], "message").contains("links a counterparty or attributes a project"),
        "{wire}"
    );
    Ok(())
}

#[test]
fn apply_rules_proposals_freeze_the_plan_and_need_another_approver() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let writer = fixture.bookkeeper()?;
    let mut clerk = fixture.client(&writer)?;
    owner.success(
        "account_create",
        &json!({"company":"acme","code":"4200","name":"Coffee sales","account_type":"revenue"}),
    )?;
    for index in 0..2 {
        sale_on(
            &mut clerk,
            &format!("cf-{index}"),
            &format!("Coffee {index}"),
        )?;
    }
    let rule = create_rule(
        &fixture,
        &writer,
        &["--contains", "coffee", "--account", "4000"],
    )?;
    let credential = fixture.issue(
        "rule_proposer",
        "ledger/read,ledger/post,ledger/propose",
        &["--write-mode", "propose-only"],
    )?;
    let uri = credential["agent_uri"]
        .as_str()
        .ok_or("missing agent URI")?
        .to_owned();
    let mut proposer = fixture.client(&credential)?;
    let request = json!({"company":"acme","account":"4100"});
    let proposal = proposer.success("rule_apply", &request)?;
    assert_eq!(proposal["status"], "pending", "{proposal}");
    let pending = owner.success("txn_proposals", &json!({"company":"acme"}))?;
    let frozen = &pending[0]["payload"]["correction"]["selection"];
    assert!(
        text(frozen, "summary").contains("Rules: 2 moved and 0 actions only"),
        "{frozen}"
    );
    assert_eq!(frozen["lines"][0]["effect"]["kind"], "rule", "{frozen}");
    assert_eq!(frozen["lines"][0]["effect"]["rule"], rule);
    assert_eq!(frozen["lines"][0]["effect"]["to_account"], "4000");

    // The proposer's own approval credential cannot approve it.
    let twin = super::review::reissue(&fixture, &uri, &["ledger/read", "ledger/approve"])?;
    let approval = json!({"company":"acme","id":proposal["proposal_id"]});
    let refused = error(&mut fixture.client(&twin)?, "txn_approve", &approval)?;
    assert_eq!(refused["code"], "FORBIDDEN", "{refused}");

    // A rule change after the proposal fails the whole approval.
    super::cli_data(fixture.command(&writer)?.args([
        "rule",
        "amend",
        rule.as_str().ok_or("missing rule")?,
        "--contains",
        "coffee",
        "--account",
        "4200",
    ]))?;
    let before = count(&mut owner)?;
    let changed = error(&mut owner, "txn_approve", &approval)?;
    assert_eq!(changed["code"], "SELECTION_CHANGED", "{changed}");
    assert_eq!(count(&mut owner)?, before);

    // A fresh proposal applies exactly the planned moves.
    proposer.success(
        "txn_reject",
        &json!({"company":"acme","id":proposal["proposal_id"],"reason":"rule changed"}),
    )?;
    let fresh = proposer.success("rule_apply", &request)?;
    let applied = owner.success(
        "txn_approve",
        &json!({"company":"acme","id":fresh["proposal_id"]}),
    )?;
    assert_eq!(applied["result"]["changed"], 2, "{applied}");
    owner.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn setup_statement_imports_run_the_categorizing_rule_actions() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let target = party(&mut owner, "Clearwater")?;
    let writer = fixture.issue(
        "statement_writer",
        "ledger/read,ledger/post,ledger/propose",
        &[],
    )?;
    let rule = create_rule(
        &fixture,
        &writer,
        &[
            "--contains",
            "clearwater",
            "--account",
            "4000",
            "--set-counterparty",
            target.as_str().ok_or("missing party")?,
        ],
    )?;
    let mut agent = fixture.client(&writer)?;
    let imported = agent.success(
        "ledger_setup_statement_import",
        &json!({"company":"acme","reference":"stmt-rules","bank":"1000","suspense":"4100",
            "currency":"USD","format":"csv",
            "content":"date,description,amount,reference\n2026-03-02,Clearwater deposit,12,cw-stmt\n2026-03-03,Other deposit,5,other-stmt\n",
            "csv":{"reference_col":"reference"}}),
    )?;
    let created = imported["created"].as_array().ok_or("missing rows")?;
    assert_eq!(created.len(), 2, "{imported}");
    assert_eq!(created[0]["rule"], rule, "{imported}");
    assert_eq!(created[0]["set_counterparty"], target);
    assert!(
        created[0]["counterparty_receipt_id"].is_number(),
        "{imported}"
    );
    assert!(created[1].get("rule").is_none(), "{imported}");
    let shown = agent.success(
        "txn_show",
        &json!({"company":"acme","id":created[0]["transaction_id"]}),
    )?;
    let accounts: Vec<_> = shown[0]["entries"]
        .as_array()
        .ok_or("missing entries")?
        .iter()
        .map(|entry| entry["account_code"].clone())
        .collect();
    assert!(accounts.contains(&json!("4000")), "{shown}");
    owner.success("verify", &json!({}))?;
    Ok(())
}

/// Each account's posted balance; reversals grow the gross totals only.
fn balances(client: &mut Client) -> Result<Vec<(Value, Value)>, Box<dyn Error>> {
    let listed = client.success(
        "account_list",
        &json!({"company":"acme","with_balances":true,"currency":"USD"}),
    )?;
    Ok(listed
        .as_array()
        .ok_or("missing accounts")?
        .iter()
        .map(|account| (account["code"].clone(), account["posted_balance"].clone()))
        .collect())
}

fn receipts(outcome: &Value, field: &str) -> Vec<Value> {
    let mut found: Vec<Value> = outcome[field]
        .as_array()
        .map(|items| items.iter().map(|item| item["receipt"].clone()).collect())
        .unwrap_or_default();
    found.sort_by_key(Value::to_string);
    found
}

fn line_receipts(applied: &Value) -> Vec<Value> {
    let mut found: Vec<Value> = applied["lines"]
        .as_array()
        .map(|lines| {
            lines
                .iter()
                .map(|line| line["receipt_id"].clone())
                .collect()
        })
        .unwrap_or_default();
    found.sort_by_key(Value::to_string);
    found
}

#[test]
fn rule_apply_after_an_undo_dates_each_move_on_the_undo_and_undoes_again() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let clerk_credential = fixture.bookkeeper()?;
    let mut clerk = fixture.client(&clerk_credential)?;
    owner.success(
        "account_create",
        &json!({"company":"acme","code":"4200","name":"Repair sales","account_type":"revenue"}),
    )?;
    for index in 0..2 {
        sale_on(
            &mut clerk,
            &format!("redo-{index}"),
            &format!("Redo sale {index}"),
        )?;
    }
    let rule = create_rule(
        &fixture,
        &clerk_credential,
        &["--contains", "redo", "--account", "4000"],
    )?;
    let before = balances(&mut owner)?;
    let request = json!({"company":"acme","account":"4100"});

    let first = clerk.success("rule_apply", &request)?;
    assert_eq!(first["changed"], 2, "{first}");
    assert!(first.get("moves_dated_after_undo").is_none(), "{first}");
    assert!(first["lines"][0]["effect"].get("move_date").is_none());
    let undone = owner.success(
        "audit_undo",
        &json!({"company":"acme","receipt":first["receipt_id"]}),
    )?;
    assert_eq!(undone["kind"], "batch_reversed", "{undone}");
    assert_eq!(receipts(&undone, "reversals"), line_receipts(&first));
    let reversal = clerk.success(
        "txn_show",
        &json!({"company":"acme","id":undone["reversals"][0]["reversal"]}),
    )?;
    let undo_date = reversal[0]["date"].clone();
    assert!(undo_date.is_string(), "{reversal}");

    // Amend the rule, then apply again with no extra input.
    super::cli_data(fixture.command(&clerk_credential)?.args([
        "rule",
        "amend",
        rule.as_str().ok_or("missing rule")?,
        "--contains",
        "redo",
        "--account",
        "4200",
    ]))?;
    let preview = clerk.success("rule_apply", &with(&request, &json!({"dry_run":true})))?;
    assert_eq!(preview["matched"], 2, "{preview}");
    assert_eq!(preview["lines"][0]["effect"]["move_date"], undo_date);
    let second = clerk.success(
        "rule_apply",
        &with(
            &request,
            &json!({"selection_token":preview["selection_token"]}),
        ),
    )?;
    assert_eq!(second["changed"], 2, "{second}");
    assert_eq!(second["moves_dated_after_undo"], 2, "{second}");
    assert!(balances(&mut owner)?.contains(&(json!("4200"), json!(2000))));
    for line in second["lines"].as_array().ok_or("missing lines")? {
        assert_eq!(line["effect"]["to_account"], "4200", "{line}");
        assert_eq!(line["effect"]["move_date"], undo_date, "{line}");
        let posted = clerk.success(
            "txn_show",
            &json!({"company":"acme","id":line["posting_id"]}),
        )?;
        assert_eq!(posted[0]["date"], undo_date, "{posted}");
    }
    assert!(
        text(&second, "summary").contains("dated on the day the line's earlier move was undone"),
        "{second}"
    );

    let again = owner.success(
        "audit_undo",
        &json!({"company":"acme","receipt":second["receipt_id"]}),
    )?;
    assert_eq!(again["kind"], "batch_reversed", "{again}");
    assert_eq!(receipts(&again, "reversals"), line_receipts(&second));
    assert_eq!(balances(&mut owner)?, before);
    owner.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn rules_with_actions_need_the_capability_their_actions_need() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let target = party(&mut owner, "Clearwater")?;
    let target = target.as_str().ok_or("missing party")?.to_owned();
    // Without ledger enforcement, a read credential may post and write rules,
    // but it may not link counterparties or attribute projects.
    super::require_exit(
        fixture
            .command(&fixture.owner)?
            .args(["policy", "set", "--enforce", "off"]),
        0,
    )?;
    let poster = fixture.issue("rule_poster", "ledger/read", &[])?;
    let plain = create_rule(
        &fixture,
        &poster,
        &["--contains", "clearwater", "--account", "4000"],
    )?;
    let plain = plain.as_str().ok_or("missing rule")?.to_owned();
    let refused = |args: &[&str]| -> Result<Value, Box<dyn Error>> {
        let output = super::require_exit(fixture.command(&poster)?.args(args), 7)?;
        let wire: Value = serde_json::from_slice(&output.stderr)?;
        Ok(wire["error"].clone())
    };
    let created = refused(&[
        "rule",
        "create",
        "--contains",
        "clearwater",
        "--account",
        "4000",
        "--set-counterparty",
        &target,
    ])?;
    assert_eq!(created["code"], "FORBIDDEN", "{created}");
    assert!(
        text(&created, "message").contains("set_counterparty or set_project"),
        "{created}"
    );
    let amended = refused(&[
        "rule",
        "amend",
        &plain,
        "--contains",
        "clearwater",
        "--account",
        "4000",
        "--set-counterparty",
        &target,
    ])?;
    assert_eq!(amended["code"], "FORBIDDEN", "{amended}");
    // Amending without actions still works.
    super::cli_data(fixture.command(&poster)?.args([
        "rule",
        "amend",
        &plain,
        "--contains",
        "clearwater",
        "--account",
        "4000",
        "--priority",
        "3",
    ]))?;

    // A direct bookkeeping credential may write actions.
    let writer = fixture.bookkeeper()?;
    create_rule(
        &fixture,
        &writer,
        &[
            "--contains",
            "harbor",
            "--account",
            "4000",
            "--set-counterparty",
            &target,
        ],
    )?;
    Ok(())
}

#[test]
fn propose_only_statement_imports_report_rule_actions_as_proposed() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let target = party(&mut owner, "Clearwater")?;
    let writer = fixture.bookkeeper()?;
    let rule = create_rule(
        &fixture,
        &writer,
        &[
            "--contains",
            "clearwater",
            "--account",
            "4000",
            "--set-counterparty",
            target.as_str().ok_or("missing party")?,
        ],
    )?;
    let proposer = fixture.issue(
        "statement_proposer",
        "ledger/read,ledger/post,ledger/propose",
        &["--write-mode", "propose-only"],
    )?;
    let mut agent = fixture.client(&proposer)?;
    let submitted = agent.success(
        "ledger_setup_statement_import",
        &json!({"company":"acme","reference":"stmt-proposed","bank":"1000","suspense":"4100",
            "currency":"USD","format":"csv",
            "content":"date,description,amount,reference\n2026-03-02,Clearwater deposit,12,cw-proposed\n",
            "csv":{"reference_col":"reference"}}),
    )?;
    let proposal = &submitted["proposals"][0];
    assert_eq!(proposal["rule"], rule, "{submitted}");
    assert!(
        proposal.get("counterparty_receipt_id").is_none(),
        "{proposal}"
    );
    assert_eq!(proposal["skipped_actions"][0]["action"], "set_counterparty");
    assert_eq!(proposal["skipped_actions"][0]["reason"], "proposed");
    assert!(
        text(&proposal["skipped_actions"][0], "message").contains("rule_apply"),
        "{proposal}"
    );
    assert!(proposal.get("set_counterparty").is_none(), "{proposal}");
    Ok(())
}
