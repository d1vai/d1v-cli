//! Schema-guided repair of well-formed but mistyped tool arguments (spec 6.2, OC
//! `tool-input-repair.ts`). Runs before a tool sees its arguments and changes a value
//! only where the tool's JSON Schema makes the fix unambiguous:
//!
//! - a stringified object or array: `'{"limit":"20"}'` -> `{"limit": 20}`
//! - numeric and boolean strings: `"20"` -> `20`, `"false"` -> `false`
//! - nullable fields: `{"count": "2"}` with `type: ["integer", "null"]` -> `{"count": 2}`
//! - optional `null` or `{}` placeholders are dropped: `{"limit": null}` -> `{}`
//! - a compatible single item for an array: `{"count": "2"}` -> `{"count": [2]}`
//! - positional tuples (`prefixItems`, or `items` as a list): each position by its schema
//! - typed dictionaries (`additionalProperties` with a schema): each value by that schema
//! - nested fields and local `$ref`s (`#/$defs/...`, `#/definitions/...`)
//!
//! Keys the schema does not list are kept: the tools accept aliases (`file_path`,
//! `cwd`, `timeoutMs`) that are not in their schemas. The tools' own field rules
//! (`"undefined"` as absent and the like) still apply afterwards.

use serde_json::{Map, Number, Value};

/// OC: nesting deeper than this is left alone.
pub const MAX_DEPTH: usize = 6;

/// `arguments` repaired against `schema`; unchanged where nothing is unambiguous.
pub fn repair(schema: &Value, arguments: Value) -> Value {
    Repairer { root: schema }.value(schema, arguments, 0)
}

struct Repairer<'a> {
    root: &'a Value,
}

/// The `type` keyword as a list (empty when absent).
fn types(schema: &Value) -> Vec<&str> {
    match schema.get("type") {
        Some(Value::String(name)) => vec![name.as_str()],
        Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

fn branches(schema: &Value) -> Option<&Vec<Value>> {
    schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(Value::as_array)
}

impl<'a> Repairer<'a> {
    /// Follows local `$ref`s, a few hops at most.
    fn resolve(&self, mut schema: &'a Value) -> &'a Value {
        for _ in 0..8 {
            let Some(reference) = schema.get("$ref").and_then(Value::as_str) else {
                break;
            };
            let Some(pointer) = reference.strip_prefix('#') else {
                break;
            };
            match self.root.pointer(pointer) {
                Some(target) => schema = target,
                None => break,
            }
        }
        schema
    }

    /// Whether `value` already has a type the schema allows. Schemas without a type
    /// (or with branches) accept anything here.
    fn accepts(&self, schema: &Value, value: &Value) -> bool {
        let schema = self.resolve(schema);
        if let Some(options) = branches(schema) {
            return options.iter().any(|option| self.accepts(option, value));
        }
        let allowed = types(schema);
        if allowed.is_empty() {
            return true;
        }
        allowed.iter().any(|name| match (*name, value) {
            ("null", Value::Null) => true,
            ("boolean", Value::Bool(_)) => true,
            ("string", Value::String(_)) => true,
            ("object", Value::Object(_)) => true,
            ("array", Value::Array(_)) => true,
            ("number", Value::Number(_)) => true,
            ("integer", Value::Number(number)) => {
                number.is_i64()
                    || number.is_u64()
                    || number.as_f64().is_some_and(|f| f.fract() == 0.0)
            }
            _ => false,
        })
    }

    fn allows_null(&self, schema: &Value) -> bool {
        self.accepts(schema, &Value::Null) && !types(self.resolve(schema)).is_empty()
            || branches(self.resolve(schema)).is_some_and(|options| {
                options
                    .iter()
                    .any(|option| types(self.resolve(option)).contains(&"null"))
            })
    }

    fn value(&self, schema: &Value, value: Value, depth: usize) -> Value {
        if depth > MAX_DEPTH {
            return value;
        }
        let schema = self.resolve(schema);
        if let Some(options) = branches(schema) {
            // Several shapes allowed: repair inside the one the value already has, else
            // coerce only when exactly one shape accepts the result.
            if let Some(option) = options.iter().find(|option| self.accepts(option, &value)) {
                return self.value(option, value, depth + 1);
            }
            let fixed: Vec<Value> = options
                .iter()
                .map(|option| self.value(option, value.clone(), depth + 1))
                .filter(|fixed| options.iter().any(|option| self.accepts(option, fixed)))
                .collect();
            return match fixed.as_slice() {
                [only] => only.clone(),
                _ => value,
            };
        }
        let allowed = types(schema);
        match value {
            Value::String(text) if !allowed.is_empty() && !allowed.contains(&"string") => {
                self.coerce_string(schema, &allowed, text, depth)
            }
            Value::Object(map)
                if allowed.contains(&"object")
                    || (allowed.is_empty() && schema.get("properties").is_some()) =>
            {
                Value::Object(self.object(schema, map, depth))
            }
            Value::Array(items) if allowed.is_empty() || allowed.contains(&"array") => {
                Value::Array(self.array(schema, items, depth))
            }
            // A single compatible item where a list is expected.
            scalar @ (Value::Number(_) | Value::Bool(_))
                if allowed.contains(&"array") && !self.accepts(schema, &scalar) =>
            {
                self.wrap(schema, scalar, depth)
            }
            other => other,
        }
    }

    fn coerce_string(&self, schema: &Value, allowed: &[&str], text: String, depth: usize) -> Value {
        let trimmed = text.trim();
        if allowed.contains(&"object") || allowed.contains(&"array") {
            match serde_json::from_str::<Value>(trimmed) {
                Ok(parsed @ (Value::Object(_) | Value::Array(_)))
                    if self.accepts(schema, &parsed) =>
                {
                    return self.value(schema, parsed, depth + 1);
                }
                _ => {}
            }
        }
        if allowed.contains(&"integer")
            && let Ok(number) = trimmed.parse::<i64>()
        {
            return Value::Number(number.into());
        }
        if allowed.contains(&"number")
            && let Ok(number) = trimmed.parse::<f64>()
            && let Some(number) = Number::from_f64(number)
        {
            return Value::Number(number);
        }
        if allowed.contains(&"boolean") {
            match trimmed {
                "true" => return Value::Bool(true),
                "false" => return Value::Bool(false),
                _ => {}
            }
        }
        if allowed.contains(&"null") && trimmed == "null" {
            return Value::Null;
        }
        if allowed.contains(&"array") {
            return self.wrap(schema, Value::String(text), depth);
        }
        Value::String(text)
    }

    /// `[item]` when the item schema accepts the (repaired) item, else the value as is.
    fn wrap(&self, schema: &Value, item: Value, depth: usize) -> Value {
        let Some(item_schema) = schema.get("items").filter(|items| items.is_object()) else {
            return item;
        };
        let fixed = self.value(item_schema, item.clone(), depth + 1);
        if self.accepts(item_schema, &fixed) && !types(self.resolve(item_schema)).is_empty() {
            Value::Array(vec![fixed])
        } else {
            item
        }
    }

    fn object(&self, schema: &Value, map: Map<String, Value>, depth: usize) -> Map<String, Value> {
        let properties = schema.get("properties").and_then(Value::as_object);
        let required: Vec<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .map(|names| names.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let dictionary = schema
            .get("additionalProperties")
            .filter(|extra| extra.is_object());
        let mut out = Map::with_capacity(map.len());
        for (key, value) in map {
            match properties.and_then(|properties| properties.get(&key)) {
                Some(field) => {
                    let placeholder = value.is_null()
                        || value.as_object().is_some_and(Map::is_empty)
                            && !self.accepts(field, &value);
                    if placeholder && !required.contains(&key.as_str()) && !self.allows_null(field)
                    {
                        continue;
                    }
                    out.insert(key, self.value(field, value, depth + 1));
                }
                None => match dictionary {
                    Some(field) => {
                        let fixed = self.value(field, value, depth + 1);
                        out.insert(key, fixed);
                    }
                    None => {
                        out.insert(key, value);
                    }
                },
            }
        }
        out
    }

    fn array(&self, schema: &Value, items: Vec<Value>, depth: usize) -> Vec<Value> {
        let tuple = schema
            .get("prefixItems")
            .and_then(Value::as_array)
            .or_else(|| schema.get("items").and_then(Value::as_array));
        if let Some(positions) = tuple {
            return items
                .into_iter()
                .enumerate()
                .map(|(index, item)| match positions.get(index) {
                    Some(position) => self.value(position, item, depth + 1),
                    None => item,
                })
                .collect();
        }
        match schema.get("items").filter(|items| items.is_object()) {
            Some(item_schema) => items
                .into_iter()
                .map(|item| self.value(item_schema, item, depth + 1))
                .collect(),
            None => items,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "limit": {"type": "integer"},
                "enabled": {"type": "boolean"},
                "ratio": {"type": "number"},
                "count": {"type": ["integer", "null"]},
                "tags": {"type": "array", "items": {"type": "string"}},
                "counts": {"type": "array", "items": {"type": "integer"}},
                "pair": {"type": "array", "prefixItems": [{"type": "integer"}, {"type": "boolean"}]},
                "dict": {"type": "object", "additionalProperties": {"type": "integer"}},
                "items": {"type": "array", "items": {"$ref": "#/$defs/item"}},
                "nested": {"type": "object", "properties": {"inner": {"type": "object", "properties": {"n": {"type": "integer"}}}}},
                "name": {"type": "string"},
                "choice": {"anyOf": [{"type": "integer"}, {"type": "string"}]},
                "pick": {"anyOf": [{"type": "integer"}, {"type": "boolean"}]}
            },
            "required": ["name"],
            "additionalProperties": false,
            "$defs": {"item": {"type": "object", "properties": {"count": {"type": "integer"}}}}
        })
    }

    #[test]
    fn scalars_and_placeholders() {
        let fixed = repair(
            &schema(),
            json!({"limit": "20", "enabled": "false", "ratio": "0.5", "count": "2", "name": "7"}),
        );
        assert_eq!(
            fixed,
            json!({"limit": 20, "enabled": false, "ratio": 0.5, "count": 2, "name": "7"})
        );
        // Optional null or {} placeholders go; a nullable field keeps its null; a
        // required field is never dropped.
        let fixed = repair(
            &schema(),
            json!({"limit": null, "enabled": {}, "count": null, "name": null}),
        );
        assert_eq!(fixed, json!({"count": null, "name": null}));
    }

    #[test]
    fn structures() {
        let fixed = repair(
            &schema(),
            json!({
                "tags": "[\"a\"]",
                "counts": "2",
                "pair": ["2", "false"],
                "dict": {"first": "2"},
                "items": [{"count": "2"}],
                "nested": "{\"inner\": {\"n\": \"3\"}}"
            }),
        );
        assert_eq!(
            fixed,
            json!({
                "tags": ["a"],
                "counts": [2],
                "pair": [2, false],
                "dict": {"first": 2},
                "items": [{"count": 2}],
                "nested": {"inner": {"n": 3}}
            })
        );
    }

    #[test]
    fn ambiguity_and_unknown_keys_are_left_alone() {
        // A string is a valid branch: kept. "true" fits only the boolean branch.
        let fixed = repair(
            &schema(),
            json!({"choice": "5", "pick": "true", "file_path": "x", "limit": "many"}),
        );
        assert_eq!(
            fixed,
            json!({"choice": "5", "pick": true, "file_path": "x", "limit": "many"})
        );
        // Deeper than the limit: untouched.
        let mut schema = json!({"type": "integer"});
        let mut value = json!("1");
        for _ in 0..8 {
            schema = json!({"type": "object", "properties": {"a": schema}});
            value = json!({ "a": value });
        }
        assert_eq!(repair(&schema, value.clone()), value);
    }
}
