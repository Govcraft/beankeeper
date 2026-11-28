//! Account listings and reports show recategorized lines under their current account.

use std::error::Error;

use serde_json::{Value, json};

use super::{Fixture, cli_data, create_recategory};
use crate::{Client, TestResult, payload, posting};

type Ids = Vec<i64>;

fn id(value: &Value) -> Result<i64, Box<dyn Error>> {
    value
        .as_i64()
        .ok_or_else(|| format!("not a transaction id: {value}").into())
}

fn sale(agent: &mut Client, reference: &str) -> Result<i64, Box<dyn Error>> {
    id(&agent.success("txn_post", &posting(reference))?["id"])
}

fn ids(rows: &Value) -> Result<Ids, Box<dyn Error>> {
    rows.as_array()
        .ok_or("missing transaction rows")?
        .iter()
        .map(|row| id(&row["id"]))
        .collect()
}

fn with_company(filters: &Value, extra: &Value) -> Result<Value, Box<dyn Error>> {
    let mut args = json!({"company":"acme"});
    let target = args.as_object_mut().ok_or("arguments are not an object")?;
    for source in [filters, extra] {
        for (key, value) in source.as_object().ok_or("filters are not an object")? {
            target.insert(key.clone(), value.clone());
        }
    }
    Ok(args)
}

fn listed(agent: &mut Client, filters: &Value) -> Result<Ids, Box<dyn Error>> {
    ids(&agent.success("txn_list", &with_company(filters, &json!({}))?)?)
}

fn counted(agent: &mut Client, filters: &Value) -> Result<Value, Box<dyn Error>> {
    let args = with_company(filters, &json!({"count":true}))?;
    Ok(agent.success("txn_list", &args)?["count"].clone())
}

fn assert_account(agent: &mut Client, filters: &Value, expected: &[i64]) -> TestResult {
    assert_eq!(listed(agent, filters)?, expected, "{filters}");
    assert_eq!(counted(agent, filters)?, expected.len(), "{filters}");
    Ok(())
}

fn assert_pages(agent: &mut Client, account: &str, expected: &[i64]) -> TestResult {
    for offset in 0..=expected.len() {
        let response = agent.call(
            "txn_list",
            &json!({"company":"acme","account":account,"limit":1,"offset":offset}),
        )?;
        let page = ids(&payload(&response)?)?;
        assert_eq!(page, expected.get(offset..=offset).unwrap_or_default());
        assert_eq!(
            response["result"]["_meta"]["pagination"]["total"],
            expected.len()
        );
    }
    Ok(())
}

fn recategorize(agent: &mut Client, args: &Value) -> Result<Value, Box<dyn Error>> {
    agent.success("txn_recategorize", &with_company(args, &json!({}))?)
}

fn show(agent: &mut Client, transaction: i64) -> Result<Value, Box<dyn Error>> {
    agent.success("txn_show", &json!({"company":"acme","id":transaction}))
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
    assert_eq!(balance["net_debit_total"], net.0, "{balance}");
    assert_eq!(balance["net_credit_total"], net.1, "{balance}");
    let ledger = ledger_account(agent, code)?;
    assert_eq!(ledger["net_total_debits"], net.0, "{ledger}");
    assert_eq!(ledger["net_total_credits"], net.1, "{ledger}");
    assert_eq!(ledger["total_debits"], balance["debit_total"]);
    assert_eq!(ledger["total_credits"], balance["credit_total"]);
    Ok(())
}

fn assert_moved(shown: &Value, to: &str, correction: &Value) -> TestResult {
    let marks = shown[0]["recategorized"]
        .as_array()
        .ok_or("missing recategorized")?;
    assert_eq!(marks.len(), 1, "{shown}");
    assert_eq!(marks[0]["from_account"], "4000");
    assert_eq!(marks[0]["to_account"], to);
    assert_eq!(marks[0]["correction_id"], correction["id"]);
    assert_eq!(marks[0]["receipt_id"], correction["receipt_id"]);
    assert_eq!(marks[0]["entry_id"], correction["entry_id"]);
    assert_eq!(marks[0]["date"], correction["date"]);
    Ok(())
}

/// Three sales credited to 4000, which the tests drain into 4100 and 4200.
struct Books {
    fixture: Fixture,
    credential: Value,
    agent: Client,
    sales: [i64; 3],
}

impl Books {
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = Fixture::new(true)?;
        let credential = fixture.issue("drainer", "ledger/read,ledger/post", &[])?;
        let mut agent = fixture.client(&credential)?;
        let mut owner = fixture.client(&fixture.owner)?;
        create_recategory(&mut owner)?;
        owner.success(
            "account_create",
            &json!({"company":"acme","code":"4200","name":"Consulting","account_type":"revenue"}),
        )?;
        let sales = [
            sale(&mut agent, "sale-a")?,
            sale(&mut agent, "sale-b")?,
            sale(&mut agent, "sale-c")?,
        ];
        Ok(Self {
            fixture,
            credential,
            agent,
            sales,
        })
    }

    fn cli(&self, args: &[&str]) -> Result<Value, Box<dyn Error>> {
        cli_data(self.fixture.command(&self.credential)?.args(args))
    }
}

/// Moves A through MCP and B through the CLI, then checks listings and parity.
fn move_two_lines(books: &mut Books) -> Result<(Value, Value), Box<dyn Error>> {
    let [a, b, c] = books.sales;
    let moved_a = recategorize(&mut books.agent, &json!({"id":a,"to_account":"4100"}))?;
    let b_id = b.to_string();
    let moved_b = books.cli(&["txn", "recategorize", "--id", &b_id, "--to-account", "4200"])?;
    let (ma, mb) = (id(&moved_a["id"])?, id(&moved_b["id"])?);

    let agent = &mut books.agent;
    assert_account(agent, &json!({"account":"4000"}), &[c])?;
    assert_pages(agent, "4000", &[c])?;
    let full = json!({"account":"4000","include_recategorized":true});
    assert_account(agent, &full, &[a, b, c, ma, mb])?;
    assert_account(agent, &json!({"account":"4100"}), &[ma])?;
    assert_account(agent, &json!({"account":"4200"}), &[mb])?;
    assert_account(agent, &json!({}), &[a, b, c, ma, mb])?;
    assert_account(agent, &json!({"direction":"debit","account":"4000"}), &[])?;

    let mcp = agent.success("txn_list", &json!({"company":"acme","account":"4000"}))?;
    assert_eq!(books.cli(&["txn", "list", "--account", "4000"])?, mcp);
    let cli_count = books.cli(&[
        "txn",
        "list",
        "--account",
        "4000",
        "--include-recategorized",
        "--count",
    ])?;
    assert_eq!(cli_count, json!({"count":5}));
    Ok((moved_a, moved_b))
}

#[test]
fn recategorized_lines_list_under_their_current_account_across_cli_and_mcp() -> TestResult {
    let mut books = Books::new()?;
    let [a, _, c] = books.sales;
    let before = show(&mut books.agent, a)?;
    let (moved_a, moved_b) = move_two_lines(&mut books)?;

    let shown = show(&mut books.agent, a)?;
    assert_moved(&shown, "4100", &moved_a)?;
    assert_eq!(shown[0]["entries"], before[0]["entries"]);
    assert_eq!(books.cli(&["txn", "show", &a.to_string()])?, shown);
    let correction = show(&mut books.agent, id(&moved_a["id"])?)?;
    assert!(correction[0].get("recategorized").is_none());

    let moved_c = recategorize(&mut books.agent, &json!({"id":c,"to_account":"4100"}))?;
    let agent = &mut books.agent;
    assert_account(agent, &json!({"account":"4000"}), &[])?;
    assert_pages(agent, "4000", &[])?;
    assert_net_activity(agent, "4000", (0, 0))?;
    let ledger = ledger_account(agent, "4000")?;
    assert_eq!(
        (&ledger["total_debits"], &ledger["total_credits"]),
        (&json!(3750), &json!(3750))
    );
    assert_eq!(ledger["closing_balance"], 0);
    assert_net_activity(agent, "4100", (0, 2500))?;
    let mcp = agent.success(
        "report",
        &json!({"company":"acme","kind":"balance","account":"4000"}),
    )?;
    assert_eq!(books.cli(&["report", "balance", "--account", "4000"])?, mcp);

    undo_then_move_again(&mut books, &before, [&moved_a, &moved_b, &moved_c])
}

/// Undoing a move restores the original listing, and a second move lists
/// the line only under its latest account.
fn undo_then_move_again(books: &mut Books, before: &Value, moves: [&Value; 3]) -> TestResult {
    let [a, ..] = books.sales;
    let [moved_a, moved_b, moved_c] = moves;
    let (ma, mb, mc) = (
        id(&moved_a["id"])?,
        id(&moved_b["id"])?,
        id(&moved_c["id"])?,
    );
    let agent = &mut books.agent;
    let undo = agent.success(
        "audit_undo",
        &json!({"company":"acme","receipt":moved_a["receipt_id"]}),
    )?;
    let reversal = id(&undo["reversal"])?;
    assert_account(agent, &json!({"account":"4000"}), &[a])?;
    assert_account(agent, &json!({"account":"4100"}), &[mc])?;
    assert_eq!(show(agent, a)?, *before);
    assert_net_activity(agent, "4000", (0, 1250))?;
    assert_eq!(ledger_account(agent, "4000")?["closing_balance"], 1250);

    let undone_on = show(agent, reversal)?[0]["date"].clone();
    let again = recategorize(agent, &json!({"id":a,"to_account":"4200","date":undone_on}))?;
    let again_id = id(&again["id"])?;
    assert_account(agent, &json!({"account":"4000"}), &[])?;
    assert_account(
        agent,
        &json!({"account":"4000","include_reversed":true}),
        &[ma, reversal],
    )?;
    assert_account(agent, &json!({"account":"4200"}), &[mb, again_id])?;
    assert_account(agent, &json!({"account":"4100"}), &[mc])?;
    assert_moved(&show(agent, a)?, "4200", &again)?;
    assert_net_activity(agent, "4000", (0, 0))?;
    assert_eq!(ledger_account(agent, "4000")?["closing_balance"], 0);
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
    recategorize(
        &mut agent,
        &json!({"id":original,"to_account":"4100","date":"2026-03-10"}),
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
