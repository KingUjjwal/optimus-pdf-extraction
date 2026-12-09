use crate::config::TokenUsage;
use crate::llm::LlmProvider;
use crate::observability::{
    record_llm_call_with_temperature, LlmCallHistory, LlmCallRecord, LlmCallType,
};
use crate::templates;
use anyhow::{anyhow, Result};
use optimus_core::TextSpan;
use std::collections::{HashMap, HashSet};

const FALLBACK_SCHEMA: &str = r#"{"invoice_number":"string","date":"string","total":"string"}"#;

#[derive(Debug, Clone, Default)]
/// Options controlling LLM schema discovery prompts, alternative exploration, and temperature.
pub struct SchemaDiscoveryOptions<'a> {
    pub custom_prompt: Option<&'a str>,
    pub temperature: Option<f32>,
    pub previous_schema: Option<&'a str>,
    pub explore_alternative: bool,
    pub variation_nonce: Option<u64>,
}

#[tracing::instrument(skip_all)]
pub async fn discover_schema_llm(
    ascii_grid: &str,
    provider: Option<&dyn LlmProvider>,
    custom_prompt: Option<&str>,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<(String, TokenUsage)> {
    discover_schema_llm_with_options(ascii_grid, provider, custom_prompt, None, history, event_tx)
        .await
}

#[tracing::instrument(skip_all)]
pub async fn discover_schema_llm_with_options(
    ascii_grid: &str,
    provider: Option<&dyn LlmProvider>,
    custom_prompt: Option<&str>,
    temperature: Option<f32>,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<(String, TokenUsage)> {
    discover_schema_llm_with_config(
        ascii_grid,
        provider,
        SchemaDiscoveryOptions {
            custom_prompt,
            temperature,
            ..Default::default()
        },
        history,
        event_tx,
    )
    .await
}

#[tracing::instrument(skip_all)]
pub async fn discover_schema_llm_with_config(
    ascii_grid: &str,
    provider: Option<&dyn LlmProvider>,
    options: SchemaDiscoveryOptions<'_>,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<(String, TokenUsage)> {
    if ascii_grid.trim().is_empty() {
        return Err(anyhow!("Document grid is empty; cannot discover schema"));
    }

    let Some(llm) = provider else {
        return Ok((FALLBACK_SCHEMA.to_string(), TokenUsage::default()));
    };

    let system = templates::SCHEMA_DISCOVERY_SYSTEM;
    // Compact the grid (collapse dot-leader runs) to cut LLM token spend,
    // falling back to the raw grid if compaction stripped everything.
    let compacted = optimus_core::compact_grid(ascii_grid);
    let effective_grid = if compacted.trim().is_empty() {
        ascii_grid
    } else {
        &compacted
    };

    let user = build_schema_discovery_user_prompt(effective_grid, &options);
    let sanitized_temp = options
        .temperature
        .and_then(crate::config::sanitize_temperature);
    let effective_temperature = if options.explore_alternative {
        let base = sanitized_temp.unwrap_or(crate::config::DEFAULT_LLM_TEMPERATURE);
        Some(base.max(0.75))
    } else {
        sanitized_temp
    };

    let (response, usage) = record_llm_call_with_temperature(
        llm,
        LlmCallType::SchemaDiscovery,
        system,
        &user,
        effective_temperature,
        history,
        event_tx,
    )
    .await?;

    let cleaned = extract_json_object(&response);

    let parsed: serde_json::Value = serde_json::from_str(cleaned).map_err(|e| {
        anyhow!(
            "LLM schema response is not valid JSON: {}. Raw: {}",
            e,
            cleaned
        )
    })?;
    // Loose array shapes (`{"field": ["Date", "Amount"]}` or `{"field": "array"}`)
    // are normalized to the canonical `{"type":"array","columns":{...}}` form so
    // the codegen stage recognizes them as arrays instead of scalar fields.
    let parsed = normalize_schema_arrays(parsed);

    if parsed.as_object().is_none_or(|o| o.is_empty()) {
        return Err(anyhow!(
            "LLM returned empty schema object. Raw: {}",
            cleaned
        ));
    }

    Ok((parsed.to_string(), usage))
}

const MAX_CUSTOM_PROMPT_CHARS: usize = 8_000;
const MAX_PREVIOUS_SCHEMA_CHARS: usize = 16_000;

fn build_schema_discovery_user_prompt(
    effective_grid: &str,
    options: &SchemaDiscoveryOptions<'_>,
) -> String {
    let mut sections: Vec<String> = Vec::new();

    if let Some(prompt) = options.custom_prompt.filter(|p| !p.trim().is_empty()) {
        sections.push(format!(
            "User instructions (follow these over the default behaviour, e.g. when the \
             document is a repeated table, emit an array field for its rows):\n{}",
            templates::cap_blob(prompt.trim(), MAX_CUSTOM_PROMPT_CHARS)
        ));
    }

    let prev = options.previous_schema.filter(|s| !s.trim().is_empty());
    if options.explore_alternative || prev.is_some() {
        let guidance = "Propose an alternative, refined schema rather than echoing the exact same keys — capture overlooked fields, break down composite blocks, or restructure repeating tables into array fields where appropriate.";
        if let Some(previous_schema) = prev {
            sections.push(format!(
                "Alternative schema guidance: {}\n\nPrevious schema:\n{}",
                guidance,
                templates::cap_blob(previous_schema.trim(), MAX_PREVIOUS_SCHEMA_CHARS)
            ));
        } else {
            sections.push(format!("Alternative schema guidance: {}", guidance));
        }
    }

    if let Some(nonce) = options.variation_nonce {
        sections.push(format!("[attempt #{}]", nonce));
    }

    sections.push(templates::schema_discovery_user(effective_grid));
    sections.join("\n\n")
}

/// Extracts the balanced top-level `{...}` JSON object from an LLM response,
/// handling optional markdown code fences and preamble/postamble prose.
pub(crate) fn extract_json_object(raw: &str) -> &str {
    let trimmed = raw.trim();

    if let Some(fence_start) = trimmed.find("```") {
        let after_ticks = &trimmed[fence_start + 3..];
        let body_start = after_ticks.find('\n').map_or(0, |i| i + 1);
        let after_header = &after_ticks[body_start..];
        if let Some(fence_end) = after_header.find("```") {
            let fenced = after_header[..fence_end].trim();
            if let Some(obj) = find_balanced_json_object(fenced) {
                return obj;
            }
        }
    }

    find_balanced_json_object(trimmed).unwrap_or(trimmed)
}

fn find_balanced_json_object(s: &str) -> Option<&str> {
    let mut first_candidate: Option<&str> = None;
    let mut search_from = 0usize;

    while let Some(rel_start) = s[search_from..].find('{') {
        let start = search_from + rel_start;
        if let Some(end) = balanced_object_end(s, start) {
            let candidate = &s[start..end];
            if first_candidate.is_none() {
                first_candidate = Some(candidate);
            }
            if serde_json::from_str::<serde_json::Value>(candidate).is_ok() {
                return Some(candidate);
            }
        }
        search_from = start + 1;
    }

    first_candidate
}

fn balanced_object_end(s: &str, start: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (idx, ch) in s[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + idx + ch.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

/// Normalizes the several shapes an LLM may use for a repeated/table field into
/// the canonical `{"type": "array", "columns": {"<label>": "<key>"}}` object
/// that `parse_schema_fields` and the codegen expect.
///
/// Handles:
/// - `{"field": ["Date", "Amount"]}` → array with derived snake_case keys.
/// - `{"field": "array"}` → array with no columns (codegen falls back to the
///   deterministically detected transaction columns).
/// - `{"field": {"type": "array", ...}}` → left untouched.
fn normalize_schema_arrays(parsed: serde_json::Value) -> serde_json::Value {
    let Some(obj) = parsed.as_object() else {
        return parsed;
    };
    let mut out = serde_json::Map::with_capacity(obj.len());
    for (key, val) in obj {
        let normalized = match val {
            serde_json::Value::Array(items) if items.iter().all(|i| i.is_string()) => {
                let columns: serde_json::Map<String, serde_json::Value> = items
                    .iter()
                    .filter_map(|i| i.as_str())
                    .filter(|label| !label.trim().is_empty())
                    .map(|label| {
                        let label = label.trim();
                        (
                            label.to_string(),
                            serde_json::Value::String(header_key(label)),
                        )
                    })
                    .collect();
                serde_json::json!({ "type": "array", "columns": columns })
            }
            serde_json::Value::String(t) if t.eq_ignore_ascii_case("array") => {
                serde_json::json!({ "type": "array", "columns": {} })
            }
            other => other.clone(),
        };
        out.insert(key.clone(), normalized);
    }
    serde_json::Value::Object(out)
}

#[tracing::instrument(skip_all)]
pub fn discover_schema_offline(_ascii_grid: &str) -> String {
    FALLBACK_SCHEMA.to_string()
}

/// Heuristic schema inference from document text spans.
/// Finds label:value pairs (either split across spans or inline in one span),
/// infers types from sample values, returns JSON schema.
pub fn infer_schema(spans: &[TextSpan]) -> String {
    let features = crate::features::DocumentFeatures::compute(spans);
    infer_schema_with_features(spans, &features)
}

/// Like `infer_schema`, but reuses precomputed document features (quality gate,
/// font stats, key-value pairs) so callers don't re-run the detectors.
pub fn infer_schema_with_features(
    spans: &[TextSpan],
    features: &crate::features::DocumentFeatures,
) -> String {
    let quality = &features.quality;
    if quality.has_encoding_issues {
        tracing::warn!(
            "infer_schema: text-quality gate flagged {} page(s) as garbled: {:?}",
            quality.pages_needing_ocr.len(),
            quality.reasons_by_page,
        );
    }
    let font_stats = &features.font_stats;

    let mut fields: Vec<(String, String)> = Vec::new();
    let mut seen = HashSet::new();
    let tolerance = 14.0;
    // Bucket spans by y-band so right-neighbour lookups scan only nearby bands
    // instead of every span (was O(labels × N)).
    let y_index = build_y_index(spans, tolerance);

    for span in spans {
        let text = span.text.trim();
        let Some(colon_idx) = text.find(':') else {
            continue;
        };
        let label = text[..colon_idx].trim();
        if label.is_empty() || label.len() > 40 || !label.chars().any(|c| c.is_alphabetic()) {
            continue;
        }
        // A label whose first token is a date (e.g. "01Nov2023 Purchasense:")
        // is a transaction line, not a document field — those are handled by the
        // transaction-column detector / array field.
        if label
            .split_whitespace()
            .next()
            .is_some_and(crate::geometry::looks_like_date)
        {
            continue;
        }
        // Font-aware prose filter: long text at the most-common body size
        // that happens to contain a colon is prose, not a field label.
        if !span.is_bold && span.font_size > 0.0 {
            let rarity = optimus_core::font_size_rarity(span.font_size, font_stats);
            let at_body_size = (span.font_size - font_stats.most_common_size).abs() < 0.5;
            if at_body_size && rarity < 0.4 && text.chars().count() > 40 {
                continue;
            }
        }
        let inline_val = text[colon_idx + 1..].trim();
        let field_name: String = label
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == ' ')
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("_");
        if !seen.insert(field_name.clone()) {
            continue;
        }
        let field_type = if !inline_val.is_empty() && inline_val.len() <= 80 {
            infer_field_type(inline_val)
        } else {
            right_neighbor_type(spans, &y_index, span, text, tolerance)
        };
        fields.push((field_name, field_type.to_string()));
    }

    // Key-value pass: catch two-span layouts without a colon
    // ("Invoice Number" + "INV-001" separated by a wide gap). Deduped against
    // colon-detected fields; the alpha-label + wide-gap guards keep
    // transaction-table column splits out.
    for kv in &features.key_value_pairs {
        let field_name: String = kv
            .label
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == ' ')
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("_");
        if field_name.is_empty() || !seen.insert(field_name.clone()) {
            continue;
        }
        let field_type = if kv.value.len() <= 80 {
            infer_field_type(&kv.value)
        } else {
            "string"
        };
        fields.push((field_name, field_type.to_string()));
    }

    if fields.is_empty() {
        // No labels detected: report an honestly empty schema instead of the
        // invoice-shaped FALLBACK_SCHEMA, which sent label-less documents
        // (e.g. prose-only PDFs) down a compile path that inevitably failed
        // validation against phantom invoice fields. Callers that need a
        // placeholder (offline LLM discovery) use FALLBACK_SCHEMA explicitly;
        // the runtime guards the empty case with a clear error.
        return "{}".to_string();
    }
    let obj: serde_json::Value = fields
        .into_iter()
        .map(|(k, v)| (k, serde_json::Value::String(v)))
        .collect();
    serde_json::to_string(&obj).unwrap_or_else(|_| FALLBACK_SCHEMA.to_string())
}

/// Detects transaction-table columns from document spans, returning (label, output key)
/// pairs. A transaction table is recognized when at least 3 date-like cells (DD-MMM-YYYY)
/// share a column, and a header row with recognized column keywords sits above them.
pub fn detect_transactions_columns(spans: &[TextSpan]) -> Vec<(String, String)> {
    let date_rows: Vec<&TextSpan> = spans
        .iter()
        .filter(|s| crate::geometry::looks_like_date(&s.text))
        .collect();
    if date_rows.len() < 3 {
        return Vec::new();
    }
    let x0 = date_rows[0].x0;
    let aligned: Vec<&TextSpan> = date_rows
        .iter()
        .filter(|s| (s.x0 - x0).abs() < 20.0)
        .copied()
        .collect();
    if aligned.len() < 3 {
        return Vec::new();
    }

    // Topmost date cell marks the first table row (y grows upward); scan spans
    // above it from closest-to-table upward, keeping recognized header keywords.
    let first_row_y = aligned.iter().map(|s| s.y0).fold(f32::MIN, f32::max);
    let mut candidates: Vec<&TextSpan> = spans
        .iter()
        .filter(|s| s.y0 > first_row_y && s.y0 <= first_row_y + 40.0 && s.x0 >= 20.0)
        .collect();
    candidates.sort_by(|a, b| a.y0.partial_cmp(&b.y0).unwrap_or(std::cmp::Ordering::Equal));

    let mut headers: Vec<(String, String)> = Vec::new();
    let mut used = HashSet::new();
    for s in candidates {
        let label = s.text.trim();
        if label.is_empty() {
            continue;
        }
        let key = header_key(label);
        let known = matches!(
            key.as_str(),
            "date"
                | "narration"
                | "amount"
                | "units"
                | "price"
                | "balance"
                | "withdrawal"
                | "deposit"
                | "chq_ref"
        );
        if !known || !used.insert(key.clone()) {
            continue;
        }
        headers.push((label.to_string(), key));
    }

    if headers.len() < 3 || !headers.iter().any(|(_, k)| k == "date") {
        return Vec::new();
    }
    headers
}

/// Maps a table header label to a normalized snake_case output key.
pub fn header_key(label: &str) -> String {
    let l = label
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if let Some(k) = match l.as_str() {
        "date" => Some("date"),
        "transaction" | "narration" | "description" | "particulars" => Some("narration"),
        "amount" | "amount (inr)" => Some("amount"),
        "units" => Some("units"),
        "price" | "price per unit" | "price unit" | "nav price" => Some("price"),
        "balance" | "balance (inr)" | "closing balance" => Some("balance"),
        "withdrawal" | "debit" | "withdrawn" | "paid out" => Some("withdrawal"),
        "deposit" | "credit" | "paid in" => Some("deposit"),
        "chq" | "cheque" | "ref" | "reference" | "chq/ref" => Some("chq_ref"),
        _ => None,
    } {
        return k.to_string();
    }
    l.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join("_")
}

/// Buckets span indices by rounded y-center so a label's right-neighbour lookup
/// scans only the nearby bands instead of every span.
fn build_y_index(spans: &[TextSpan], tolerance: f32) -> HashMap<i32, Vec<usize>> {
    let bucket = tolerance.max(1.0);
    let mut index: HashMap<i32, Vec<usize>> = HashMap::new();
    for (i, s) in spans.iter().enumerate() {
        let key = (((s.y0 + s.y1) / 2.0) / bucket).floor() as i32;
        index.entry(key).or_default().push(i);
    }
    index
}

/// Inferred type of the nearest right-neighbour value of `span`, searching only
/// the y-bands that can contain a span within `tolerance` of the label.
fn right_neighbor_type<'a>(
    spans: &'a [TextSpan],
    y_index: &HashMap<i32, Vec<usize>>,
    span: &TextSpan,
    label_text: &str,
    tolerance: f32,
) -> &'a str {
    let c = (span.y0 + span.y1) / 2.0;
    let bucket = tolerance.max(1.0);
    let key = (c / bucket).floor() as i32;
    let mut best: Option<&TextSpan> = None;
    let mut best_dx = f32::MAX;
    for k in (key - 1)..=(key + 1) {
        let Some(ids) = y_index.get(&k) else {
            continue;
        };
        for &i in ids {
            let o = &spans[i];
            if o.x0 < span.x1 || o.text.trim() == label_text {
                continue;
            }
            let cb = (o.y0 + o.y1) / 2.0;
            if (c - cb).abs() > tolerance {
                continue;
            }
            let dx = o.x0 - span.x1;
            if dx < best_dx {
                best_dx = dx;
                best = Some(o);
            }
        }
    }
    best.map(|v| infer_field_type(v.text.trim()))
        .unwrap_or("string")
}

fn infer_field_type(sample: &str) -> &str {
    let s = sample.trim();
    if s.is_empty() || s.len() > 100 {
        return "string";
    }
    // ISO date: YYYY-MM-DD with valid ranges
    if s.len() == 10 && s.chars().filter(|c| *c == '-').count() == 2 {
        let parts: Vec<&str> = s.split('-').collect();
        if parts.len() == 3
            && parts.iter().all(|p| p.len() == 4 || p.len() == 2)
            && parts.iter().all(|p| p.chars().all(|c| c.is_numeric()))
        {
            if let (Ok(y), Ok(m), Ok(d)) = (
                parts[0].parse::<u16>(),
                parts[1].parse::<u8>(),
                parts[2].parse::<u8>(),
            ) {
                if (2020..=2099).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d) {
                    return "date";
                }
            }
        }
    }
    // US date: M[M]/D[D]/YYYY or MM/DD/YYYY with valid ranges
    if s.chars().filter(|c| *c == '/').count() == 2 {
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_numeric()))
        {
            if let (Ok(m), Ok(d), Ok(y)) = (
                parts[0].parse::<u8>(),
                parts[1].parse::<u8>(),
                parts[2].parse::<u16>(),
            ) {
                if (1..=12).contains(&m) && (1..=31).contains(&d) && (2020..=2099).contains(&y) {
                    return "date";
                }
            }
        }
    }
    // Currency: $X.XX (also handles thousand-separated like $1,000.50)
    if s.starts_with('$') && s.len() > 1 {
        let rest = &s[1..];
        if !rest.is_empty()
            && rest.chars().all(|c| c.is_numeric() || c == '.' || c == ',')
            && rest.chars().filter(|c| *c == '.').count() <= 1
        {
            return "number";
        }
    }
    // Percentage: handles "99.9%", "1,000%", "50%" etc.
    if s.ends_with('%') && s.len() > 1 {
        let body = &s[..s.len() - 1];
        if !body.is_empty()
            && body.chars().all(|c| c.is_numeric() || c == '.' || c == ',')
            && body.chars().filter(|c| *c == '.').count() <= 1
        {
            return "number";
        }
    }
    // Number: digits, at most 2 non-digit chars (decimal, comma, minus)
    let digits: String = s.chars().filter(|c| c.is_numeric()).collect();
    if !digits.is_empty() {
        let non_digit = s.chars().filter(|c| !c.is_numeric()).count();
        if non_digit <= 3
            && !s.chars().any(|c| c.is_alphabetic())
            && s.chars().filter(|c| *c == '-').count() <= 1
            && s.chars().filter(|c| *c == '.').count() <= 1
        {
            return "number";
        }
    }
    "string"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_spans() -> Vec<TextSpan> {
        vec![
            TextSpan {
                text: "INVOICE".into(),
                x0: 50.0,
                y0: 750.0,
                x1: 150.0,
                y1: 770.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Invoice Number:".into(),
                x0: 50.0,
                y0: 700.0,
                x1: 160.0,
                y1: 715.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "INV-2026-001".into(),
                x0: 180.0,
                y0: 700.0,
                x1: 280.0,
                y1: 715.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Date:".into(),
                x0: 50.0,
                y0: 680.0,
                x1: 100.0,
                y1: 695.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "2026-05-23".into(),
                x0: 180.0,
                y0: 680.0,
                x1: 270.0,
                y1: 695.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Bill To:".into(),
                x0: 50.0,
                y0: 630.0,
                x1: 100.0,
                y1: 645.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Acme Corp".into(),
                x0: 50.0,
                y0: 610.0,
                x1: 120.0,
                y1: 625.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Total:".into(),
                x0: 400.0,
                y0: 400.0,
                x1: 450.0,
                y1: 415.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "$500.50".into(),
                x0: 500.0,
                y0: 400.0,
                x1: 555.0,
                y1: 415.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
        ]
    }

    #[test]
    fn test_infer_schema() {
        let spans = mock_spans();
        let schema = infer_schema(&spans);
        let parsed: serde_json::Value = serde_json::from_str(&schema).unwrap();
        let obj = parsed.as_object().unwrap();
        assert!(obj.contains_key("invoice_number"));
        assert!(obj.contains_key("date"));
        assert!(obj.contains_key("total"));
        assert_eq!(obj["invoice_number"], "string");
        assert_eq!(obj["date"], "date");
        assert_eq!(obj["total"], "number");
    }

    #[test]
    fn test_normalize_schema_arrays() {
        // `{"field": "array"}` → canonical array object.
        let v = normalize_schema_arrays(serde_json::json!({"transactions": "array"}));
        assert_eq!(v["transactions"]["type"], "array");
        assert!(v["transactions"]["columns"].as_object().unwrap().is_empty());

        // `{"field": ["Date","Amount"]}` → array with derived keys.
        let v = normalize_schema_arrays(serde_json::json!({"txns": ["Date", "Amount"]}));
        assert_eq!(v["txns"]["type"], "array");
        assert_eq!(v["txns"]["columns"]["Date"], "date");
        assert_eq!(v["txns"]["columns"]["Amount"], "amount");

        // Canonical arrays and scalars are preserved.
        let v = normalize_schema_arrays(serde_json::json!({
            "account": "string",
            "transactions": {"type": "array", "columns": {"Date": "date"}}
        }));
        assert_eq!(v["account"], "string");
        assert_eq!(v["transactions"]["columns"]["Date"], "date");
    }

    #[test]
    fn test_infer_schema_skips_transaction_date_labels() {
        // Rows starting with a date ("01Nov2023 Purchasense:") are table rows,
        // not document fields; they must not become scalar schema keys.
        fn s(text: &str) -> TextSpan {
            TextSpan {
                text: text.into(),
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0,
                page: Some(1),
                font_size: 10.0,
                is_bold: false,
                is_italic: false,
            }
        }
        let spans = vec![
            s("01Nov2023 Purchasense: 1234.00"),
            s("Account Number: ABC123"),
        ];
        let schema = infer_schema(&spans);
        let parsed: serde_json::Value = serde_json::from_str(&schema).unwrap();
        let obj = parsed.as_object().unwrap();
        assert!(obj.contains_key("account_number"), "schema: {schema}");
        assert!(
            !obj.keys().any(|k| k.contains("purchasense")),
            "transaction row leaked into schema: {schema}"
        );
    }

    #[test]
    fn test_detect_transactions_columns_compact_dates() {
        // Compact `DDMMMYYYY` dates (no dashes) anchor transaction rows too.
        let mut spans = vec![
            TextSpan {
                text: "Date".into(),
                x0: 28.0,
                y0: 500.0,
                x1: 65.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Transaction".into(),
                x0: 74.0,
                y0: 500.0,
                x1: 300.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Amount".into(),
                x0: 340.0,
                y0: 500.0,
                x1: 372.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
        ];
        for (i, y) in [480.0, 470.0, 460.0].iter().enumerate() {
            let date = format!("0{}Nov202{}", i + 1, 3 - i);
            spans.push(TextSpan {
                text: date,
                x0: 28.0,
                y0: *y,
                x1: 65.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
            spans.push(TextSpan {
                text: "SIP Purchase".into(),
                x0: 74.0,
                y0: *y,
                x1: 300.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
            spans.push(TextSpan {
                text: "7,999.60".into(),
                x0: 340.0,
                y0: *y,
                x1: 372.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
        }

        let cols = detect_transactions_columns(&spans);
        assert!(cols.iter().any(|(l, k)| l == "Date" && k == "date"));
        assert!(cols.iter().any(|(_, k)| k == "amount"));
        assert!(cols.len() >= 3, "detected: {cols:?}");
    }

    #[test]
    fn test_infer_field_type() {
        assert_eq!(infer_field_type("2026-05-23"), "date");
        assert_eq!(infer_field_type("01/15/2026"), "date");
        assert_eq!(infer_field_type("$500.50"), "number");
        assert_eq!(infer_field_type("42"), "number");
        assert_eq!(infer_field_type("99.9%"), "number");
        assert_eq!(infer_field_type("Acme Corp"), "string");
        assert_eq!(infer_field_type(""), "string");
    }

    #[test]
    fn test_detect_transactions_columns() {
        let mut spans = vec![
            TextSpan {
                text: "Date".into(),
                x0: 28.0,
                y0: 500.0,
                x1: 65.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Transaction".into(),
                x0: 74.0,
                y0: 500.0,
                x1: 300.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Amount".into(),
                x0: 340.0,
                y0: 500.0,
                x1: 372.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Units".into(),
                x0: 402.0,
                y0: 500.0,
                x1: 430.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Price".into(),
                x0: 461.0,
                y0: 500.0,
                x1: 488.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
            TextSpan {
                text: "Balance".into(),
                x0: 538.0,
                y0: 500.0,
                x1: 566.0,
                y1: 509.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
        ];
        for (i, y) in [480.0, 470.0, 460.0].iter().enumerate() {
            let date = format!("0{}-Jan-202{}", i + 1, 5 - i);
            spans.push(TextSpan {
                text: date,
                x0: 28.0,
                y0: *y,
                x1: 65.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
            spans.push(TextSpan {
                text: "SIP Purchase".into(),
                x0: 74.0,
                y0: *y,
                x1: 300.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
            spans.push(TextSpan {
                text: "7,999.60".into(),
                x0: 340.0,
                y0: *y,
                x1: 372.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
            spans.push(TextSpan {
                text: "67.647".into(),
                x0: 402.0,
                y0: *y,
                x1: 430.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
            spans.push(TextSpan {
                text: "118.2548".into(),
                x0: 461.0,
                y0: *y,
                x1: 488.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
            spans.push(TextSpan {
                text: "2,285.727".into(),
                x0: 538.0,
                y0: *y,
                x1: 566.0,
                y1: y + 9.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            });
        }

        let cols = detect_transactions_columns(&spans);
        assert!(cols.iter().any(|(l, k)| l == "Date" && k == "date"));
        assert!(cols
            .iter()
            .any(|(l, k)| l == "Transaction" && k == "narration"));
        assert!(cols.iter().any(|(l, k)| l == "Amount" && k == "amount"));
        assert!(cols.iter().any(|(l, k)| l == "Balance" && k == "balance"));
        assert!(cols.len() >= 3);
    }

    #[test]
    fn test_infer_schema_font_aware_prose_filter() {
        // Long colon-prose at the most-common body size is skipped; a short
        // label at the same size is kept.
        fn s(text: &str, font_size: f32, bold: bool) -> TextSpan {
            TextSpan {
                text: text.into(),
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 10.0,
                page: Some(1),
                font_size,
                is_bold: bold,
                is_italic: false,
            }
        }
        let spans = vec![
            s("body text appears here and there", 10.0, false),
            s(
                "Please note: this long sentence is body prose not a field label",
                10.0,
                false,
            ),
            s("Invoice Number: INV-001", 10.0, true),
            s("Total: $500.50", 14.0, false),
        ];
        let schema = infer_schema(&spans);
        let parsed: serde_json::Value = serde_json::from_str(&schema).unwrap();
        let obj = parsed.as_object().unwrap();
        assert!(
            obj.contains_key("invoice_number"),
            "bold label missed: {schema}"
        );
        assert!(
            obj.contains_key("total"),
            "rare-size label missed: {schema}"
        );
        assert!(
            !obj.contains_key("please_note"),
            "body prose should not become a schema field: {schema}"
        );
    }

    #[test]
    fn infer_schema_on_prose_only_spans_is_empty_object() {
        // No labels anywhere: the schema must be honestly empty, not the
        // invoice-shaped fallback (which produced phantom-field compile
        // failures on prose-only documents).
        fn s(text: &str) -> TextSpan {
            TextSpan {
                text: text.into(),
                x0: 0.0,
                y0: 0.0,
                x1: 100.0,
                y1: 12.0,
                page: Some(1),
                font_size: 12.0,
                is_bold: false,
                is_italic: false,
            }
        }
        let spans = vec![
            s("This is just a paragraph of ordinary prose text."),
            s("It has no labels and no key value pairs at all."),
        ];
        assert_eq!(infer_schema(&spans), "{}");
        assert_eq!(crate::discover_schema_from_spans(&spans), "{}");
    }

    #[test]
    fn extract_json_object_handles_fences_preamble_and_strings() {
        let fenced = "Here is the schema you requested:\n```json\n{\"vendor_name\":\"string\",\"items\":{\"type\":\"array\",\"columns\":{\"Item\":\"item\",\"Price\":\"price\"}}}\n```\nLet me know if you need changes!";
        let extracted = extract_json_object(fenced);
        let v: serde_json::Value = serde_json::from_str(extracted).unwrap();
        assert_eq!(v["vendor_name"], "string");
        assert_eq!(v["items"]["type"], "array");

        let with_braces_in_string =
            "Note {draft}: {\"note\":\"value with {nested} braces\",\"total\":\"number\"} -- end";
        let extracted2 = extract_json_object(with_braces_in_string);
        let v2: serde_json::Value = serde_json::from_str(extracted2).unwrap();
        assert_eq!(v2["note"], "value with {nested} braces");
        assert_eq!(v2["total"], "number");
    }

    #[tokio::test]
    async fn discover_schema_llm_with_options_routes_temperature_and_cleans_json() {
        use std::sync::Mutex;

        struct MockLlm {
            calls: Mutex<Vec<(String, Option<f32>)>>,
            reply: String,
        }

        #[async_trait::async_trait]
        impl LlmProvider for MockLlm {
            async fn complete(&self, _system: &str, _user: &str) -> Result<(String, TokenUsage)> {
                self.calls.lock().unwrap().push(("complete".into(), None));
                Ok((self.reply.clone(), TokenUsage::default()))
            }

            async fn complete_with_temperature(
                &self,
                _system: &str,
                _user: &str,
                temperature: f32,
            ) -> Result<(String, TokenUsage)> {
                self.calls
                    .lock()
                    .unwrap()
                    .push(("complete_with_temperature".into(), Some(temperature)));
                Ok((self.reply.clone(), TokenUsage::default()))
            }

            fn model_name(&self) -> &str {
                "mock-model"
            }

            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let llm = MockLlm {
            calls: Mutex::new(Vec::new()),
            reply: "Sure! Here is the schema:\n```json\n{\"receipt_id\":\"string\",\"amount\":\"number\"}\n```\nHope this helps.".into(),
        };

        let (schema_default, _) =
            discover_schema_llm("Receipt ID: R-1", Some(&llm), None, None, None)
                .await
                .unwrap();
        let (schema_temp, _) = discover_schema_llm_with_options(
            "Receipt ID: R-1",
            Some(&llm),
            None,
            Some(0.7),
            None,
            None,
        )
        .await
        .unwrap();

        let calls = llm.calls.lock().unwrap();
        assert_eq!(calls[0], ("complete".to_string(), None));
        assert_eq!(
            calls[1],
            ("complete_with_temperature".to_string(), Some(0.7))
        );

        let v1: serde_json::Value = serde_json::from_str(&schema_default).unwrap();
        let v2: serde_json::Value = serde_json::from_str(&schema_temp).unwrap();
        assert_eq!(v1["receipt_id"], "string");
        assert_eq!(v2["amount"], "number");
    }

    #[tokio::test]
    async fn discover_schema_llm_with_config_rejects_empty_grid() {
        let err = discover_schema_llm_with_config(
            "   \n  ",
            None,
            SchemaDiscoveryOptions::default(),
            None,
            None,
        )
        .await
        .expect_err("empty grid must be rejected");
        assert!(err.to_string().contains("empty"), "{err}");
    }

    #[tokio::test]
    async fn discover_schema_llm_with_config_explore_alternative_and_compact_fallback() {
        use std::sync::Mutex;

        struct CapturingLlm {
            calls: Mutex<Vec<(String, String, Option<f32>)>>,
            reply: String,
        }

        #[async_trait::async_trait]
        impl LlmProvider for CapturingLlm {
            async fn complete(&self, system: &str, user: &str) -> Result<(String, TokenUsage)> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((system.into(), user.into(), None));
                Ok((self.reply.clone(), TokenUsage::default()))
            }

            async fn complete_with_temperature(
                &self,
                system: &str,
                user: &str,
                temperature: f32,
            ) -> Result<(String, TokenUsage)> {
                self.calls
                    .lock()
                    .unwrap()
                    .push((system.into(), user.into(), Some(temperature)));
                Ok((self.reply.clone(), TokenUsage::default()))
            }

            fn model_name(&self) -> &str {
                "mock-schema-explorer"
            }

            fn cost_config(&self) -> (f64, f64) {
                (0.0, 0.0)
            }
        }

        let llm = CapturingLlm {
            calls: Mutex::new(Vec::new()),
            reply: r#"{"policy_number":"string","filing_date":"date"}"#.into(),
        };

        let prev_schema = r#"{"invoice_number":"string"}"#;
        let (schema, _) = discover_schema_llm_with_config(
            "Policy Number: POL-77\nFiling Date: 2026-01-15",
            Some(&llm),
            SchemaDiscoveryOptions {
                temperature: Some(0.2),
                previous_schema: Some(prev_schema),
                explore_alternative: true,
                variation_nonce: Some(7),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();

        // When compact_grid collapses everything (e.g., dot-only line), fall back to raw ascii_grid.
        let _ = discover_schema_llm_with_config(
            "...........",
            Some(&llm),
            SchemaDiscoveryOptions::default(),
            None,
            None,
        )
        .await
        .unwrap();

        let calls = llm.calls.lock().unwrap();
        let (sys, user, temp) = &calls[0];
        assert!(sys.contains("invoice_number"));
        assert!(sys.contains("--font-stats--"));
        assert!(user.contains(prev_schema), "user prompt: {user}");
        assert!(user.contains("[attempt #7]"), "user prompt: {user}");
        assert!(
            temp.is_some_and(|t| t >= 0.75),
            "expected boosted temperature >= 0.75, got {:?}",
            temp
        );

        let parsed: serde_json::Value = serde_json::from_str(&schema).unwrap();
        assert_eq!(parsed["policy_number"], "string");

        let (_, fallback_user, fallback_temp) = &calls[1];
        assert!(fallback_user.contains("..........."));
        assert_eq!(*fallback_temp, None);
    }

    #[test]
    fn build_schema_discovery_user_prompt_caps_custom_prompt_and_previous_schema() {
        let huge_prompt = "p".repeat(MAX_CUSTOM_PROMPT_CHARS + 500);
        let huge_prev = "s".repeat(MAX_PREVIOUS_SCHEMA_CHARS + 500);

        let user = build_schema_discovery_user_prompt(
            "Doc: 123",
            &SchemaDiscoveryOptions {
                custom_prompt: Some(&huge_prompt),
                previous_schema: Some(&huge_prev),
                explore_alternative: true,
                ..Default::default()
            },
        );

        assert!(user.contains("[truncated: showing 8000 of 8500 chars]"));
        assert!(user.contains("[truncated: showing 16000 of 16500 chars]"));
        assert!(
            user.len() < huge_prompt.len() + huge_prev.len(),
            "prompt should be bounded: len={}",
            user.len()
        );
    }
}
