//! Every published tool input says what it is and where its value comes from.
//!
//! An agent fills a tool call from the published schema alone, so each input
//! property, at the top level and inside objects and lists, carries a
//! `description`. A new input without one fails here.

use super::{DemoLedgerTool, LedgerAccess, host::HostToolHandler};
use serde_json::{Map, Value};
use std::{collections::BTreeSet, path::PathBuf};

/// Inputs published without a description, as `(tool, path)`.
///
/// Add an input here only when its name and schema leave nothing to say. An
/// ID, revision, token, digest, date, amount or account always needs its
/// source, format or default described instead.
const SELF_EVIDENT: &[(&str, &str)] = &[];

/// One input property of one tool, addressed by its path inside the schema.
type Input = (String, String);

/// Paths of the properties in `schema` that have no description.
///
/// A property pinned by `const` is the tag of one union branch: the branch
/// and the top-level tag describe the choice, so the tag itself is exempt.
fn undescribed(schema: &Value) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    collect(schema, "", &mut found);
    found
}

fn collect(schema: &Value, path: &str, found: &mut BTreeSet<String>) {
    let Some(object) = schema.as_object() else {
        return;
    };
    for (name, property) in properties(object) {
        let here = join(path, name);
        if !is_described(property) && property.get("const").is_none() {
            found.insert(here.clone());
        }
        collect(property, &here, found);
    }
    for keyword in ["anyOf", "oneOf", "allOf"] {
        for branch in object
            .get(keyword)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            collect(branch, path, found);
        }
    }
    if let Some(items) = object.get("items") {
        collect(items, &format!("{path}[]"), found);
    }
    if let Some(values) = object.get("additionalProperties") {
        collect(values, &format!("{path}{{}}"), found);
    }
}

fn properties(object: &Map<String, Value>) -> impl Iterator<Item = (&String, &Value)> {
    object
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
}

fn is_described(property: &Value) -> bool {
    property
        .get("description")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

/// Every undescribed input of every ledger tool an owner connection publishes,
/// and of the host tools composed beside them.
fn published_gaps() -> BTreeSet<Input> {
    let ledger = LedgerAccess::ReadWrite
        .catalog()
        .iter()
        .map(|entry| entry.tool().clone())
        .collect::<Vec<_>>();
    let host = DemoLedgerTool::new(PathBuf::new(), None)
        .tools()
        .into_iter()
        .map(|entry| entry.tool);
    ledger
        .into_iter()
        .chain(host)
        .flat_map(|tool| {
            let name = tool.name.to_string();
            undescribed(&Value::Object((*tool.input_schema).clone()))
                .into_iter()
                .map(move |path| (name.clone(), path))
        })
        .collect()
}

fn allowed() -> BTreeSet<Input> {
    SELF_EVIDENT
        .iter()
        .map(|(tool, path)| ((*tool).to_owned(), (*path).to_owned()))
        .collect()
}

fn listing(inputs: &BTreeSet<Input>) -> String {
    inputs
        .iter()
        .map(|(tool, path)| format!("  {tool}: {path}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_published_tool_input_is_described() {
    let missing: BTreeSet<Input> = published_gaps().difference(&allowed()).cloned().collect();
    assert!(
        missing.is_empty(),
        "{} published tool inputs have no description. Add a doc comment (or \
         #[schemars(description = \"...\")] on a clap type) saying what the value is, where \
         it comes from and its default:\n{}",
        missing.len(),
        listing(&missing)
    );
}

#[test]
fn the_self_evident_list_names_only_inputs_that_are_still_undescribed() {
    let stale: BTreeSet<Input> = allowed().difference(&published_gaps()).cloned().collect();
    assert!(
        stale.is_empty(),
        "remove these entries from SELF_EVIDENT; the input is described or no longer published:\n{}",
        listing(&stale)
    );
}

#[test]
fn nested_objects_lists_maps_and_union_branches_are_walked() {
    let schema = serde_json::json!({
        "type": "object",
        "properties": {
            "company": {"type": "string", "description": "Company slug."},
            "blank": {"type": "string", "description": "  "},
            "terms": {
                "type": "object",
                "description": "Draft terms.",
                "properties": {
                    "lines": {
                        "type": "array",
                        "items": {"type": "object", "properties": {"account": {"type": "string"}}}
                    },
                    "tags": {
                        "type": "object",
                        "description": "Labels.",
                        "additionalProperties": {
                            "type": "object",
                            "properties": {"note": {"type": "string"}}
                        }
                    }
                }
            }
        },
        "oneOf": [
            {"properties": {"kind": {"const": "a"}, "from": {"type": "string"}}},
            {"properties": {"kind": {"const": "b"}}}
        ]
    });
    let expected: BTreeSet<String> = [
        "blank",
        "from",
        "terms.lines",
        "terms.lines[].account",
        "terms.tags{}.note",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    assert_eq!(undescribed(&schema), expected);
}
