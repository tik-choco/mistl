//! Bounded, fail-closed validation of the supported JSON Schema 2020-12
//! vocabulary. No network resolution or execution of provider-supplied code.
//! Unsupported assertion keywords reject the definition, not the validation.

use serde_json::Value;

const MAX_STEPS: usize = 16_384;

pub(super) fn definition(schema: &Value) -> bool {
    schema["type"] == "object" && check(schema, schema, 0)
}

fn check(s: &Value, root: &Value, depth: usize) -> bool {
    if depth > 32 {
        return false;
    }
    if s.is_boolean() {
        return true;
    }
    let Some(o) = s.as_object() else {
        return false;
    };
    let kind = |v: &Value| {
        matches!(
            v.as_str(),
            Some("object" | "array" | "string" | "number" | "integer" | "boolean" | "null")
        )
    };
    o.iter().all(|(key, v)| match key.as_str() {
        "type" => {
            kind(v)
                || v.as_array()
                    .is_some_and(|a| !a.is_empty() && a.iter().all(kind))
        }
        "properties" | "$defs" => v
            .as_object()
            .is_some_and(|o| o.values().all(|v| check(v, root, depth + 1))),
        "additionalProperties" | "items" | "not" => check(v, root, depth + 1),
        "allOf" | "anyOf" | "oneOf" | "prefixItems" => v
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(|v| check(v, root, depth + 1))),
        "required" => v.as_array().is_some_and(|a| {
            a.iter().all(Value::is_string) && a.iter().enumerate().all(|(i, v)| !a[..i].contains(v))
        }),
        "enum" => v.as_array().is_some_and(|a| !a.is_empty()),
        "const" | "default" | "examples" => true,
        "minLength" | "maxLength" | "minItems" | "maxItems" | "minProperties" | "maxProperties" => {
            v.as_u64().is_some()
        }
        "minimum" | "maximum" | "exclusiveMinimum" | "exclusiveMaximum" => v.as_f64().is_some(),
        "uniqueItems" => v.is_boolean(),
        "$ref" => v.as_str().is_some_and(|r| {
            r == "#"
                || r.strip_prefix("#/$defs/").is_some_and(|p| {
                    !p.contains('/')
                        && root
                            .pointer(&r[1..])
                            .is_some_and(|v| v.is_object() || v.is_boolean())
                })
        }),
        "$schema" => v == "https://json-schema.org/draft/2020-12/schema",
        "title" | "description" | "$comment" | "format" => v.is_string(),
        "readOnly" | "writeOnly" | "deprecated" => v.is_boolean(),
        _ => false,
    })
}

pub(super) fn arguments(schema: &Value, value: &Value) -> bool {
    let mut budget = MAX_STEPS;
    value.is_object() && validate(schema, schema, value, 0, &mut budget).unwrap_or(false)
}

fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|b| equal(v, b)))
        }
        _ => a == b,
    }
}

fn validate(s: &Value, root: &Value, v: &Value, depth: usize, budget: &mut usize) -> Option<bool> {
    if depth > 64 || *budget == 0 {
        return None;
    }
    *budget -= 1;
    if let Some(b) = s.as_bool() {
        return Some(b);
    }
    let o = s.as_object()?;
    let kind = |t: &Value| match t.as_str() {
        Some("object") => v.is_object(),
        Some("array") => v.is_array(),
        Some("string") => v.is_string(),
        Some("boolean") => v.is_boolean(),
        Some("null") => v.is_null(),
        Some("number") => v.is_number(),
        Some("integer") => v.as_f64().is_some_and(|n| n.fract() == 0.0),
        _ => false,
    };
    if let Some(t) = o.get("type") {
        if !t.as_array().map_or_else(|| kind(t), |a| a.iter().any(kind)) {
            return Some(false);
        }
    }
    if let Some(c) = o.get("const") {
        if !equal(c, v) {
            return Some(false);
        }
    }
    if let Some(a) = s["enum"].as_array() {
        if !a.iter().any(|c| equal(c, v)) {
            return Some(false);
        }
    }
    if let Some(r) = s["$ref"].as_str() {
        if !validate(
            root.pointer(r.strip_prefix('#')?)?,
            root,
            v,
            depth + 1,
            budget,
        )? {
            return Some(false);
        }
    }
    for k in ["allOf", "anyOf", "oneOf"] {
        if let Some(a) = s[k].as_array() {
            let mut count = 0;
            for sub in a {
                if validate(sub, root, v, depth + 1, budget)? {
                    count += 1;
                }
            }
            if match k {
                "allOf" => count != a.len(),
                "anyOf" => count == 0,
                _ => count != 1,
            } {
                return Some(false);
            }
        }
    }
    if let Some(sub) = o.get("not") {
        if validate(sub, root, v, depth + 1, budget)? {
            return Some(false);
        }
    }
    let limit = |min: &str, max: &str, n: usize| {
        s[min].as_u64().is_none_or(|m| n as u64 >= m)
            && s[max].as_u64().is_none_or(|m| n as u64 <= m)
    };
    if let Some(obj) = v.as_object() {
        if !limit("minProperties", "maxProperties", obj.len()) {
            return Some(false);
        }
        if s["required"].as_array().is_some_and(|a| {
            a.iter()
                .any(|k| !obj.contains_key(k.as_str().unwrap_or_default()))
        }) {
            return Some(false);
        }
        for (k, v) in obj {
            if let Some(sub) = s["properties"]
                .get(k)
                .or_else(|| o.get("additionalProperties"))
            {
                if !validate(sub, root, v, depth + 1, budget)? {
                    return Some(false);
                }
            }
        }
    }
    if let Some(a) = v.as_array() {
        if !limit("minItems", "maxItems", a.len()) {
            return Some(false);
        }
        let prefix = s["prefixItems"].as_array();
        for (i, v) in a.iter().enumerate() {
            if let Some(sub) = prefix.and_then(|p| p.get(i)).or_else(|| o.get("items")) {
                if !validate(sub, root, v, depth + 1, budget)? {
                    return Some(false);
                }
            }
            if s["uniqueItems"] == true {
                *budget = budget.checked_sub(i)?;
                if a[..i].iter().any(|b| equal(v, b)) {
                    return Some(false);
                }
            }
        }
    }
    if let Some(t) = v.as_str() {
        if !limit("minLength", "maxLength", t.chars().count()) {
            return Some(false);
        }
    }
    if let Some(n) = v.as_f64() {
        if s["minimum"].as_f64().is_some_and(|m| n < m)
            || s["maximum"].as_f64().is_some_and(|m| n > m)
            || s["exclusiveMinimum"].as_f64().is_some_and(|m| n <= m)
            || s["exclusiveMaximum"].as_f64().is_some_and(|m| n >= m)
        {
            return Some(false);
        }
    }
    Some(true)
}
