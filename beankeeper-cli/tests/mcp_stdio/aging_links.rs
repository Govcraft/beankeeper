//! Settlement links resolve by the same explicit rules over MCP and the CLI,
//! and every write or report names the transaction a link resolved to.

use std::{error::Error, path::Path};

use assert_cmd::prelude::*;
use serde_json::{Value, json};

use super::{Client, TestResult, bk, seed, tempdir};

fn open_client(path: &Path) -> Result<Client, Box<dyn Error>> {
    let mut command = bk(path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    Ok(client)
}

fn charge(reference: &str, amount: &str, date: &str) -> Value {
    json!({"company":"acme", "description":reference, "date":date, "currency":"USD",
        "reference":reference,
        "debits":[{"account":"1200", "amount":amount}],
        "credits":[{"account":"4000", "amount":amount}]})
}

fn payment(reference: &str, amount: &str, date: &str, link: &str) -> Value {
    json!({"company":"acme", "description":reference, "date":date, "currency":"USD",
        "reference":reference,
        "debits":[{"account":"1000", "amount":amount}],
        "credits":[{"account":"1200", "amount":amount}],
        "meta":{"applies_to":link}})
}

fn id(value: &Value) -> Result<i64, Box<dyn Error>> {
    Ok(value["id"].as_i64().ok_or("missing id")?)
}

fn cli_json(path: &Path, args: &[&str]) -> Result<Value, Box<dyn Error>> {
    let output = bk(path)?
        .args(["--json", "--company", "acme"])
        .args(args)
        .assert()
        .success();
    Ok(serde_json::from_slice(&output.get_output().stdout)?)
}

/// `(link, reason, resolved transaction id, resolved_by)` per unmatched link.
fn unmatched(report: &Value) -> Vec<(Value, String, Value, Value)> {
    report["unmatched_links"]
        .as_array()
        .map(|links| {
            links
                .iter()
                .map(|u| {
                    (
                        u["link"].clone(),
                        u["reason"].as_str().unwrap_or_default().to_string(),
                        u["resolved"]["transaction_id"].clone(),
                        u["resolved"]["resolved_by"].clone(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn links_resolve_explicitly_and_name_their_transaction_in_writes_and_reports() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("links.db");
    seed(&path)?;
    let mut client = open_client(&path)?;
    client.success(
        "account_create",
        &json!({"company":"acme", "code":"1200", "name":"Receivables", "account_type":"asset"}),
    )?;
    // Transaction 1 is invoice INV-122; another charge has the reference "1"
    // and another the reference "#7".
    let inv = id(&client.success("txn_post", &charge("INV-122", "100.00", "2026-03-01"))?)?;
    assert_eq!(inv, 1);
    let one = id(&client.success("txn_post", &charge("1", "40.00", "2026-03-02"))?)?;
    let hash = id(&client.success("txn_post", &charge("#7", "30.00", "2026-03-03"))?)?;

    // A `#` string is a reference: it matches "#7", and "#1" matches nothing
    // even though transaction 1 exists.
    let paid_hash = client.success("txn_post", &payment("P-HASH", "30.00", "2026-03-10", "#7"))?;
    let note = &paid_hash["settlement_link"];
    assert_eq!(note["key"], "applies_to");
    assert_eq!(note["targets"][0]["resolved"]["transaction_id"], hash);
    assert_eq!(note["targets"][0]["resolved"]["resolved_by"], "reference");
    assert_eq!(note["targets"][0]["resolved"]["reference"], "#7");
    assert_eq!(note["targets"][0]["resolved"]["date"], "2026-03-03");
    assert_eq!(note["targets"][0]["resolved"]["amount"], 3000);
    assert_eq!(note["targets"][0]["resolved"]["amount_display"], "30.00");
    assert_eq!(note["targets"][0]["resolved"]["currency"], "USD");
    assert_eq!(note["warnings"], json!([]));
    let missing = client.success("txn_post", &payment("P-MISS", "5.00", "2026-03-11", "#1"))?;
    assert_eq!(
        missing["settlement_link"]["targets"][0]["resolved"],
        Value::Null
    );
    let warning = missing["settlement_link"]["warnings"][0]
        .as_str()
        .unwrap_or_default();
    assert!(warning.contains("matches no transaction yet"), "{warning}");

    // A bare integer with a matching reference is that reference.
    let by_reference = client.success("txn_post", &payment("P-ONE", "40.00", "2026-03-12", "1"))?;
    assert_eq!(
        by_reference["settlement_link"]["targets"][0]["resolved"]["transaction_id"],
        one
    );
    // The explicit form names the invoice by id.
    let explicit = format!("txn:{inv}");
    let by_id = client.success(
        "txn_post",
        &payment("P-ID", "60.00", "2026-03-13", &explicit),
    )?;
    let resolved = &by_id["settlement_link"]["targets"][0]["resolved"];
    assert_eq!(resolved["transaction_id"], inv);
    assert_eq!(resolved["resolved_by"], "explicit_id");
    assert_eq!(resolved["reference"], "INV-122");

    // A bare integer without a matching reference falls back to an id, and
    // the write says so.
    let paid_hash_id = id(&paid_hash)?;
    let fallback = paid_hash_id.to_string();
    let by_fallback = client.success(
        "txn_post",
        &payment("P-FALL", "1.00", "2026-03-14", &fallback),
    )?;
    let note = &by_fallback["settlement_link"];
    assert_eq!(
        note["targets"][0]["resolved"]["transaction_id"],
        paid_hash_id
    );
    assert_eq!(
        note["targets"][0]["resolved"]["resolved_by"],
        "integer_fallback"
    );
    let warning = note["warnings"][0].as_str().unwrap_or_default();
    assert!(warning.contains("integer fallback"), "{warning}");
    assert!(
        warning.contains(&format!("txn:{paid_hash_id}")),
        "{warning}"
    );

    // Arrays mix targets and report each one in order.
    let mixed = client.success(
        "txn_post",
        &json!({"company":"acme", "description":"mixed", "date":"2026-03-15",
            "currency":"USD", "reference":"P-MIX",
            "debits":[{"account":"1000", "amount":"2.00"}],
            "credits":[{"account":"1200", "amount":"2.00"}],
            "metadata":format!(r#"{{"applies_to":["INV-122","txn:{one}","nope"]}}"#)}),
    )?;
    let targets = mixed["settlement_link"]["targets"]
        .as_array()
        .ok_or("targets")?;
    assert_eq!(targets.len(), 3);
    assert_eq!(targets[0]["resolved"]["transaction_id"], inv);
    assert_eq!(targets[1]["link"], format!("txn:{one}"));
    assert_eq!(targets[1]["resolved"]["resolved_by"], "explicit_id");
    assert_eq!(targets[2]["resolved"], Value::Null);

    // A posting without a link carries no note.
    let plain = client.success("txn_post", &charge("INV-200", "10.00", "2026-03-16"))?;
    assert!(plain.get("settlement_link").is_none(), "{plain}");

    assert_report_matches_cli(&mut client, &path, paid_hash_id, &by_fallback)
}

/// The report names the resolved transaction of every unmatched link, and the
/// CLI returns the same report and write-time note as MCP.
fn assert_report_matches_cli(
    client: &mut Client,
    path: &Path,
    paid_hash_id: i64,
    by_fallback: &Value,
) -> TestResult {
    let fallback = paid_hash_id.to_string();
    let arguments = json!({"company":"acme", "kind":"aging", "account":["1200"],
        "method":"specific", "as_of":"2026-03-31"});
    let report = client.success("report", &arguments)?;
    assert_eq!(
        unmatched(&report),
        vec![
            (json!("#1"), "not_found".into(), Value::Null, Value::Null),
            (
                json!(fallback),
                "not_a_charge".into(),
                json!(paid_hash_id),
                json!("integer_fallback"),
            ),
            (json!("nope"), "not_found".into(), Value::Null, Value::Null),
        ]
    );
    let entry = &report["unmatched_links"][1]["resolved"];
    assert_eq!(entry["reference"], "P-HASH");
    assert_eq!(entry["date"], "2026-03-10");
    assert_eq!(entry["amount"], 3000);

    // CLI parity: the same report and the same write-time note.
    let cli = cli_json(
        path,
        &[
            "report",
            "aging",
            "--account",
            "1200",
            "--method",
            "specific",
            "--as-of",
            "2026-03-31",
        ],
    )?;
    assert_eq!(cli["data"], report);
    let cli_post = cli_json(
        path,
        &[
            "txn",
            "post",
            "-d",
            "cli fallback",
            "--date",
            "2026-03-17",
            "-r",
            "P-CLI",
            "--debit",
            "1000:1.00",
            "--credit",
            "1200:1.00",
            "--meta",
            &format!("applies_to={fallback}"),
        ],
    )?;
    assert_eq!(
        cli_post["data"]["settlement_link"],
        by_fallback["settlement_link"]
    );
    Ok(())
}

#[test]
fn default_aging_honours_payment_links_and_summarises_matching_over_both_transports() -> TestResult
{
    // Dated after any real link-creation date: payment links count only from
    // the day they are recorded.
    let dir = tempdir()?;
    let path = dir.path().join("default.db");
    seed(&path)?;
    let mut client = open_client(&path)?;
    client.success(
        "account_create",
        &json!({"company":"acme", "code":"1200", "name":"Receivables", "account_type":"asset"}),
    )?;
    let old = id(&client.success("txn_post", &charge("INV-1", "400.00", "2099-01-05"))?)?;
    let recent = id(&client.success("txn_post", &charge("INV-2", "300.00", "2099-03-01"))?)?;
    // A typed payment link, a metadata link that disagrees with its typed
    // link, and an unlinked payment.
    let unlinked_payment = |reference: &str, amount: &str, date: &str| {
        let mut posting = payment(reference, amount, date, "");
        posting.as_object_mut().map(|fields| fields.remove("meta"));
        posting
    };
    let typed = id(&client.success("txn_post", &unlinked_payment("P-1", "100.00", "2099-03-10"))?)?;
    let disagree =
        id(&client.success("txn_post", &payment("P-2", "50.00", "2099-03-11", "INV-1"))?)?;
    let unlinked = client.success("txn_post", &unlinked_payment("P-3", "25.00", "2099-03-12"))?;
    for settlement in [typed, disagree] {
        client.success(
            "txn_link",
            &json!({"company":"acme", "source_id":settlement, "target_id":recent,
                "kind":"payment"}),
        )?;
    }

    let report = client.success(
        "report",
        &json!({"company":"acme", "kind":"aging", "account":["1200"], "as_of":"2099-03-31"}),
    )?;
    assert_eq!(report["method"], "specific");
    assert_eq!(report["matching"]["linked"]["settlements"], 2);
    assert_eq!(report["matching"]["linked"]["amount"], 15000);
    assert_eq!(report["matching"]["fifo"]["settlements"], 1);
    assert_eq!(report["matching"]["fifo"]["amount"], 2500);
    let items = report["groups"][0]["open_items"]
        .as_array()
        .ok_or("open items")?;
    assert_eq!(items[0]["transaction_id"], old);
    assert_eq!(items[0]["open_amount"], 37500);
    assert_eq!(
        items[0]["applied"][0]["settlement_transaction_id"],
        unlinked["id"]
    );
    assert_eq!(items[0]["applied"][0]["by"], "fifo");
    assert_eq!(items[1]["open_amount"], 15000);
    assert_eq!(items[1]["applied"][0]["by"], "link");
    // The disagreeing metadata link is reported; its payment link was used.
    let u = &report["unmatched_links"][0];
    assert_eq!(u["settlement_transaction_id"], disagree);
    assert_eq!(u["source"], "metadata");
    assert_eq!(u["reason"], "disagrees_with_payment_link");
    assert_eq!(u["fallback"], "payment_link");

    // CLI parity for the default and for --method fifo.
    let cli = cli_json(
        &path,
        &[
            "report",
            "aging",
            "--account",
            "1200",
            "--as-of",
            "2099-03-31",
        ],
    )?;
    assert_eq!(cli["data"], report);
    let fifo = client.success(
        "report",
        &json!({"company":"acme", "kind":"aging", "account":["1200"], "as_of":"2099-03-31",
            "method":"fifo"}),
    )?;
    assert_eq!(fifo["matching"]["linked"]["settlements"], 0);
    assert_eq!(fifo["matching"]["fifo"]["amount"], 17500);
    let cli_fifo = cli_json(
        &path,
        &[
            "report",
            "aging",
            "--account",
            "1200",
            "--as-of",
            "2099-03-31",
            "--method",
            "fifo",
        ],
    )?;
    assert_eq!(cli_fifo["data"], fifo);
    Ok(())
}

#[test]
fn import_reports_links_resolved_after_the_whole_batch() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("import.db");
    seed(&path)?;
    let mut client = open_client(&path)?;
    client.success(
        "account_create",
        &json!({"company":"acme", "code":"1200", "name":"Receivables", "account_type":"asset"}),
    )?;
    let entries = |debit: &str, credit: &str| {
        json!([
            {"account_code": debit, "direction": "debit", "amount": "25.00"},
            {"account_code": credit, "direction": "credit", "amount": "25.00"}
        ])
    };
    let batch = json!({"company":"acme", "transactions":[
        {"date":"2026-04-02", "description":"payment first", "currency":"USD",
            "reference":"PAY-9", "metadata":{"applies_to":"INV-9"},
            "entries": entries("1000", "1200")},
        {"date":"2026-04-01", "description":"invoice", "currency":"USD",
            "reference":"INV-9", "entries": entries("1200", "4000")},
        {"date":"2026-04-03", "description":"unknown", "currency":"USD",
            "reference":"PAY-10", "metadata":{"applies_to":"txn:999"},
            "entries": entries("1000", "1200")}
    ]});
    let mut preview = batch.clone();
    preview["dry_run"] = json!(true);
    for (arguments, dry_run) in [(preview, true), (batch, false)] {
        let result = client.success("txn_import", &arguments)?;
        let rows = result["transactions"].as_array().ok_or("rows")?;
        let note = &rows[0]["settlement_link"];
        let resolved = &note["targets"][0]["resolved"];
        assert_eq!(resolved["reference"], "INV-9");
        assert_eq!(resolved["resolved_by"], "reference");
        if dry_run {
            // The rolled-back invoice is named by its batch row, never an id.
            assert_eq!(resolved["batch_row"], 2, "{resolved}");
            assert!(resolved.get("transaction_id").is_none(), "{resolved}");
        } else {
            assert_eq!(resolved["transaction_id"], 2, "{resolved}");
        }
        assert_eq!(note["warnings"], json!([]));
        assert!(rows[1].get("settlement_link").is_none(), "{}", rows[1]);
        let unknown = &rows[2]["settlement_link"];
        assert_eq!(unknown["targets"][0]["link"], "txn:999");
        assert_eq!(unknown["targets"][0]["resolved"], Value::Null);
        let warning = unknown["warnings"][0].as_str().unwrap_or_default();
        assert!(warning.contains("names no transaction"), "{warning}");
    }
    Ok(())
}

#[test]
fn mcp_writes_refuse_new_references_with_the_reserved_prefix() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("reserved.db");
    seed(&path)?;
    let mut client = open_client(&path)?;
    client.success(
        "account_create",
        &json!({"company":"acme", "code":"1200", "name":"Receivables", "account_type":"asset"}),
    )?;
    let expected = "reference 'TXN:7' starts with the reserved prefix 'txn:', which settlement \
                    links use for transaction IDs; choose a reference that does not start with \
                    'txn:'";
    let posted = client.call("txn_post", &charge("TXN:7", "1.00", "2026-03-01"))?;
    assert_eq!(posted["result"]["isError"], true, "{posted}");
    let error = super::payload(&posted)?;
    assert_eq!(error["code"], "VALIDATION");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains(expected)),
        "{error}"
    );
    let imported = client.call(
        "txn_import",
        &json!({"company":"acme", "dry_run": true, "transactions":[
            {"date":"2026-04-01", "description":"x", "currency":"USD", "reference":"TXN:7",
             "entries":[{"account_code":"1200", "direction":"debit", "amount":"1"},
                        {"account_code":"4000", "direction":"credit", "amount":"1"}]}]}),
    )?;
    assert_eq!(imported["result"]["isError"], true, "{imported}");
    let error = super::payload(&imported)?;
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains(expected)),
        "{error}"
    );
    let listed = cli_json(&path, &["txn", "list", "--count"])?;
    assert_eq!(listed["data"]["count"], 0);
    Ok(())
}

#[test]
fn txn_link_refuses_a_reversed_payment_link_and_warns_when_direction_is_unknown() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("direction.db");
    seed(&path)?;
    let mut client = open_client(&path)?;
    client.success(
        "account_create",
        &json!({"company":"acme", "code":"1200", "name":"Receivables", "account_type":"asset"}),
    )?;
    let invoice = id(&client.success("txn_post", &charge("INV-1", "100.00", "2026-03-01"))?)?;
    let paid = payment("PAY-1", "100.00", "2026-03-05", "");
    let mut paid = paid;
    paid.as_object_mut().map(|fields| fields.remove("meta"));
    let pay = id(&client.success("txn_post", &paid)?)?;

    // Charge -> payment is refused with the right order named.
    let reversed = client.call(
        "txn_link",
        &json!({"company":"acme", "source_id":invoice, "target_id":pay, "kind":"payment"}),
    )?;
    assert_eq!(reversed["result"]["isError"], true, "{reversed}");
    let error = super::payload(&reversed)?;
    assert_eq!(error["code"], "VALIDATION");
    let expected = format!(
        "payment link is reversed: transaction #{invoice} is the charge and #{pay} the payment \
         on account 1200; record it as `txn link {pay} {invoice} --kind payment` (source = the \
         payment, target = the charge it paid)"
    );
    assert_eq!(
        error["message"].as_str(),
        Some(expected.as_str()),
        "{error}"
    );
    // The CLI refuses it the same way, and nothing was recorded.
    let cli = bk(&path)?
        .args(["--company", "acme", "txn", "link"])
        .args([invoice.to_string(), pay.to_string()])
        .args(["--kind", "payment"])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&cli.get_output().stderr).into_owned();
    assert!(stderr.contains(&expected), "{stderr}");

    // Payment -> charge is accepted without a warning.
    let linked = client.success(
        "txn_link",
        &json!({"company":"acme", "source_id":pay, "target_id":invoice, "kind":"payment"}),
    )?;
    assert!(linked.get("warnings").is_none(), "{linked}");

    // Two charges share the account but neither settles: accepted, with a
    // warning in the result.
    let other = id(&client.success("txn_post", &charge("INV-2", "5.00", "2026-03-02"))?)?;
    let unknown = client.success(
        "txn_link",
        &json!({"company":"acme", "source_id":other, "target_id":invoice, "kind":"payment"}),
    )?;
    let warning = unknown["warnings"][0].as_str().unwrap_or_default();
    assert!(
        warning.starts_with(&format!(
            "could not tell which transaction is the payment: #{other} and #{invoice}"
        )),
        "{unknown}"
    );
    // Other kinds are never checked: a charge may relate to a payment.
    let mut second = payment("PAY-2", "1.00", "2026-03-06", "");
    second.as_object_mut().map(|fields| fields.remove("meta"));
    let refund = id(&client.success("txn_post", &second)?)?;
    let related = client.success(
        "txn_link",
        &json!({"company":"acme", "source_id":invoice, "target_id":refund, "kind":"related"}),
    )?;
    assert!(related.get("warnings").is_none(), "{related}");
    Ok(())
}

/// `(open transaction, open amount)` of every open item in an aging report.
fn open_amounts(report: &Value) -> Vec<(i64, i64)> {
    report["groups"][0]["open_items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|i| {
                    (
                        i["transaction_id"].as_i64().unwrap_or_default(),
                        i["open_amount"].as_i64().unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_payment_link_counts_from_its_receipt_date_and_an_undone_link_never_counts() -> TestResult {
    use beankeeper_cli::db::{self, Actor, Db};

    let dir = tempdir()?;
    let path = dir.path().join("undo.db");
    let passphrase_file = dir.path().join("passphrase");
    super::identity_ledger(&path, &passphrase_file)?;
    let db = Db::open_existing(&path, Some(&"mcp-test-passphrase".into()))?;
    super::Granted::<super::Admin>::with_db(&db, &Actor::new("fixture".parse()?), |grant| {
        db::create_account(
            grant,
            &super::CreateAccountParams {
                company_slug: &"acme".parse()?,
                code: "1200",
                name: "Receivables",
                account_type: beankeeper::types::AccountType::Asset,
                default_tax_category: None,
            },
        )
    })?;
    let identity = super::proposal_identity(
        &db,
        "bookkeeper",
        &["ledger/read", "ledger/post", "ledger/reverse"],
    )?;
    let token = identity["token"].as_str().ok_or("missing credential")?;
    let mut client = super::identity_client(&path, &passphrase_file, Some(token), false)?;

    let old = id(&client.success("txn_post", &charge("INV-1", "400.00", "2026-01-01"))?)?;
    let recent = id(&client.success("txn_post", &charge("INV-2", "300.00", "2026-05-01"))?)?;
    let mut paid = payment("PAY-1", "100.00", "2026-06-01", "");
    paid.as_object_mut().map(|fields| fields.remove("meta"));
    let pay = id(&client.success("txn_post", &paid)?)?;
    // Recorded today, after the 2026-06-30 period end.
    let link = client.success(
        "txn_link",
        &json!({"company":"acme", "source_id":pay, "target_id":recent, "kind":"payment"}),
    )?;
    let aging = |client: &mut Client, as_of: &str| {
        client.success(
            "report",
            &json!({"company":"acme", "kind":"aging", "account":["1200"], "as_of":as_of}),
        )
    };

    let past = aging(&mut client, "2026-06-30")?;
    assert_eq!(past["unmatched_links"][0]["reason"], "link_after_as_of");
    assert_eq!(past["unmatched_links"][0]["source"], "payment_link");
    assert_eq!(past["unmatched_links"][0]["fallback"], "fifo");
    assert_eq!(past["unmatched_links"][0]["link"], format!("txn:{recent}"));
    assert_eq!(open_amounts(&past), vec![(old, 30_000), (recent, 30_000)]);
    let later = aging(&mut client, "2099-12-31")?;
    assert_eq!(later["unmatched_links"], json!([]));
    assert_eq!(open_amounts(&later), vec![(old, 40_000), (recent, 20_000)]);

    // Undone, the link counts at no date.
    let undo = client.success(
        "audit_undo",
        &json!({"company":"acme", "receipt":link["receipt"]}),
    )?;
    assert_eq!(undo["kind"], "transaction_link_undone");
    for as_of in ["2026-06-30", "2099-12-31"] {
        let report = aging(&mut client, as_of)?;
        assert_eq!(report["unmatched_links"], json!([]), "{as_of}");
        assert_eq!(
            open_amounts(&report),
            vec![(old, 30_000), (recent, 30_000)],
            "{as_of}"
        );
        assert_eq!(report["matching"]["fifo"]["amount"], 10_000, "{as_of}");
        assert_eq!(report["matching"]["linked"]["amount"], 0, "{as_of}");
    }
    // The CLI agrees.
    let cli = bk(&path)?
        .arg("--passphrase-file")
        .arg(&passphrase_file)
        .env("BK_AGENT_TOKEN", token)
        .args([
            "--json",
            "--company",
            "acme",
            "report",
            "aging",
            "--account",
            "1200",
        ])
        .args(["--as-of", "2099-12-31"])
        .assert()
        .success();
    let cli: Value = serde_json::from_slice(&cli.get_output().stdout)?;
    assert_eq!(cli["data"], aging(&mut client, "2099-12-31")?);
    Ok(())
}
