use super::{
    Client, TestResult, assert_parameter_rejection, bk, identity_client, identity_ledger, payload,
    posting, proposal_identity, tempdir,
};
use assert_cmd::prelude::*;
use beankeeper_cli::db::Db;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::error::Error;

#[test]
fn tools_list_inlines_structured_input_schemas() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("schema.db");
    bk(&path)?.arg("init").assert().success();
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    let listed = client.request("tools/list", &json!({}))?;
    let tools = listed["result"]["tools"]
        .as_array()
        .ok_or("missing tools")?;
    for tool in tools {
        let name = tool["name"].as_str().ok_or("missing tool name")?;
        assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
        assert_inline_schema(name, &tool["inputSchema"]);
    }

    let properties = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .map(|tool| &tool["inputSchema"]["properties"])
            .ok_or_else(|| format!("missing {name}"))
    };
    let setup = properties("ledger_setup_book_initialize")?;
    let post = properties("txn_post")?;
    let statement = properties("ledger_setup_statement_import")?;
    let policy = properties("bookkeeping_policy_set")?;
    assert_eq!(
        json!({
            "target_type": setup["target"]["type"],
            "target_required": setup["target"]["required"],
            "company_type": setup["target"]["properties"]["company"]["type"],
            "generation_type": setup["target"]["properties"]["generation"]["type"],
            "settings_type": setup["settings"]["type"],
            "settings_required": setup["settings"]["required"],
            "csv_type": statement["csv"]["type"],
            "debits_type": post["debits"]["type"],
            "debits_min_items": post["debits"]["minItems"],
            "line_type": post["debits"]["items"]["type"],
            "line_required": post["debits"]["items"]["required"],
            "amount_type": post["debits"]["items"]["properties"]["amount"]["type"],
            "meta_type": post["meta"]["type"],
            "policy_type": policy["policy"]["type"],
        }),
        json!({
            "target_type": "object",
            "target_required": ["company", "reference"],
            "company_type": "string",
            "generation_type": ["integer", "null"],
            "settings_type": "object",
            "settings_required": ["purpose", "base_currency", "fiscal_year_start"],
            "csv_type": ["object", "null"],
            "debits_type": "array",
            "debits_min_items": 1,
            "line_type": "object",
            "line_required": ["account", "amount"],
            "amount_type": "string",
            "meta_type": "object",
            "policy_type": "object",
        })
    );
    Ok(())
}

#[test]
fn tools_list_publishes_optional_fields_and_union_tags() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("books.db");
    super::seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    let listed = client.request("tools/list", &json!({}))?;
    let tools = listed["result"]["tools"]
        .as_array()
        .ok_or("missing tools")?;

    let mut violations = Vec::new();
    for tool in tools {
        let name = tool["name"].as_str().ok_or("missing tool name")?;
        nullable_required(name, &tool["inputSchema"], &mut violations);
        unpublished_union_tags(name, &tool["inputSchema"], &mut violations);
    }
    assert!(violations.is_empty(), "{violations:#?}");

    let tool = |name: &str| {
        tools
            .iter()
            .find(|tool| tool["name"] == name)
            .ok_or_else(|| format!("missing {name}"))
    };
    let report = tool("report")?;
    let schema = &report["inputSchema"];
    assert_eq!(schema["required"], json!(["company", "kind"]), "{schema}");
    let kinds: BTreeSet<String> = schema["properties"]["kind"]["enum"]
        .as_array()
        .ok_or("missing top-level report kinds")?
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    assert_eq!(kinds, super::cli_report_kinds()?);
    assert_eq!(schema["properties"]["kind"]["type"], "string");
    let branches = schema["oneOf"]
        .as_array()
        .ok_or("missing report branches")?;
    assert_eq!(branches.len(), kinds.len());
    let description = report["description"].as_str().ok_or("missing text")?;
    assert!(description.contains("Set kind to"), "{description}");

    let list = &tool("txn_list")?["inputSchema"];
    assert_eq!(list["required"], json!(["company"]), "{list}");
    assert_eq!(
        list["properties"]["direction"]["enum"],
        json!(["debit", "credit", null])
    );
    let limit = &list["properties"]["limit"];
    assert_eq!(
        json!({
            "minimum": limit["minimum"],
            "maximum": limit["maximum"],
            "default": limit["default"],
        }),
        json!({"minimum": -1, "maximum": u32::MAX, "default": 50})
    );
    let text = limit["description"].as_str().ok_or("missing limit text")?;
    assert!(!text.contains("SQLite"), "{text}");
    for contract in ["-1", "50", &u32::MAX.to_string()] {
        assert!(text.contains(contract), "{text}");
    }

    let clear = &tool("txn_clear")?["inputSchema"];
    assert_eq!(
        clear["properties"]["target"]["enum"],
        json!(["entry", "reference", "batch"])
    );
    assert_eq!(clear["required"], json!(["target"]), "{clear}");

    let listed = client.success("txn_list", &json!({"company":"acme", "limit":-1}))?;
    assert!(listed.is_array(), "{listed}");
    let rejected = client.call("txn_list", &json!({"company":"acme", "limit":-2}))?;
    assert_eq!(rejected["result"]["isError"], true, "{rejected}");
    assert!(
        rejected.to_string().contains("-1 for all matches"),
        "{rejected}"
    );
    Ok(())
}

/// Report required properties that also accept null, which marks an
/// optional field that strict clients would be forced to send.
fn nullable_required(tool: &str, schema: &Value, violations: &mut Vec<String>) {
    let Some(object) = schema.as_object() else {
        return;
    };
    let properties = object.get("properties").and_then(Value::as_object);
    for required in object
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if properties
            .and_then(|properties| properties.get(required))
            .is_some_and(admits_null)
        {
            violations.push(format!("{tool}: optional `{required}` is required"));
        }
    }
    for child in child_schemas(object) {
        nullable_required(tool, child, violations);
    }
}

/// Report a top-level tagged union whose discriminator is only visible
/// inside its branches.
fn unpublished_union_tags(tool: &str, schema: &Value, violations: &mut Vec<String>) {
    let Some(branches) = schema.get("oneOf").and_then(Value::as_array) else {
        return;
    };
    let Some(first) = branches.first() else {
        return;
    };
    let tags = first
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, property)| property.get("const").is_some())
        .map(|(tag, _)| tag)
        .filter(|tag| {
            branches
                .iter()
                .all(|branch| branch["properties"][tag.as_str()].get("const").is_some())
        });
    for tag in tags {
        let expected: Vec<&Value> = branches
            .iter()
            .map(|branch| &branch["properties"][tag.as_str()]["const"])
            .collect();
        let published: Vec<&Value> = schema["properties"][tag.as_str()]["enum"]
            .as_array()
            .map(|values| values.iter().collect())
            .unwrap_or_default();
        if published != expected {
            violations.push(format!(
                "{tool}: `{tag}` enum is not published at top level"
            ));
        }
        let required = schema["required"]
            .as_array()
            .is_some_and(|required| required.iter().any(|name| name == tag.as_str()));
        if !required {
            violations.push(format!("{tool}: `{tag}` is not required at top level"));
        }
    }
}

fn admits_null(schema: &Value) -> bool {
    let types = &schema["type"];
    types == "null"
        || types
            .as_array()
            .is_some_and(|types| types.iter().any(|kind| kind == "null"))
        || schema["enum"]
            .as_array()
            .is_some_and(|values| values.iter().any(Value::is_null))
        || ["anyOf", "oneOf"].iter().any(|keyword| {
            schema[*keyword]
                .as_array()
                .is_some_and(|branches| branches.iter().any(admits_null))
        })
}

fn child_schemas(schema: &serde_json::Map<String, Value>) -> Vec<&Value> {
    let mut children: Vec<&Value> = schema
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(serde_json::Map::values)
        .collect();
    for keyword in ["items", "additionalProperties", "not", "if", "then", "else"] {
        children.extend(schema.get(keyword));
    }
    for keyword in ["oneOf", "anyOf", "allOf", "prefixItems"] {
        children.extend(
            schema
                .get(keyword)
                .and_then(Value::as_array)
                .into_iter()
                .flatten(),
        );
    }
    children
}

fn assert_inline_schema(tool: &str, schema: &Value) {
    let Some(schema) = schema.as_object() else {
        return;
    };
    for keyword in ["$ref", "$defs"] {
        assert!(!schema.contains_key(keyword), "{tool}: {schema:?}");
    }
    let has_type = |keyword: &str| {
        schema.get("type").is_some_and(|value| {
            value == keyword
                || value
                    .as_array()
                    .is_some_and(|types| types.iter().any(|kind| kind == keyword))
        })
    };
    if schema.contains_key("properties") || schema.contains_key("additionalProperties") {
        assert!(has_type("object"), "{tool}: {schema:?}");
    }
    if schema.contains_key("items") || schema.contains_key("prefixItems") {
        assert!(has_type("array"), "{tool}: {schema:?}");
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for property in properties.values() {
            assert_inline_schema(tool, property);
        }
    }
    for keyword in ["items", "additionalProperties", "not", "if", "then", "else"] {
        if let Some(child) = schema.get(keyword) {
            assert_inline_schema(tool, child);
        }
    }
    for keyword in ["oneOf", "anyOf", "allOf", "prefixItems"] {
        if let Some(children) = schema.get(keyword).and_then(Value::as_array) {
            for child in children {
                assert_inline_schema(tool, child);
            }
        }
    }
}

#[test]
fn stringified_setup_and_posting_match_native_arguments() -> TestResult {
    assert_eq!(onboard_and_post(true)?, onboard_and_post(false)?);
    Ok(())
}

fn onboard_and_post(stringify: bool) -> Result<[Value; 3], Box<dyn Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("onboarding.db");
    let passfile = dir.path().join("passphrase");
    identity_ledger(&path, &passfile)?;
    let passphrase = secrecy::SecretString::from("mcp-test-passphrase");
    let db = Db::open_existing(&path, Some(&passphrase))?;
    let bookkeeper = proposal_identity(
        &db,
        "bookkeeper",
        &["ledger/read", "ledger/chart", "ledger/post"],
    )?;
    let token = bookkeeper["token"]
        .as_str()
        .ok_or("missing bookkeeper token")?;
    let mut client = identity_client(&path, &passfile, Some(token), false)?;
    let wire = |value: Value| {
        if stringify {
            Value::String(value.to_string())
        } else {
            value
        }
    };

    let profile = client.success("ledger_setup_book_initialize", &json!({
        "target":wire(json!({"company":"acme", "reference":"initialize"})),
        "settings":wire(json!({"purpose":"personal", "base_currency":"USD", "fiscal_year_start":"01-01"}))
    }))?;
    assert_eq!(profile["profile"]["company"], "acme");
    let account = client.success(
        "ledger_setup_account_add",
        &json!({
            "target":wire(json!({"company":"acme", "reference":"savings"})),
            "code":"1100", "name":" Savings ", "account_type":"asset"
        }),
    )?;
    assert_eq!(account["name"], "Savings");
    let mut post = posting("structured-sale");
    let description = r#"{"literal":"description"}"#;
    post["description"] = json!(description);
    post["debits"][0]["account"] = json!("1100");
    for field in ["debits", "credits", "meta"] {
        post[field] = wire(post[field].take());
    }
    let mut posted = client.success("txn_post", &post)?;
    assert_eq!(posted["created"], true);
    let id = posted
        .as_object_mut()
        .and_then(|post| post.remove("id"))
        .ok_or("missing transaction ID")?;
    let stored = client.success("txn_show", &json!({"company":"acme", "id":id}))?;
    let transaction = &stored[0];
    assert_eq!(transaction["description"], description);
    assert_eq!(transaction["entries"][0]["account_code"], "1100");
    assert_eq!(transaction["entries"][0]["amount"], 1250);
    assert_eq!(transaction["entries"][0]["memo"], "bank receipt");
    let metadata = transaction["metadata"].as_str().ok_or("missing metadata")?;
    assert_eq!(
        serde_json::from_str::<Value>(metadata)?,
        json!({"invoice":"one"})
    );
    Ok([profile, account, posted])
}

#[test]
fn stringified_posting_keeps_input_and_ledger_validation() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("validation.db");
    super::seed(&path)?;
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    let mut post = posting("invalid");
    for (debits, detail) in [
        ("[", "EOF"),
        ("[]", "a non-empty array"),
        ("null", "expected a JSON object or array"),
        (r#"[{"account":"1000","amount":"oops"}]"#, "invalid amount"),
        (
            r#"[{"account":"1000","amount":"1","extra":true}]"#,
            "unknown field",
        ),
    ] {
        post["debits"] = json!(debits);
        assert_parameter_rejection(&client.call("txn_post", &post)?, detail);
    }
    post["debits"] = json!(r#"[{"account":"1000","amount":"1"}]"#);
    let response = client.call("txn_post", &post)?;
    assert_eq!(response["result"]["isError"], true);
    assert_eq!(payload(&response)?["code"], "VALIDATION");
    let transactions = client.success("txn_list", &json!({"company":"acme"}))?;
    assert_eq!(transactions, json!([]));
    Ok(())
}
