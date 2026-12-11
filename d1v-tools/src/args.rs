//! Argument parsing shared by the tools: typed structs through serde, readable errors,
//! and the input repairs of spec section 9 item 17 (numbers as strings, the literal
//! strings `"undefined"` / `"null"` for an absent optional value).

use d1v_core::ToolOutput;
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::Value;

/// Parses `arguments` into `T`, or returns the spec's invalid-arguments text.
pub fn parse<T: DeserializeOwned>(tool: &str, arguments: &Value) -> Result<T, ToolOutput> {
    // Some models send the arguments object as a JSON string.
    let value = match arguments {
        Value::String(text) => serde_json::from_str(text).unwrap_or_else(|_| arguments.clone()),
        Value::Null => Value::Object(Default::default()),
        other => other.clone(),
    };
    serde_json::from_value(value.clone()).map_err(|error| invalid(tool, &error.to_string(), &value))
}

pub fn invalid(tool: &str, details: &str, value: &Value) -> ToolOutput {
    let json = serde_json::to_string_pretty(value).unwrap_or_default();
    ToolOutput::error(format!(
        "Invalid arguments for tool \"{tool}\":\n{details}\n\nArguments provided:\n{json}\n\nUpdate the arguments and call the tool again."
    ))
}

fn is_absent(text: &str) -> bool {
    matches!(text.trim(), "" | "undefined" | "null")
}

/// An optional non-negative integer that may arrive as a number or a numeric string.
pub fn opt_u64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u64>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            if let Some(n) = number.as_u64() {
                Ok(Some(n))
            } else if let Some(f) = number.as_f64().filter(|f| *f >= 0.0 && f.fract() == 0.0) {
                Ok(Some(f as u64))
            } else {
                Err(serde::de::Error::custom(format!(
                    "expected a non-negative integer, got {number}"
                )))
            }
        }
        Some(Value::String(text)) if is_absent(&text) => Ok(None),
        Some(Value::String(text)) => text.trim().parse::<u64>().map(Some).map_err(|_| {
            serde::de::Error::custom(format!("expected a non-negative integer, got \"{text}\""))
        }),
        Some(other) => Err(serde::de::Error::custom(format!(
            "expected a non-negative integer, got {other}"
        ))),
    }
}

/// An optional boolean that may arrive as `"true"` / `"false"`.
pub fn opt_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<bool>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(flag)),
        Some(Value::String(text)) if is_absent(&text) => Ok(None),
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Ok(Some(true)),
            "false" | "no" | "0" => Ok(Some(false)),
            _ => Err(serde::de::Error::custom(format!(
                "expected a boolean, got \"{text}\""
            ))),
        },
        Some(other) => Err(serde::de::Error::custom(format!(
            "expected a boolean, got {other}"
        ))),
    }
}

/// An optional string where `""`, `"undefined"` and `"null"` mean absent.
pub fn opt_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let value = Option::<String>::deserialize(deserializer)?;
    Ok(value.filter(|text| !is_absent(text)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[derive(Debug, Deserialize)]
    struct Probe {
        #[serde(default, deserialize_with = "opt_u64")]
        n: Option<u64>,
        #[serde(default, deserialize_with = "opt_bool")]
        b: Option<bool>,
        #[serde(default, deserialize_with = "opt_string")]
        s: Option<String>,
    }

    #[test]
    fn repairs_common_model_slips() {
        let probe: Probe = parse("t", &json!({"n": "12", "b": "true", "s": "undefined"})).unwrap();
        assert_eq!(probe.n, Some(12));
        assert_eq!(probe.b, Some(true));
        assert_eq!(probe.s, None);
        let probe: Probe = parse("t", &json!("{\"n\": 3}")).unwrap();
        assert_eq!(probe.n, Some(3));
        let probe: Probe = parse("t", &Value::Null).unwrap();
        assert_eq!(probe.n, None);
    }

    #[test]
    fn invalid_arguments_text_follows_spec() {
        let error = parse::<Probe>("t", &json!({"n": "x"})).unwrap_err();
        assert!(
            error
                .output
                .starts_with("Invalid arguments for tool \"t\":")
        );
        assert!(
            error
                .output
                .ends_with("Update the arguments and call the tool again.")
        );
    }
}
