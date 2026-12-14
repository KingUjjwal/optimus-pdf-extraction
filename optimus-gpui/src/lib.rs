//! Shared, UI-independent helpers for the Optimus GPUI app.

use std::path::{Path, PathBuf};

/// Default LLM temperature matching `optimus-agent`'s default.
pub const DEFAULT_TEMPERATURE: f32 = 0.3;

/// Maximum characters sent in the LLM schema discovery grid prompt (`optimus-agent`).
pub const LLM_PROMPT_GRID_CAP: usize = 60_000;

/// Parses the settings token field, clamping to the same 1..=16384 range the
/// backend enforces. Invalid input falls back to the default budget.
pub fn clamp_tokens(value: &str) -> u32 {
    value.trim().parse::<u32>().unwrap_or(16384).clamp(1, 16384)
}

/// Parses the settings temperature field, clamping finite values to `0.0..=2.0`.
/// Invalid, empty, or non-finite inputs fall back to [`DEFAULT_TEMPERATURE`].
pub fn clamp_temperature(value: &str) -> f32 {
    match value.trim().parse::<f32>() {
        Ok(temp) if temp.is_finite() => temp.clamp(0.0, 2.0),
        _ => DEFAULT_TEMPERATURE,
    }
}

/// Pretty-prints a JSON string for readable display in the schema editor.
pub fn pretty_json(raw: &str) -> Result<String, String> {
    let parsed: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| format!("Invalid JSON: {e}"))?;
    serde_json::to_string_pretty(&parsed).map_err(|e| format!("Format JSON: {e}"))
}

/// Returns a char-boundary-safe 16-char prefix of a layout id (or `"—"` when empty).
pub fn short_id(id: &str) -> String {
    if id.is_empty() {
        return "—".to_string();
    }
    match id.char_indices().nth(16) {
        Some((idx, _)) => id[..idx].to_string(),
        None => id.to_string(),
    }
}

/// Formats a byte count as B / KB / MB for display in summaries.
pub fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Collects an ordered union of column keys from an array of JSON objects,
/// preserving first-seen key order so tables stay readable.
pub fn array_table_columns(items: &[serde_json::Value]) -> Vec<String> {
    let mut columns = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for item in items {
        if let Some(map) = item.as_object() {
            for key in map.keys() {
                if seen.insert(key.as_str()) {
                    columns.push(key.clone());
                }
            }
        }
    }
    columns
}

/// Splits source code into 1-indexed `(line_number, line_text)` pairs.
pub fn numbered_lines(code: &str) -> Vec<(usize, String)> {
    code.lines()
        .enumerate()
        .map(|(idx, line)| (idx + 1, line.to_string()))
        .collect()
}

/// Returns `(char_count, exceeds_llm_cap)` for an ASCII grid string.
pub fn grid_cap_status(grid: &str) -> (usize, bool) {
    let chars = grid.chars().count();
    (chars, chars > LLM_PROMPT_GRID_CAP)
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

/// Token category for lightweight per-line Rust syntax highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RustTokenKind {
    Plain,
    Keyword,
    Type,
    String,
    Comment,
    Attribute,
    MacroOrFn,
    Number,
}

/// A single syntax-highlighted slice of a Rust source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustToken {
    pub kind: RustTokenKind,
    pub text: String,
}

fn push_rust_token(tokens: &mut Vec<RustToken>, kind: RustTokenKind, text: &str) {
    if text.is_empty() {
        return;
    }
    if kind == RustTokenKind::Plain {
        if let Some(last) = tokens.last_mut() {
            if last.kind == RustTokenKind::Plain {
                last.text.push_str(text);
                return;
            }
        }
    }
    tokens.push(RustToken {
        kind,
        text: text.to_string(),
    });
}

fn classify_rust_ident(ident: &str) -> RustTokenKind {
    match ident {
        "fn" | "let" | "mut" | "pub" | "extern" | "if" | "else" | "for" | "in" | "loop"
        | "match" | "return" | "use" | "mod" | "const" | "static" | "unsafe" | "struct"
        | "enum" | "impl" | "true" | "false" | "as" | "while" | "break" | "continue" | "Some"
        | "None" | "Ok" | "Err" => RustTokenKind::Keyword,
        "String" | "Vec" | "Option" | "Result" | "JsonValue" | "FlatGraphLine" | "u8" | "u32"
        | "usize" | "i32" | "f32" | "bool" => RustTokenKind::Type,
        "parse_flat_graph"
        | "find_label_value"
        | "find_label_values"
        | "find_right_of"
        | "find_left_of"
        | "find_below"
        | "find_top_of"
        | "find_header"
        | "rows_below"
        | "table_rows_below"
        | "cell_for_header"
        | "row_to_object"
        | "find_transaction_rows"
        | "looks_like_date"
        | "emit_json"
        | "emit_json_typed"
        | "emit_json_typed_with_confidence" => RustTokenKind::MacroOrFn,
        _ => RustTokenKind::Plain,
    }
}

fn scan_string_end(line: &str, start_after_quote: usize) -> usize {
    let mut escaped = false;
    for (rel_idx, ch) in line[start_after_quote..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return start_after_quote + rel_idx + 1;
        }
    }
    line.len()
}

fn try_scan_raw_string_end(line: &str, start: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    if bytes.get(start) != Some(&b'r') {
        return None;
    }
    let mut hashes = 0usize;
    while bytes.get(start + 1 + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if bytes.get(start + 1 + hashes) != Some(&b'"') {
        return None;
    }
    let content_start = start + 1 + hashes + 1;
    let mut idx = content_start;
    while idx < bytes.len() {
        if bytes[idx] == b'"' {
            let after_quote = &bytes[idx + 1..];
            if after_quote.len() >= hashes && after_quote[..hashes].iter().all(|&b| b == b'#') {
                return Some(idx + 1 + hashes);
            }
        }
        idx += 1;
    }
    Some(line.len())
}

fn try_scan_char_literal_end(line: &str, start: usize) -> Option<usize> {
    if !line[start..].starts_with('\'') {
        return None;
    }
    let after = start + 1;
    let mut chars = line[after..].char_indices();
    let (_, first) = chars.next()?;
    if first == '\'' {
        return None;
    }
    if first == '\\' {
        let (_, esc) = chars.next()?;
        match esc {
            'x' => {
                // \xHH'
                let (_, _) = chars.next()?;
                let (_, _) = chars.next()?;
                let (close_rel, close) = chars.next()?;
                return (close == '\'').then_some(after + close_rel + 1);
            }
            'u' => {
                // \u{...}'
                let (_, brace) = chars.next()?;
                if brace != '{' {
                    return None;
                }
                while let Some((_, ch)) = chars.next() {
                    if ch == '}' {
                        let (close_rel, close) = chars.next()?;
                        return (close == '\'').then_some(after + close_rel + 1);
                    }
                    if !ch.is_ascii_hexdigit() && ch != '_' {
                        return None;
                    }
                }
                return None;
            }
            _ => {
                let (close_rel, close) = chars.next()?;
                return (close == '\'').then_some(after + close_rel + 1);
            }
        }
    }
    let (close_rel, close) = chars.next()?;
    (close == '\'').then_some(after + close_rel + 1)
}

fn try_scan_lifetime_end(line: &str, start: usize) -> Option<usize> {
    if !line[start..].starts_with('\'') {
        return None;
    }
    let after = start + 1;
    let bytes = line.as_bytes();
    let first = *bytes.get(after)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut end = after + 1;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    Some(end)
}

fn scan_attribute_end(line: &str, bracket_start: usize) -> usize {
    let mut depth = 0usize;
    let mut idx = bracket_start;
    while idx < line.len() {
        if let Some(end) = try_scan_raw_string_end(line, idx) {
            idx = end;
            continue;
        }
        if let Some(end) = try_scan_char_literal_end(line, idx) {
            idx = end;
            continue;
        }
        let ch = line[idx..].chars().next().unwrap();
        match ch {
            '"' => {
                idx = scan_string_end(line, idx + 1);
            }
            '[' => {
                depth += 1;
                idx += 1;
            }
            ']' => {
                depth = depth.saturating_sub(1);
                idx += 1;
                if depth == 0 {
                    return idx;
                }
            }
            _ => {
                idx += ch.len_utf8();
            }
        }
    }
    line.len()
}

fn scan_number_end(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut i = start;
    if line[start..].starts_with("0x")
        || line[start..].starts_with("0X")
        || line[start..].starts_with("0b")
        || line[start..].starts_with("0B")
        || line[start..].starts_with("0o")
        || line[start..].starts_with("0O")
    {
        i += 2;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
    } else {
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
        if i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1].is_ascii_digit() {
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
        }
        if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
            let mut exp_i = i + 1;
            if exp_i < bytes.len() && (bytes[exp_i] == b'+' || bytes[exp_i] == b'-') {
                exp_i += 1;
            }
            if exp_i < bytes.len() && bytes[exp_i].is_ascii_digit() {
                i = exp_i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                    i += 1;
                }
            }
        }
    }
    // Consume optional Rust numeric type suffix (i*/u*/f*), avoiding incomplete exponents like `1e+`.
    if i < bytes.len() && matches!(bytes[i], b'i' | b'u' | b'f') {
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
            i += 1;
        }
    }
    i
}

/// Tokenizes one line of Rust code into char-boundary-safe syntax tokens.
pub fn tokenize_rust_line(line: &str) -> Vec<RustToken> {
    let mut tokens = Vec::new();
    let mut idx = 0usize;

    while idx < line.len() {
        let rest = &line[idx..];
        if rest.starts_with("//") {
            push_rust_token(&mut tokens, RustTokenKind::Comment, rest);
            break;
        }
        if rest.starts_with("#[") {
            let end = scan_attribute_end(line, idx + 1);
            push_rust_token(&mut tokens, RustTokenKind::Attribute, &line[idx..end]);
            idx = end;
            continue;
        }
        if rest.starts_with("#![") {
            let end = scan_attribute_end(line, idx + 2);
            push_rust_token(&mut tokens, RustTokenKind::Attribute, &line[idx..end]);
            idx = end;
            continue;
        }
        if let Some(end) = try_scan_raw_string_end(line, idx) {
            push_rust_token(&mut tokens, RustTokenKind::String, &line[idx..end]);
            idx = end;
            continue;
        }
        if rest.starts_with('"') {
            let end = scan_string_end(line, idx + 1);
            push_rust_token(&mut tokens, RustTokenKind::String, &line[idx..end]);
            idx = end;
            continue;
        }
        if let Some(end) = try_scan_char_literal_end(line, idx) {
            push_rust_token(&mut tokens, RustTokenKind::String, &line[idx..end]);
            idx = end;
            continue;
        }
        if let Some(end) = try_scan_lifetime_end(line, idx) {
            push_rust_token(&mut tokens, RustTokenKind::Plain, &line[idx..end]);
            idx = end;
            continue;
        }

        let ch = rest.chars().next().unwrap();
        if ch.is_ascii_digit() {
            let end = scan_number_end(line, idx);
            push_rust_token(&mut tokens, RustTokenKind::Number, &line[idx..end]);
            idx = end;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let mut end = idx + ch.len_utf8();
            while end < line.len() {
                let next = line.as_bytes()[end];
                if next.is_ascii_alphanumeric() || next == b'_' {
                    end += 1;
                } else {
                    break;
                }
            }
            let ident = &line[idx..end];
            let kind = classify_rust_ident(ident);
            if kind == RustTokenKind::Plain
                && line[end..].starts_with('!')
                && !line[end..].starts_with("!=")
            {
                end += 1;
                push_rust_token(&mut tokens, RustTokenKind::MacroOrFn, &line[idx..end]);
            } else {
                push_rust_token(&mut tokens, kind, ident);
            }
            idx = end;
            continue;
        }

        let next_idx = idx + ch.len_utf8();
        push_rust_token(&mut tokens, RustTokenKind::Plain, &line[idx..next_idx]);
        idx = next_idx;
    }

    tokens
}

/// Returns the number of top-level fields if `raw` parses as a JSON object.
pub fn parse_schema_field_count(raw: &str) -> Option<usize> {
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| value.as_object().map(|map| map.len()))
}

/// Summarizes top-level key differences between two JSON schema objects.
pub fn schema_diff_summary(prev_json: &str, next_json: &str) -> String {
    let Some(next_obj) = serde_json::from_str::<serde_json::Value>(next_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
    else {
        return "Invalid schema".to_string();
    };

    let Some(prev_obj) = serde_json::from_str::<serde_json::Value>(prev_json)
        .ok()
        .and_then(|v| v.as_object().cloned())
    else {
        return format!("{} fields", next_obj.len());
    };

    let added: Vec<&str> = next_obj
        .keys()
        .filter(|key| !prev_obj.contains_key(*key))
        .map(String::as_str)
        .collect();
    let removed_count = prev_obj
        .keys()
        .filter(|key| !next_obj.contains_key(*key))
        .count();
    let kept_count = next_obj
        .keys()
        .filter(|key| prev_obj.contains_key(*key))
        .count();

    if added.is_empty() && removed_count == 0 {
        return format!("Identical keys ({kept_count})");
    }

    let mut parts = Vec::new();
    if !added.is_empty() {
        let preview = if added.len() <= 3 {
            added.join(", ")
        } else {
            format!("{}, …", added[..3].join(", "))
        };
        parts.push(format!("+{} added ({preview})", added.len()));
    }
    if removed_count > 0 {
        parts.push(format!("-{removed_count} removed"));
    }
    if kept_count > 0 {
        parts.push(format!("{kept_count} kept"));
    }
    parts.join(", ")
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

    #[test]
    fn temperature_is_clamped_and_handles_invalid_inputs() {
        assert!((clamp_temperature("0.7") - 0.7).abs() < 1e-6);
        assert!((clamp_temperature("-1.0") - 0.0).abs() < 1e-6);
        assert!((clamp_temperature("5.0") - 2.0).abs() < 1e-6);
        assert!((clamp_temperature("NaN") - DEFAULT_TEMPERATURE).abs() < 1e-6);
        assert!((clamp_temperature("inf") - DEFAULT_TEMPERATURE).abs() < 1e-6);
        assert!((clamp_temperature("abc") - DEFAULT_TEMPERATURE).abs() < 1e-6);
    }

    #[test]
    fn pretty_json_formats_valid_and_rejects_invalid() {
        let formatted = pretty_json(r#"{"a":1,"b":"x"}"#).expect("valid json");
        assert!(formatted.contains('\n'));
        assert!(formatted.contains("  \"a\": 1"));
        assert!(pretty_json("{bad").is_err());
    }

    #[test]
    fn short_id_truncates_safely() {
        assert_eq!(short_id(""), "—");
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id(&"a".repeat(64)), "a".repeat(16));
        let multi = "é".repeat(20);
        assert_eq!(short_id(&multi).chars().count(), 16);
    }

    #[test]
    fn format_bytes_scales_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2.00 MB");
    }

    #[test]
    fn array_table_columns_preserves_first_seen_order() {
        let items = vec![
            serde_json::json!({"date": "01", "desc": "A"}),
            serde_json::json!({"desc": "B", "amount": "10"}),
        ];
        assert_eq!(array_table_columns(&items), vec!["date", "desc", "amount"]);
    }

    #[test]
    fn grid_cap_status_reports_length_and_threshold() {
        assert_eq!(grid_cap_status("abc"), (3, false));
        let over = "x".repeat(LLM_PROMPT_GRID_CAP + 1);
        assert_eq!(grid_cap_status(&over), (LLM_PROMPT_GRID_CAP + 1, true));
    }

    #[test]
    fn tokenize_rust_line_handles_keywords_types_strings_and_comments() {
        let line =
            r#"pub fn extract(lines: &[FlatGraphLine]) -> Option<String> { // keep "quotes""#;
        let tokens = tokenize_rust_line(line);
        let reconstructed: String = tokens.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(reconstructed, line);
        assert_eq!(
            tokens,
            vec![
                RustToken {
                    kind: RustTokenKind::Keyword,
                    text: "pub".into(),
                },
                RustToken {
                    kind: RustTokenKind::Plain,
                    text: " ".into(),
                },
                RustToken {
                    kind: RustTokenKind::Keyword,
                    text: "fn".into(),
                },
                RustToken {
                    kind: RustTokenKind::Plain,
                    text: " extract(lines: &[".into(),
                },
                RustToken {
                    kind: RustTokenKind::Type,
                    text: "FlatGraphLine".into(),
                },
                RustToken {
                    kind: RustTokenKind::Plain,
                    text: "]) -> ".into(),
                },
                RustToken {
                    kind: RustTokenKind::Type,
                    text: "Option".into(),
                },
                RustToken {
                    kind: RustTokenKind::Plain,
                    text: "<".into(),
                },
                RustToken {
                    kind: RustTokenKind::Type,
                    text: "String".into(),
                },
                RustToken {
                    kind: RustTokenKind::Plain,
                    text: "> { ".into(),
                },
                RustToken {
                    kind: RustTokenKind::Comment,
                    text: "// keep \"quotes\"".into(),
                },
            ]
        );
    }

    #[test]
    fn tokenize_rust_line_handles_attributes_numbers_escapes_and_guest_fns() {
        let attrs = tokenize_rust_line(r#"#![allow(unused)] #[cfg(target_arch = "wasm32")]"#);
        assert_eq!(attrs[0].kind, RustTokenKind::Attribute);
        assert_eq!(attrs[0].text, "#![allow(unused)]");
        assert_eq!(attrs[1].kind, RustTokenKind::Plain);
        assert_eq!(attrs[2].kind, RustTokenKind::Attribute);
        assert_eq!(attrs[2].text, r#"#[cfg(target_arch = "wasm32")]"#);

        let stmt = r#"let total = find_label_value(&lines, "Total \"Net\""); emit_json_typed(0..10, 3.14f32, 0xff);"#;
        let tokens = tokenize_rust_line(stmt);
        let reconstructed: String = tokens.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(reconstructed, stmt);
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::MacroOrFn && t.text == "find_label_value"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::MacroOrFn && t.text == "emit_json_typed"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::String && t.text == r#""Total \"Net\"""#));
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Number && t.text == "0"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Number && t.text == "10"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Number && t.text == "3.14f32"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Number && t.text == "0xff"));
    }

    #[test]
    fn tokenize_rust_line_is_char_boundary_safe_on_unicode_and_unclosed_tokens() {
        let line = r#"let msg = "café — €10 // not comment"; // résumé 🦀"#;
        let tokens = tokenize_rust_line(line);
        let reconstructed: String = tokens.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(reconstructed, line);
        assert!(
            tokens
                .iter()
                .any(|t| t.kind == RustTokenKind::String
                    && t.text == r#""café — €10 // not comment""#)
        );
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Comment && t.text == "// résumé 🦀"));

        let unclosed = r#"let s = "unterminated café"#;
        let unclosed_tokens = tokenize_rust_line(unclosed);
        assert_eq!(unclosed_tokens.last().unwrap().kind, RustTokenKind::String);
        assert_eq!(
            unclosed_tokens
                .iter()
                .map(|t| t.text.as_str())
                .collect::<String>(),
            unclosed
        );
    }

    #[test]
    fn schema_diff_summary_reports_added_removed_kept_and_identical() {
        let prev =
            r#"{"invoice_number":"string","date":"string","total":"string","notes":"string"}"#;
        let next_same =
            r#"{"total":"number","date":"string","invoice_number":"string","notes":"string"}"#;
        assert_eq!(schema_diff_summary(prev, next_same), "Identical keys (4)");

        let next_changed = r#"{"invoice_number":"string","date":"string","total":"string","vendor":"string","tax":"string"}"#;
        assert_eq!(
            schema_diff_summary(prev, next_changed),
            "+2 added (vendor, tax), -1 removed, 3 kept"
        );

        assert_eq!(schema_diff_summary("", next_changed), "5 fields");
        assert_eq!(schema_diff_summary("not json", next_changed), "5 fields");
        assert_eq!(schema_diff_summary(prev, "not json"), "Invalid schema");
    }

    #[test]
    fn parse_schema_field_count_counts_object_keys_only() {
        assert_eq!(
            parse_schema_field_count(r#"{"a":"string","b":"number"}"#),
            Some(2)
        );
        assert_eq!(parse_schema_field_count("{}"), Some(0));
        assert_eq!(parse_schema_field_count("[1, 2, 3]"), None);
        assert_eq!(parse_schema_field_count("not json"), None);
    }

    #[test]
    fn tokenize_rust_line_handles_char_literals_raw_strings_lifetimes_and_incomplete_exponents() {
        let char_quote = r#"let q = '"'; let esc = '\''; let u = '\u{1F980}'; // after"#;
        let tokens = tokenize_rust_line(char_quote);
        assert_eq!(
            tokens.iter().map(|t| t.text.as_str()).collect::<String>(),
            char_quote
        );
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::String && t.text == "'\"'"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::String && t.text == "'\\''"));
        assert!(tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::String && t.text == "'\\u{1F980}'"));
        assert_eq!(
            tokens.last().unwrap(),
            &RustToken {
                kind: RustTokenKind::Comment,
                text: "// after".into(),
            }
        );

        let raw = r##"let s = r#"hello "world" // ok"#; let b = r"plain";"##;
        let raw_tokens = tokenize_rust_line(raw);
        assert_eq!(
            raw_tokens
                .iter()
                .map(|t| t.text.as_str())
                .collect::<String>(),
            raw
        );
        assert!(raw_tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::String && t.text == r##"r#"hello "world" // ok"#"##));
        assert!(raw_tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::String && t.text == r#"r"plain""#));

        let lifetime = "fn f<'a>(x: &'static str) -> &'a str { x }";
        let lt_tokens = tokenize_rust_line(lifetime);
        assert_eq!(
            lt_tokens
                .iter()
                .map(|t| t.text.as_str())
                .collect::<String>(),
            lifetime
        );
        assert!(!lt_tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Keyword && t.text == "static"));
        assert!(!lt_tokens.iter().any(|t| t.kind == RustTokenKind::String));

        let exp = "let x = 1e+ + 1e+2;";
        let exp_tokens = tokenize_rust_line(exp);
        assert_eq!(
            exp_tokens
                .iter()
                .map(|t| t.text.as_str())
                .collect::<String>(),
            exp
        );
        assert!(exp_tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Number && t.text == "1"));
        assert!(exp_tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Number && t.text == "1e+2"));
        assert!(!exp_tokens
            .iter()
            .any(|t| t.kind == RustTokenKind::Number && t.text == "1e"));
    }
}
