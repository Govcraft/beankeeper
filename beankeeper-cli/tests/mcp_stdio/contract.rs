use super::{Client, TestResult, bk, tempdir};
use assert_cmd::prelude::*;
use beankeeper_cli::{error::ErrorCode, mcp::LedgerAccess};
use schemars::{Schema, transform::transform_subschemas};
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, env, fs, path::Path};

const UPDATE: &str =
    "BK_UPDATE_MCP_GOLDEN=1 cargo test -p beankeeper-cli --test mcp_stdio mcp_contract";

#[test]
fn mcp_contract() -> TestResult {
    let dir = tempdir()?;
    let path = dir.path().join("contract.db");
    bk(&path)?.arg("init").assert().success();
    let mut command = bk(&path)?;
    command.args(["mcp", "serve"]);
    let mut client = Client::spawn(command)?;
    client.initialize()?;
    let listed = client.request("tools/list", &json!({}))?;
    let result = &listed["result"];
    assert!(
        result["nextCursor"].is_null(),
        "collect all pages of tools/list"
    );
    let tools = result["tools"]
        .as_array()
        .ok_or("missing tools/list result")?;
    let mut local = Map::new();
    for tool in tools {
        let name = tool["name"].as_str().ok_or("missing MCP tool name")?;
        assert!(
            local
                .insert(name.into(), input_schema(tool["inputSchema"].clone())?)
                .is_none(),
            "tools/list returned {name} twice"
        );
    }

    let mut inline_only = Map::new();
    let mut local_only: BTreeSet<_> = local.keys().map(String::as_str).collect();
    for tool in LedgerAccess::ReadWrite.tools() {
        let name = tool.name.as_ref();
        local_only.remove(name);
        let schema = input_schema(tool.schema_as_json_value())?;
        if local.get(name) != Some(&schema) {
            inline_only.insert(tool.name.into_owned(), schema);
        }
    }
    inline_only.extend(
        local_only
            .into_iter()
            .map(|name| (name.into(), Value::Null)),
    );

    let mut contract = json!({
        "errorCodes": named_error_codes(),
        "inlineOnlyInputSchemas": inline_only,
        "tools": local,
    });
    contract.sort_all_objects();
    let actual = serde_json::to_string_pretty(&contract)? + "\n";
    let golden = Path::new(env!("CARGO_MANIFEST_DIR")).join("../docs/mcp/tools.v1.json");
    if env::var("BK_UPDATE_MCP_GOLDEN").as_deref() == Ok("1") {
        fs::write(&golden, actual)?;
        return Ok(());
    }

    let expected = fs::read_to_string(&golden).map_err(|error| {
        format!(
            "Could not read {} ({error}). Regenerate the MCP golden with {UPDATE}",
            golden.display()
        )
    })?;
    if expected.replace("\r\n", "\n") != actual {
        let line = expected
            .lines()
            .zip(actual.lines())
            .take_while(|(expected, actual)| expected == actual)
            .count()
            + 1;
        panic!(
            "The MCP tools/list contract differs from docs/mcp/tools.v1.json starting at line {line}.\n\
             Schema changes are breaking changes for agents and must be called out in CHANGELOG.md.\n\
             To accept an intentional change, run {UPDATE} and review git diff -- docs/mcp/tools.v1.json."
        );
    }
    Ok(())
}

fn input_schema(value: Value) -> Result<Value, serde_json::Error> {
    let mut schema = Schema::try_from(value)?;
    strip_descriptions(&mut schema);
    Ok(schema.into())
}

fn strip_descriptions(schema: &mut Schema) {
    if let Some(object) = schema.as_object_mut() {
        object.remove("description");
    }
    transform_subschemas(&mut strip_descriptions, schema);
}

fn named_error_codes() -> Vec<ErrorCode> {
    // Keep the variant list exhaustive while using the same wire spelling as
    // both MCP tool errors and the named errors returned by the HTTP server.
    macro_rules! codes {
        ($($variant:ident),+ $(,)?) => {{
            const _: fn(ErrorCode) = |code| {
                let ($(ErrorCode::$variant)|+) = code;
            };
            [$(ErrorCode::$variant),+]
        }};
    }
    let mut codes = codes![
        Usage,
        Unauthorized,
        Forbidden,
        LedgerWriteDenied,
        Validation,
        FuturePeriodCutoff,
        ReferenceConflict,
        FxInvalid,
        FxRateMissing,
        DuplicateAccountName,
        RecategorizeBlocked,
        AmbiguousEntry,
        BatchLimitExceeded,
        SelectionChanged,
        RuleStatementAccount,
        StatementDiscrepancy,
        StatementFile,
        UndoUnsupported,
        UndoOwnerOnly,
        UndoIneligible,
        Database,
        SchemaMismatch,
        NotFound,
        Unimplemented,
        Io,
        General,
    ];
    codes.sort_unstable_by_key(|code| code.as_str());
    codes.to_vec()
}

#[test]
fn schema_snapshot_omits_prose_and_keeps_description_fields() -> TestResult {
    let schema = json!({
        "description": "Tool input",
        "properties": {
            "description": {"type": "string", "description": "Property help"},
            "lines": {"items": {"oneOf": [{"const": {"description": "literal"}, "description": "Branch help"}]}}
        }
    });
    assert_eq!(
        input_schema(schema)?,
        json!({
            "properties": {
                "description": {"type": "string"},
                "lines": {"items": {"oneOf": [{"const": {"description": "literal"}}]}}
            }
        })
    );
    Ok(())
}
