//! Shared, UI-independent helpers for the Optimus GPUI app.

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
}
