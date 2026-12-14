//! Shared bounded parameter validators for Komaphone engine commands.

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::{EngineError, Result};

fn error(message: impl Into<String>) -> EngineError {
    EngineError::Other(message.into())
}

/// Verify `params` is a JSON object whose keys are all in `allowed`
/// (also accepts `null` when `allowed` is empty).
pub(crate) fn fields(params: &Value, allowed: &[&str], scope: &str) -> Result<()> {
    if params.is_null() && allowed.is_empty() {
        return Ok(());
    }
    let object = params.as_object().ok_or_else(|| error(format!("Expected {scope} parameters as an object")))?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(error(format!("Unknown {scope} parameter")));
    }
    Ok(())
}

/// Verify `params` carries no parameters (`null` or `{}`).
pub(crate) fn empty(params: &Value, scope: &str) -> Result<()> {
    if params.is_null() || params.as_object().is_some_and(|o| o.is_empty()) { Ok(()) } else { Err(error(format!("This {scope} command takes no parameters"))) }
}

/// Deserialize `params` into `T` after bounding JSON depth, node count, string/array length,
/// object key count, and total byte budget.
pub(crate) fn bounded_parse<T: DeserializeOwned>(value: &Value, scope: &str, max_bytes: usize) -> Result<T> {
    let mut stack = vec![(value, 0usize)];
    let mut count = 0usize;
    let mut bytes = 0usize;
    while let Some((v, depth)) = stack.pop() {
        count = count.saturating_add(1);
        if depth > 24 || count > 65_536 || bytes > max_bytes {
            return Err(error(format!("{scope} command exceeds its bounded parameter budget")));
        }
        match v {
            Value::String(s) => {
                if s.len() > 8192 {
                    return Err(error(format!("{scope} parameter string is too long")));
                }
                bytes = bytes.saturating_add(s.len());
            }
            Value::Array(a) => {
                if a.len() > photocraft_scene::MAX_POINTS {
                    return Err(error(format!("{scope} parameter array is too long")));
                }
                stack.extend(a.iter().map(|v| (v, depth + 1)));
            }
            Value::Object(o) => {
                if o.len() > 32 {
                    return Err(error(format!("Too many {scope} parameter fields")));
                }
                for (key, v) in o {
                    bytes = bytes.saturating_add(key.len());
                    stack.push((v, depth + 1));
                }
            }
            _ => {}
        }
    }
    T::deserialize(value).map_err(|e| error(format!("Invalid {scope} parameters: {e}")))
}

/// Read a required non-empty UTF-8 string parameter bounded to `limit` bytes.
pub(crate) fn text<'a>(params: &'a Value, key: &str, limit: usize) -> Result<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= limit)
        .ok_or_else(|| error(format!("{key} must be a nonempty string of at most {limit} bytes")))
}

/// Read an optional `u64` parameter validated against `range`.
/// Returns `Ok(None)` if absent (or `null` when `allow_null` is true).
pub(crate) fn u64_range(params: &Value, key: &str, range: std::ops::RangeInclusive<u64>, allow_null: bool, err_msg: &str) -> Result<Option<u64>> {
    match params.get(key) {
        None => Ok(None),
        Some(Value::Null) if allow_null => Ok(None),
        Some(value) => value.as_u64().filter(|n| range.contains(n)).map(Some).ok_or_else(|| error(err_msg)),
    }
}
