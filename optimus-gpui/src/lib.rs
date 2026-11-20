//! Shared, UI-independent helpers for the Optimus GPUI app.

/// Parses the settings token field, clamping to the same 1..=16384 range the
/// backend enforces. Invalid input falls back to the default budget.
pub fn clamp_tokens(value: &str) -> u32 {
    value.trim().parse::<u32>().unwrap_or(16384).clamp(1, 16384)
}

/// Renders a JSON value as display text.
pub fn value_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "—".into(),
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Array(items) => {
            if items.iter().all(|item| item.is_object()) {
                format!("{} rows", items.len())
            } else {
                items.iter().map(value_text).collect::<Vec<_>>().join(", ")
            }
        }
        serde_json::Value::Object(map) => serde_json::to_string(&map).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_values_render_readably() {
        assert_eq!(value_text(&serde_json::json!("Acme")), "Acme");
        assert_eq!(value_text(&serde_json::json!(42)), "42");
        assert_eq!(value_text(&serde_json::json!(null)), "—");
    }

    #[test]
    fn object_arrays_report_row_counts() {
        let value = serde_json::json!([{"date": "01-Nov-2023"}, {"date": "02-Nov-2023"}]);
        assert_eq!(value_text(&value), "2 rows");
    }

    #[test]
    fn primitive_arrays_join_values() {
        let value = serde_json::json!(["a", "b", "c"]);
        assert_eq!(value_text(&value), "a, b, c");
    }

    #[test]
    fn tokens_are_clamped_to_backend_range() {
        assert_eq!(clamp_tokens("4096"), 4096);
        assert_eq!(clamp_tokens("0"), 1);
        assert_eq!(clamp_tokens("999999"), 16384);
        assert_eq!(clamp_tokens("nonsense"), 16384);
    }
}
