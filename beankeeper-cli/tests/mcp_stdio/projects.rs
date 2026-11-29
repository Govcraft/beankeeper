use super::*;

const READS: &[&str] = &[
    "project_list",
    "project_show",
    "project_time",
    "project_unbilled",
    "project_report",
];

const WRITES: &[&str] = &[
    "project_create",
    "project_archive",
    "project_record",
    "project_approve",
    "project_split",
    "project_budget",
    "project_draft_invoice",
    "project_cancel_invoice",
];

#[test]
fn project_catalog_preserves_read_only_ceiling() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().join("books.db");
    seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve", "--read-only"]);
    let mut reader = Client::spawn(command)?;
    reader.initialize()?;
    let catalog = reader.request("tools/list", &json!({}))?;
    let names = tool_names(&catalog)?;
    for read in READS {
        assert!(names.contains(read), "missing {read}");
    }
    for write in WRITES {
        assert!(!names.contains(write), "unexpected {write}");
    }
    assert_eq!(
        reader.success("project_list", &json!({"company":"acme"}))?,
        json!([])
    );
    Ok(())
}

#[test]
fn project_billing_and_report_share_cli_and_mcp_results() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().join("books.db");
    seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    let customer = client.success(
        "counterparty_create",
        &json!({
            "company":"acme","name":"Bayside","role":"customer","payment_terms":30,
        }),
    )?;
    let project = client.success("project_create",&json!({
        "company":"acme","terms":{"code":"oak","name":"Oak","customer":customer["party"]["id"],"currency":"USD"},
    }))?;
    let id = &project["project"]["id"];
    let work = client.success("project_record",&json!({
        "company":"acme","work":{"project":id,"date":"2026-01-02","description":"Work","minutes":60,"rate_minor":8000},
    }))?;
    client.success(
        "project_approve",
        &json!({
            "company":"acme","id":work["work"]["id"],"date":"2026-01-03",
        }),
    )?;
    let dates = json!({"company":"acme","id":id,"from":"2026-01-01","through":"2026-01-31"});
    let source = client.success("project_unbilled", &dates)?;
    assert_eq!(source[0]["amount_minor"], 8000);
    let invoice = client.success("project_draft_invoice",&json!({
        "company":"acme","invoice":{"project":id,"number":"JOB-1","receivable_account":"1000",
            "revenue_account":"4000","from":"2026-01-01","through":"2026-01-10","sources":[source[0]["source"]]},
    }))?;
    client.success(
        "document_issue",
        &json!({
            "company":"acme","id":invoice["result"]["record"]["id"],"date":"2026-01-11",
        }),
    )?;
    assert_eq!(client.success("project_unbilled", &dates)?, json!([]));
    let report = client.success(
        "project_report",
        &json!({
            "company":"acme","month":"2026-01","currency":"USD","detail":true,
        }),
    )?;
    assert_eq!(report["projects"][0]["revenue_minor"], 8000);
    let output = bk(&path)?
        .args([
            "--company",
            "acme",
            "--json",
            "project",
            "report",
            "--month",
            "2026-01",
            "--currency",
            "USD",
            "--detail",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cli: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report, cli["data"]);
    client.success("verify", &json!({}))?;
    Ok(())
}

fn customer_project(client: &mut Client) -> Result<Value, Box<dyn Error>> {
    let customer = client.success(
        "counterparty_create",
        &json!({"company":"acme","name":"Harbor","role":"customer"}),
    )?;
    let project = client.success("project_create",&json!({
        "company":"acme","terms":{"code":"dock","name":"Dock","customer":customer["party"]["id"],"currency":"USD"},
    }))?;
    Ok(project["project"]["id"].clone())
}

fn import_with_project(project: &Value) -> Value {
    json!({"company":"acme","transactions":[{
        "date":"2026-01-08","description":"Dock deposit","reference":"DOCK-1","entries":[
            {"account_code":"1000","direction":"debit","amount":"75.25"},
            {"account_code":"4000","direction":"credit","amount":"75.25","project":project},
        ]
    }]})
}

/// A replay that MCP skips by default tells the agent which line still needs a
/// split, and the reported transaction and entry select it for `project_split`.
#[test]
fn skipped_import_replay_reports_the_line_to_attribute() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().join("books.db");
    seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    let project = customer_project(&mut client)?;
    let posted = client.success(
        "txn_post",
        &json!({
            "company":"acme","date":"2026-01-08","description":"Dock deposit","reference":"DOCK-1",
            "debits":[{"account":"1000","amount":"75.25"}],
            "credits":[{"account":"4000","amount":"75.25"}],
        }),
    )?;
    let replay = client.success("txn_import", &import_with_project(&project))?;
    assert_eq!(replay["skipped"], 1, "{replay}");
    let row = &replay["transactions"][0];
    assert_eq!(row["status"], "skipped");
    assert_eq!(row["existing_id"], posted["id"]);
    assert_eq!(row["entries"], posted["entries"]);
    let attribution = &row["project_attribution"][0];
    assert_eq!(attribution["state"], "unattributed", "{attribution}");
    assert_eq!(attribution["line"], 2);
    assert_eq!(attribution["transaction_id"], posted["id"]);
    assert_eq!(attribution["entry"], posted["entries"][1]["id"]);
    assert_eq!(revenue_minor(&mut client)?, 0);

    client.success(
        "project_split",
        &json!({
            "company":"acme","transaction_id":attribution["transaction_id"],
            "account":attribution["account_code"],"entry":attribution["entry"],
            "date":"2026-01-08","project":attribution["project"],
        }),
    )?;
    assert_eq!(revenue_minor(&mut client)?, 7525);
    let again = client.success("txn_import", &import_with_project(&project))?;
    assert_eq!(
        again["transactions"][0]["project_attribution"][0]["state"],
        "attributed"
    );
    assert_eq!(revenue_minor(&mut client)?, 7525);
    client.success("verify", &json!({}))?;
    Ok(())
}

/// The ambiguity error is identical through MCP and the CLI.
fn assert_ambiguous_like_cli(
    client: &mut Client,
    path: &Path,
    selection: &Value,
    lines: &[Value],
) -> TestResult {
    let ambiguous = client.call("project_split", selection)?;
    assert_eq!(ambiguous["result"]["isError"], true, "{ambiguous}");
    let error = payload(&ambiguous)?;
    assert_eq!(error["code"], "AMBIGUOUS_ENTRY", "{error}");
    assert_eq!(error["details"]["entry_ids"], json!(lines));
    let project_text = selection["project"].as_str().ok_or("project without ID")?;
    let cli = bk(path)?
        .args([
            "--company",
            "acme",
            "--json",
            "project",
            "split",
            "--reference",
            "SALE-1",
            "--account",
            "4000",
            "--date",
            "2026-01-02",
            "--project",
            project_text,
        ])
        .output()?;
    assert_eq!(cli.status.code(), Some(3));
    assert_eq!(
        serde_json::from_slice::<Value>(&cli.stderr)?["error"],
        error
    );
    Ok(())
}

#[test]
fn project_split_by_account_and_import_attribution_match_the_cli() -> TestResult {
    let directory = tempdir()?;
    let path = directory.path().join("books.db");
    seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    let project = customer_project(&mut client)?;
    let posted = client.success(
        "txn_post",
        &json!({
            "company":"acme","date":"2026-01-02","description":"Two-part sale","reference":"SALE-1",
            "debits":[{"account":"1000","amount":"100.00"}],
            "credits":[{"account":"4000","amount":"60.00"},{"account":"4000","amount":"40.00"}],
        }),
    )?;
    let lines = posted["entries"]
        .as_array()
        .ok_or("posting without entries")?
        .iter()
        .filter(|entry| entry["account_code"] == "4000")
        .map(|entry| entry["id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(lines.len(), 2, "{posted}");

    let selection = json!({
        "company":"acme","reference":"SALE-1","account":"4000","date":"2026-01-02","project":project,
    });
    assert_ambiguous_like_cli(&mut client, &path, &selection, &lines)?;

    let mut chosen = selection.clone();
    chosen["entry"] = lines[1].clone();
    chosen["splits"] = json!([{"project":project,"amount":"15.50"}]);
    chosen
        .as_object_mut()
        .ok_or("selection is not an object")?
        .remove("project");
    let split = client.success("project_split", &chosen)?;
    assert_eq!(split["distribution"]["splits"][0]["amount_minor"], 1550);
    assert_eq!(split["distribution"]["unallocated_minor"], 2450);
    let legacy = client.success(
        "project_split",
        &json!({
            "company":"acme","entry":lines[0],"date":"2026-01-02",
            "splits":[{"project":project,"amount_minor":6000}],
        }),
    )?;
    assert_eq!(legacy["distribution"]["splits"][0]["amount_minor"], 6000);
    let rounding = client.call(
        "project_split",
        &json!({
            "company":"acme","entry":lines[0],"date":"2026-01-03",
            "splits":[{"project":project,"amount":"1.001"}],
        }),
    )?;
    assert_eq!(payload(&rounding)?["code"], "VALIDATION", "{rounding}");

    let imported = client.success("txn_import", &import_with_project(&project))?;
    let entry = &imported["transactions"][0]["entries"][1];
    assert_eq!(entry["account_code"], "4000");
    assert_eq!(
        entry["project_split"]["distribution"]["splits"][0]["amount_minor"],
        7525
    );
    assert!(entry["project_split"]["receipt_id"].as_i64().is_some());

    let report = client.success(
        "project_report",
        &json!({"company":"acme","month":"2026-01","currency":"USD"}),
    )?;
    assert_eq!(report["projects"][0]["revenue_minor"], 1550 + 6000 + 7525);
    let cli = bk(&path)?
        .args([
            "--company",
            "acme",
            "--json",
            "project",
            "report",
            "--month",
            "2026-01",
            "--currency",
            "USD",
        ])
        .output()?;
    assert_eq!(
        serde_json::from_slice::<Value>(&cli.stdout)?["data"],
        report
    );
    client.success("verify", &json!({}))?;
    Ok(())
}

#[test]
fn undoing_an_imported_posting_withdraws_its_project_split() -> TestResult {
    use beankeeper_cli::db::Db;

    let directory = tempdir()?;
    let path = directory.path().join("undo.db");
    let passphrase = directory.path().join("passphrase");
    identity_ledger(&path, &passphrase)?;
    let secret = secrecy::SecretString::from("mcp-test-passphrase");
    let db = Db::open_existing(&path, Some(&secret))?;
    let owner = proposal_identity(&db, "split_owner", &["ledger/admin", "ledger/read"])?;
    let owner_token = owner["token"].as_str().ok_or("missing owner token")?;
    let mut local = identity_client(&path, &passphrase, None, false)?;
    let mut owner = identity_client(&path, &passphrase, Some(owner_token), false)?;
    let project = customer_project(&mut local)?;
    local.success("txn_import", &import_with_project(&project))?;
    let month = json!({"company":"acme","month":"2026-01","currency":"USD"});
    let report = local.success("project_report", &month)?;
    assert_eq!(report["projects"][0]["revenue_minor"], 7525);

    let receipts = owner.success("audit_receipts", &json!({"company":"acme"}))?;
    let posting = receipts["receipts"]
        .as_array()
        .ok_or("missing receipts")?
        .iter()
        .find(|receipt| receipt["change"]["source_reference"] == "DOCK-1")
        .ok_or_else(|| format!("missing import receipt in {receipts}"))?["id"]
        .clone();
    let undone = owner.success("audit_undo", &json!({"company":"acme","receipt":posting}))?;
    assert_eq!(undone["kind"], "reversed", "{undone}");
    // The undo posts a reversal on its own date, which carries the split as a negative share.
    let reversal = local.success(
        "txn_show",
        &json!({"company":"acme","id":undone["reversal"]}),
    )?;
    let reversal_month = reversal[0]["date"]
        .as_str()
        .and_then(|date| date.get(..7))
        .ok_or_else(|| format!("reversal without a date: {reversal}"))?;
    let report = local.success(
        "project_report",
        &json!({"company":"acme","month":reversal_month,"currency":"USD"}),
    )?;
    assert_eq!(report["projects"][0]["revenue_minor"], -7525, "{report}");
    assert_eq!(report["unallocated"]["revenue_minor"], 0);
    local.success("verify", &json!({}))?;
    Ok(())
}

fn issue_split_proposer(path: &Path, passphrase: &Path) -> Result<Value, Box<dyn Error>> {
    let output = bk(path)?
        .arg("--passphrase-file")
        .arg(passphrase)
        .args([
            "--json",
            "agent",
            "issue",
            "--name",
            "split_proposer",
            "--generate-key",
            "--caps",
            "ledger/read,ledger/propose,ledger/post",
            "--write-mode",
            "propose-only",
        ])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice::<Value>(&output.stdout)?["data"].clone())
}

fn revenue_minor(client: &mut Client) -> Result<Value, Box<dyn Error>> {
    let report = client.success(
        "project_report",
        &json!({"company":"acme","month":"2026-01","currency":"USD"}),
    )?;
    Ok(report["projects"][0]["revenue_minor"].clone())
}

/// The new selectors and decimal amounts keep the existing grants: a read-only
/// credential is denied, a proposal-only credential queues the split, and an
/// import cannot attribute projects without the bookkeeping grant.
#[test]
fn credentials_gate_attribution_by_account_and_at_import() -> TestResult {
    use beankeeper_cli::db::Db;

    let directory = tempdir()?;
    let path = directory.path().join("grants.db");
    let passphrase = directory.path().join("passphrase");
    let reader = identity_ledger(&path, &passphrase)?;
    let secret = secrecy::SecretString::from("mcp-test-passphrase");
    let db = Db::open_existing(&path, Some(&secret))?;
    let owner = proposal_identity(
        &db,
        "grant_owner",
        &[
            "ledger/read",
            "ledger/post",
            "ledger/admin",
            "ledger/approve",
        ],
    )?;
    let proposer = issue_split_proposer(&path, &passphrase)?;
    let mut owner = identity_client(&path, &passphrase, owner["token"].as_str(), false)?;
    let mut reader = identity_client(&path, &passphrase, reader["token"].as_str(), false)?;
    let mut proposer = identity_client(&path, &passphrase, proposer["token"].as_str(), false)?;
    let project = customer_project(&mut owner)?;
    owner.success(
        "txn_post",
        &json!({
            "company":"acme","date":"2026-01-02","description":"Survey","reference":"SALE-2",
            "debits":[{"account":"1000","amount":"90.00"}],
            "credits":[{"account":"4000","amount":"90.00"}],
        }),
    )?;
    let selection = json!({
        "company":"acme","reference":"SALE-2","account":"4000","date":"2026-01-02",
        "splits":[{"project":project,"amount":"12.34"}],
    });

    let listed = reader.request("tools/list", &json!({}))?;
    assert!(!tool_names(&listed)?.contains("project_split"));
    let denied = reader.call("project_split", &selection)?;
    assert!(
        denied.get("error").is_some() || denied["result"]["isError"] == true,
        "{denied}"
    );
    assert_eq!(revenue_minor(&mut owner)?, 0);

    let queued = proposer.success("project_split", &selection)?;
    assert_eq!(queued["status"], "pending", "{queued}");
    assert_eq!(revenue_minor(&mut owner)?, 0);
    let approved = owner.success(
        "txn_approve",
        &json!({"company":"acme","id":queued["proposal_id"]}),
    )?;
    assert_eq!(approved["status"], "approved", "{approved}");
    assert_eq!(revenue_minor(&mut owner)?, 1234);

    let mut import = json!({"company":"acme","transactions":[
        {"date":"2026-01-03","description":"Plain","reference":"PLAIN-1","entries":[
            {"account_code":"1000","direction":"debit","amount":"5.00"},
            {"account_code":"4000","direction":"credit","amount":"5.00"},
        ]},
        {"date":"2026-01-04","description":"Tagged","reference":"TAGGED-1","entries":[
            {"account_code":"1000","direction":"debit","amount":"7.00"},
            {"account_code":"4000","direction":"credit","amount":"7.00","project":project},
        ]},
    ]});
    let refused = reader.call("txn_import", &import)?;
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let error = payload(&refused)?;
    assert_eq!(error["code"], "FORBIDDEN", "{error}");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|text| text.contains("import transaction 2")),
        "{error}"
    );
    let listed = owner.success("txn_list", &json!({"company":"acme"}))?;
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");
    import["transactions"][1]["entries"][1]
        .as_object_mut()
        .ok_or("entry is not an object")?
        .remove("project");
    assert_eq!(reader.success("txn_import", &import)?["imported"], 2);
    assert_eq!(revenue_minor(&mut owner)?, 1234);
    owner.success("verify", &json!({}))?;
    Ok(())
}
