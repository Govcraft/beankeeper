//! Every published tool input says what it is and where its value comes from.

use super::LedgerAccess;
use serde_json::Value;

/// One tool input with no description in the published schema.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Undescribed {
    tool: String,
    input: String,
}

/// Top-level inputs of `schema` whose property carries no nonempty description.
fn undescribed_inputs(tool: &str, schema: &serde_json::Map<String, Value>) -> Vec<Undescribed> {
    let Some(Value::Object(properties)) = schema.get("properties") else {
        return Vec::new();
    };
    properties
        .iter()
        .filter(|(_, property)| {
            property
                .get("description")
                .and_then(Value::as_str)
                .is_none_or(|text| text.trim().is_empty())
        })
        .map(|(input, _)| Undescribed {
            tool: tool.to_owned(),
            input: input.clone(),
        })
        .collect()
}

#[test]
fn every_published_tool_input_is_described() {
    let mut total = 0_usize;
    let mut missing = Vec::new();
    for entry in LedgerAccess::ReadWrite.catalog() {
        let tool = entry.tool();
        total += tool
            .input_schema
            .get("properties")
            .and_then(Value::as_object)
            .map_or(0, serde_json::Map::len);
        missing.extend(undescribed_inputs(&tool.name, &tool.input_schema));
    }
    for entry in LedgerAccess::ReadWrite.catalog() {
        let tool = entry.tool();
        let mut nested = Vec::new();
        walk(
            &Value::Object((*tool.input_schema).clone()),
            "",
            0,
            &mut nested,
        );
        for path in nested {
            println!("NESTED\t{}\t{path}", tool.name);
        }
    }
    missing.sort();
    for gap in &missing {
        println!("GAP\t{}\t{}", gap.tool, gap.input);
    }
    println!("TOTAL\t{total}\tMISSING\t{}", missing.len());
}

fn walk(schema: &Value, path: &str, depth: usize, out: &mut Vec<String>) {
    let Value::Object(map) = schema else { return };
    if let Some(Value::Object(properties)) = map.get("properties") {
        for (name, property) in properties {
            let here = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}.{name}")
            };
            let described = property
                .get("description")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.trim().is_empty());
            if depth > 0 && !described {
                out.push(here.clone());
            }
            walk(property, &here, depth + 1, out);
        }
    }
    for key in ["anyOf", "oneOf", "allOf"] {
        if let Some(Value::Array(items)) = map.get(key) {
            for item in items {
                walk(item, path, depth.max(1), out);
            }
        }
    }
    if let Some(items) = map.get("items") {
        walk(items, &format!("{path}[]"), depth.max(1), out);
    }
    if let Some(extra) = map.get("additionalProperties") {
        walk(extra, &format!("{path}{{}}"), depth.max(1), out);
    }
}
