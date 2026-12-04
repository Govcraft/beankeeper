//! One intercompany operation records two independently balanced, linked books.

use std::path::Path;

use assert_cmd::prelude::*;
use beankeeper_cli::{
    db::{self, Actor, Db},
    identity::{Admin, Granted},
};
use serde_json::{Value, json};
use tempfile::tempdir;

use super::{
    Client, TestResult, bk, identity_client, identity_ledger, payload, posting, proposal_identity,
    seed, tool_names,
};

fn second_book(path: &Path, passphrase: Option<&Path>) -> TestResult {
    for args in [
        vec!["company", "create", "other", "Other"],
        vec![
            "--company",
            "other",
            "account",
            "create",
            "1000",
            "Cash",
            "--type",
            "asset",
        ],
        vec![
            "--company",
            "other",
            "account",
            "create",
            "2000",
            "Due to Acme",
            "--type",
            "liability",
        ],
    ] {
        let mut command = bk(path)?;
        if let Some(passphrase) = passphrase {
            command.arg("--passphrase-file").arg(passphrase);
        }
        command.args(args).assert().success();
    }
    Ok(())
}

const CLI_TERMS: &[&str] = &[
    "--json",
    "--company",
    "acme",
    "txn",
    "intercompany",
    "--other-company",
    "other",
    "--debit",
    "1000",
    "--credit",
    "4000",
    "--other-debit",
    "1000",
    "--other-credit",
    "2000",
    "--amount",
    "809.54",
    "--currency",
    "USD",
    "--date",
    "2026-01-05",
    "-d",
    "Shared purchase",
    "-r",
    "PAIR-1",
];

fn terms() -> Value {
    json!({
        "company":"acme", "other_company":"other",
        "debit":"1000", "credit":"4000", "other_debit":"1000", "other_credit":"2000",
        "date":"2026-01-05", "amount":"809.54", "currency":"USD",
        "description":"Shared purchase", "reference":"PAIR-1"
    })
}

#[test]
fn intercompany_cli_and_mcp_return_the_same_pair_and_validate_retries() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("books.db");
    seed(&path)?;
    second_book(&path, None)?;
    let first = bk(&path)?
        .args(CLI_TERMS)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let first: Value = serde_json::from_slice(&first)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    assert_eq!(first["meta"]["command"], "txn.intercompany");
    assert_eq!(first["data"]["skipped"], false);
    let replay = client.success("txn_intercompany", &terms())?;
    assert_eq!(replay["skipped"], true);
    assert_eq!(replay["transactions"], first["data"]["transactions"]);

    let mut different = terms();
    different["amount"] = json!("809.55");
    let conflict = client.call("txn_intercompany", &different)?;
    assert_eq!(payload(&conflict)?["code"], "REFERENCE_CONFLICT");
    assert_eq!(conflict["result"]["isError"], true);

    client.success("txn_post", &posting("ONE-SIDE"))?;
    let mut partial = terms();
    partial["reference"] = json!("ONE-SIDE");
    let conflict = client.call("txn_intercompany", &partial)?;
    assert_eq!(payload(&conflict)?["code"], "REFERENCE_CONFLICT");
    let untouched = client.success(
        "txn_list",
        &json!({"company":"other", "reference":"ONE-SIDE"}),
    )?;
    assert_eq!(untouched, json!([]));

    let transactions = replay["transactions"]
        .as_array()
        .ok_or("missing transactions")?;
    let [debit, credit] = transactions.as_slice() else {
        return Err("expected two journals".into());
    };
    assert_eq!(debit["company"], "acme");
    assert_eq!(credit["company"], "other");
    for (side, partner) in [(debit, credit), (credit, debit)] {
        let args = json!({"company":side["company"], "reference":"PAIR-1"});
        let found = client.success("txn_list", &args)?;
        assert_eq!(found.as_array().map(Vec::len), Some(1));
        assert_eq!(found[0]["id"], side["transaction_id"]);
        let metadata: Value =
            serde_json::from_str(found[0]["metadata"].as_str().ok_or("missing metadata")?)?;
        assert_eq!(metadata["correlate"], partner["transaction_id"]);
        assert!(side["receipt_id"].as_i64().is_some());
    }
    assert_eq!(client.success("txn_reconcile", &json!({}))?, json!([]));
    client.success(
        "period_close",
        &json!({"company":"other", "through":"2026-01-05"}),
    )?;
    assert_eq!(client.success("txn_intercompany", &terms())?, replay);
    bk(&path)?.arg("verify").assert().success();
    Ok(())
}

#[test]
fn denied_or_closed_second_book_leaves_the_first_book_unwritten() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("books.db");
    let passphrase = dir.path().join("passphrase");
    identity_ledger(&path, &passphrase)?;
    second_book(&path, Some(&passphrase))?;
    let secret: secrecy::SecretString = "mcp-test-passphrase".into();
    let db = Db::open_existing(&path, Some(&secret))?;
    let owner = proposal_identity(&db, "pair_owner", &["ledger/admin", "ledger/read"])?;
    let poster = proposal_identity(&db, "pair_poster", &["ledger/post", "ledger/read"])?;
    let proposer = proposal_identity(&db, "pair_proposer", &["ledger/propose", "ledger/read"])?;
    Granted::<Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
        db::audit::set_policy(grant, true)
    })?;

    let token = proposer["token"].as_str().ok_or("missing proposer token")?;
    let mut proposer = identity_client(&path, &passphrase, Some(token), false)?;
    let listed = proposer.request("tools/list", &json!({}))?;
    assert!(!tool_names(&listed)?.contains("txn_intercompany"));
    let refused = bk(&path)?
        .arg("--passphrase-file")
        .arg(&passphrase)
        .args(["--agent-token", token])
        .args(CLI_TERMS)
        .output()?;
    assert!(!refused.status.success());
    let refusal: Value = serde_json::from_slice(&refused.stdout)?;
    assert_eq!(refusal["error"]["code"], "FORBIDDEN");
    let mut admin = identity_client(&path, &passphrase, owner["token"].as_str(), false)?;
    admin.success(
        "period_close",
        &json!({"company":"other", "through":"2026-01-05"}),
    )?;

    let mut poster = identity_client(&path, &passphrase, poster["token"].as_str(), false)?;
    let closed = poster.call("txn_intercompany", &terms())?;
    assert_eq!(closed["result"]["isError"], true, "{closed}");
    assert!(payload(&closed)?.to_string().contains("closed"), "{closed}");
    for company in ["acme", "other"] {
        let found = admin.success(
            "txn_list",
            &json!({"company":company, "reference":"PAIR-1"}),
        )?;
        assert_eq!(found, json!([]));
        let receipts = admin.success(
            "audit_log",
            &json!({"company":company, "entity":"transaction"}),
        )?;
        assert_eq!(receipts, json!([]));
    }
    Ok(())
}
