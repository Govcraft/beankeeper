//! Agents correct many matched lines in one audited batch through the CLI and MCP.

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

#[path = "bulk_review.rs"]
mod review;

#[path = "bulk_followup.rs"]
mod followup;

const BULK_TOOLS: [&str; 3] = [
    "txn_bulk_recategorize",
    "txn_bulk_associate",
    "txn_bulk_attribute",
];

struct Fixture {
    _dir: TempDir,
    path: PathBuf,
    passphrase: PathBuf,
    owner: Value,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempdir()?;
        let path = dir.path().join("bulk.db");
        let passphrase = dir.path().join("passphrase");
        identity_ledger(&path, &passphrase)?;
        let secret: secrecy::SecretString = "mcp-test-passphrase".into();
        let db = Db::open_existing(&path, Some(&secret))?;
        let owner = proposal_identity(
            &db,
            "bulk_owner",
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
        self.issue("bulk_bookkeeper", "ledger/read,ledger/post", &[])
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

fn cli_data(command: &mut Command) -> Result<Value, Box<dyn Error>> {
    let output = require_exit(command, 0)?;
    let wire: Value = serde_json::from_slice(&output.stdout)?;
    Ok(wire["data"].clone())
}

fn cli_recategorize(
    fixture: &Fixture,
    credential: &Value,
    extra: &[&str],
) -> Result<Value, Box<dyn Error>> {
    cli_data(
        fixture
            .command(credential)?
            .args(["txn", "bulk", "recategorize", "--account", "4000"])
            .args(["--to-account", "4100", "-d", "MCP sale"])
            .args(extra),
    )
}

fn post_sales(
    agent: &mut Client,
    prefix: &str,
    count: usize,
) -> Result<Vec<Value>, Box<dyn Error>> {
    (0..count)
        .map(|index| {
            let posted = agent.success("txn_post", &posting(&format!("{prefix}-{index}")))?;
            Ok(posted["id"].clone())
        })
        .collect()
}

fn count(agent: &mut Client) -> Result<Value, Box<dyn Error>> {
    Ok(agent.success("txn_list", &json!({"company":"acme","count":true}))?["count"].clone())
}

fn recategorize_args() -> Value {
    json!({"company":"acme","account":"4000","to_account":"4100","description":"MCP sale"})
}

fn error_code(agent: &mut Client, tool: &str, args: &Value) -> Result<Value, Box<dyn Error>> {
    let response = agent.call(tool, args)?;
    assert_eq!(response["result"]["isError"], true, "{response}");
    Ok(payload(&response)?["code"].clone())
}

fn assert_single_form_postings(agent: &mut Client, lines: &[Value]) -> TestResult {
    // Each line is posted exactly as the single form posts it.
    for line in lines {
        let moved = agent.success(
            "txn_show",
            &json!({"company":"acme","id":line["posting_id"]}),
        )?;
        let entries = moved[0]["entries"].as_array().ok_or("missing entries")?;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["account_code"], "4000");
        assert_eq!(entries[0]["direction"], "debit");
        assert_eq!(entries[0]["amount"], 1250);
        assert_eq!(entries[1]["account_code"], "4100");
        assert_eq!(entries[1]["direction"], "credit");
        assert_eq!(moved[0]["date"], "2026-03-01");
    }
    let receipts = agent.success("audit_receipts", &json!({"company":"acme"}))?;
    let moves = receipts["receipts"]
        .as_array()
        .ok_or("missing receipts")?
        .iter()
        .filter(|receipt| receipt["change"]["action"] == "recategorize")
        .count();
    assert_eq!(moves, 3);
    Ok(())
}

fn import_filler(agent: &mut Client) -> TestResult {
    for batch in 0..2 {
        let journals: Vec<_> = (0..251)
            .map(|index| {
                json!({
                    "date":"2026-04-01","description":"Filler sale","currency":"USD",
                    "reference":format!("filler-{batch}-{index}"),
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
    }
    Ok(())
}

#[test]
fn bulk_recategorization_previews_applies_retries_and_undoes_as_one_receipt() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    let originals = post_sales(&mut agent, "bulk", 3)?;
    let mut other = posting("other-income");
    other["description"] = json!("Other income");
    agent.success("txn_post", &other)?;
    let before = count(&mut agent)?;

    let mut args = recategorize_args();
    args["dry_run"] = json!(true);
    let preview = agent.success("txn_bulk_recategorize", &args)?;
    assert_eq!(preview["dry_run"], true);
    assert_eq!(preview["action"], "recategorize");
    assert_eq!(preview["matched"], 3);
    assert_eq!(
        preview["totals"],
        json!([{
            "currency":"USD","amount":3750,"amount_display":"37.50",
            "debit":0,"debit_display":"0.00","credit":3750,"credit_display":"37.50",
            "net":-3750,"net_display":"-37.50"
        }])
    );
    assert!(
        preview["selection_token"]
            .as_str()
            .is_some_and(|token| token.starts_with("3-"))
    );
    assert_eq!(preview["excluded"], json!([]));
    assert!(preview.get("receipt_id").is_none());
    assert_eq!(preview["lines"].as_array().map(Vec::len), Some(3));
    assert_eq!(preview["lines"][0]["transaction_id"], originals[0]);
    assert_eq!(preview["lines"][0]["account"], "4000");
    assert_eq!(preview["lines"][0]["amount_display"], "12.50");
    assert_eq!(count(&mut agent)?, before);
    let cli_preview = cli_recategorize(&fixture, &credential, &["--dry-run"])?;
    assert_eq!(cli_preview["matched"], preview["matched"]);
    assert_eq!(cli_preview["totals"], preview["totals"]);
    assert_eq!(cli_preview["lines"], preview["lines"]);

    let applied = cli_recategorize(&fixture, &credential, &["--posting-reference", "bulk-fix"])?;
    assert_eq!(applied["dry_run"], false);
    assert_eq!(applied["changed"], 3);
    assert_eq!(applied["skipped"], false);
    assert!(applied["desktop_path"].is_string());
    let lines = applied["lines"].as_array().ok_or("missing lines")?.clone();
    assert_eq!(applied["receipt_id"], lines[0]["receipt_id"]);

    assert_single_form_postings(&mut agent, &lines)?;

    let mut retry = recategorize_args();
    retry["posting_reference"] = json!("bulk-fix");
    assert_eq!(
        error_code(&mut agent, "txn_bulk_recategorize", &retry)?,
        "RECATEGORIZE_BLOCKED"
    );
    retry["on_conflict"] = json!("skip");
    let replay = agent.success("txn_bulk_recategorize", &retry)?;
    assert_eq!(replay["skipped"], true);
    assert_eq!(replay["receipt_id"], applied["receipt_id"]);
    assert_eq!(replay["matched"], 3);
    retry["to_tax_category"] = json!("different intent");
    assert_eq!(
        error_code(&mut agent, "txn_bulk_recategorize", &retry)?,
        "RECATEGORIZE_BLOCKED"
    );

    // Moved lines no longer match the source account.
    let again = agent.success("txn_bulk_recategorize", &recategorize_args())?;
    assert_eq!(again["matched"], 0);
    assert!(again.get("receipt_id").is_none());

    let member = &lines[2]["receipt_id"];
    let undo = agent.success("audit_undo", &json!({"company":"acme","receipt":member}))?;
    assert_eq!(undo["kind"], "batch_reversed");
    assert_eq!(undo["batch_receipt"], applied["receipt_id"]);
    assert_eq!(undo["reversals"].as_array().map(Vec::len), Some(3));
    let lead = cli_data(fixture.command(&credential)?.args([
        "audit",
        "undo",
        &applied["receipt_id"].to_string(),
    ]))?;
    assert_eq!(lead["reversals"], undo["reversals"]);
    assert_eq!(lead["undo_receipt"], undo["undo_receipt"]);
    assert_eq!(count(&mut agent)?, before);
    // As with the single form, a new move must be dated on or after the undo.
    let blocked = payload(&agent.call("txn_bulk_recategorize", &args)?)?;
    assert!(
        blocked["message"]
            .as_str()
            .unwrap_or_default()
            .contains("last undo"),
        "{blocked}"
    );
    agent.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn bulk_recategorization_is_atomic_bounded_and_period_checked() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    let originals = post_sales(&mut agent, "atomic", 3)?;
    let last = owner.success("txn_show", &json!({"company":"acme","id":originals[2]}))?;
    owner.success(
        "txn_clear",
        &json!({
            "company":"acme","target":"entry","transaction_id":originals[2],
            "entry":last[0]["entries"][1]["id"],"date":"2026-03-02","status":"reconciled"
        }),
    )?;
    let before = count(&mut agent)?;
    assert_eq!(
        error_code(&mut agent, "txn_bulk_recategorize", &recategorize_args())?,
        "RECATEGORIZE_BLOCKED"
    );
    assert_eq!(count(&mut agent)?, before);
    let receipts = agent.success("audit_receipts", &json!({"company":"acme"}))?;
    assert!(
        receipts["receipts"]
            .as_array()
            .ok_or("missing receipts")?
            .iter()
            .all(|receipt| receipt["change"]["action"] != "recategorize")
    );

    let mut narrowed = recategorize_args();
    narrowed["reference"] = json!("atomic-0");
    owner.success(
        "period_close",
        &json!({"company":"acme","through":"2026-03-01"}),
    )?;
    let blocked = payload(&agent.call("txn_bulk_recategorize", &narrowed)?)?;
    assert!(
        blocked["message"]
            .as_str()
            .unwrap_or_default()
            .contains("closed period"),
        "{blocked}"
    );
    assert_eq!(count(&mut agent)?, before);
    owner.success(
        "period_reopen",
        &json!({"company":"acme","reason":"Bulk test"}),
    )?;
    assert_eq!(
        agent.success("txn_bulk_recategorize", &narrowed)?["changed"],
        1
    );

    import_filler(&mut agent)?;
    let mut filler = recategorize_args();
    filler["description"] = json!("Filler sale");
    filler["dry_run"] = json!(true);
    let response = agent.call("txn_bulk_recategorize", &filler)?;
    let limit = payload(&response)?;
    assert_eq!(limit["code"], "BATCH_LIMIT_EXCEEDED", "{response}");
    assert!(
        limit["message"]
            .as_str()
            .unwrap_or_default()
            .contains("500")
    );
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
            "Filler sale",
        ]),
        3,
    )?;
    let wire: Value = serde_json::from_slice(&output.stderr)?;
    assert_eq!(wire["error"]["code"], "BATCH_LIMIT_EXCEEDED");
    assert_eq!(wire["error"]["details"], json!({"limit":500,"matched":502}));
    filler["to"] = json!("2026-03-31");
    filler["dry_run"] = json!(false);
    assert_eq!(
        agent.success("txn_bulk_recategorize", &filler)?["matched"],
        0
    );
    Ok(())
}

#[test]
fn propose_only_bulk_corrections_queue_one_proposal_for_the_batch() -> TestResult {
    let fixture = Fixture::new()?;
    let depositor = fixture.bookkeeper()?;
    post_sales(&mut fixture.client(&depositor)?, "queued", 2)?;
    let credential = fixture.issue(
        "bulk_proposer",
        "ledger/read,ledger/post,ledger/propose",
        &["--write-mode", "propose-only"],
    )?;
    let mut proposer = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
    let before = count(&mut owner)?;

    let mut preview = recategorize_args();
    preview["dry_run"] = json!(true);
    assert_eq!(
        proposer.success("txn_bulk_recategorize", &preview)?["matched"],
        2
    );
    let proposal = proposer.success("txn_bulk_recategorize", &recategorize_args())?;
    assert_eq!(proposal["status"], "pending");
    assert_eq!(
        proposer.success("txn_bulk_recategorize", &recategorize_args())?,
        proposal
    );
    assert_eq!(count(&mut owner)?, before);
    let pending = owner.success("txn_proposals", &json!({"company":"acme"}))?;
    assert_eq!(pending.as_array().map(Vec::len), Some(1));
    assert_eq!(
        pending[0]["payload"]["correction"]["kind"], "bulk",
        "{pending}"
    );

    let approval = json!({"company":"acme","id":proposal["proposal_id"]});
    let applied = owner.success("txn_approve", &approval)?;
    assert_eq!(applied["status"], "approved");
    assert_eq!(applied["effect"], "bulk");
    assert_eq!(applied["result"]["changed"], 2);
    assert_eq!(owner.success("txn_approve", &approval)?, applied);
    let undo = owner.success(
        "audit_undo",
        &json!({"company":"acme","receipt":applied["receipt_id"]}),
    )?;
    assert_eq!(undo["kind"], "batch_reversed");
    assert_eq!(undo["reversals"].as_array().map(Vec::len), Some(2));
    owner.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn bulk_association_and_attribution_share_the_selector() -> TestResult {
    let fixture = Fixture::new()?;
    let credential = fixture.bookkeeper()?;
    let mut agent = fixture.client(&credential)?;
    let mut owner = fixture.client(&fixture.owner)?;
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

    let mut associate =
        json!({"company":"acme","counterparty":party,"description":"MCP sale","dry_run":true});
    let preview = owner.success("txn_bulk_associate", &associate)?;
    assert_eq!(preview["matched"], 2);
    assert_eq!(preview["totals"][0]["amount"], 2500);
    let cli_preview = cli_data(fixture.command(&fixture.owner)?.args([
        "txn",
        "bulk",
        "associate",
        "--counterparty",
        party.as_str().ok_or("missing party id")?,
        "-d",
        "MCP sale",
        "--dry-run",
    ]))?;
    assert_eq!(cli_preview["lines"], preview["lines"]);
    associate["dry_run"] = json!(false);
    let linked = owner.success("txn_bulk_associate", &associate)?;
    assert_eq!(linked["changed"], 2);
    assert!(linked["lines"][0]["receipt_id"].is_number());
    assert_eq!(
        owner.success("txn_bulk_associate", &associate)?["changed"],
        0
    );

    let attribute =
        json!({"company":"acme","account":"4000","project":project,"description":"MCP sale"});
    let attributed = owner.success("txn_bulk_attribute", &attribute)?;
    assert_eq!(attributed["action"], "attribute");
    assert_eq!(attributed["changed"], 2);
    let replay = owner.success("txn_bulk_attribute", &attribute)?;
    assert_eq!(replay["changed"], 0);
    assert_eq!(replay["matched"], 2);
    let report = owner.success(
        "project_report",
        &json!({"company":"acme","month":"2026-03","currency":"USD"}),
    )?;
    assert_eq!(report["projects"][0]["revenue_minor"], 2500);
    let missing = json!({"company":"acme","project":project,"description":"MCP sale"});
    let response = owner.call("txn_bulk_attribute", &missing)?;
    assert_eq!(response["result"]["isError"], true, "{response}");
    owner.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn bulk_tools_stay_out_of_read_only_discovery() -> TestResult {
    let fixture = Fixture::new()?;
    let reader = fixture.issue("bulk_reader", "ledger/read", &[])?;
    let mut client = fixture.client(&reader)?;
    let catalog = client.request("tools/list", &json!({}))?;
    let names = tool_names(&catalog)?;
    for tool in BULK_TOOLS {
        assert!(!names.contains(tool), "{tool}");
    }
    require_exit(
        fixture.command(&reader)?.args([
            "txn",
            "bulk",
            "recategorize",
            "--account",
            "4000",
            "--to-account",
            "4100",
            "--dry-run",
        ]),
        7,
    )?;
    let bookkeeper = fixture.bookkeeper()?;
    let catalog = fixture
        .client(&bookkeeper)?
        .request("tools/list", &json!({}))?;
    let names = tool_names(&catalog)?;
    for tool in BULK_TOOLS {
        assert!(names.contains(tool), "{tool}");
        let schema = catalog["result"]["tools"]
            .as_array()
            .and_then(|tools| tools.iter().find(|listed| listed["name"] == tool))
            .map(|listed| &listed["inputSchema"])
            .ok_or(tool)?;
        let required = schema["required"].as_array().ok_or("missing required")?;
        assert!(!required.contains(&json!("direction")), "{tool}");
        assert!(!required.contains(&json!("dry_run")), "{tool}");
        assert!(required.contains(&json!("company")), "{tool}");
    }
    Ok(())
}
