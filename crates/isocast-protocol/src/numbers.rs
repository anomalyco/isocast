//! Numbers as people write them.

use std::fmt::Display;

use serde::Serialize;
use serde_json::{Value, json};

/// `value` as JSON with each `f32` as it was written: 0.6, not the
/// 0.6000000238418579 that `serde_json::to_value` and `json!` widen it to.
/// Text has it shortest, so it goes through text.
pub fn to_json(value: impl Serialize) -> serde_json::Result<Value> {
    serde_json::from_slice(&serde_json::to_vec(&value)?)
}

/// The same for a `value` that was widened already.
pub fn as_written(value: Value) -> Value {
    match value {
        Value::Number(n) => {
            let long = n.as_f64().filter(|long| f64::from(*long as f32) == *long);
            match long.and_then(|long| (long as f32).to_string().parse::<f64>().ok()) {
                Some(short) if n.is_f64() => json!(short),
                _ => Value::Number(n),
            }
        }
        Value::Array(items) => items.into_iter().map(as_written).collect(),
        Value::Object(fields) => fields
            .into_iter()
            .map(|(field, value)| (field, as_written(value)))
            .collect(),
        other => other,
    }
}

/// `one` or its plural, for `n` of them.
pub fn plural<N: PartialEq + From<u8>>(n: N, one: &str) -> String {
    if n == N::from(1) {
        one.into()
    } else {
        format!("{one}s")
    }
}

/// "1 scene", "2 scenes".
pub fn counted<N: Display + Copy + PartialEq + From<u8>>(n: N, one: &str) -> String {
    format!("{n} {}", plural(n, one))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_as_written() {
        let json = to_json([0.6f32, 0.1, -12.5, 1.0]).unwrap();
        assert_eq!(json.to_string(), "[0.6,0.1,-12.5,1.0]");
        let long = 0.1f64 + 0.2;
        assert_eq!(to_json(long).unwrap().as_f64(), Some(long));
        assert_eq!(as_written(json!([0.6f32, long, 3])), json!([0.6, long, 3]));
        assert_eq!(counted(0u64, "scene"), "0 scenes");
        assert_eq!(counted(1u32, "scene"), "1 scene");
        assert_eq!(counted(2usize, "scene"), "2 scenes");
    }
}
