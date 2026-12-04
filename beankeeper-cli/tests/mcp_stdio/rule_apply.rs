//! Richer categorization rules and their retroactive apply through the CLI and MCP.

use std::{
    error::Error,
    path::PathBuf,
    process::{Command, Output},
};

use beankeeper_cli::{
    db::{self, Actor, Db},
    identity::{Admin, Granted},
};
use serde_json::{Value, json};
use tempfile::{TempDir, tempdir};

use super::{
    Client, TestResult, bk, identity_client, identity_ledger, payload, posting, proposal_identity,
    tool_names,
};

struct Fixture {
    _dir: TempDir,
    path: PathBuf,
    passphrase: PathBuf,
    owner: Value,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("rules.db");
        let passphrase = dir.path().join("passphrase");
        identity_ledger(&path, &passphrase)?;
        let secret: secrecy::SecretString = "mcp-test-passphrase".into();
        let db = Db::open_existing(&path, Some(&secret))?;
        let owner = proposal_identity(
            &db,
            "rules_owner",
            &[
                "ledger/read",
                "ledger/admin",
                "ledger/approve",
                "ledger/reconcile",
            ],
        )?;
        Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
            db::audit::set_policy(grant, true)
        })?;
        let fixture = Self {
            _dir: dir,
            path,
            passphrase,
            owner,
        };
        fixture.client(&fixture.owner)?.success(
            "account_create",
            &json!({"company":"acme","code":"4100","name":"Services","account_type":"revenue"}),
        )?;
        Ok(fixture)
    }

    fn command(&self, credential: &Value) -> Result<Command, Box<dyn Error>> {
        let mut command = bk(&self.path)?;
        command
            .arg("--passphrase-file")
            .arg(&self.passphrase)
            .env(
                "BK_AGENT_TOKEN",
                credential["token"].as_str().ok_or("missing credential")?,
            )
            .args(["--company", "acme", "--json"]);
        Ok(command)
    }

    fn client(&self, credential: &Value) -> Result<Client, Box<dyn Error>> {
        identity_client(
            &self.path,
            &self.passphrase,
            credential["token"].as_str(),
            false,
        )
    }

    fn issue(&self, name: &str, grants: &str, arguments: &[&str]) -> Result<Value, Box<dyn Error>> {
        let issue = require_exit(
            self.command(&self.owner)?
                .args([
                    "agent",
                    "issue",
                    "--name",
                    name,
                    "--generate-key",
                    "--caps",
                    grants,
                ])
                .args(arguments),
            0,
        )?;
        let wire: Value = serde_json::from_slice(&issue.stdout)?;
        Ok(wire["data"].clone())
    }

    fn bookkeeper(&self) -> Result<Value, Box<dyn Error>> {
        self.issue("rules_bookkeeper", "ledger/read,ledger/post", &[])
    }

    fn cli(&self, credential: &Value, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        let output = require_exit(self.command(credential)?.args(args), 0)?;
        let wire: Value = serde_json::from_slice(&output.stdout)?;
        Ok(wire["data"].clone())
    }
}

fn require_exit(command: &mut Command, code: i32) -> Result<Output, Box<dyn Error>> {
    let output = command.output()?;
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn post_sales(agent: &mut Client, prefix: &str, count: usize) -> TestResult {
    for index in 0..count {
        agent.success("txn_post", &posting(&format!("{prefix}-{index}")))?;
    }
    Ok(())
}

fn count(agent: &mut Client) -> Result<Value, Box<dyn Error>> {
    Ok(agent.success("txn_list", &json!({"company":"acme","count":true}))?["count"].clone())
}

/// An inflow rule moving the posted sales from 4000 to 4100.
fn sales_rule(client: &mut Client) -> Result<String, Box<dyn Error>> {
    let created = client.success(
        "rule_create",
        &json!({"company":"acme","contains":"mcp sale","direction":"inflow","account":"4100"}),
    )?;
    Ok(created[0]["id"]
        .as_str()
        .ok_or("missing rule ID")?
        .to_owned())
}

#[test]
fn richer_rule_terms_and_matches_agree_across_cli_and_mcp() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;

    let empty = agent.call("rule_create", &json!({"company":"acme","account":"4100"}))?;
    assert_eq!(payload(&empty)?["code"], "VALIDATION", "{empty}");
    let bad_currency = agent.call(
        "rule_create",
        &json!({"company":"acme","direction":"outflow","currency":"USD","account":"4100"}),
    )?;
    assert_eq!(
        payload(&bad_currency)?["code"],
        "VALIDATION",
        "{bad_currency}"
    );

    let large = agent.success(
        "rule_create",
        &json!({
            "company":"acme","direction":"outflow","amount_gt":"100.00",
            "account":"4100","priority":5
        }),
    )?;
    assert_eq!(large[0]["direction"], "outflow");
    assert_eq!(large[0]["currency"], "USD");
    assert_eq!(large[0]["amount_gt"], 10_000);
    assert_eq!(large[0]["amount_gt_display"], "100.00");
    assert!(large[0].get("contains").is_none(), "{large}");
    let cli_rule = fixture.cli(
        &credential,
        &[
            "rule",
            "create",
            "--contains",
            "coffee",
            "--direction",
            "outflow",
            "--amount-lt",
            "20",
            "--account",
            "4000",
        ],
    )?;
    assert_eq!(cli_rule[0]["amount_lt"], 2000);
    assert_eq!(
        agent.success("rule_list", &json!({"company":"acme"}))?,
        fixture.cli(&credential, &["rule", "list"])?
    );

    let candidate = json!({
        "company":"acme","description":"Coffee shop","direction":"outflow","amount":"4.50"
    });
    let matched = agent.success("rule_match", &candidate)?;
    assert_eq!(matched["outcome"], "match");
    assert_eq!(matched["rule"], cli_rule[0]);
    assert_eq!(
        matched,
        fixture.cli(
            &credential,
            &[
                "rule",
                "match",
                "--description",
                "Coffee shop",
                "--direction",
                "outflow",
                "--amount",
                "4.50",
            ],
        )?
    );
    // The priority-5 amount rule beats the description rule when both hold.
    let mut big = candidate.clone();
    big["amount"] = json!("150.00");
    assert_eq!(agent.success("rule_match", &big)?["rule"], large[0]);
    // A condition on a fact the caller leaves out does not hold.
    let bare = json!({"company":"acme","description":"Coffee shop"});
    assert_eq!(
        agent.success("rule_match", &bare)?,
        json!({"outcome":"no_match"})
    );
    agent.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn source_account_and_regex_are_discoverable_and_match_posted_statement_lines() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    let rule = agent.success(
        "rule_create",
        &json!({
            "company":"acme", "bank_account":"1000", "description_regex":"^mcp [Ss]ale$",
            "account":"4100"
        }),
    )?;
    assert_eq!(rule[0]["bank_account"], "1000");
    assert_eq!(rule[0]["description_regex"], "^mcp [Ss]ale$");
    for (account, expected) in [("1000", "match"), ("1010", "no_match")] {
        let matched = agent.success(
            "rule_match",
            &json!({
                "company":"acme", "bank_account":account, "description":"MCP sale"
            }),
        )?;
        assert_eq!(matched["outcome"], expected);
    }
    let missing_source = agent.success(
        "rule_match",
        &json!({
            "company":"acme", "description":"MCP sale"
        }),
    )?;
    assert_eq!(missing_source["outcome"], "no_match");
    let tools = agent.request("tools/list", &json!({}))?;
    let rule_input = tools["result"]["tools"]
        .as_array()
        .ok_or("missing tools")?
        .iter()
        .find(|tool| tool["name"] == "rule_create")
        .ok_or("missing rule_create")?;
    assert!(
        rule_input["inputSchema"]["properties"]
            .get("bank_account")
            .is_some()
    );
    assert!(
        rule_input["inputSchema"]["properties"]
            .get("description_regex")
            .is_some()
    );
    post_sales(&mut agent, "source-test", 1)?;
    let preview = agent.success(
        "rule_apply",
        &json!({
            "company":"acme", "account":"4000", "dry_run":true
        }),
    )?;
    assert_eq!(preview["matched"], 1);
    Ok(())
}

#[test]
fn rule_apply_previews_applies_retries_and_undoes_as_one_receipt() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    post_sales(&mut agent, "rule", 3)?;
    let mut other = posting("other-income");
    other["description"] = json!("Other income");
    agent.success("txn_post", &other)?;
    let rule = sales_rule(&mut agent)?;
    let before = count(&mut agent)?;

    let preview = agent.success(
        "rule_apply",
        &json!({"company":"acme","account":"4000","dry_run":true}),
    )?;
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["action"], "apply_rules");
    assert_eq!(preview["matched"], 3);
    assert_eq!(preview["lines"][0]["rule"], rule.as_str());
    assert!(preview.get("receipt_id").is_none());
    assert_eq!(count(&mut agent)?, before);
    let cli_preview = fixture.cli(
        &credential,
        &["rule", "apply", "--account", "4000", "--dry-run"],
    )?;
    assert_eq!(cli_preview["matched"], preview["matched"]);
    assert_eq!(cli_preview["totals"], preview["totals"]);
    assert_eq!(cli_preview["lines"], preview["lines"]);

    let applied = fixture.cli(
        &credential,
        &[
            "rule",
            "apply",
            "--account",
            "4000",
            "--posting-reference",
            "rules-fix",
        ],
    )?;
    assert_eq!(applied["changed"], 3);
    assert_eq!(applied["skipped"], false);
    assert!(applied["desktop_path"].is_string(), "{applied}");
    assert!(applied["receipt_id"].is_number(), "{applied}");

    let retry = json!({
        "company":"acme","account":"4000","posting_reference":"rules-fix","on_conflict":"skip"
    });
    let replay = agent.success("rule_apply", &retry)?;
    assert_eq!(replay["skipped"], true);
    assert_eq!(replay["receipt_id"], applied["receipt_id"]);

    // Moved lines are no longer on the source account, and the rule account is skipped.
    let again = agent.success("rule_apply", &json!({"company":"acme","account":"4000"}))?;
    assert_eq!(again["matched"], 0);
    let on_target = agent.success("rule_apply", &json!({"company":"acme","account":"4100"}))?;
    assert_eq!(on_target["matched"], 0);

    let undo = agent.success(
        "audit_undo",
        &json!({"company":"acme","receipt":applied["receipt_id"]}),
    )?;
    assert_eq!(undo["kind"], "batch_reversed");
    assert_eq!(undo["reversals"].as_array().map(Vec::len), Some(3));
    agent.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn rule_apply_links_counterparties_and_attributes_projects() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let mut agent = fixture.client(&fixture.bookkeeper()?)?;
    post_sales(&mut agent, "party", 2)?;
    let customer = owner.success(
        "counterparty_create",
        &json!({"company":"acme","name":"Bayside","role":"customer","payment_terms":30}),
    )?;
    let party = customer["party"]["id"].clone();
    let project = owner.success(
        "project_create",
        &json!({
            "company":"acme","terms":{"code":"oak","name":"Oak","customer":party,"currency":"USD"},
        }),
    )?;
    let project = project["project"]["id"].clone();
    agent.success(
        "rule_create",
        &json!({
            "company":"acme","contains":"mcp sale","account":"4100",
            "set_counterparty":party,"set_project":project
        }),
    )?;

    let applied = agent.success("rule_apply", &json!({"company":"acme","account":"4000"}))?;
    assert_eq!(applied["changed"], 2);
    assert!(
        applied["lines"][0]["counterparty_receipt_id"].is_number(),
        "{applied}"
    );
    assert!(
        applied["lines"][0]["project_receipt_id"].is_number(),
        "{applied}"
    );
    let report = owner.success(
        "project_report",
        &json!({"company":"acme","month":"2026-03","currency":"USD"}),
    )?;
    assert_eq!(report["projects"][0]["revenue_minor"], 2500, "{report}");

    // Undo reverses the moved lines, and their project splits net out in the
    // month the reversals are dated.
    let undo = agent.success(
        "audit_undo",
        &json!({"company":"acme","receipt":applied["receipt_id"]}),
    )?;
    let reversal = agent.success(
        "txn_show",
        &json!({"company":"acme","id":undo["reversals"][0]["reversal"]}),
    )?;
    let month = reversal[0]["date"]
        .as_str()
        .and_then(|date| date.get(..7))
        .ok_or("missing reversal date")?;
    let reversed = owner.success(
        "project_report",
        &json!({"company":"acme","month":month,"currency":"USD"}),
    )?;
    assert_eq!(
        reversed["projects"][0]["revenue_minor"], -2500,
        "{reversed}"
    );
    owner.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn propose_only_rule_apply_queues_one_proposal() -> TestResult {
    let fixture = Fixture::new()?;
    let mut owner = fixture.client(&fixture.owner)?;
    let mut agent = fixture.client(&fixture.bookkeeper()?)?;
    post_sales(&mut agent, "queued", 2)?;
    sales_rule(&mut agent)?;
    let credential = fixture.issue(
        "rules_proposer",
        "ledger/read,ledger/post,ledger/propose",
        &["--write-mode", "propose-only"],
    )?;
    let mut proposer = fixture.client(&credential)?;
    let before = count(&mut owner)?;

    let args = json!({"company":"acme","account":"4000"});
    let mut preview = args.clone();
    preview["dry_run"] = json!(true);
    assert_eq!(proposer.success("rule_apply", &preview)?["matched"], 2);
    let proposal = proposer.success("rule_apply", &args)?;
    assert_eq!(proposal["status"], "pending");
    assert_eq!(proposer.success("rule_apply", &args)?, proposal);
    assert_eq!(count(&mut owner)?, before);

    let approval = json!({"company":"acme","id":proposal["proposal_id"]});
    let applied = owner.success("txn_approve", &approval)?;
    assert_eq!(applied["status"], "approved");
    assert_eq!(applied["result"]["changed"], 2);
    let undo = owner.success(
        "audit_undo",
        &json!({"company":"acme","receipt":applied["receipt_id"]}),
    )?;
    assert_eq!(undo["kind"], "batch_reversed");
    owner.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn rule_apply_stays_out_of_read_only_discovery() -> TestResult {
    let fixture = Fixture::new()?;
    let reader = fixture.issue("rules_reader", "ledger/read", &[])?;
    let catalog = fixture.client(&reader)?.request("tools/list", &json!({}))?;
    let names = tool_names(&catalog)?;
    assert!(!names.contains("rule_apply"));
    assert!(names.contains("rule_match"));
    require_exit(
        fixture
            .command(&reader)?
            .args(["rule", "apply", "--account", "4000", "--dry-run"]),
        7,
    )?;
    let bookkeeper = fixture.bookkeeper()?;
    let catalog = fixture
        .client(&bookkeeper)?
        .request("tools/list", &json!({}))?;
    let schema = catalog["result"]["tools"]
        .as_array()
        .and_then(|tools| tools.iter().find(|tool| tool["name"] == "rule_apply"))
        .map(|tool| &tool["inputSchema"])
        .ok_or("rule_apply is not listed")?;
    let required = schema["required"].as_array().ok_or("missing required")?;
    assert!(required.contains(&json!("company")));
    assert!(required.contains(&json!("account")));
    assert!(!required.contains(&json!("dry_run")));
    Ok(())
}
