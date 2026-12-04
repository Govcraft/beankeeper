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
    assert_eq!(marks[0]["to_accounts"], json!([to]));
    assert_eq!(marks[0]["split"], false);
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
fn follow_up_recategorization_moves_only_the_destination_and_undoes_in_order() -> TestResult {
    let mut books = Books::new()?;
    let [a, b, c] = books.sales;
    let first = recategorize(&mut books.agent, &json!({"id":a,"to_account":"4100"}))?;
    let first_id = id(&first["id"])?;
    let earlier = show(&mut books.agent, first_id)?;
    let offset = earlier[0]["entries"]
        .as_array()
        .ok_or("missing correction entries")?
        .iter()
        .find(|entry| entry["account_code"] == "4000")
        .ok_or("missing offset entry")?;
    let blocked = payload(&books.agent.call(
        "txn_recategorize",
        &json!({"company":"acme","id":first_id,"entry_id":offset["id"],"to_account":"4200"}),
    )?)?;
    assert_eq!(blocked["code"], "RECATEGORIZE_BLOCKED");
    assert!(
        blocked["message"]
            .as_str()
            .is_some_and(|message| message.contains("offset"))
    );

    let later = books.cli(&[
        "txn",
        "recategorize",
        "--id",
        &first_id.to_string(),
        "--to-account",
        "4200",
        "--date",
        "2026-03-02",
        "--posting-reference",
        "follow-up",
    ])?;
    let later_id = id(&later["id"])?;
    assert_eq!(later["original_id"], first_id);
    assert_eq!(later["from_account"], "4100");
    assert_eq!(later["amount"], first["amount"]);

    let agent = &mut books.agent;
    let retried = recategorize(
        agent,
        &json!({
            "id":first_id,"to_account":"4200","date":"2026-03-02",
            "posting_reference":"follow-up","on_conflict":"skip"
        }),
    )?;
    assert_eq!(retried["id"], later_id);
    assert_eq!(retried["skipped"], true);
    assert_account(agent, &json!({"account":"4000"}), &[b, c])?;
    assert_account(agent, &json!({"account":"4100"}), &[])?;
    assert_account(agent, &json!({"account":"4200"}), &[later_id])?;
    assert_account(
        agent,
        &json!({
            "account":"4200","reference":"sale-a","description":"MCP sale",
            "meta":["invoice=one"],"amount_eq":"12.50","currency":"USD"
        }),
        &[later_id],
    )?;
    assert_account(
        agent,
        &json!({"account":"4100","to":"2026-03-01"}),
        &[first_id],
    )?;
    assert_net_activity(agent, "4100", (0, 0))?;
    assert_net_activity(agent, "4200", (0, 1250))?;
    assert_eq!(show(agent, first_id)?[0]["entries"], earlier[0]["entries"]);

    let undo_first = json!({"company":"acme","receipt":first["receipt_id"]});
    let blocked = payload(&agent.call("audit_undo", &undo_first)?)?;
    assert!(
        blocked["message"]
            .as_str()
            .is_some_and(|message| message.contains("active recategorization"))
    );
    agent.success(
        "audit_undo",
        &json!({"company":"acme","receipt":later["receipt_id"]}),
    )?;
    assert_account(agent, &json!({"account":"4200"}), &[])?;
    assert_account(agent, &json!({"account":"4100"}), &[first_id])?;
    agent.success("audit_undo", &undo_first)?;
    assert_account(agent, &json!({"account":"4100"}), &[])?;
    assert_account(agent, &json!({"account":"4000"}), &[a, b, c])?;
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

/// Table output of a CLI command for the given credential.
fn table_output(books: &Books, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = super::bk(&books.fixture.path)?
        .arg("--passphrase-file")
        .arg(&books.fixture.passphrase)
        .env(
            "BK_AGENT_TOKEN",
            books.credential["token"]
                .as_str()
                .ok_or("missing credential")?,
        )
        .args(["--company", "acme"])
        .args(args)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(String::from_utf8(output.stdout)?)
}

#[test]
fn text_filters_find_a_moved_line_through_its_original() -> TestResult {
    let mut books = Books::new()?;
    let [a, b, c] = books.sales;
    let moved = recategorize(&mut books.agent, &json!({"id":a,"to_account":"4100"}))?;
    let ma = id(&moved["id"])?;
    let agent = &mut books.agent;

    for text in [
        json!({"meta":["invoice=one"]}),
        json!({"description":"MCP sale"}),
        json!({"reference":"sale-a"}),
        json!({"metadata":"one"}),
        json!({"description":"MCP sale","meta":["invoice=one"],"reference":"sale-a"}),
    ] {
        let mut destination = text.clone();
        destination["account"] = json!("4100");
        assert_account(agent, &destination, &[ma])?;
        let mut source = text.clone();
        source["account"] = json!("4000");
        let expected: &[i64] = if text.get("reference").is_some() {
            &[]
        } else {
            &[b, c]
        };
        assert_account(agent, &source, expected)?;
    }
    // The correction matches only through its own original.
    assert_account(agent, &json!({"account":"4100","reference":"sale-b"}), &[])?;
    assert_account(
        agent,
        &json!({"account":"4100","meta":["invoice=two"]}),
        &[],
    )?;
    // Its own description still matches.
    assert_account(
        agent,
        &json!({"account":"4100","description":"Recategorize #"}),
        &[ma],
    )?;
    // Without an entry filter nothing is hidden and the original matches as stored.
    assert_account(agent, &json!({"meta":["invoice=one"]}), &[a, b, c])?;
    assert_account(
        agent,
        &json!({"account":"4100","meta":["invoice=one"],"include_recategorized":true}),
        &[],
    )?;

    let rows = agent.success(
        "txn_list",
        &json!({"company":"acme","account":"4100","meta":["invoice=one"]}),
    )?;
    assert_eq!(rows[0]["recategorizes"], a);
    let all = agent.success("txn_list", &json!({"company":"acme"}))?;
    let originals: Vec<&Value> = all
        .as_array()
        .ok_or("missing rows")?
        .iter()
        .map(|row| &row["recategorizes"])
        .collect();
    assert_eq!(
        originals,
        [&Value::Null, &Value::Null, &Value::Null, &json!(a)]
    );
    let cli = books.cli(&[
        "txn",
        "list",
        "--account",
        "4100",
        "--filter-metadata",
        "invoice=one",
    ])?;
    assert_eq!(cli, rows);
    let table = table_output(&books, &["txn", "list", "--account", "4100"])?;
    assert!(
        table.contains(&format!("Transaction {ma} recategorizes transaction {a}.")),
        "{table}"
    );
    Ok(())
}

fn windowed_balance(
    agent: &mut Client,
    code: &str,
    window: &Value,
) -> Result<(Value, Value, Value, Value), Box<dyn Error>> {
    let balance = agent.success(
        "report",
        &with_company(window, &json!({"kind":"balance","account":code}))?,
    )?;
    Ok((
        balance["debit_total"].clone(),
        balance["credit_total"].clone(),
        balance["net_debit_total"].clone(),
        balance["net_credit_total"].clone(),
    ))
}

#[test]
fn period_listings_follow_the_window_of_a_cross_period_move() -> TestResult {
    let mut books = Books::new()?;
    let [a, b, c] = books.sales;
    let moved = recategorize(
        &mut books.agent,
        &json!({"id":a,"to_account":"4100","date":"2026-03-10"}),
    )?;
    let ma = id(&moved["id"])?;
    let agent = &mut books.agent;

    // Before the correction the sale is still in 4000, as the balance says.
    let before = json!({"to":"2026-03-05"});
    let mut filter = before.clone();
    filter["account"] = json!("4000");
    assert_account(agent, &filter, &[a, b, c])?;
    assert_eq!(
        windowed_balance(agent, "4000", &before)?,
        (json!(0), json!(3750), json!(0), json!(3750))
    );
    filter["account"] = json!("4100");
    assert_account(agent, &filter, &[])?;
    assert_eq!(
        windowed_balance(agent, "4100", &before)?,
        (json!(0), json!(0), json!(0), json!(0))
    );

    // After the original date only the offset is in 4000, as the ledger says.
    let after = json!({"from":"2026-03-05"});
    let mut filter = after.clone();
    filter["account"] = json!("4000");
    assert_account(agent, &filter, &[ma])?;
    assert_eq!(
        windowed_balance(agent, "4000", &after)?,
        (json!(1250), json!(0), json!(1250), json!(0))
    );
    let ledger = agent.success(
        "report",
        &json!({"company":"acme","kind":"ledger","account":["4000"],"from":"2026-03-05"}),
    )?;
    assert_eq!(
        ledger["accounts"][0]["entries"].as_array().map(Vec::len),
        Some(1)
    );
    filter["account"] = json!("4100");
    assert_account(agent, &filter, &[ma])?;

    // A window holding both sides hides the pair, and nets it out of the totals.
    let both = json!({"from":"2026-03-01","to":"2026-03-31"});
    let mut filter = both.clone();
    filter["account"] = json!("4000");
    assert_account(agent, &filter, &[b, c])?;
    assert_eq!(
        windowed_balance(agent, "4000", &both)?,
        (json!(1250), json!(3750), json!(0), json!(2500))
    );
    filter["include_recategorized"] = json!(true);
    assert_account(agent, &filter, &[a, b, c, ma])?;
    // Without a window the listing is unchanged from before this fix.
    assert_account(agent, &json!({"account":"4000"}), &[b, c])?;
    Ok(())
}

#[test]
fn entry_filters_without_an_account_also_follow_the_move() -> TestResult {
    let mut books = Books::new()?;
    let [a, b, c] = books.sales;
    let mut tagged = posting("sale-tagged");
    tagged["tax"] = json!(["4000=old-tax"]);
    let t = id(&books.agent.success("txn_post", &tagged)?["id"])?;
    let ma = id(&recategorize(&mut books.agent, &json!({"id":a,"to_account":"4100"}))?["id"])?;
    let mt = id(&recategorize(&mut books.agent, &json!({"id":t,"to_account":"4200"}))?["id"])?;
    let agent = &mut books.agent;

    // Before the PR a credit listing returned both sales; now each moved
    // credit is listed through its correction.
    assert_account(agent, &json!({"direction":"credit"}), &[b, c, ma, mt])?;
    assert_account(agent, &json!({"direction":"debit"}), &[a, b, c, t])?;
    assert_account(
        agent,
        &json!({"direction":"credit","include_recategorized":true}),
        &[a, b, c, t, ma, mt],
    )?;
    assert_account(agent, &json!({"tax_category":"old-tax"}), &[mt])?;
    assert_account(
        agent,
        &json!({"tax_category":"old-tax","include_recategorized":true}),
        &[t, mt],
    )?;
    assert_account(
        agent,
        &json!({"amount_eq":"12.50","direction":"credit","currency":"USD"}),
        &[b, c, ma, mt],
    )?;
    assert_account(
        agent,
        &json!({"amount_gt":"10.00","currency":"USD"}),
        &[a, b, c, t, ma, mt],
    )?;
    Ok(())
}

#[test]
fn moves_in_another_company_do_not_change_this_listing() -> TestResult {
    let mut books = Books::new()?;
    let [a, b, c] = books.sales;
    let mut owner = books.fixture.client(&books.fixture.owner)?;
    owner.success("company_create", &json!({"slug":"beta","name":"Beta"}))?;
    for (code, kind) in [("1000", "asset"), ("4000", "revenue"), ("4100", "revenue")] {
        owner.success(
            "account_create",
            &json!({"company":"beta","code":code,"name":code,"account_type":kind}),
        )?;
    }
    let mut beta_sale = posting("sale-a");
    beta_sale["company"] = json!("beta");
    let beta = id(&books.agent.success("txn_post", &beta_sale)?["id"])?;
    let moved = books.agent.success(
        "txn_recategorize",
        &json!({"company":"beta","id":beta,"to_account":"4100"}),
    )?;
    let agent = &mut books.agent;

    assert_account(agent, &json!({"account":"4000"}), &[a, b, c])?;
    assert_account(agent, &json!({"account":"4100"}), &[])?;
    assert_account(agent, &json!({"account":"4100","reference":"sale-a"}), &[])?;
    assert_net_activity(agent, "4000", (0, 3750))?;
    assert!(show(agent, a)?[0].get("recategorized").is_none());

    let beta_list = |agent: &mut Client, account: &str| -> Result<Ids, Box<dyn Error>> {
        ids(&agent.success(
            "txn_list",
            &json!({"company":"beta","account":account,"reference":"sale-a"}),
        )?)
    };
    assert_eq!(beta_list(agent, "4000")?, Ids::new());
    assert_eq!(beta_list(agent, "4100")?, vec![id(&moved["id"])?]);
    Ok(())
}

#[test]
fn reversing_the_correction_restores_the_listing() -> TestResult {
    let mut books = Books::new()?;
    let [a, b, c] = books.sales;
    let moved = recategorize(&mut books.agent, &json!({"id":a,"to_account":"4100"}))?;
    let ma = id(&moved["id"])?;
    let agent = &mut books.agent;
    let reversal = agent.success("txn_reverse", &json!({"company":"acme","id":ma}))?;
    let r = id(&reversal["id"])?;

    assert_account(agent, &json!({"account":"4000"}), &[a, b, c])?;
    assert_account(agent, &json!({"account":"4100"}), &[])?;
    assert_account(
        agent,
        &json!({"account":"4100","include_reversed":true}),
        &[ma, r],
    )?;
    assert_net_activity(agent, "4000", (0, 3750))?;
    assert_net_activity(agent, "4100", (0, 0))?;
    assert!(show(agent, a)?[0].get("recategorized").is_none());
    Ok(())
}

#[test]
fn a_second_line_on_the_source_account_stays_listed() -> TestResult {
    let mut books = Books::new()?;
    let [a, b, c] = books.sales;
    let agent = &mut books.agent;
    let original = id(&agent.success(
        "txn_post",
        &json!({
            "company":"acme","description":"Two lines","date":"2026-03-01","currency":"USD",
            "reference":"two-lines",
            "debits":[{"account":"1000","amount":"20.00"}],
            "credits":[{"account":"4000","amount":"12.50"},{"account":"4000","amount":"7.50"}]
        }),
    )?["id"])?;
    let shown = show(agent, original)?;
    let line = |amount: i64| -> Result<Value, Box<dyn Error>> {
        shown[0]["entries"]
            .as_array()
            .ok_or("missing lines")?
            .iter()
            .find(|line| line["amount"] == amount)
            .map(|line| line["id"].clone())
            .ok_or_else(|| format!("no {amount} line").into())
    };
    let small = recategorize(
        agent,
        &json!({"id":original,"entry_id":line(750)?,"to_account":"4100"}),
    )?;
    let ms = id(&small["id"])?;

    assert_account(agent, &json!({"account":"4000"}), &[a, b, c, original])?;
    assert_account(agent, &json!({"account":"4100"}), &[ms])?;
    assert_net_activity(agent, "4000", (0, 5000))?;

    let large = recategorize(
        agent,
        &json!({"id":original,"entry_id":line(1250)?,"to_account":"4200"}),
    )?;
    let ml = id(&large["id"])?;
    assert_account(agent, &json!({"account":"4000"}), &[a, b, c])?;
    assert_account(agent, &json!({"account":"4200"}), &[ml])?;
    assert_net_activity(agent, "4000", (0, 3750))?;
    let marks = show(agent, original)?[0]["recategorized"].clone();
    assert_eq!(marks.as_array().map(Vec::len), Some(2), "{marks}");
    Ok(())
}

/// Sum each account's stored debits and credits from every listed transaction.
fn stored_totals(
    agent: &mut Client,
) -> Result<std::collections::BTreeMap<String, (i64, i64)>, Box<dyn Error>> {
    let rows = agent.success(
        "txn_list",
        &json!({"company":"acme","limit":-1,"include_reversed":true,"include_recategorized":true}),
    )?;
    let mut totals = std::collections::BTreeMap::<String, (i64, i64)>::new();
    for row in rows.as_array().ok_or("missing rows")? {
        for line in row["entries"].as_array().ok_or("missing lines")? {
            let account = line["account_code"].as_str().ok_or("missing account")?;
            let amount = line["amount"].as_i64().ok_or("missing amount")?;
            let total = totals.entry(account.to_owned()).or_default();
            if line["direction"] == "debit" {
                total.0 += amount;
            } else {
                total.1 += amount;
            }
        }
    }
    Ok(totals)
}

#[test]
fn statements_count_every_stored_line_whatever_the_listing_hides() -> TestResult {
    let mut books = Books::new()?;
    let [a, b, _] = books.sales;
    recategorize(&mut books.agent, &json!({"id":a,"to_account":"4100"}))?;
    recategorize(&mut books.agent, &json!({"id":b,"to_account":"4200"}))?;
    let agent = &mut books.agent;
    let stored = stored_totals(agent)?;

    let trial = agent.success("report", &json!({"company":"acme","kind":"trial-balance"}))?;
    let reported: std::collections::BTreeMap<String, (i64, i64)> = trial["accounts"]
        .as_array()
        .ok_or("missing accounts")?
        .iter()
        .filter(|row| row["debit_total"] != 0 || row["credit_total"] != 0)
        .map(|row| {
            (
                row["code"].as_str().unwrap_or_default().to_owned(),
                (
                    row["debit_total"].as_i64().unwrap_or_default(),
                    row["credit_total"].as_i64().unwrap_or_default(),
                ),
            )
        })
        .collect();
    assert_eq!(reported, stored, "{trial}");

    let revenue: i64 = ["4000", "4100", "4200"]
        .iter()
        .filter_map(|code| stored.get(*code))
        .map(|(debits, credits)| credits - debits)
        .sum();
    let income = agent.success(
        "report",
        &json!({"company":"acme","kind":"income-statement"}),
    )?;
    assert_eq!(income["net_income"], revenue, "{income}");
    assert_eq!(revenue, 3750);
    assert_eq!(
        books.cli(&["report", "trial-balance"])?,
        trial,
        "CLI and MCP agree"
    );
    Ok(())
}

fn create_split_accounts(books: &Books) -> TestResult {
    let mut owner = books.fixture.client(&books.fixture.owner)?;
    for (code, name, kind) in [
        ("5100", "Supplies", "expense"),
        ("6100", "Processor fees", "expense"),
    ] {
        owner.success(
            "account_create",
            &json!({"company":"acme","code":code,"name":name,"account_type":kind}),
        )?;
    }
    Ok(())
}

#[test]
fn a_split_keeping_part_on_the_source_lists_and_nets_that_part() -> TestResult {
    let mut books = Books::new()?;
    create_split_accounts(&books)?;
    let agent = &mut books.agent;
    let order = id(&agent.success(
        "txn_post",
        &json!({
            "company":"acme","description":"Office order","date":"2026-03-01","currency":"USD",
            "reference":"office-order",
            "debits":[{"account":"5100","amount":"100.00"}],
            "credits":[{"account":"1000","amount":"100.00"}]
        }),
    )?["id"])?;
    let split = recategorize(
        agent,
        &json!({"id":order,"split":[
            {"account":"5100","amount":"60.00"},
            {"account":"6100","amount":"40.00"}
        ]}),
    )?;
    let ms = id(&split["id"])?;

    assert_account(agent, &json!({"account":"5100"}), &[ms])?;
    assert_account(agent, &json!({"account":"6100"}), &[ms])?;
    assert_account(
        agent,
        &json!({"account":"5100","reference":"office-order"}),
        &[ms],
    )?;
    assert_account(
        agent,
        &json!({"account":"5100","include_recategorized":true}),
        &[order, ms],
    )?;
    assert_pages(agent, "5100", &[ms])?;
    assert_net_activity(agent, "5100", (6000, 0))?;
    assert_net_activity(agent, "6100", (4000, 0))?;
    let ledger = ledger_account(agent, "5100")?;
    assert_eq!(
        (&ledger["total_debits"], &ledger["total_credits"]),
        (&json!(16000), &json!(10000))
    );
    assert_eq!(ledger["closing_balance"], 6000);

    let marks = show(agent, order)?[0]["recategorized"].clone();
    assert_eq!(marks[0]["to_accounts"], json!(["5100", "6100"]), "{marks}");
    assert_eq!(marks[0]["split"], true);
    assert_eq!(marks[0]["correction_id"], ms);
    let table = table_output(&books, &["txn", "show", &order.to_string()])?;
    assert!(table.contains("split from 5100 into 5100, 6100"), "{table}");

    books.agent.success(
        "audit_undo",
        &json!({"company":"acme","receipt":split["receipt_id"]}),
    )?;
    let agent = &mut books.agent;
    assert_account(agent, &json!({"account":"5100"}), &[order])?;
    assert_account(agent, &json!({"account":"6100"}), &[])?;
    assert_net_activity(agent, "5100", (10000, 0))?;
    Ok(())
}

#[test]
fn a_split_off_the_source_account_drains_it() -> TestResult {
    let mut books = Books::new()?;
    create_split_accounts(&books)?;
    let [a, b, c] = books.sales;
    let agent = &mut books.agent;
    let gross = recategorize(
        agent,
        &json!({"id":a,"split":[
            {"account":"4100","amount":"13.00"},
            {"account":"6100","amount":"-0.50"}
        ]}),
    )?;
    let ma = id(&gross["id"])?;
    assert_account(agent, &json!({"account":"4000"}), &[b, c])?;
    assert_account(agent, &json!({"account":"4100"}), &[ma])?;
    assert_account(agent, &json!({"account":"6100"}), &[ma])?;
    assert_net_activity(agent, "4000", (0, 2500))?;
    assert_net_activity(agent, "4100", (0, 1300))?;

    // A split line on the source account on the opposite side is retained money.
    let reduced = recategorize(
        agent,
        &json!({"id":b,"split":[
            {"account":"4000","amount":"-0.50"},
            {"account":"4100","amount":"13.00"}
        ]}),
    )?;
    let mb = id(&reduced["id"])?;
    assert_account(agent, &json!({"account":"4000"}), &[c, mb])?;
    assert_account(agent, &json!({"account":"4000","direction":"debit"}), &[mb])?;
    assert_net_activity(agent, "4000", (50, 1250))?;
    assert_account(agent, &json!({"account":"4100"}), &[ma, mb])?;
    Ok(())
}

#[test]
fn reference_lookup_matches_id_lookup_on_both_transports() -> TestResult {
    let mut books = Books::new()?;
    let expected = show(&mut books.agent, books.sales[0])?;
    let reference = json!({"company":"acme", "reference":"sale-a"});
    assert_eq!(books.agent.success("txn_show", &reference)?, expected);
    assert_eq!(
        books.cli(&["txn", "show", "--reference", "sale-a"])?,
        expected
    );

    let missing = books.agent.call(
        "txn_show",
        &json!({"company":"acme", "reference":"sale-unknown"}),
    )?;
    assert_eq!(payload(&missing)?["code"], "NOT_FOUND");
    for selector in [
        json!({"company":"acme"}),
        json!({"company":"acme", "id":books.sales[0], "reference":"sale-a"}),
    ] {
        let invalid = books.agent.call("txn_show", &selector)?;
        assert_eq!(payload(&invalid)?["code"], "VALIDATION");
    }
    Ok(())
}

#[test]
fn filtered_account_rows_identify_the_effective_line_in_major_units() -> TestResult {
    let mut books = Books::new()?;
    let [a, _, _] = books.sales;
    let moved = recategorize(&mut books.agent, &json!({"id":a,"to_account":"4100"}))?;
    let filters = json!({
        "company":"acme","account":"4100","reference":"sale-a",
        "amount_eq":"12.50","direction":"credit","currency":"USD"
    });
    let rows = books.agent.success("txn_list", &filters)?;
    let row = &rows[0];
    assert_eq!(row["id"], moved["id"]);
    assert_eq!(row["recategorizes"], a);
    let journal = row["entries"].as_array().ok_or("missing journal")?;
    assert_eq!(journal.len(), 2);
    let line = journal
        .iter()
        .find(|line| line["account_code"] == "4100")
        .ok_or("missing line")?;
    assert_eq!(line["amount_display"], "12.50");
    assert_eq!(row["matching_entry_ids"], json!([line["id"]]));
    assert_eq!(
        books.cli(&[
            "txn",
            "list",
            "--account",
            "4100",
            "--reference",
            "sale-a",
            "--amount-eq",
            "12.50",
            "--direction",
            "credit",
            "--currency",
            "USD",
        ])?,
        rows
    );
    let mut wrong_side = filters;
    wrong_side["direction"] = json!("debit");
    assert_eq!(books.agent.success("txn_list", &wrong_side)?, json!([]));
    Ok(())
}

#[test]
fn summary_identifies_suspense_lines_as_of_the_selected_date() -> TestResult {
    let mut books = Books::new()?;
    let mut owner = books.fixture.client(&books.fixture.owner)?;
    owner.success(
        "account_create",
        &json!({"company":"acme","code":"4300","name":"Sales Suspense","account_type":"revenue"}),
    )?;
    let mut sale = posting("awaiting-classification");
    sale["credits"][0]["account"] = json!("4300");
    let original = books.agent.success("txn_post", &sale)?;
    let move_result = recategorize(
        &mut books.agent,
        &json!({"id":original["id"],"to_account":"4100","date":"2026-03-02"}),
    )?;
    books.agent.success(
        "txn_reverse",
        &json!({"company":"acme","id":move_result["id"],"date":"2026-03-04"}),
    )?;

    for (date, expected) in [("2026-03-01", 1), ("2026-03-03", 0), ("2026-03-04", 1)] {
        let summary = books.agent.success(
            "financial_summary",
            &json!({"company":"acme","currency":"USD","to":date}),
        )?;
        let item = &summary["data"]["needs_attention"]["items"]["uncategorized"];
        assert_eq!(item["count"], expected, "{date}: {item}");
        assert_eq!(item["entry_count"], expected);
        assert_eq!(item["entries_truncated"], false);
        assert_eq!(item["entries"].as_array().map(Vec::len), Some(expected));
        if expected == 1 {
            assert_eq!(item["entries"][0]["transaction_id"], original["id"]);
            assert_eq!(item["entries"][0]["account"], "4300");
            assert_eq!(item["entries"][0]["amount_display"], "12.50");
        }
    }
    Ok(())
}
