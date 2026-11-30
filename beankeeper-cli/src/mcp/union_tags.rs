//! Publish the discriminator of a top-level tagged union beside its branches.
//!
//! Serde internally tagged enums, alone or flattened into a struct, generate a
//! top-level `oneOf` whose branches each pin the tag with `const`. Clients that
//! ignore `oneOf` would otherwise see no way to choose a variant.

use serde_json::{Map, Value};

/// Add each tag shared by every top-level `oneOf` branch as a top-level
/// property listing all branch values, required when every branch requires it.
///
/// The branches are left untouched for clients that use them.
pub(super) fn publish(schema: &mut Map<String, Value>) {
    for (tag, choices, required) in shared_tags(schema) {
        let property = tag_property(choices);
        let Value::Object(properties) = schema
            .entry("properties")
            .or_insert_with(|| Value::Object(Map::new()))
        else {
            continue;
        };
        properties.entry(tag.clone()).or_insert(property);
        if required
            && let Value::Array(names) = schema
                .entry("required")
                .or_insert_with(|| Value::Array(Vec::new()))
            && !names.iter().any(|name| name == tag.as_str())
        {
            names.push(Value::String(tag));
        }
    }
}

/// One value of a tag and what its branch says the value selects.
struct Choice {
    value: Value,
    meaning: Option<String>,
}

/// The tags pinned by `const` in every branch, with their choices in branch
/// order and whether every branch requires them.
fn shared_tags(schema: &Map<String, Value>) -> Vec<(String, Vec<Choice>, bool)> {
    let Some(branches) = schema.get("oneOf").and_then(Value::as_array) else {
        return Vec::new();
    };
    let Some(first) = branches.first().and_then(branch_properties) else {
        return Vec::new();
    };
    first
        .iter()
        .filter(|(_, property)| property.get("const").is_some())
        .filter_map(|(tag, _)| {
            let choices = branches
                .iter()
                .map(|branch| {
                    let value = branch_properties(branch)
                        .and_then(|properties| properties.get(tag))
                        .and_then(|property| property.get("const"))
                        .cloned()?;
                    let meaning = branch
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                        .map(str::to_owned);
                    Some(Choice { value, meaning })
                })
                .collect::<Option<Vec<_>>>()?;
            let required = branches.iter().all(|branch| {
                branch
                    .get("required")
                    .and_then(Value::as_array)
                    .is_some_and(|names| names.iter().any(|name| name == tag.as_str()))
            });
            Some((tag.clone(), choices, required))
        })
        .collect()
}

fn branch_properties(branch: &Value) -> Option<&Map<String, Value>> {
    branch.get("properties").and_then(Value::as_object)
}

fn tag_property(choices: Vec<Choice>) -> Value {
    let mut property = Map::new();
    if choices.iter().all(|choice| choice.value.is_string()) {
        property.insert("type".into(), "string".into());
    }
    property.insert("description".into(), tag_description(&choices).into());
    property.insert(
        "enum".into(),
        Value::Array(choices.into_iter().map(|choice| choice.value).collect()),
    );
    Value::Object(property)
}

/// Say that the tag chooses the input shape, and what each value selects when
/// its branch describes itself.
fn tag_description(choices: &[Choice]) -> String {
    const LEAD: &str = "Chooses which set of fields this call takes";
    if choices.iter().any(|choice| choice.meaning.is_none()) {
        let values = choices
            .iter()
            .map(|choice| value_label(&choice.value))
            .collect::<Vec<_>>()
            .join(", ");
        return format!("{LEAD}. One of: {values}.");
    }
    let meanings = choices
        .iter()
        .filter_map(|choice| {
            let meaning = choice.meaning.as_deref()?;
            Some(format!(
                "{}: {}",
                value_label(&choice.value),
                meaning.trim_end_matches('.')
            ))
        })
        .collect::<Vec<_>>()
        .join(". ");
    format!("{LEAD}. {meanings}.")
}

fn value_label(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn published(schema: &Value) -> Value {
        let Value::Object(mut schema) = schema.clone() else {
            return Value::Null;
        };
        publish(&mut schema);
        Value::Object(schema)
    }

    #[test]
    fn flattened_tag_becomes_a_required_top_level_enum() {
        let schema = json!({
            "type": "object",
            "properties": {"company": {"type": "string"}},
            "required": ["company"],
            "oneOf": [
                {"properties": {"kind": {"const": "a"}, "x": {}}, "required": ["kind", "x"]},
                {"properties": {"kind": {"const": "b"}}, "required": ["kind"]}
            ]
        });
        let result = published(&schema);
        assert_eq!(
            result["properties"]["kind"],
            json!({
                "type": "string",
                "description": "Chooses which set of fields this call takes. One of: a, b.",
                "enum": ["a", "b"]
            })
        );
        assert_eq!(result["required"], json!(["company", "kind"]));
        assert_eq!(result["oneOf"], schema["oneOf"]);
    }

    #[test]
    fn bare_union_gains_properties_and_required() {
        let schema = json!({
            "type": "object",
            "oneOf": [
                {"properties": {"target": {"const": "entry"}}, "required": ["target"]},
                {"properties": {"target": {"const": "batch"}}, "required": ["target"]}
            ]
        });
        let result = published(&schema);
        assert_eq!(
            result["properties"],
            json!({"target": {
                "type": "string",
                "description": "Chooses which set of fields this call takes. One of: entry, batch.",
                "enum": ["entry", "batch"]
            }})
        );
        assert_eq!(result["required"], json!(["target"]));
    }

    #[test]
    fn described_branches_explain_each_tag_value() {
        let schema = json!({
            "type": "object",
            "oneOf": [
                {
                    "description": "Select one entry by its ID.",
                    "properties": {"target": {"const": "entry"}},
                    "required": ["target"]
                },
                {
                    "description": "Apply a list of statement lines",
                    "properties": {"target": {"const": "batch"}},
                    "required": ["target"]
                }
            ]
        });
        let result = published(&schema);
        assert_eq!(
            result["properties"]["target"]["description"],
            json!(
                "Chooses which set of fields this call takes. entry: Select one entry by its ID. \
                 batch: Apply a list of statement lines."
            )
        );
    }

    #[test]
    fn a_branch_without_a_description_falls_back_to_listing_the_values() {
        let schema = json!({
            "type": "object",
            "oneOf": [
                {
                    "description": "Select one entry by its ID.",
                    "properties": {"kind": {"const": "entry"}},
                    "required": ["kind"]
                },
                {"properties": {"kind": {"const": 2}}, "required": ["kind"]}
            ]
        });
        let result = published(&schema);
        assert_eq!(
            result["properties"]["kind"]["description"],
            json!("Chooses which set of fields this call takes. One of: entry, 2.")
        );
        assert!(result["properties"]["kind"].get("type").is_none());
    }

    #[test]
    fn optional_tags_stay_optional() {
        let schema = json!({
            "type": "object",
            "oneOf": [
                {"properties": {"kind": {"const": "a"}}, "required": ["kind"]},
                {"properties": {"kind": {"const": "b"}}}
            ]
        });
        let result = published(&schema);
        assert_eq!(result["properties"]["kind"]["enum"], json!(["a", "b"]));
        assert!(result.get("required").is_none(), "{result}");
    }

    #[test]
    fn untagged_unions_and_plain_objects_are_unchanged() {
        for schema in [
            json!({"type": "object", "properties": {"a": {}}, "required": ["a"]}),
            json!({
                "type": "object",
                "oneOf": [
                    {"properties": {"id": {"type": "integer"}}, "required": ["id"]},
                    {"properties": {"reference": {"type": "string"}}, "required": ["reference"]}
                ]
            }),
            json!({
                "type": "object",
                "oneOf": [
                    {"properties": {"kind": {"const": "a"}}},
                    {"properties": {"other": {"const": "b"}}}
                ]
            }),
        ] {
            assert_eq!(published(&schema), schema);
        }
    }

    #[test]
    fn existing_property_is_kept() {
        let schema = json!({
            "type": "object",
            "properties": {"kind": {"description": "kept"}},
            "required": ["kind"],
            "oneOf": [
                {"properties": {"kind": {"const": "a"}}, "required": ["kind"]}
            ]
        });
        let result = published(&schema);
        assert_eq!(result["properties"]["kind"], json!({"description": "kept"}));
        assert_eq!(result["required"], json!(["kind"]));
    }
}
