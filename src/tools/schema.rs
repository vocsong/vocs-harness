//! Checks tool input against the tool's JSON schema.
//!
//! Tool input arrives unchecked, because it is streamed as the model writes it. This covers the
//! parts of JSON Schema that tools use; unknown keywords are ignored.

use serde_json::{Map, Value};

const MAX_DEPTH: usize = 64;

/// Repairs input that is right except for how it is written: numbers, booleans, lists and objects
/// inside strings, and `null` for a field that could have been left out.
pub fn coerce(schema: &Value, value: Value) -> Value {
    coerce_at(schema, schema, value, 0)
}

fn coerce_at(root: &Value, schema: &Value, value: Value, depth: usize) -> Value {
    let schema = resolve(root, schema);
    if depth > MAX_DEPTH || fits_type(schema, &value) != Some(false) {
        return match value {
            Value::Object(object) => coerce_object(root, schema, object, depth),
            Value::Array(items) => match schema.get("items") {
                Some(item) => {
                    items.into_iter().map(|value| coerce_at(root, item, value, depth + 1)).collect()
                }
                None => Value::Array(items),
            },
            value => value,
        };
    }
    match &value {
        Value::String(text) => match serde_json::from_str::<Value>(text.trim()) {
            Ok(parsed) if fits_type(schema, &parsed) == Some(true) => {
                coerce_at(root, schema, parsed, depth + 1)
            }
            _ => value,
        },
        Value::Number(_) | Value::Bool(_) if allows(schema, "string") => value.to_string().into(),
        // One item where a list belongs.
        Value::Object(_) if allows(schema, "array") => {
            coerce_at(root, schema, Value::Array(vec![value]), depth + 1)
        }
        _ => value,
    }
}

fn coerce_object(root: &Value, schema: &Value, object: Map<String, Value>, depth: usize) -> Value {
    let Some(properties) = schema.get("properties") else {
        return Value::Object(object);
    };
    let required = |name: &str| {
        schema["required"].as_array().is_some_and(|names| names.iter().any(|other| other == name))
    };
    let coerced = object
        .into_iter()
        .filter_map(|(name, value)| match properties.get(&name) {
            Some(schema) => {
                let useless = value.is_null()
                    && !required(&name)
                    && fits_type(resolve(root, schema), &value) == Some(false);
                (!useless).then(|| (name, coerce_at(root, schema, value, depth + 1)))
            }
            None => Some((name, value)),
        })
        .collect();
    Value::Object(coerced)
}

/// The first way in which the value does not fit the schema.
pub fn check(schema: &Value, value: &Value) -> Result<(), String> {
    check_at(schema, schema, value, "", 0)
}

fn check_at(
    root: &Value,
    schema: &Value,
    value: &Value,
    at: &str,
    depth: usize,
) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Ok(());
    }
    let schema = resolve(root, schema);
    let place = || if at.is_empty() { "the input".to_owned() } else { format!("\"{at}\"") };
    if fits_type(schema, value) == Some(false) {
        let expected = match &schema["type"] {
            Value::Array(types) => {
                let names: Vec<&str> = types.iter().filter_map(Value::as_str).collect();
                names.join(" or ")
            }
            kind => kind.as_str().unwrap_or("").to_owned(),
        };
        return Err(format!("{} must be {expected}, not {}", place(), type_name(value)));
    }
    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        let allowed: Vec<String> = allowed.iter().map(Value::to_string).collect();
        return Err(format!("{} must be one of {}", place(), allowed.join(", ")));
    }
    if let Some(expected) = schema.get("const")
        && expected != value
    {
        return Err(format!("{} must be {expected}", place()));
    }
    for (keyword, all) in [("allOf", true), ("anyOf", false), ("oneOf", false)] {
        let Some(options) = schema.get(keyword).and_then(Value::as_array) else {
            continue;
        };
        let mut results = options.iter().map(|option| check_at(root, option, value, at, depth + 1));
        if all {
            results.collect::<Result<(), _>>()?;
        } else if !options.is_empty() && !results.any(|result| result.is_ok()) {
            return Err(format!("{} does not match any of the allowed forms", place()));
        }
    }
    match value {
        Value::Object(object) => check_object(root, schema, object, at, depth),
        Value::Array(items) => {
            let limit = |name: &str| schema.get(name).and_then(Value::as_u64);
            if limit("minItems").is_some_and(|min| (items.len() as u64) < min) {
                return Err(format!("{} has too few items", place()));
            }
            if limit("maxItems").is_some_and(|max| items.len() as u64 > max) {
                return Err(format!("{} has too many items", place()));
            }
            match schema.get("items") {
                Some(item) => items.iter().enumerate().try_for_each(|(index, value)| {
                    check_at(root, item, value, &format!("{at}[{index}]"), depth + 1)
                }),
                None => Ok(()),
            }
        }
        Value::Number(number) => {
            let number = number.as_f64().unwrap_or(0.0);
            let limit = |name: &str| schema.get(name).and_then(Value::as_f64);
            if let Some(min) = limit("minimum").filter(|min| number < *min) {
                return Err(format!("{} must be at least {min}", place()));
            }
            if let Some(max) = limit("maximum").filter(|max| number > *max) {
                return Err(format!("{} must be at most {max}", place()));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn check_object(
    root: &Value,
    schema: &Value,
    object: &Map<String, Value>,
    at: &str,
    depth: usize,
) -> Result<(), String> {
    let inside = |name: &str| if at.is_empty() { name.to_owned() } else { format!("{at}.{name}") };
    let required = schema["required"].as_array().map_or(&[][..], Vec::as_slice);
    if let Some(name) =
        required.iter().filter_map(Value::as_str).find(|name| !object.contains_key(*name))
    {
        return Err(format!("\"{}\" is missing", inside(name)));
    }
    let properties = schema.get("properties").and_then(Value::as_object);
    for (name, value) in object {
        match (
            properties.and_then(|properties| properties.get(name)),
            schema.get("additionalProperties"),
        ) {
            (Some(schema), _) => check_at(root, schema, value, &inside(name), depth + 1)?,
            (None, Some(Value::Bool(false))) => {
                let known: Vec<&str> =
                    properties.into_iter().flatten().map(|(name, _)| name.as_str()).collect();
                return Err(format!(
                    "\"{}\" is not a known field (known: {})",
                    inside(name),
                    known.join(", ")
                ));
            }
            (None, Some(schema @ Value::Object(_))) => {
                check_at(root, schema, value, &inside(name), depth + 1)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn resolve<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let target = schema["$ref"].as_str().and_then(|name| name.strip_prefix('#'));
    target.and_then(|pointer| root.pointer(pointer)).unwrap_or(schema)
}

/// `None` if the schema does not name a type.
fn fits_type(schema: &Value, value: &Value) -> Option<bool> {
    let fits = |name: &str| match name {
        "integer" => value.as_f64().is_some_and(|number| number.fract() == 0.0),
        "number" => value.is_number(),
        name => name == type_name(value),
    };
    match schema.get("type")? {
        Value::String(name) => Some(fits(name)),
        Value::Array(names) => Some(names.iter().filter_map(Value::as_str).any(fits)),
        _ => None,
    }
}

fn allows(schema: &Value, kind: &str) -> bool {
    match &schema["type"] {
        Value::String(name) => name == kind,
        Value::Array(names) => names.iter().any(|name| name == kind),
        _ => false,
    }
}

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1},
                "mode": {"type": "string", "enum": ["a", "b"]},
                "edits": {"type": "array", "minItems": 1, "items": {"$ref": "#/$defs/edit"}},
                "maybe": {"type": ["string", "null"]},
            },
            "required": ["path"],
            "additionalProperties": false,
            "$defs": {"edit": {
                "type": "object",
                "properties": {"old": {"type": "string"}, "all": {"type": "boolean"}},
                "required": ["old"],
            }},
        })
    }

    #[test]
    fn names_the_first_problem() {
        for (input, problem) in [
            (json!({}), "\"path\" is missing"),
            (json!({"path": ["x"]}), "\"path\" must be string, not array"),
            (json!({"path": "x", "limit": 1.5}), "\"limit\" must be integer, not number"),
            (json!({"path": "x", "limit": 0}), "\"limit\" must be at least 1"),
            (json!({"path": "x", "mode": "c"}), "\"mode\" must be one of \"a\", \"b\""),
            (json!({"path": "x", "edits": []}), "\"edits\" has too few items"),
            (json!({"path": "x", "edits": [{"old": "1"}, {}]}), "\"edits[1].old\" is missing"),
            (
                json!({"path": "x", "file": 1}),
                "\"file\" is not a known field (known: path, limit, mode, edits, maybe)",
            ),
            (json!("x"), "the input must be object, not string"),
        ] {
            assert_eq!(check(&schema(), &input).unwrap_err(), problem, "{input}");
        }
        let valid =
            json!({"path": "x", "limit": 3.0, "edits": [{"old": "", "all": true}], "maybe": null});
        assert_eq!(check(&schema(), &valid), Ok(()));
    }

    #[test]
    fn repairs_common_slips() {
        let input = json!({
            "path": 12,
            "limit": "5",
            "mode": null,
            "edits": r#"[{"old": "x", "all": "true"}]"#,
            "maybe": null,
        });
        assert_eq!(
            coerce(&schema(), input),
            json!({"path": "12", "limit": 5, "edits": [{"old": "x", "all": true}], "maybe": null})
        );
        let single = json!({"path": "x", "edits": {"old": "y"}});
        assert_eq!(coerce(&schema(), single)["edits"], json!([{"old": "y"}]));
        // Text stays text, even when it looks like something else.
        assert_eq!(coerce(&schema(), json!({"path": "[1]"})), json!({"path": "[1]"}));
        assert_eq!(coerce(&schema(), json!({"path": "x", "limit": "many"}))["limit"], "many");
    }
}
