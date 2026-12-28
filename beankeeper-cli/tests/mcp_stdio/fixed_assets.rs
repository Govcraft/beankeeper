use super::*;

#[test]
fn fixed_assets_cli_and_mcp_share_read_and_write_results() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("books.db");
    seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    for (code, name, kind) in [
        ("1230", "Equipment", "asset"),
        ("1231", "Accumulated depreciation", "asset"),
        ("5230", "Depreciation", "expense"),
    ] {
        client.success(
            "account_create",
            &json!({"company":"acme","code":code,"name":name,"account_type":kind}),
        )?;
    }
    let asset = client.success("fixed_asset_register", &json!({
        "company":"acme", "name":"Milling machine", "currency":"USD",
        "acquired_on":"2026-01-01", "in_service":"2026-01-01", "cost_minor":1000,
        "life_months":3, "cost_account":"1230","accumulated_account":"1231","expense_account":"5230",
        "offset_account":"1000","reference":"machine-1"
    }))?;
    let id = asset["asset"]["id"].as_str().ok_or("asset ID")?;
    let input = json!({"company":"acme","id":id,"date":"2026-01-31"});
    let preview = client.success("fixed_asset_preview", &input)?;
    assert_eq!(preview[0]["amount"], 333);
    let posting = client.success("fixed_asset_depreciate", &input)?;
    assert_eq!(posting[0]["amount"], 333);
    let mcp = client.success("fixed_asset_show", &input)?;
    assert_eq!(mcp["book_value"], 667);
    let cli = bk(&path)?
        .args([
            "--json",
            "--company",
            "acme",
            "fixed-asset",
            "show",
            id,
            "--as-of",
            "2026-01-31",
        ])
        .output()?;
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let response: Value = serde_json::from_slice(&cli.stdout)?;
    assert_eq!(response["data"], mcp);

    let mut reader = bk(&path)?;
    reader.args(["mcp", "serve", "--read-only"]);
    let mut reader = Client::spawn(reader)?;
    reader.initialize()?;
    let listed = reader.request("tools/list", &json!({}))?;
    let names = tool_names(&listed)?;
    assert!(names.contains("fixed_asset_show"));
    assert!(!names.contains("fixed_asset_depreciate"));
    Ok(())
}

#[test]
fn opening_asset_registers_with_its_original_dates() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("books.db");
    seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    for (code, name, kind) in [
        ("1230", "Equipment", "asset"),
        ("1231", "Accumulated depreciation", "asset"),
        ("5230", "Depreciation", "expense"),
    ] {
        client.success(
            "account_create",
            &json!({"company":"acme","code":code,"name":name,"account_type":kind}),
        )?;
    }
    let journal = client.success(
        "txn_post",
        &json!({
            "company":"acme", "description":"Opening press", "date":"2025-12-31", "currency":"USD",
        "debits":[{"account":"1230", "amount":"10.00"}],
        "credits":[{"account":"1000", "amount":"10.00"}]
        }),
    )?;
    let asset = client.success(
        "fixed_asset_register",
        &json!({
            "company":"acme", "name":"Press", "currency":"USD",
            "acquired_on":"2021-03-01", "in_service":"2021-04-01", "opening_date":"2025-12-31",
            "cost_minor":1000, "life_months":2,
            "cost_account":"1230", "accumulated_account":"1231", "expense_account":"5230",
            "acquisition_transaction":journal["id"]
        }),
    )?;
    assert_eq!(asset["as_of"], "2025-12-31");
    assert_eq!(asset["asset"]["terms"]["acquired_on"], "2021-03-01");
    let id = asset["asset"]["id"].as_str().ok_or("asset ID")?;
    let preview = client.success(
        "fixed_asset_preview",
        &json!({"company":"acme","id":id,"date":"2026-12-31"}),
    )?;
    assert_eq!(preview[0]["date"], "2026-01-31");
    assert_eq!(preview[0]["amount"], 500);
    Ok(())
}

#[test]
fn tax_depreciation_tools_match_the_command_line() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("books.db");
    seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    for (code, name, kind) in [
        ("1230", "Vehicles", "asset"),
        ("1231", "Accumulated depreciation", "asset"),
        ("5230", "Depreciation", "expense"),
    ] {
        client.success(
            "account_create",
            &json!({"company":"acme","code":code,"name":name,"account_type":kind}),
        )?;
    }
    let asset = client.success("fixed_asset_register", &json!({
        "company":"acme", "name":"Sedan", "currency":"USD",
        "acquired_on":"2026-02-01", "in_service":"2026-02-01", "cost_minor":5_000_000,
        "tax_basis":true, "cost_account":"1230","accumulated_account":"1231","expense_account":"5230",
        "offset_account":"1000","reference":"sedan-1"
    }))?;
    let id = asset["asset"]["id"].as_str().ok_or("asset ID")?;
    let set = client.success(
        "fixed_asset_tax_set",
        &json!({
            "company":"acme", "id":id, "class":"5-year", "special_allowance":"elect-out",
            "vehicle":"passenger-auto", "business_use_percent":"80",
            "business_use_by_year":[{"year":2027,"percent":"75"}]
        }),
    )?;
    // Rev. Proc. 2026-15: $12,300 without the allowance, then $19,800.
    // Regular depreciation is lower in the first year, 20% of $50,000.
    assert_eq!(set["schedule"][0]["depreciation_minor"], 800_000);
    assert_eq!(set["schedule"][1]["depreciation_minor"], 1_200_000);
    let shown = client.success("fixed_asset_tax_show", &json!({"company":"acme","id":id}))?;
    assert_eq!(shown, set);
    let year = json!({"company":"acme","year":2026});
    let posted = client.success("fixed_asset_tax_post", &year)?;
    assert_eq!(posted[0]["amount"], 800_000);
    let sheet = client.success("fixed_asset_tax_worksheet", &year)?;
    assert_eq!(sheet["form_4562"][0]["line"], "26");
    assert_eq!(sheet["totals"]["ledger_difference_minor"], 0);
    let cli = bk(&path)?
        .args([
            "--json",
            "--company",
            "acme",
            "fixed-asset",
            "tax-worksheet",
            "--year",
            "2026",
        ])
        .output()?;
    let response: Value = serde_json::from_slice(&cli.stdout)?;
    assert_eq!(response["data"], sheet);

    let mut reader = bk(&path)?;
    reader.args(["mcp", "serve", "--read-only"]);
    let mut reader = Client::spawn(reader)?;
    reader.initialize()?;
    let listed = reader.request("tools/list", &json!({}))?;
    let names = tool_names(&listed)?;
    assert!(names.contains("fixed_asset_tax_worksheet"));
    assert!(names.contains("fixed_asset_tax_show"));
    assert!(!names.contains("fixed_asset_tax_set"));
    assert!(!names.contains("fixed_asset_tax_post"));
    Ok(())
}
