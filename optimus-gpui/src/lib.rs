//! Shared, UI-independent helpers for the Optimus GPUI app.

use std::path::{Path, PathBuf};

/// Parses the settings token field, clamping to the same 1..=16384 range the
/// backend enforces. Invalid input falls back to the default budget.
pub fn clamp_tokens(value: &str) -> u32 {
    value.trim().parse::<u32>().unwrap_or(16384).clamp(1, 16384)
}

/// Escapes one CSV field following RFC 4180: fields containing a comma, quote,
/// CR/LF, or edge whitespace are quoted and embedded quotes are doubled.
pub fn csv_escape(field: &str) -> String {
    let needs_quotes =
        field.contains([',', '"', '\n', '\r']) || field.starts_with(' ') || field.ends_with(' ');
    if needs_quotes {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// Renders a header row and data rows as CSV with CRLF line endings.
pub fn csv_document(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    let header = headers
        .iter()
        .map(|field| csv_escape(field))
        .collect::<Vec<_>>()
        .join(",");
    out.push_str(&header);
    out.push_str("\r\n");
    for row in rows {
        let line = row
            .iter()
            .map(|field| csv_escape(field))
            .collect::<Vec<_>>()
            .join(",");
        out.push_str(&line);
        out.push_str("\r\n");
    }
    out
}

/// Sorted union of top-level field names across records, ignoring the
/// `_confidence` sidecar that the runtime adds.
pub fn record_headers(records: &[serde_json::Value]) -> Vec<String> {
    let mut headers = Vec::new();
    for record in records {
        if let Some(map) = record.as_object() {
            for key in map.keys() {
                if key != "_confidence" && !headers.contains(key) {
                    headers.push(key.clone());
                }
            }
        }
    }
    headers.sort();
    headers
}

/// Cell text for one field: scalars render directly, composite values as JSON.
pub fn record_cell(record: &serde_json::Value, key: &str) -> String {
    match record.get(key) {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Number(number)) => number.to_string(),
        Some(serde_json::Value::Bool(flag)) => flag.to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// Adds `path` to the front of `recent`, de-duplicating and capping the list.
pub fn push_recent(recent: &mut Vec<PathBuf>, path: &Path, limit: usize) {
    recent.retain(|existing| existing != path);
    recent.insert(0, path.to_path_buf());
    recent.truncate(limit.max(1));
}

/// Default export name: `<pdf stem>-<suffix>.csv`, or `optimus-<suffix>.csv`.
pub fn export_file_name(pdf: Option<&Path>, suffix: &str) -> String {
    let stem = pdf
        .and_then(|path| path.file_stem())
        .and_then(|stem| stem.to_str())
        .unwrap_or("optimus");
    format!("{stem}-{suffix}.csv")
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

    #[test]
    fn csv_fields_are_quoted_only_when_needed() {
        assert_eq!(csv_escape("Acme Corp"), "Acme Corp");
        assert_eq!(csv_escape("Acme, Inc."), "\"Acme, Inc.\"");
        assert_eq!(csv_escape("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_escape("line\nbreak"), "\"line\nbreak\"");
        assert_eq!(csv_escape(" padded "), "\" padded \"");
    }

    #[test]
    fn csv_document_writes_header_and_crlf_rows() {
        let headers = vec!["file".to_string(), "total".to_string()];
        let rows = vec![vec!["a, b.pdf".to_string(), "$1.00".to_string()]];
        assert_eq!(
            csv_document(&headers, &rows),
            "file,total\r\n\"a, b.pdf\",$1.00\r\n"
        );
    }

    #[test]
    fn record_headers_union_fields_and_skip_confidence() {
        let records = vec![
            serde_json::json!({"total": "$5", "_confidence": {"total": "exact"}}),
            serde_json::json!({"date": "2026-05-23"}),
        ];
        assert_eq!(record_headers(&records), vec!["date", "total"]);
    }

    #[test]
    fn record_cells_serialize_composites() {
        let record = serde_json::json!({
            "text": "Acme",
            "count": 3,
            "flag": true,
            "missing": null,
            "rows": [{"date": "01-Nov-2023"}]
        });
        assert_eq!(record_cell(&record, "text"), "Acme");
        assert_eq!(record_cell(&record, "count"), "3");
        assert_eq!(record_cell(&record, "flag"), "true");
        assert_eq!(record_cell(&record, "missing"), "");
        assert_eq!(record_cell(&record, "absent"), "");
        assert_eq!(record_cell(&record, "rows"), r#"[{"date":"01-Nov-2023"}]"#);
    }

    #[test]
    fn recent_files_are_unique_newest_first_and_capped() {
        let mut recent = Vec::new();
        push_recent(&mut recent, Path::new("a.pdf"), 2);
        push_recent(&mut recent, Path::new("b.pdf"), 2);
        push_recent(&mut recent, Path::new("a.pdf"), 2);
        assert_eq!(recent, vec![PathBuf::from("a.pdf"), PathBuf::from("b.pdf")]);
        push_recent(&mut recent, Path::new("c.pdf"), 2);
        assert_eq!(recent, vec![PathBuf::from("c.pdf"), PathBuf::from("a.pdf")]);
    }

    #[test]
    fn export_names_use_the_document_stem() {
        assert_eq!(
            export_file_name(Some(Path::new("C:/docs/invoice.pdf")), "results"),
            "invoice-results.csv"
        );
        assert_eq!(export_file_name(None, "batch"), "optimus-batch.csv");
    }
}
