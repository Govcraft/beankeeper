//! Statement rows skipped as repeats: every import tool lists them with the
//! transaction they matched, and imports the ones their owner confirms.

use super::{
    Client, TestResult, bk, identity_client, identity_ledger, payload, proposal_identity, seed,
    tempdir,
};
use assert_cmd::prelude::*;
use beankeeper_cli::db::Db;
use serde_json::{Value, json};
use std::{error::Error, path::Path};

const FEBRUARY: &str = "date,description,amount\n2026-02-27,Coffee,-4.50\n";
/// The second coffee was bought on the same day and posted late.
const MARCH: &str = "date,description,amount\n2026-02-27,Coffee,-4.50\n2026-03-02,Books,-20\n";

fn import(reference: &str, content: &str, confirmed: &[&Value]) -> Value {
    let mut request = json!({
        "company":"acme", "reference":reference, "bank":"1000", "suspense":"4000",
        "currency":"USD", "format":"csv", "content":content
    });
    if !confirmed.is_empty() {
        request["import_skipped"] = json!(confirmed);
    }
    request
}

fn statement(client: &mut Client, request: &Value) -> Result<Value, Box<dyn Error>> {
    client.success("ledger_setup_statement_import", request)
}

fn transactions(client: &mut Client) -> Result<usize, Box<dyn Error>> {
    Ok(client
        .success("txn_list", &json!({"company":"acme"}))?
        .as_array()
        .ok_or("missing transactions")?
        .len())
}

/// The single skipped coffee, which matched `transaction`.
fn skipped_coffee(outcome: &Value, transaction: &Value) -> Result<Value, Box<dyn Error>> {
    let rows = outcome["skipped_rows"]
        .as_array()
        .ok_or("missing skipped rows")?;
    let [row] = rows.as_slice() else {
        return Err(format!("expected one skipped row: {outcome}").into());
    };
    assert_eq!(
        row,
        &json!({
            "date":"2026-02-27", "description":"Coffee", "amount":450, "amount_display":"4.50",
            "currency":"USD", "direction":"credit", "transaction_id":transaction,
            "import_key":row["import_key"]
        })
    );
    Ok(row["import_key"].clone())
}

#[test]
fn direct_import_lists_a_late_purchase_and_posts_it_once_when_confirmed() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("late.db");
    let passfile = dir.path().join("passphrase");
    identity_ledger(&path, &passfile)?;
    let db = Db::open_existing(&path, Some(&"mcp-test-passphrase".into()))?;
    let owner = proposal_identity(
        &db,
        "owner",
        &["ledger/admin", "ledger/read", "ledger/post"],
    )?;
    let mut client = identity_client(&path, &passfile, owner["token"].as_str(), false)?;

    let first = statement(&mut client, &import("february", FEBRUARY, &[]))?;
    assert!(first.get("skipped_rows").is_none(), "{first}");
    let coffee = &first["created"][0]["transaction_id"];
    let march = import("march", MARCH, &[]);
    let imported = statement(&mut client, &march)?;
    assert_eq!(imported["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(&imported["preexisting"][0]["transaction_id"], coffee);
    let key = skipped_coffee(&imported, coffee)?;
    assert_eq!(
        statement(&mut client, &march)?,
        imported,
        "an exact retry replays its receipt, skipped rows included"
    );
    assert_eq!(transactions(&mut client)?, 2);

    // The confirmation changes the request, so it needs its own reference.
    let reused = client.call(
        "ledger_setup_statement_import",
        &import("march", MARCH, &[&key]),
    )?;
    assert_eq!(payload(&reused)?["code"], "VALIDATION");
    let unknown = json!("0123456789abcdef:2");
    let failed = payload(&client.call(
        "ledger_setup_statement_import",
        &import("march-unknown", MARCH, &[&key, &unknown]),
    )?)?;
    assert_eq!(failed["code"], "VALIDATION");
    assert!(
        failed["message"]
            .as_str()
            .is_some_and(|message| message.contains("0123456789abcdef:2")),
        "{failed}"
    );
    assert_eq!(transactions(&mut client)?, 2);

    let confirmed = statement(&mut client, &import("march-coffee", MARCH, &[&key]))?;
    assert!(confirmed.get("skipped_rows").is_none(), "{confirmed}");
    let [second] = confirmed["created"].as_array().ok_or("no rows")?.as_slice() else {
        return Err(format!("expected one new coffee: {confirmed}").into());
    };
    assert_ne!(&second["transaction_id"], coffee);
    assert_eq!(transactions(&mut client)?, 3);
    let again = statement(&mut client, &import("march-again", MARCH, &[&key]))?;
    assert_eq!(again["created"], json!([]));
    assert_eq!(transactions(&mut client)?, 3);

    client.success(
        "audit_undo",
        &json!({"company":"acme", "receipt":confirmed["receipt_id"]}),
    )?;
    let reversals = client.success("audit_log", &json!({"company":"acme","action":"reverse"}))?;
    let [reversal] = reversals.as_array().ok_or("no reversals")?.as_slice() else {
        return Err(format!("expected one reversal: {reversals}").into());
    };
    assert_eq!(
        reversal["entity_id"],
        second["transaction_id"].to_string(),
        "undo reverses the confirmed coffee only"
    );
    client.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn proposed_import_lists_a_late_purchase_and_proposes_it_when_confirmed() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("proposed.db");
    let passfile = dir.path().join("passphrase");
    identity_ledger(&path, &passfile)?;
    let db = Db::open_existing(&path, Some(&"mcp-test-passphrase".into()))?;
    let owner = proposal_identity(
        &db,
        "owner",
        &["ledger/admin", "ledger/read", "ledger/approve"],
    )?;
    let owner_token = owner["token"].as_str().ok_or("missing owner token")?;
    let token = proposer(&path, &passfile, owner_token)?;
    let mut reviewer = identity_client(&path, &passfile, Some(owner_token), false)?;
    let mut agent = identity_client(&path, &passfile, Some(&token), false)?;
    let approve = |reviewer: &mut Client, outcome: &Value| {
        reviewer.success(
            "txn_approve",
            &json!({"company":"acme", "id":outcome["proposals"][0]["proposal_id"]}),
        )
    };

    let first = statement(&mut agent, &import("february", FEBRUARY, &[]))?;
    let coffee = approve(&mut reviewer, &first)?["transaction_id"].clone();
    let proposed = statement(&mut agent, &import("march", MARCH, &[]))?;
    assert_eq!(proposed["proposals"].as_array().map(Vec::len), Some(1));
    let key = skipped_coffee(&proposed, &coffee)?;
    approve(&mut reviewer, &proposed)?;

    let request = import("march-coffee", MARCH, &[&key]);
    let confirmed = statement(&mut agent, &request)?;
    assert_eq!(confirmed["proposals"].as_array().map(Vec::len), Some(1));
    assert_eq!(statement(&mut agent, &request)?, confirmed);
    assert_eq!(transactions(&mut agent)?, 2);
    approve(&mut reviewer, &confirmed)?;
    assert_eq!(transactions(&mut agent)?, 3);
    reviewer.success("verify", &json!({}))?;
    Ok(())
}

/// Books with a meals account for a categorization rule to choose.
fn books_with_meals(directory: &Path) -> Result<Client, Box<dyn Error>> {
    let path = directory.join("rule.db");
    let passfile = directory.join("passphrase");
    identity_ledger(&path, &passfile)?;
    let db = Db::open_existing(&path, Some(&"mcp-test-passphrase".into()))?;
    let owner = proposal_identity(
        &db,
        "owner",
        &["ledger/admin", "ledger/read", "ledger/post"],
    )?;
    let mut client = identity_client(&path, &passfile, owner["token"].as_str(), false)?;
    client.success(
        "ledger_setup_account_add",
        &json!({
            "target":{"company":"acme", "reference":"meals"},
            "code":"5000", "name":"Meals", "account_type":"expense"
        }),
    )?;
    Ok(client)
}

fn ofx(name: &str, amount: &str) -> String {
    format!(
        "OFXHEADER:100\nDATA:OFXSGML\nVERSION:102\nSECURITY:NONE\nENCODING:USASCII\n\
         CHARSET:1252\nCOMPRESSION:NONE\nOLDFILEUID:NONE\nNEWFILEUID:NONE\n\n\
         <OFX><SIGNONMSGSRSV1><SONRS><STATUS><CODE>0<SEVERITY>INFO</STATUS>\
         <DTSERVER>20260301<LANGUAGE>ENG</SONRS></SIGNONMSGSRSV1>\
         <BANKMSGSRSV1><STMTTRNRS><TRNUID>1<STATUS><CODE>0<SEVERITY>INFO</STATUS>\
         <STMTRS><CURDEF>USD<BANKACCTFROM><BANKID>1<ACCTID>9<ACCTTYPE>CHECKING</BANKACCTFROM>\
         <BANKTRANLIST><DTSTART>20260201<DTEND>20260331<STMTTRN><TRNTYPE>DEBIT\
         <DTPOSTED>20260227<TRNAMT>{amount}<FITID>F1<NAME>{name}</STMTTRN></BANKTRANLIST>\
         <LEDGERBAL><BALAMT>1<DTASOF>20260301</LEDGERBAL></STMTRS></STMTTRNRS></BANKMSGSRSV1></OFX>"
    )
}

#[test]
fn a_rule_added_between_statements_does_not_block_bank_references() -> TestResult {
    let dir = tempdir()?;
    let mut client = books_with_meals(dir.path())?;
    let csv = |date: &str, name: &str, amount: &str| {
        format!("date,description,amount,reference\n{date},{name},{amount},bank-1\n")
    };
    let submit = |client: &mut Client, reference: &str, format: &str, content: &str| {
        let mut request = import(reference, content, &[]);
        request["format"] = json!(format);
        client.call("ledger_setup_statement_import", &request)
    };
    let coffee = csv("2026-02-27", "Coffee", "-4.50");
    let bank_file = ofx("Coffee", "-4.50");
    submit(&mut client, "csv", "csv", &coffee)?;
    submit(&mut client, "ofx", "ofx", &bank_file)?;
    assert_eq!(transactions(&mut client)?, 2);
    client.success(
        "rule_create",
        &json!({"company":"acme", "contains":"Coffee", "account":"5000"}),
    )?;

    for (reference, format, content) in [
        ("csv-overlap", "csv", &coffee),
        ("ofx-overlap", "ofx", &bank_file),
    ] {
        let overlap = payload(&submit(&mut client, reference, format, content)?)?;
        assert_eq!(overlap["created"], json!([]), "{overlap}");
        assert_eq!(overlap["preexisting"].as_array().map(Vec::len), Some(1));
        assert!(overlap.get("skipped_rows").is_none(), "{overlap}");
    }
    for (reference, format, content) in [
        ("date", "csv", csv("2026-02-28", "Coffee", "-4.50")),
        ("amount", "csv", csv("2026-02-27", "Coffee", "-4.51")),
        ("direction", "csv", csv("2026-02-27", "Coffee", "4.50")),
        (
            "description",
            "csv",
            csv("2026-02-27", "Coffee bar", "-4.50"),
        ),
        ("ofx-amount", "ofx", ofx("Coffee", "-4.51")),
    ] {
        let refused = payload(&submit(&mut client, reference, format, &content)?)?;
        assert_eq!(refused["code"], "VALIDATION", "{reference}: {refused}");
    }
    assert_eq!(transactions(&mut client)?, 2);
    client.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn a_rule_added_between_statements_does_not_block_the_overlap() -> TestResult {
    let dir = tempdir()?;
    let mut client = books_with_meals(dir.path())?;

    let first = statement(&mut client, &import("february", FEBRUARY, &[]))?;
    client.success(
        "rule_create",
        &json!({"company":"acme", "contains":"Coffee", "account":"5000"}),
    )?;
    let imported = statement(&mut client, &import("march", MARCH, &[]))?;
    let key = skipped_coffee(&imported, &first["created"][0]["transaction_id"])?;
    let confirmed = statement(&mut client, &import("march-coffee", MARCH, &[&key]))?;
    let posted = client.success(
        "txn_show",
        &json!({"company":"acme", "id":confirmed["created"][0]["transaction_id"]}),
    )?;
    assert!(
        posted[0]["entries"]
            .as_array()
            .is_some_and(|entries| entries.iter().any(|entry| entry["account_code"] == "5000")),
        "the new posting follows the rule: {posted}"
    );
    client.success("verify", &json!({}))?;
    Ok(())
}

fn proposer(path: &Path, passfile: &Path, owner: &str) -> Result<String, Box<dyn Error>> {
    let issued = bk(path)?
        .arg("--passphrase-file")
        .arg(passfile)
        .args(["--json", "--agent-token", owner])
        .args(["agent", "issue", "--name", "proposer", "--generate-key"])
        .args(["--caps", "ledger/read,ledger/post,ledger/propose"])
        .args(["--write-mode", "propose-only"])
        .assert()
        .success();
    let issued: Value = serde_json::from_slice(&issued.get_output().stdout)?;
    Ok(issued["data"]["token"]
        .as_str()
        .ok_or("missing proposer token")?
        .to_owned())
}

/// A reviewed setup batch shows the skipped row before the owner approves it.
pub(super) fn assert_reviewed_batch(
    setup: &mut Client,
    approver: &mut Client,
    local: &mut Client,
    source: &Value,
) -> TestResult {
    let mut batch = |reference: &str, content: &str, confirmed: Value| {
        let mut request = source.clone();
        request["reference"] = json!(reference);
        request["content"] = json!(content);
        request["import_skipped"] = confirmed;
        let preview = setup.success("ledger_setup_statement_preview", &request)?;
        let receipt = approver.success(
            "ledger_setup_statement_commit",
            &json!({"company":request["company"], "batch_id":preview["batch_id"],
                "preview_sha256":preview["preview_sha256"]}),
        )?;
        Ok::<_, Box<dyn Error>>((preview, receipt))
    };
    let july = "date,description,amount\n2026-07-31,Coffee,-4.50\n";
    let (preview, posted) = batch("july", july, json!([]))?;
    assert!(preview.get("skipped_rows").is_none(), "{preview}");
    let coffee = &posted["created"][0]["transaction_id"];
    let (preview, posted) = batch("august", july, json!([]))?;
    assert_eq!(posted["created"], json!([]));
    let row = &preview["skipped_rows"][0];
    assert_eq!(&row["transaction_id"], coffee, "{preview}");
    let (preview, posted) = batch("august-coffee", july, json!([row["import_key"]]))?;
    assert!(preview.get("skipped_rows").is_none(), "{preview}");
    assert_eq!(posted["created"].as_array().map(Vec::len), Some(1));
    assert_ne!(&posted["created"][0]["transaction_id"], coffee);

    let tea = "date,description,amount,reference\n2026-07-31,Tea,-3,tea-1\n";
    batch("tea", tea, json!([]))?;
    local.success(
        "rule_create",
        &json!({"company":source["company"], "contains":"Tea", "account":"4000"}),
    )?;
    let (_, posted) = batch("tea-overlap", tea, json!([]))?;
    assert_eq!(posted["created"], json!([]));
    assert_eq!(posted["preexisting"][0]["reference"], "tea-1");
    Ok(())
}

#[test]
fn journal_import_lists_a_repeat_and_posts_it_when_confirmed() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("journal.db");
    seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;

    let mut request = json!({"company":"acme", "transactions":[{
        "date":"2026-02-27", "description":"Coffee", "currency":"USD", "entries":[
            {"account_code":"1000", "direction":"credit", "amount":"4.50"},
            {"account_code":"4000", "direction":"debit", "amount":"4.50"}
        ]
    }]});
    let first = client.success("txn_import", &request)?;
    assert_eq!(first["imported"], 1);
    let repeat = client.success("txn_import", &request)?;
    assert_eq!(repeat["skipped"], 1);
    let row = &repeat["skipped_rows"][0];
    assert_eq!(row["transaction_id"], first["transactions"][0]["id"]);
    assert_eq!(row["amount"], 450);
    assert!(row.get("direction").is_none(), "{row}");

    request["import_skipped"] = json!([row["import_key"]]);
    assert_eq!(client.success("txn_import", &request)?["imported"], 1);
    let again = client.success("txn_import", &request)?;
    assert_eq!(
        (&again["imported"], &again["skipped"]),
        (&json!(0), &json!(1))
    );
    assert_eq!(transactions(&mut client)?, 2);
    client.success("verify", &json!({}))?;
    Ok(())
}
