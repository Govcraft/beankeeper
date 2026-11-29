//! Bulk corrections change exactly the reviewed lines and report what they left out.

use std::{error::Error, time::Duration};

use serde_json::{Value, json};

use super::{Fixture, cli_data, count, error_code, post_sales, recategorize_args, require_exit};
use crate::{Client, TestResult, payload};

#[path = "../support/raw_ledger.rs"]
mod raw_ledger;

fn sale(reference: &str, description: &str, currency: &str) -> Value {
    json!({"company":"acme", "description":description, "date":"2026-03-01",
        "currency":currency, "reference":reference, "on_conflict":"skip",
        "debits":[{"account":"1000", "amount":"12.50"}],
        "credits":[{"account":"4000", "amount":"12.50"}]})
}

fn post(agent: &mut Client, request: &Value) -> Result<Value, Box<dyn Error>> {
    Ok(agent.success("txn_post", request)?["id"].clone())
}

pub(super) fn with(base: &Value, extra: &Value) -> Value {
    let mut request = base.clone();
    if let (Some(target), Some(fields)) = (request.as_object_mut(), extra.as_object()) {
        for (key, value) in fields {
            target.insert(key.clone(), value.clone());
        }
    }
    request
}

pub(super) fn error(agent: &mut Client, tool: &str, args: &Value) -> Result<Value, Box<dyn Error>> {
    let response = agent.call(tool, args)?;
    assert_eq!(response["result"]["isError"], true, "{response}");
    payload(&response)
}

fn recategorize_receipts(agent: &mut Client) -> Result<usize, Box<dyn Error>> {
    let receipts = agent.success("audit_receipts", &json!({"company":"acme"}))?;
    Ok(receipts["receipts"]
        .as_array()
        .ok_or("missing receipts")?
        .iter()
        .filter(|receipt| receipt["change"]["action"] == "recategorize")
        .count())
}

fn transaction_ids(lines: &Value) -> Vec<Value> {
    let mut ids: Vec<Value> = lines
        .as_array()
        .map(|lines| {
            lines
                .iter()
                .map(|line| line["transaction_id"].clone())
                .collect()
        })
        .unwrap_or_default();
    ids.sort_by_key(Value::as_i64);
    ids.dedup();
    ids
}

fn listed_ids(listed: &Value) -> Vec<Value> {
    let mut ids: Vec<Value> = listed
        .as_array()
        .map(|rows| rows.iter().map(|row| row["id"].clone()).collect())
        .unwrap_or_default();
    ids.sort_by_key(Value::as_i64);
    ids
}

fn import_sales(agent: &mut Client, prefix: &str, count: usize) -> TestResult {
    let journals: Vec<_> = (0..count)
        .map(|index| {
            json!({
                "date":"2026-04-01","description":"Filler sale","currency":"USD",
                "reference":format!("{prefix}-{index}"),
                "entries":[
                    {"account_code":"1000","direction":"debit","amount":"1.00"},
                    {"account_code":"4000","direction":"credit","amount":"1.00"}
                ]
            })
        })
        .collect();
    agent.success(
        "txn_import",
        &json!({"company":"acme","transactions":journals}),
    )?;
    Ok(())
}

#[test]
fn batch_undo_reverses_the_moves_still_in_effect() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    post_sales(&mut agent, "partial", 3)?;
    let applied = agent.success("txn_bulk_recategorize", &recategorize_args())?;
    let lines = applied["lines"].as_array().ok_or("missing lines")?.clone();
    let reversed = agent.success(
        "txn_reverse",
        &json!({"company":"acme","id":lines[1]["posting_id"]}),
    )?;

    let undo = json!({"company":"acme","receipt":applied["receipt_id"]});
    let outcome = agent.success("audit_undo", &undo)?;
    assert_eq!(outcome["kind"], "batch_reversed", "{outcome}");
    let reversals = outcome["reversals"].as_array().ok_or("missing reversals")?;
    assert_eq!(
        reversals
            .iter()
            .map(|reversal| reversal["transaction"].clone())
            .collect::<Vec<_>>(),
        vec![
            lines[0]["posting_id"].clone(),
            lines[2]["posting_id"].clone()
        ]
    );
    assert_eq!(
        outcome["already_reversed"],
        json!([{
            "transaction":lines[1]["posting_id"],"reversal":reversed["id"],
            "receipt":lines[1]["receipt_id"],
            "reversal_receipt":outcome["already_reversed"][0]["reversal_receipt"],
        }])
    );
    assert!(outcome["already_reversed"][0]["reversal_receipt"].is_number());
    // A retry reports the recorded undo instead of failing.
    assert_eq!(agent.success("audit_undo", &undo)?, outcome);
    let cli = cli_data(fixture.command(&credential)?.args([
        "audit",
        "undo",
        &applied["receipt_id"].to_string(),
    ]))?;
    assert_eq!(cli["already_reversed"], outcome["already_reversed"]);

    // A batch whose every move was reversed elsewhere has nothing left to undo.
    let mut others = Vec::new();
    for index in 0..2 {
        others.push(post(
            &mut agent,
            &sale(&format!("gone-{index}"), "Gone sale", "USD"),
        )?);
    }
    let gone = agent.success(
        "txn_bulk_recategorize",
        &with(&recategorize_args(), &json!({"description":"Gone sale"})),
    )?;
    for line in gone["lines"].as_array().ok_or("missing lines")? {
        agent.success(
            "txn_reverse",
            &json!({"company":"acme","id":line["posting_id"]}),
        )?;
    }
    let before = count(&mut agent)?;
    let blocked = error(
        &mut agent,
        "audit_undo",
        &json!({"company":"acme","receipt":gone["receipt_id"]}),
    )?;
    assert_eq!(blocked["code"], "UNDO_INELIGIBLE", "{blocked}");
    assert!(
        blocked["message"]
            .as_str()
            .is_some_and(|text| text.contains("nothing is left to undo")),
        "{blocked}"
    );
    assert_eq!(count(&mut agent)?, before);
    agent.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn selection_tokens_refuse_lines_that_changed_since_the_dry_run() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    post_sales(&mut agent, "token", 2)?;
    let preview = agent.success(
        "txn_bulk_recategorize",
        &with(&recategorize_args(), &json!({"dry_run":true})),
    )?;
    let token = preview["selection_token"].clone();
    assert!(
        preview["summary"]
            .as_str()
            .is_some_and(|text| text.contains("selection_token")),
        "{preview}"
    );
    post_sales(&mut agent, "token-late", 1)?;
    let before = count(&mut agent)?;
    let changed = error(
        &mut agent,
        "txn_bulk_recategorize",
        &with(&recategorize_args(), &json!({"selection_token":token})),
    )?;
    assert_eq!(changed["code"], "SELECTION_CHANGED", "{changed}");
    let output = require_exit(
        fixture.command(&credential)?.args([
            "txn",
            "bulk",
            "recategorize",
            "--account",
            "4000",
            "--to-account",
            "4100",
            "-d",
            "MCP sale",
            "--selection-token",
            token.as_str().ok_or("missing token")?,
        ]),
        3,
    )?;
    let wire: Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(wire["error"]["code"], "SELECTION_CHANGED");
    assert_eq!(wire["error"]["details"], json!({"previewed":2,"current":3}));
    assert_eq!(count(&mut agent)?, before);
    assert_eq!(recategorize_receipts(&mut agent)?, 0);
    assert_eq!(
        error_code(
            &mut agent,
            "txn_bulk_recategorize",
            &with(&recategorize_args(), &json!({"selection_token":"2-nothex"})),
        )?,
        "VALIDATION"
    );

    let fresh = agent.success(
        "txn_bulk_recategorize",
        &with(&recategorize_args(), &json!({"dry_run":true})),
    )?;
    let reference = json!({
        "selection_token":fresh["selection_token"],
        "posting_reference":"token-fix","on_conflict":"skip",
    });
    let applied = agent.success(
        "txn_bulk_recategorize",
        &with(&recategorize_args(), &reference),
    )?;
    assert_eq!(applied["changed"], 3);
    assert_eq!(applied["selection_token"], fresh["selection_token"]);

    // An exact retry reports the recorded batch, even after new lines match.
    post_sales(&mut agent, "token-after", 1)?;
    let retry = with(
        &recategorize_args(),
        &json!({"posting_reference":"token-fix","on_conflict":"skip"}),
    );
    let replay = agent.success("txn_bulk_recategorize", &retry)?;
    assert_eq!(replay["skipped"], true);
    assert_eq!(replay["matched"], 3);
    assert_eq!(replay["receipt_id"], applied["receipt_id"]);
    let dry_replay = agent.success(
        "txn_bulk_recategorize",
        &with(&retry, &json!({"dry_run":true})),
    )?;
    assert_eq!(dry_replay["skipped"], true);
    assert_eq!(dry_replay["dry_run"], true);
    assert_eq!(dry_replay["receipt_id"], applied["receipt_id"]);

    // After the batch is undone, the retry still reports it rather than moving again.
    agent.success(
        "audit_undo",
        &json!({"company":"acme","receipt":applied["receipt_id"]}),
    )?;
    let undone = agent.success("txn_bulk_recategorize", &retry)?;
    assert_eq!(undone["skipped"], true);
    assert_eq!(undone["batch_undone"], true);
    assert_eq!(undone["changed"], 0);
    assert!(
        undone["summary"]
            .as_str()
            .is_some_and(|text| text.contains("undone")),
        "{undone}"
    );
    Ok(())
}

#[test]
fn bulk_proposals_freeze_the_reviewed_lines() -> TestResult {
    let fixture = Fixture::new()?;
    let depositor = fixture.bookkeeper()?;
    let mut agent = fixture.client(&depositor)?;
    post_sales(&mut agent, "frozen", 2)?;
    let credential = fixture.issue(
        "bulk_proposer",
        "ledger/read,ledger/post,ledger/propose",
        &["--write-mode", "propose-only"],
    )?;
    let mut proposer = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;

    let request = with(
        &recategorize_args(),
        &json!({"posting_reference":"frozen-fix","on_conflict":"skip"}),
    );
    let proposal = proposer.success("txn_bulk_recategorize", &request)?;
    assert_eq!(proposal["status"], "pending");
    let pending = owner.success("txn_proposals", &json!({"company":"acme"}))?;
    let frozen = &pending[0]["payload"]["correction"]["selection"];
    assert_eq!(frozen["matched"], 2, "{pending}");
    assert_eq!(frozen["totals"][0]["credit"], 2500);
    assert_eq!(frozen["totals"][0]["net_display"], "-25.00");
    assert_eq!(frozen["lines"].as_array().map(Vec::len), Some(2));
    assert!(
        frozen["summary"]
            .as_str()
            .is_some_and(|text| text.contains("exactly these 2 lines")),
        "{frozen}"
    );

    // A line that starts matching after the proposal is never picked up.
    let late = post_sales(&mut agent, "frozen-late", 1)?;
    let approval = json!({"company":"acme","id":proposal["proposal_id"]});
    let applied = owner.success("txn_approve", &approval)?;
    assert_eq!(applied["result"]["changed"], 2, "{applied}");
    let remaining = agent.success(
        "txn_bulk_recategorize",
        &with(&recategorize_args(), &json!({"dry_run":true})),
    )?;
    assert_eq!(remaining["matched"], 1);
    assert_eq!(remaining["lines"][0]["transaction_id"], late[0]);

    // If a frozen line stops matching, approval fails whole and names it.
    let second = proposer.success("txn_bulk_recategorize", &recategorize_args())?;
    agent.success(
        "txn_recategorize",
        &json!({"company":"acme","id":late[0],"to_account":"4100"}),
    )?;
    let before = count(&mut owner)?;
    let changed = error(
        &mut owner,
        "txn_approve",
        &json!({"company":"acme","id":second["proposal_id"]}),
    )?;
    assert_eq!(changed["code"], "SELECTION_CHANGED", "{changed}");
    assert_eq!(changed["details"]["previewed"], 1);
    assert_eq!(changed["details"]["current"], 0);
    assert_eq!(
        changed["details"]["ineligible"][0]["transaction_id"],
        late[0]
    );
    assert_eq!(count(&mut owner)?, before);
    Ok(())
}

/// A second registered token for the same agent URI, as on key rotation.
pub(super) fn reissue(
    fixture: &Fixture,
    uri: &str,
    grants: &[&str],
) -> Result<Value, Box<dyn Error>> {
    use agent_uri_attestation::{AttestationClaims, Issuer, SigningKey};
    use beankeeper_cli::{db::Db, identity};

    let registered = fixture.issue("bulk_twin", &grants.join(","), &[])?;
    let token = registered["token"].as_str().ok_or("missing token")?;
    let secret: secrecy::SecretString = "mcp-test-passphrase".into();
    let db = Db::open_existing(&fixture.path, Some(&secret))?;
    let jti = identity::verify(db.read(), token)?.jti().to_owned();
    let (root, seed): (String, Vec<u8>) = db.read().query_row(
        "SELECT trust_root, private_key FROM identity_root",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    drop(db);
    let claims = AttestationClaims::builder()
        .jti(&jti)
        .agent_uri(uri)
        .agent_key(&SigningKey::generate().verifying_key())
        .capabilities(grants.iter().map(ToString::to_string).collect::<Vec<_>>())
        .issuer(&root)
        .ttl(Duration::from_hours(1))
        .build()?;
    raw_ledger::open(&fixture.path, Some("mcp-test-passphrase"))?.execute(
        "UPDATE agent_tokens SET agent_uri = ?1, agent_key = ?2 WHERE jti = ?3",
        rusqlite::params![claims.agent_uri, claims.agent_key, claims.jti],
    )?;
    let seed: &[u8; 32] = seed.as_slice().try_into()?;
    let token = Issuer::new(root, SigningKey::from_bytes(seed)?, Duration::from_hours(1))
        .issue_claims(&claims)?;
    Ok(json!({"token":token}))
}

#[test]
fn proposers_cannot_approve_their_own_bulk_corrections() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    post_sales(&mut fixture.client(&fixture.bookkeeper()?)?, "self", 1)?;
    let customer = owner.success(
        "counterparty_create",
        &json!({"company":"acme","name":"Selfie","role":"customer"}),
    )?;
    let credential = fixture.issue(
        "bulk_self",
        "ledger/read,ledger/post,ledger/propose",
        &["--write-mode", "propose-only"],
    )?;
    let uri = credential["agent_uri"]
        .as_str()
        .ok_or("missing agent URI")?;
    let mut proposer = fixture.client(&credential)?;
    let twin = reissue(&fixture, uri, &["ledger/read", "ledger/approve"])?;
    let mut approver = fixture.client(&twin)?;
    for (tool, request) in [
        ("txn_bulk_recategorize", recategorize_args()),
        (
            "txn_bulk_associate",
            json!({"company":"acme","counterparty":customer["party"]["id"],"description":"MCP sale"}),
        ),
    ] {
        let proposal = proposer.success(tool, &request)?;
        assert_eq!(proposal["status"], "pending", "{proposal}");
        let approval = json!({"company":"acme","id":proposal["proposal_id"]});
        let refused = error(&mut approver, "txn_approve", &approval)?;
        assert_eq!(refused["code"], "FORBIDDEN", "{tool}: {refused}");
        // Someone else can still approve it.
        owner.success("txn_approve", &approval)?;
    }
    Ok(())
}

#[test]
fn bulk_association_keeps_other_links_unless_replacing() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let sales = post_sales(&mut fixture.client(&fixture.bookkeeper()?)?, "links", 3)?;
    let party = |owner: &mut Client, name: &str| -> Result<Value, Box<dyn Error>> {
        let created = owner.success(
            "counterparty_create",
            &json!({"company":"acme","name":name,"role":"customer"}),
        )?;
        Ok(created["party"]["id"].clone())
    };
    let target = party(&mut owner, "Target")?;
    let other = party(&mut owner, "Other")?;
    for (party, sale) in [(&other, &sales[0]), (&target, &sales[1])] {
        owner.success(
            "counterparty_associate",
            &json!({"company":"acme","id":party,"transaction_id":sale}),
        )?;
    }

    let request = json!({"company":"acme","counterparty":target,"description":"MCP sale"});
    let preview = owner.success(
        "txn_bulk_associate",
        &with(&request, &json!({"dry_run":true})),
    )?;
    assert_eq!(preview["matched"], 3);
    assert_eq!(
        preview["association"],
        json!({"newly_linked":1,"already_linked":1,"replaced":0,"skipped_linked_elsewhere":1})
    );
    assert_eq!(preview["lines"][0]["linked_counterparty"], other);
    let linked = owner.success("txn_bulk_associate", &request)?;
    assert_eq!(linked["changed"], 1);
    assert_eq!(linked["lines"][0]["link"], "skipped_linked_elsewhere");
    assert_eq!(linked["lines"][2]["link"], "linked");
    let kept = owner.success(
        "txn_bulk_associate",
        &with(&request, &json!({"dry_run":true})),
    )?;
    assert_eq!(kept["lines"][0]["linked_counterparty"], other);

    let replace = with(&request, &json!({"replace_existing":true}));
    let replaced = owner.success("txn_bulk_associate", &replace)?;
    assert_eq!(
        replaced["association"],
        json!({"newly_linked":0,"already_linked":2,"replaced":1,"skipped_linked_elsewhere":0})
    );
    assert_eq!(replaced["changed"], 1);
    let after = owner.success(
        "txn_bulk_associate",
        &with(&request, &json!({"dry_run":true})),
    )?;
    assert_eq!(after["association"]["already_linked"], 3);
    let cli = cli_data(fixture.command(&fixture.owner)?.args([
        "txn",
        "bulk",
        "associate",
        "--counterparty",
        other.as_str().ok_or("missing party")?,
        "-d",
        "MCP sale",
        "--dry-run",
    ]))?;
    assert_eq!(cli["association"]["skipped_linked_elsewhere"], 3);

    // Every bulk tool refuses a selector that does not narrow the books.
    for (tool, request) in [
        (
            "txn_bulk_associate",
            json!({"company":"acme","counterparty":target}),
        ),
        (
            "txn_bulk_associate",
            json!({"company":"acme","counterparty":target,"direction":"credit","currency":"USD"}),
        ),
    ] {
        let refused = error(&mut owner, tool, &request)?;
        assert_eq!(refused["code"], "VALIDATION", "{refused}");
    }
    require_exit(
        fixture.command(&fixture.owner)?.args([
            "txn",
            "bulk",
            "associate",
            "--counterparty",
            target.as_str().ok_or("missing party")?,
        ]),
        3,
    )?;
    Ok(())
}

#[test]
fn text_filters_match_wildcards_literally_and_refuse_empty_values() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    for (reference, description) in [
        ("percent", "Fee 100%"),
        ("digits", "Fee 1000"),
        ("underscore", "Fee a_b"),
        ("letter", "Fee axb"),
        ("backslash", r"Fee c\d"),
    ] {
        post(&mut agent, &sale(reference, description, "USD"))?;
    }
    for (filter, expected) in [("100%", 1), ("a_b", 1), (r"c\d", 1), ("Fee", 5)] {
        let listed = agent.success(
            "txn_list",
            &json!({"company":"acme","description":filter,"count":true}),
        )?;
        assert_eq!(listed["count"], expected, "{filter}");
        let preview = agent.success(
            "txn_bulk_recategorize",
            &with(
                &recategorize_args(),
                &json!({"description":filter,"dry_run":true}),
            ),
        )?;
        assert_eq!(preview["matched"], expected, "{filter}");
    }
    for blank in [
        json!({"description":""}),
        json!({"description":"   "}),
        json!({"metadata":""}),
        json!({"tax_category":""}),
    ] {
        let refused = error(
            &mut agent,
            "txn_bulk_recategorize",
            &with(&recategorize_args(), &blank),
        )?;
        assert_eq!(refused["code"], "VALIDATION", "{blank}: {refused}");
    }
    Ok(())
}

#[test]
fn bulk_selection_matches_the_listing_after_moves_and_splits() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    let sales = post_sales(&mut agent, "moved", 3)?;
    agent.success(
        "txn_recategorize",
        &json!({"company":"acme","id":sales[0],"to_account":"4100"}),
    )?;
    let split = agent.success(
        "txn_recategorize",
        &json!({"company":"acme","id":sales[1],"split":[
            {"account":"4000","amount":"10.00"},{"account":"4100","amount":"2.50"}
        ]}),
    )?;
    let window = json!({"company":"acme","account":"4000","from":"2026-03-01","to":"2026-03-01"});
    let listed = listed_ids(&agent.success("txn_list", &window)?);
    assert_eq!(listed, {
        let mut ids = vec![split["id"].clone(), sales[2].clone()];
        ids.sort_by_key(Value::as_i64);
        ids
    });

    let customer = owner.success(
        "counterparty_create",
        &json!({"company":"acme","name":"Lister","role":"customer"}),
    )?;
    let associate = owner.success(
        "txn_bulk_associate",
        &with(
            &window,
            &json!({"counterparty":customer["party"]["id"],"dry_run":true}),
        ),
    )?;
    assert_eq!(transaction_ids(&associate["lines"]), listed);
    assert_eq!(associate["excluded"], json!([]));

    // Recategorization lists the kept split line but never moves it twice.
    let recategorize = with(&window, &json!({"to_account":"4100"}));
    let preview = agent.success(
        "txn_bulk_recategorize",
        &with(&recategorize, &json!({"dry_run":true})),
    )?;
    assert_eq!(preview["matched"], 1);
    assert_eq!(preview["lines"][0]["transaction_id"], sales[2]);
    assert_eq!(preview["excluded"][0]["reason"], "correction_posting");
    assert_eq!(preview["excluded"][0]["count"], 1);
    assert!(
        preview["summary"]
            .as_str()
            .is_some_and(|text| text.contains("Left out 1 listed line")),
        "{preview}"
    );
    assert_eq!(
        agent.success("txn_bulk_recategorize", &recategorize)?["changed"],
        1
    );

    // Attribution selects the live replacement lines of standing corrections.
    let project = owner.success(
        "project_create",
        &json!({"company":"acme","terms":{
            "code":"elm","name":"Elm","customer":customer["party"]["id"],"currency":"USD"
        }}),
    )?;
    let attribute = with(
        &window,
        &json!({"account":"4100","project":project["project"]["id"]}),
    );
    let attributed = owner.success("txn_bulk_attribute", &attribute)?;
    assert_eq!(attributed["changed"], 3, "{attributed}");
    let attributed_ids = transaction_ids(&attributed["lines"]);
    let listed_4100 =
        listed_ids(&agent.success("txn_list", &with(&window, &json!({"account":"4100"})))?);
    assert_eq!(attributed_ids, listed_4100);
    let kept = owner.success(
        "txn_bulk_attribute",
        &with(&window, &json!({"project":project["project"]["id"]})),
    )?;
    assert_eq!(kept["changed"], 1, "{kept}");
    assert_eq!(kept["lines"][0]["transaction_id"], split["id"]);
    assert_eq!(kept["lines"][0]["amount"], 1000);
    agent.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn batches_move_two_lines_per_transaction_and_refuse_derived_reference_collisions() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    let two = json!({"company":"acme", "description":"Two line sale", "date":"2026-03-01",
        "currency":"USD", "reference":"two-lines",
        "debits":[{"account":"1000", "amount":"12.50"}],
        "credits":[{"account":"4000", "amount":"6.00"},{"account":"4000", "amount":"6.50"}]});
    let original = post(&mut agent, &two)?;
    let request = with(
        &recategorize_args(),
        &json!({"description":"Two line sale"}),
    );
    let preview = agent.success(
        "txn_bulk_recategorize",
        &with(&request, &json!({"dry_run":true})),
    )?;
    assert_eq!(preview["matched"], 2);
    assert_eq!(preview["lines"][0]["transaction_id"], original);
    assert_eq!(preview["lines"][1]["transaction_id"], original);
    let second_entry = preview["lines"][1]["entry_id"].clone();

    // Another posting already uses the reference derived for the second line.
    let mut squatter = sale(&format!("dup-fix:{second_entry}"), "Unrelated", "USD");
    squatter["credits"][0]["account"] = json!("4100");
    post(&mut agent, &squatter)?;
    let before = count(&mut agent)?;
    let blocked = error(
        &mut agent,
        "txn_bulk_recategorize",
        &with(&request, &json!({"posting_reference":"dup-fix"})),
    )?;
    assert_eq!(blocked["code"], "RECATEGORIZE_BLOCKED", "{blocked}");
    assert_eq!(count(&mut agent)?, before);
    assert_eq!(recategorize_receipts(&mut agent)?, 0);

    let applied = agent.success(
        "txn_bulk_recategorize",
        &with(&request, &json!({"posting_reference":"two-fix"})),
    )?;
    assert_eq!(applied["changed"], 2);
    let derived = agent.success(
        "txn_show",
        &json!({"company":"acme","id":applied["lines"][1]["posting_id"]}),
    )?;
    assert_eq!(derived[0]["reference"], format!("two-fix:{second_entry}"));
    Ok(())
}

#[test]
fn batches_total_each_currency_and_stay_inside_their_company() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    post(&mut agent, &sale("usd-sale", "Mixed sale", "USD"))?;
    post(&mut agent, &sale("eur-sale", "Mixed sale", "EUR"))?;
    owner.success("company_create", &json!({"slug":"beta","name":"Beta"}))?;
    for (code, name, kind) in [
        ("1000", "Cash", "asset"),
        ("4000", "Sales", "revenue"),
        ("4100", "Services", "revenue"),
    ] {
        owner.success(
            "account_create",
            &json!({"company":"beta","code":code,"name":name,"account_type":kind}),
        )?;
    }
    let mut beta = sale("beta-sale", "Mixed sale", "USD");
    beta["company"] = json!("beta");
    post(&mut agent, &beta)?;

    let request = with(&recategorize_args(), &json!({"description":"Mixed sale"}));
    let preview = agent.success(
        "txn_bulk_recategorize",
        &with(&request, &json!({"dry_run":true})),
    )?;
    assert_eq!(preview["matched"], 2);
    assert_eq!(
        preview["totals"].as_array().map(|totals| totals
            .iter()
            .map(|total| total["currency"].clone())
            .collect::<Vec<_>>()),
        Some(vec![json!("USD"), json!("EUR")])
    );
    assert_eq!(preview["totals"][1]["credit_display"], "12.50");
    assert_eq!(preview["totals"][1]["net"], -1250);
    let applied = agent.success("txn_bulk_recategorize", &request)?;
    assert_eq!(applied["changed"], 2);
    let untouched = agent.success(
        "txn_bulk_recategorize",
        &with(&request, &json!({"company":"beta","dry_run":true})),
    )?;
    assert_eq!(untouched["matched"], 1);
    Ok(())
}

#[test]
fn batch_limits_stop_at_exactly_five_hundred_lines() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    import_sales(&mut agent, "edge-a", 250)?;
    import_sales(&mut agent, "edge-b", 250)?;
    let request = with(
        &recategorize_args(),
        &json!({"description":"Filler sale","dry_run":true}),
    );
    let full = agent.success("txn_bulk_recategorize", &request)?;
    assert_eq!(full["matched"], 500);
    assert_eq!(full["lines_truncated"], true);
    import_sales(&mut agent, "edge-c", 1)?;
    let over = error(&mut agent, "txn_bulk_recategorize", &request)?;
    assert_eq!(over["code"], "BATCH_LIMIT_EXCEEDED");
    assert_eq!(over["details"], json!({"limit":500,"matched":501}));
    Ok(())
}

#[test]
fn spend_limits_apply_across_the_whole_batch() -> TestResult {
    let fixture = Fixture::new()?;
    post_sales(&mut fixture.client(&fixture.bookkeeper()?)?, "limit", 3)?;
    let credential = fixture.issue("bulk_limited", "ledger/read,ledger/post", &[])?;
    let uri = credential["agent_uri"]
        .as_str()
        .ok_or("missing agent URI")?;
    let limit = |daily: &str| {
        require_exit(
            fixture.command(&fixture.owner)?.args([
                "agent",
                "limit",
                "set",
                uri,
                "--currency",
                "USD",
                "--daily-limit",
                daily,
            ]),
            0,
        )
        .map(drop)
    };
    limit("30")?;
    let mut agent = fixture.client(&credential)?;
    let before = count(&mut agent)?;
    let refused = error(&mut agent, "txn_bulk_recategorize", &recategorize_args())?;
    assert_eq!(refused["code"], "FORBIDDEN", "{refused}");
    assert_eq!(count(&mut agent)?, before);
    assert_eq!(recategorize_receipts(&mut agent)?, 0);
    limit("40")?;
    assert_eq!(
        agent.success("txn_bulk_recategorize", &recategorize_args())?["changed"],
        3
    );
    Ok(())
}

#[test]
fn propose_only_retries_report_the_recorded_batch_without_a_new_proposal() -> TestResult {
    let fixture = Fixture::new()?;
    post_sales(&mut fixture.client(&fixture.bookkeeper()?)?, "retry", 2)?;
    let credential = fixture.issue(
        "bulk_retrier",
        "ledger/read,ledger/post,ledger/propose",
        &["--write-mode", "propose-only"],
    )?;
    let mut proposer = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    let request = with(
        &recategorize_args(),
        &json!({"posting_reference":"retry-fix","on_conflict":"skip"}),
    );
    let proposal = proposer.success("txn_bulk_recategorize", &request)?;
    let applied = owner.success(
        "txn_approve",
        &json!({"company":"acme","id":proposal["proposal_id"]}),
    )?;
    for dry_run in [true, false] {
        let replay = proposer.success(
            "txn_bulk_recategorize",
            &with(&request, &json!({"dry_run":dry_run})),
        )?;
        assert_eq!(replay["skipped"], true, "{replay}");
        assert_eq!(replay["dry_run"], dry_run);
        assert_eq!(replay["matched"], 2);
        assert_eq!(replay["receipt_id"], applied["receipt_id"]);
        assert!(replay.get("proposal_id").is_none(), "{replay}");
    }
    let open = owner.success("txn_proposals", &json!({"company":"acme"}))?;
    assert_eq!(open.as_array().map(Vec::len), Some(0), "{open}");
    Ok(())
}
