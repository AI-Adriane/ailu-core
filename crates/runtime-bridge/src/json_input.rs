//! Parse JSON handed over by the bindings without echoing it. serde quotes the value it refused,
//! which may be a prompt, a text or a key passed in the wrong field or under the wrong type; these
//! errors keep only the field name and the type serde expected.

use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

/// The type serde expected: the end of `<what it got>, expected <type>[ at line L column C]`.
fn expected(error: &serde_json::Error) -> String {
    let message = error.to_string();
    let position = format!(" at line {} column {}", error.line(), error.column());
    let head = message.strip_suffix(&position).unwrap_or(&message);
    head.rsplit_once(", expected ")
        .map_or("another value", |(_, expected)| expected)
        .to_owned()
}

/// Read `json` as a `T`. On a refused value, the error holds the type serde expected.
pub(crate) fn parse<T: DeserializeOwned>(what: &str, json: &str) -> Result<T, String> {
    serde_json::from_str(json).map_err(|error| {
        if error.is_data() {
            format!("invalid {what} JSON: expected {}", expected(&error))
        } else {
            // Syntax and end-of-input errors carry only a position.
            format!("invalid {what} JSON: {error}")
        }
    })
}

/// [`parse`] for a struct: the error also names the first field whose value is refused.
pub(crate) fn parse_struct<T: DeserializeOwned>(what: &str, json: &str) -> Result<T, String> {
    serde_json::from_str(json).map_err(|error| {
        // Syntax errors carry a position, a missing field its name: neither holds a value.
        if !error.is_data() || error.to_string().starts_with("missing field") {
            return format!("invalid {what} JSON: {error}");
        }
        // A field read on its own fails on its value; its required siblings only go missing.
        let field = serde_json::from_str::<Map<String, Value>>(json)
            .ok()
            .and_then(|fields| {
                fields.into_iter().find_map(|(name, value)| {
                    let alone = Value::Object(Map::from_iter([(name.clone(), value)]));
                    serde_json::from_value::<T>(alone)
                        .err()
                        .filter(|error| !error.to_string().starts_with("missing field"))
                        .map(|error| (name, error))
                })
            });
        match field {
            Some((name, error)) => {
                format!(
                    "invalid {what} JSON: field `{name}`: expected {}",
                    expected(&error)
                )
            }
            None => format!("invalid {what} JSON: expected {}", expected(&error)),
        }
    })
}
