//! The deliberately bounded JSON Schema subset carried by port contracts.
use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;

/// Check bytecode as strictly as the compiler: unknown keywords must never be
/// silently ignored, and references must never read a file or make a request.
fn check_subset(schema: &Value, root: &Value, depth: usize) -> Result<()> {
    ensure!(depth <= 64, "JSON Schema nesting exceeds 64 levels");
    let fields = schema.as_object().context("a schema must be an object")?;
    let ty = fields.get("type").and_then(Value::as_str);
    if let Some(kind) = fields.get("type") {
        ensure!(
            kind.as_str().is_some_and(|ty| [
                "object", "array", "string", "integer", "number", "boolean", "null"
            ]
            .contains(&ty)),
            "unsupported JSON Schema type {kind}"
        );
    }
    for (key, value) in fields {
        match key.as_str() {
            "type" | "enum" | "const" | "default" => {}
            "$defs" => {
                for child in value
                    .as_object()
                    .context("$defs must be an object")?
                    .values()
                {
                    check_subset(child, root, depth + 1)?;
                }
            }
            "$ref" => {
                let reference = value.as_str().context("$ref must be a string")?;
                let name = reference
                    .strip_prefix("#/$defs/")
                    .context("only local #/$defs/ references are supported")?;
                ensure!(
                    !name.contains(['/', '%'])
                        && !name.replace("~0", "").replace("~1", "").contains('~'),
                    "invalid local definition reference {reference:?}"
                );
                ensure!(
                    root.pointer(&reference[1..]).is_some(),
                    "unresolved local definition reference {reference:?}"
                );
            }
            "anyOf" => {
                let choices = value.as_array().context("anyOf must be an array")?;
                ensure!(!choices.is_empty(), "anyOf must not be empty");
                for child in choices {
                    check_subset(child, root, depth + 1)?;
                }
            }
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
            "properties" if ty == Some("object") => {
                for (name, child) in value.as_object().context("properties must be an object")? {
                    check_subset(child, root, depth + 1)
                        .with_context(|| format!("property {name:?}"))?;
                }
            }
            "required" if ty == Some("object") => {
                let entries = value.as_array().context("required must be an array")?;
                let mut names = std::collections::BTreeSet::new();
                for entry in entries {
                    let name = entry.as_str().context("required entries must be strings")?;
                    ensure!(names.insert(name), "duplicate required property {name:?}");
                }
            }
            "additionalProperties" if ty == Some("object") => {
                if !value.is_boolean() {
                    check_subset(value, root, depth + 1).context("additionalProperties")?;
                }
            }
            "items" if ty == Some("array") => {
                check_subset(value, root, depth + 1).context("array items")?
            }
            "minItems" | "maxItems" | "uniqueItems" if ty == Some("array") => {}
            "minLength" | "maxLength" | "pattern" if ty == Some("string") => {}
            "minProperties" | "maxProperties" if ty == Some("object") => {}
            "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" | "multipleOf"
                if matches!(ty, Some("integer" | "number")) => {}

            _ => bail!("unsupported JSON Schema keyword '{key}' for type {ty:?}"),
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
    check_subset(&schema, &schema, 0)?;
    // The supported keywords have the same meaning in draft 7 and 2020-12.
    jsonschema::options()
        .with_draft(jsonschema::Draft::Draft202012)
        .build(&schema)
        .map_err(|error| anyhow::anyhow!("invalid JSON Schema: {error}"))
}

pub fn validate(source: &str, value: &Value) -> Result<()> {
    compile(source)?.validate(value).map_err(|error| {
        let path = error.instance_path().to_string();
        let location = if path.is_empty() { "<root>" } else { &path };
        anyhow::anyhow!("JSON Schema validation failed at {location}: {error}")
    })
}

/// Preserve local reference targets when a contract is nested in a tool schema.
/// Only schema nodes are visited; defaults, enums and constants are user data.
pub(crate) fn relocate(schema: &mut Value, prefix: &str) {
    let Some(fields) = schema.as_object_mut() else {
        return;
    };
    fields.remove("$schema");
    if let Some(reference) = fields.get_mut("$ref") {
        if let Some(fragment) = reference.as_str().and_then(|s| s.strip_prefix('#')) {
            *reference = Value::String(format!("#{prefix}{fragment}"));
        }
    }
    for key in ["properties", "$defs"] {
        if let Some(children) = fields.get_mut(key).and_then(Value::as_object_mut) {
            for child in children.values_mut() {
                relocate(child, prefix);
            }
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = fields.get_mut(key) {
            relocate(child, prefix);
        }
    }
    if let Some(choices) = fields.get_mut("anyOf").and_then(Value::as_array_mut) {
        for child in choices {
            relocate(child, prefix);
        }
    }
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
    fn bounded_briefings_validate_recursively_and_report_the_bad_path() {
        let schema = include_str!("../tests/topology/src/schemas/briefing.json");
        let item = |title: &str| json!({"title":title,"score":0.5});
        let five: Vec<_> = (0..5).map(|i| item(&i.to_string())).collect();
        validate(schema, &json!(five)).unwrap();
        for value in [
            json!([]),
            json!([item("same"), item("same")]),
            json!((0..6).map(|i| item(&i.to_string())).collect::<Vec<_>>()),
            json!([{"title":"","score":0.5}]),
            json!([{"title":"   ","score":0.5}]),
            json!([{"title":"x".repeat(81),"score":0.5}]),
            json!([{"title":"News","score":1.1}]),
            json!([{"title":"News","score":-0.1}]),
            json!([{"title":"News"}]),
            json!([{"title":"News","score":0.5,"extra":true}]),
        ] {
            assert!(validate(schema, &value).is_err(), "{value}");
        }
        assert!(validate(schema, &json!([]))
            .unwrap_err()
            .to_string()
            .contains("<root>"));
        let error = validate(schema, &json!([{"title":"News","score":2}])).unwrap_err();
        assert!(error.to_string().contains("/0/score"), "{error}");
    }

    #[test]
    fn constraint_boundaries_follow_json_schema_semantics() {
        for (schema, valid, invalid) in [
            (
                json!({"type":"string","minLength":2,"maxLength":2}),
                json!("é🦀"),
                json!("é"),
            ),
            (
                json!({"type":"string","enum":["go","stop"],"minLength":3}),
                json!("stop"),
                json!("go"),
            ),
            (
                json!({"type":"string","pattern":"cat"}),
                json!("a cat sleeps"),
                json!("dog"),
            ),
            (
                json!({"type":"number","minimum":-1,"maximum":1}),
                json!(-1),
                json!(1.01),
            ),
            (
                json!({"type":"number","exclusiveMinimum":0,"exclusiveMaximum":1}),
                json!(0.5),
                json!(0),
            ),
            (
                json!({"type":"number","exclusiveMaximum":1}),
                json!(0.99),
                json!(1),
            ),
            (
                json!({"type":"number","multipleOf":0.25}),
                json!(0.5),
                json!(0.3),
            ),
            (
                json!({"type":"integer","minimum":0,"maximum":5,"multipleOf":2}),
                json!(4),
                json!(3),
            ),
            (
                json!({"type":"object","minProperties":1,"maxProperties":1}),
                json!({"x":1}),
                json!({}),
            ),
            (
                json!({"type":"object","maxProperties":1}),
                json!({}),
                json!({"x":1,"y":2}),
            ),
            (
                json!({"type":"array","maxItems":5.0}),
                json!([1, 2, 3, 4, 5]),
                json!([1, 2, 3, 4, 5, 6]),
            ),
            (json!({"type":"array","maxItems":0}), json!([]), json!([1])),
            (
                json!({"type":"array","uniqueItems":true}),
                json!([1, 2]),
                json!([1, 1.0]),
            ),
        ] {
            let source = schema.to_string();
            validate(&source, &valid).unwrap();
            assert!(validate(&source, &invalid).is_err(), "{schema}: {invalid}");
        }
    }

    #[test]
    fn malformed_constraints_fail_admission_and_unsatisfiable_ones_reject_values() {
        for schema in [
            json!({"type":"array","minItems":-1}),
            json!({"type":"array","maxItems":1.5}),
            json!({"type":"array","uniqueItems":"yes"}),
            json!({"type":"string","minLength":true}),
            json!({"type":"string","pattern":"["}),
            json!({"type":"string","pattern":1}),
            json!({"type":"number","minimum":"0"}),
            json!({"type":"number","exclusiveMinimum":true}),
            json!({"type":"number","multipleOf":0}),
            json!({"type":"number","multipleOf":-1}),
            json!({"type":"object","maxProperties":-1}),
            json!({"type":"string","maxItems":5}),
        ] {
            assert!(compile(&schema.to_string()).is_err(), "{schema}");
        }
        let impossible = r#"{"type":"array","minItems":2,"maxItems":1}"#;
        compile(impossible).unwrap();
        assert!(validate(impossible, &json!([])).is_err());
        assert!(validate(impossible, &json!([1, 2])).is_err());
    }

    #[test]
    fn pydantic_exports_validate_without_python_or_schema_rewriting() {
        let cases: Value =
            serde_json::from_str(include_str!("../tests/topology/src/schemas/pydantic.json"))
                .unwrap();
        for case in cases["fixtures"].as_array().unwrap() {
            let source = case["schema"].to_string();
            compile(&source).unwrap_or_else(|e| panic!("{}: {e}", case["name"]));
            for sample in case["samples"].as_array().unwrap() {
                assert_eq!(
                    validate(&source, &sample["value"]).is_ok(),
                    sample["valid"].as_bool().unwrap(),
                    "{}: {sample}",
                    case["name"]
                );
            }
        }
    }

    #[test]
    fn defaults_are_annotations_and_never_fill_or_coerce_values() {
        let schema = r#"{"type":"object","properties":{"count":{"type":"integer","default":3}}}"#;
        let value = json!({});
        validate(schema, &value).unwrap();
        assert_eq!(value, json!({}));
        assert!(validate(schema, &json!({"count":"3"})).is_err());
        // Annotation data is not a schema to traverse or fetch.
        compile(r#"{"default":{"$ref":"https://example.com/data"}}"#).unwrap();
    }

    #[test]
    fn references_are_checked_without_fetching_or_following_annotations() {
        for schema in [
            json!({"$ref":"https://example.com/schema"}),
            json!({"$ref":"file:///etc/passwd"}),
            json!({"$ref":"other.json#/$defs/T"}),
            json!({"$ref":"#/$defs/Missing","$defs":{}}),
            json!({"$ref":"#/default","default":{"$ref":"https://example.com/schema"}}),
            json!({"$defs":{"Unused":{"type":"string","format":"email"}}}),
            json!({"$defs":{"T":{"type":"string"}},"$ref":"#/$defs/T/nope"}),
            json!({"$defs":{"T":{"type":"string"}},"$ref":"#/$defs/%54"}),
            json!({"$defs":{"T":{"type":"string"}},"$ref":"#/$defs/T~2"}),
            json!({"anyOf":[]}),
            json!({"anyOf":[42]}),
            json!({"$defs":[]}),
        ] {
            assert!(compile(&schema.to_string()).is_err(), "{schema}");
        }
        let escaped = r##"{"$defs":{"a/b~c":{"type":"string"}},"$ref":"#/$defs/a~1b~0c"}"##;
        validate(escaped, &json!("ok")).unwrap();
        assert!(validate(escaped, &json!(2)).is_err());
    }

    #[test]
    fn integer_literals_remain_exact_beyond_u64() {
        let bound = "18446744073709551617";
        let source = format!(r#"{{"type":"integer","const":{bound}}}"#);
        let valid: Value = serde_json::from_str(bound).unwrap();
        let invalid: Value = serde_json::from_str("18446744073709551618").unwrap();
        validate(&source, &valid).unwrap();
        assert!(validate(&source, &invalid).is_err());
        assert_eq!(valid.to_string(), bound);
    }

    #[test]
    fn numeric_constraints_do_not_round_large_integers_or_decimal_text() {
        let schema = r#"{"type":"integer","maximum":18446744073709551617}"#;
        validate(
            schema,
            &serde_json::from_str("18446744073709551617").unwrap(),
        )
        .unwrap();
        assert!(validate(
            schema,
            &serde_json::from_str("18446744073709551618").unwrap()
        )
        .is_err());
        let decimal = r#"{"type":"number","multipleOf":0.1}"#;
        validate(decimal, &serde_json::from_str("0.3").unwrap()).unwrap();
        assert!(validate(
            decimal,
            &serde_json::from_str("0.30000000000000000001").unwrap()
        )
        .is_err());
    }

    #[test]
    fn unsupported_keywords_and_bad_schemas_fail_closed() {
        for schema in [
            json!({"type":"object","properties":{"x":{"type":"string","format":"email"}}}),
            json!({"type":"array","contains":{"type":"number"}}),
            json!({"type":"string","$ref":"file:///etc/passwd"}),
            json!({"type":"string","$schema":"https://example.com/schema"}),
            json!({"type":["string","null"]}),
            json!({"type":"object","required":[1]}),
            json!({"type":"object","required":["x","x"]}),
            json!({"type":"string","enum":[]}),
            json!({"type":"string","enum":["x","x"]}),
            json!({"type":"object","additionalProperties":42}),
        ] {
            assert!(compile(&schema.to_string()).is_err(), "{schema}");
        }
    }
}
