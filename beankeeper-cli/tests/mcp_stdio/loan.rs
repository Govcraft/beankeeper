//! Verify that MCP and CLI share loan schedules, payments and proposals.

use std::{fs, path::Path};

use serde_json::{Value, json};
use tempfile::tempdir;

use super::{
    Client, TestResult, bk, identity_client, identity_ledger, payload, proposal_identity, seed,
};

const LENDER_CSV: &str = "date,payment,principal,interest,balance\n\
    2026-01-15,340.00,330.00,10.00,670.00\n\
    2026-02-15,340.00,333.30,6.70,336.70\n\
    2026-03-15,340.07,336.70,3.37,0.00\n";

fn cli(path: &Path, args: &[&str]) -> Result<Value, Box<dyn std::error::Error>> {
    let output = bk(path)?.args(args).output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice::<Value>(&output.stdout)?["data"].clone())
}

/// Add the liability and expense accounts that a loan payment debits.
fn add_loan_accounts(path: &Path, global: &[&str]) -> TestResult {
    for (code, name, kind) in [
        ("2000", "Truck loan", "liability"),
        ("5000", "Interest", "expense"),
    ] {
        let mut args = global.to_vec();
        args.extend(["--json", "--company", "acme", "account", "create"]);
        args.extend([code, name, "--type", kind]);
        cli(path, &args)?;
    }
    Ok(())
}

fn serve(path: &Path) -> Result<Client, Box<dyn std::error::Error>> {
    let mut command = bk(path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    Ok(client)
}

fn payment(loan: &Value, number: u32, reference: &str) -> Value {
    json!({
        "company":"acme", "loan":loan, "payment_number":number, "liability":"2000",
        "interest_account":"5000", "paying_account":"1000", "reference":reference,
    })
}

#[test]
fn loan_schedule_matches_the_cli_for_terms_and_a_lender_schedule() -> TestResult {
    let tmp = tempdir()?;
    let books = tmp.path().join("loan-schedule.db");
    seed(&books)?;
    let file = tmp.path().join("lender.csv");
    fs::write(&file, LENDER_CSV)?;
    let file = file.to_str().ok_or("temporary path is not UTF-8")?;
    let mut client = serve(&books)?;

    for (loan, flags) in [
        (
            json!({"principal":"1000", "rate":"6", "months":12}),
            vec!["--principal", "1000", "--rate", "6", "--months", "12"],
        ),
        (
            json!({"principal":"1000", "rate":"6", "payment":"100"}),
            vec!["--principal", "1000", "--rate", "6", "--payment", "100"],
        ),
        (
            json!({"lender_schedule_csv":LENDER_CSV}),
            vec!["--lender-schedule", file],
        ),
    ] {
        let mut args = vec!["--json", "loan", "schedule"];
        args.extend(flags);
        assert_eq!(
            client.success("loan_schedule", &json!({"loan":loan}))?,
            cli(&books, &args)?
        );
    }
    Ok(())
}

#[test]
fn loan_schedule_pages_a_long_loan_without_changing_its_totals() -> TestResult {
    let tmp = tempdir()?;
    let books = tmp.path().join("loan-pages.db");
    seed(&books)?;
    let mut client = serve(&books)?;
    let loan = json!({"principal":"200000", "rate":"6", "months":100});

    let first = client.call("loan_schedule", &json!({"loan":loan}))?;
    let page = &first["result"]["_meta"]["pagination"];
    assert_eq!(page["total"], 100, "{first}");
    assert_eq!(page["next_offset"], 60);
    let first = payload(&first)?;
    assert_eq!(first["payments"].as_array().map(Vec::len), Some(60));

    let last = client.call("loan_schedule", &json!({"loan":loan, "offset":60}))?;
    assert!(last["result"]["_meta"]["pagination"]["next_offset"].is_null());
    let last = payload(&last)?;
    assert_eq!(last["payments"].as_array().map(Vec::len), Some(40));
    assert_eq!(last["payments"][0]["number"], 61);
    assert_eq!(last["payments"][39]["balance"], 0);
    assert_eq!(last["total_paid"], first["total_paid"]);

    let one = client.success("loan_schedule", &json!({"loan":loan, "limit":1}))?;
    assert_eq!(one["payments"].as_array().map(Vec::len), Some(1));
    Ok(())
}

#[test]
fn loan_pay_posts_the_lender_split_once_and_shares_references_with_the_cli() -> TestResult {
    let tmp = tempdir()?;
    let books = tmp.path().join("loan-pay.db");
    seed(&books)?;
    add_loan_accounts(&books, &[])?;
    let mut client = serve(&books)?;
    let mut request = payment(
        &json!({"lender_schedule_csv":LENDER_CSV}),
        2,
        "truck-2026-02",
    );

    let posted = client.success("loan_pay", &request)?;
    assert_eq!(posted["created"], true);
    let shown = client.success("txn_show", &json!({"company":"acme", "id":posted["id"]}))?;
    assert_eq!(shown[0]["date"], "2026-02-15");
    let entries = shown[0]["entries"].as_array().ok_or("missing entries")?;
    let split = entries
        .iter()
        .map(|entry| (entry["account_code"].as_str(), entry["amount"].as_i64()))
        .collect::<Vec<_>>();
    assert_eq!(split.len(), 3);
    for line in [("2000", 33_330), ("5000", 670), ("1000", 34_000)] {
        assert!(split.contains(&(Some(line.0), Some(line.1))), "{shown}");
    }

    let duplicate = client.call("loan_pay", &request)?;
    assert_eq!(duplicate["result"]["isError"], true, "{duplicate}");
    request["on_conflict"] = json!("skip");
    let skipped = client.success("loan_pay", &request)?;
    assert_eq!(skipped["skipped"], true);
    assert_eq!(skipped["existing_id"], posted["id"]);

    let file = tmp.path().join("lender.csv");
    fs::write(&file, LENDER_CSV)?;
    let from_cli = cli(
        &books,
        &[
            "--json",
            "--company",
            "acme",
            "loan",
            "pay",
            "--lender-schedule",
            file.to_str().ok_or("temporary path is not UTF-8")?,
            "--payment-number",
            "2",
            "--liability",
            "2000",
            "--interest-account",
            "5000",
            "--paying-account",
            "1000",
            "--reference",
            "truck-2026-02",
            "--on-conflict",
            "skip",
        ],
    )?;
    assert_eq!(from_cli, skipped);
    Ok(())
}

#[test]
fn loan_tools_refuse_ambiguous_oversized_and_misdirected_input() -> TestResult {
    let tmp = tempdir()?;
    let books = tmp.path().join("loan-errors.db");
    seed(&books)?;
    add_loan_accounts(&books, &[])?;
    let mut client = serve(&books)?;
    let terms = json!({"principal":"1000", "rate":"6", "months":12});
    let lender = json!({"lender_schedule_csv":LENDER_CSV});
    let mixed = json!({"lender_schedule_csv":LENDER_CSV, "months":12});
    let oversized = json!({"lender_schedule_csv":"x".repeat(128 * 1024 + 1)});
    let mut swapped = payment(&lender, 1, "swapped");
    swapped["liability"] = json!("4000");

    for (tool, arguments, message) in [
        (
            "loan_schedule",
            json!({"loan":mixed}),
            "lender_schedule_csv cannot be used with",
        ),
        (
            "loan_schedule",
            json!({"loan":{"principal":"1000"}}),
            "loan needs principal and rate",
        ),
        (
            "loan_schedule",
            json!({"loan":{"principal":"1000", "rate":"6"}}),
            "need months or payment",
        ),
        (
            "loan_schedule",
            json!({"loan":oversized}),
            "larger than 128 KiB",
        ),
        (
            "loan_pay",
            payment(&terms, 1, "undated"),
            "supply the payment date",
        ),
        (
            "loan_pay",
            payment(&lender, 4, "past-the-end"),
            "payment number must be from 1 to 3",
        ),
        ("loan_pay", swapped, "must have type liability"),
    ] {
        let response = client.call(tool, &arguments)?;
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(response.to_string().contains(message), "{response}");
    }
    let posted = client.success("txn_list", &json!({"company":"acme"}))?;
    assert_eq!(posted.as_array().map(Vec::len), Some(0), "{posted}");
    Ok(())
}

#[test]
fn proposal_only_loan_payments_wait_for_approval_from_mcp_and_the_cli() -> TestResult {
    let tmp = tempdir()?;
    let books = tmp.path().join("loan-proposals.db");
    let passphrase = tmp.path().join("passphrase");
    identity_ledger(&books, &passphrase)?;
    let secret = passphrase.to_str().ok_or("temporary path is not UTF-8")?;
    let unlock = ["--passphrase-file", secret];
    add_loan_accounts(&books, &unlock)?;
    let proposer = cli(
        &books,
        &[
            "--passphrase-file",
            secret,
            "--json",
            "agent",
            "issue",
            "--name",
            "loan_proposer",
            "--generate-key",
            "--caps",
            "ledger/read,ledger/propose,ledger/post",
            "--write-mode",
            "propose-only",
        ],
    )?;
    let db = beankeeper_cli::db::Db::open_existing(&books, Some(&"mcp-test-passphrase".into()))?;
    let owner = proposal_identity(&db, "loan_owner", &["ledger/read", "ledger/approve"])?;
    let mut owner = identity_client(&books, &passphrase, owner["token"].as_str(), false)?;
    let token = proposer["token"].as_str().ok_or("missing token")?;
    let mut agent = identity_client(&books, &passphrase, Some(token), false)?;

    let loan = json!({"lender_schedule_csv":LENDER_CSV});
    let from_mcp = agent.success("loan_pay", &payment(&loan, 1, "truck-2026-01"))?;
    let file = tmp.path().join("lender.csv");
    fs::write(&file, LENDER_CSV)?;
    let from_cli = cli(
        &books,
        &[
            "--passphrase-file",
            secret,
            "--agent-token",
            token,
            "--json",
            "--company",
            "acme",
            "loan",
            "pay",
            "--lender-schedule",
            file.to_str().ok_or("temporary path is not UTF-8")?,
            "--payment-number",
            "2",
            "--liability",
            "2000",
            "--interest-account",
            "5000",
            "--paying-account",
            "1000",
            "--reference",
            "truck-2026-02",
        ],
    )?;
    let listing = json!({"company":"acme"});
    for proposal in [&from_mcp, &from_cli] {
        assert_eq!(proposal["status"], "pending", "{proposal}");
        assert!(proposal["transaction_id"].is_null(), "{proposal}");
    }
    let before = owner.success("txn_list", &listing)?;
    assert_eq!(before.as_array().map(Vec::len), Some(0), "{before}");

    for proposal in [from_mcp, from_cli] {
        owner.success(
            "txn_approve",
            &json!({"company":"acme", "id":proposal["id"]}),
        )?;
    }
    let after = owner.success("txn_list", &listing)?;
    assert_eq!(after.as_array().map(Vec::len), Some(2), "{after}");
    Ok(())
}
