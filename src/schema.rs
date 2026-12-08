//! The deliberately bounded JSON Schema subset carried by port contracts.
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;

/// Check bytecode as strictly as the compiler: unknown keywords must never be
/// silently ignored, and references must never read a file or make a request.
fn check_subset(schema: &Value, depth: usize) -> Result<()> {
    ensure!(depth <= 64, "JSON Schema nesting exceeds 64 levels");
    let fields = schema.as_object().context("a schema must be an object")?;
    let ty = fields
        .get("type")
        .and_then(Value::as_str)
        .context("schema requires a single string type")?;
    ensure!(
        ["object", "array", "string", "integer", "number", "boolean", "null"].contains(&ty),
        "unsupported JSON Schema type '{ty}'"
    );
    for (key, value) in fields {
        match key.as_str() {
            "type" | "enum" => {}
            "title" | "description" => ensure!(value.is_string(), "schema {key} must be a string"),
            "$schema" => {
                let dialect = value.as_str().context("$schema must be a string")?;
                let dialect = dialect.strip_suffix('#').unwrap_or(dialect);
                ensure!(
                    [
                        "https://json-schema.org/draft/2020-12/schema",
                        "http://json-schema.org/draft-07/schema",
                        "https://json-schema.org/draft-07/schema"
                    ]
                    .contains(&dialect),
                    "unsupported JSON Schema dialect '{dialect}'"
                );
            }
            "properties" if ty == "object" => {
                for (name, child) in value.as_object().context("properties must be an object")? {
                    check_subset(child, depth + 1).with_context(|| format!("property {name:?}"))?;
                }
            }
            "required" if ty == "object" => {
                let entries = value.as_array().context("required must be an array")?;
                let mut names = std::collections::BTreeSet::new();
                for entry in entries {
                    let name = entry.as_str().context("required entries must be strings")?;
                    ensure!(names.insert(name), "duplicate required property {name:?}");
                }
            }
            "additionalProperties" if ty == "object" => {
                ensure!(value.is_boolean(), "additionalProperties must be a boolean")
            }
            "items" if ty == "array" => check_subset(value, depth + 1).context("array items")?,
            _ => bail!("unsupported JSON Schema keyword '{key}' for type '{ty}'"),
        }
    }
    if let Some(values) = fields.get("enum") {
        let values = values.as_array().context("enum must be an array")?;
        ensure!(!values.is_empty(), "enum must not be empty");
        for (index, value) in values.iter().enumerate() {
            ensure!(
                !values[..index].contains(value),
                "duplicate JSON Schema enum value {value}"
            );
        }
    }
    Ok(())
}

pub fn compile(source: &str) -> Result<jsonschema::Validator> {
    let schema: Value = serde_json::from_str(source).context("invalid embedded JSON Schema")?;
    check_subset(&schema, 0)?;
    // The supported keywords have the same meaning in draft 7 and 2020-12.
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&schema)
        .map_err(|error| anyhow::anyhow!("invalid JSON Schema: {error}"))
}

pub fn validate(source: &str, value: &Value) -> Result<()> {
    compile(source)?.validate(value).map_err(|error| {
        anyhow::anyhow!(
            "JSON Schema validation failed at {}: {error}",
            error.instance_path()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_objects_arrays_required_and_closed_objects() {
        let schema = json!({"type":"object","required":["items"],"additionalProperties":false,"properties":{
            "items":{"type":"array","items":{"type":"object","required":["title","kind"],"properties":{
                "title":{"type":"string"},"kind":{"type":"string","enum":["paper","release"]},"score":{"type":"number"}
            }}}
        }}).to_string();
        for value in [
            json!({"items":[]}),
            json!({"items":[{"title":"雪","kind":"paper","score":1.5,"extra":true}]}),
        ] {
            validate(&schema, &value).unwrap();
        }
        for value in [
            json!({}),
            json!({"items":{},"extra":1}),
            json!({"items":[{"title":"x"}]}),
            json!({"items":[{"title":42,"kind":"paper"}]}),
            json!({"items":[{"title":"x","kind":"other"}]}),
        ] {
            assert!(validate(&schema, &value).is_err(), "{value}");
        }
    }

    #[test]
    fn primitives_numeric_enums_and_json_values_not_encoded_strings() {
        for (schema, valid, invalid) in [
            (
                json!({"type":"integer","enum":[1,2]}),
                json!(1.0),
                json!(1.5),
            ),
            (json!({"type":"number"}), json!(2.5), json!("2.5")),
            (json!({"type":"boolean"}), json!(false), json!(0)),
            (json!({"type":"null"}), Value::Null, json!("null")),
            (json!({"type":"string"}), json!(""), Value::Null),
            (json!({"type":"array"}), json!([1, "x", null]), json!("[]")),
            (
                json!({"type":"object","required":["x"]}),
                json!({"x":null}),
                json!("{\"x\":null}"),
            ),
        ] {
            validate(&schema.to_string(), &valid).unwrap();
            assert!(validate(&schema.to_string(), &invalid).is_err());
        }
    }

    #[test]
    fn unsupported_keywords_and_bad_schemas_fail_closed() {
        for schema in [
            json!({"type":"object","properties":{"x":{"type":"string","minLength":1}}}),
            json!({"type":"array","maxItems":5}),
            json!({"type":"string","$ref":"file:///etc/passwd"}),
            json!({"type":"string","$schema":"https://example.com/schema"}),
            json!({"type":["string","null"]}),
            json!({"type":"object","required":[1]}),
            json!({"type":"object","required":["x","x"]}),
            json!({"type":"string","enum":[]}),
            json!({"type":"string","enum":["x","x"]}),
            json!({"type":"object","additionalProperties":{}}),
        ] {
            assert!(compile(&schema.to_string()).is_err(), "{schema}");
        }
    }
}
