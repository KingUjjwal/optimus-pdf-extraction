//! Deterministic key-value (`Field: Value`) detection from text spans.
//!
//! Invoice/statement headers are usually rendered as a short label span
//! followed by a value span separated by a wide horizontal gap, or as a
//! single `Label: value` inline span. This module detects both layouts
//! without an LLM, giving schema inference a strong prior and the offline
//! codegen path a deterministic fallback. Adapted from firecrawl/pdf-inspector
//! `try_build_key_value_table_from_rows`.
//!
//! The wide-gap layout requires EXACTLY two spans per row (one label + one
//! value). Rows of three or more spans are table/line-item rows ("Widget  2
//! 5.00  10.00"), whose widest gap is not a label/value boundary.

use crate::geometry::{group_rows, merge_row_fragments};
use optimus_core::TextSpan;

/// A detected `Label: value` pair.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KvField {
    pub label: String,
    pub value: String,
}

/// Detect key-value pairs in a span set.
///
/// Two layouts are recognized per visual row:
/// - a single span containing a colon: `"Invoice Number: INV-001"`
/// - exactly two spans (one label + one value) separated by a wide x-gap:
///   `Invoice Number` + `INV-001`
///
/// Guards keep prose and transaction-table rows out: labels are short,
/// alpha-containing, and deduplicated; values are non-empty.
pub fn detect_key_value_pairs(spans: &[TextSpan]) -> Vec<KvField> {
    let rows = group_rows(spans, 4.0);
    // Merge tight horizontal kerning fragments within each row up-front so split
    // labels ("Invoice" + "Number:") become cohesive label spans while wide
    // column gaps remain intact.
    let merged_rows: Vec<Vec<TextSpan>> = rows.iter().map(|r| merge_row_fragments(r)).collect();
    let mut fields: Vec<KvField> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (row_idx, row) in merged_rows.iter().enumerate() {
        // Single span: either inline `Label: value` or standalone `Label:` above its value.
        if row.len() == 1 {
            if let Some(pair) = split_inline_colon(&row[0].text) {
                push_unique(&mut fields, &mut seen, pair);
                continue;
            }
            if let Some(pair) = detect_stacked_pair(&row[0], row_idx, &merged_rows) {
                push_unique(&mut fields, &mut seen, pair);
            }
            continue;
        }

        // Check if every segment on a multi-span row is an inline `Label: value`
        // (e.g. two-column header row: `"Date: 2026-01-01    Status: Paid"`).
        let all_inline: Option<Vec<KvField>> =
            row.iter().map(|s| split_inline_colon(&s.text)).collect();
        if let Some(pairs) = all_inline {
            for pair in pairs {
                push_unique(&mut fields, &mut seen, pair);
            }
            continue;
        }

        // Split wide horizontal gaps cleanly.
        let mut sorted: Vec<&TextSpan> = row.iter().collect();
        sorted.sort_by(|a, b| a.x0.total_cmp(&b.x0));

        // Only a true two-span label/value row qualifies when values lack colons;
        // 3–5 column line-item rows ("Widget 2 5.00 10.00") must not become KVs.
        if sorted.len() == 2 {
            let gap = sorted[1].x0 - sorted[0].x1;
            if gap >= 10.0 {
                let label = sorted[0].text.trim_end_matches(':').trim().to_string();
                let value = sorted[1].text.trim().to_string();
                if is_valid_label(&label) && !value.is_empty() && !is_toc_entry(&label, &value) {
                    push_unique(&mut fields, &mut seen, KvField { label, value });
                }
                continue;
            }
        }

        // Multi-column form row with paired gaps (e.g. `Date: | 2026-01-01 | Status: | Paid`
        // where each colon-ending label immediately precedes its value).
        if sorted.len() >= 4 && sorted.len().is_multiple_of(2) {
            let mut pairs = Vec::new();
            let mut valid = true;
            for chunk in sorted.as_chunks::<2>().0 {
                let l_raw = chunk[0].text.trim();
                let v_raw = chunk[1].text.trim();
                let gap = chunk[1].x0 - chunk[0].x1;
                if l_raw.ends_with(':') && gap >= 6.0 && !v_raw.is_empty() && !v_raw.ends_with(':')
                {
                    let label = l_raw.trim_end_matches(':').trim().to_string();
                    if is_valid_label(&label) {
                        pairs.push(KvField {
                            label,
                            value: v_raw.to_string(),
                        });
                        continue;
                    }
                }
                valid = false;
                break;
            }
            if valid {
                for pair in pairs {
                    push_unique(&mut fields, &mut seen, pair);
                }
            }
        }
    }

    fields
}

/// Detect form-style stacked `Label:` with its value directly below (`Bill To:` / `Acme Corp`).
/// `merged_rows` is sorted ascending in y (bottom-to-top in PDF coordinates), so
/// the visual row immediately below `row_idx` is `row_idx - 1`.
fn detect_stacked_pair(
    label_span: &TextSpan,
    row_idx: usize,
    merged_rows: &[Vec<TextSpan>],
) -> Option<KvField> {
    if row_idx == 0 {
        return None;
    }
    let raw = label_span.text.trim();
    if !raw.ends_with(':') {
        return None;
    }
    let label = raw.trim_end_matches(':').trim();
    if !is_valid_label(label) {
        return None;
    }
    let next_row = &merged_rows[row_idx - 1];
    if next_row.len() != 1 {
        return None;
    }
    let val_span = &next_row[0];
    if label_span.page.is_some() && val_span.page.is_some() && label_span.page != val_span.page {
        return None;
    }
    let dy = label_span.y0 - val_span.y0;
    if !(2.0..=28.0).contains(&dy) {
        return None;
    }
    // Same column alignment check.
    let x_close = (val_span.x0 - label_span.x0).abs() <= 24.0
        || (val_span.x0 <= label_span.x1 && val_span.x1 >= label_span.x0);
    if !x_close {
        return None;
    }
    let val = val_span.text.trim();
    // Skip prose paragraphs under section headings ("Summary:\nThis quarter...").
    if val.is_empty()
        || val.len() > 48
        || val.split_whitespace().count() > 6
        || val.ends_with(':')
        || val.ends_with('.')
        || val.contains(':')
    {
        return None;
    }
    Some(KvField {
        label: label.to_string(),
        value: val.to_string(),
    })
}

/// True when a wide-gap pair is a table-of-contents entry rather than a real
/// field: the value is a bare page number (1-3 digits) and the label carries
/// no colon signal (TOC entries read "Introduction ..... 5").
///
/// Page numbers are capped at 3 digits so 4-digit numeric *fields* such as
/// `Year  2026` are not misclassified as TOC entries.
pub fn is_toc_entry(label: &str, value: &str) -> bool {
    let value_trimmed = value.trim();
    let is_page_number = !value_trimmed.is_empty()
        && value_trimmed.chars().all(|c| c.is_ascii_digit())
        && value_trimmed.len() <= 3;
    is_page_number && !label.trim_end().ends_with(':')
}

/// A plausible field label: short, non-empty, and alpha-containing. Shared by
/// the inline-colon and wide-gap layouts so both apply identical guards.
fn is_valid_label(label: &str) -> bool {
    let l = label.trim();
    !l.is_empty()
        && l.len() <= 40
        && l.chars().any(|c| c.is_alphabetic())
        && !l
            .split_whitespace()
            .next()
            .is_some_and(crate::geometry::looks_like_date)
}

/// Split a single `Label: value` span at the first colon.
fn split_inline_colon(text: &str) -> Option<KvField> {
    let idx = text.find(':')?;
    let label = text[..idx].trim();
    let value = text[idx + 1..].trim();
    if !is_valid_label(label) || value.is_empty() {
        return None;
    }
    Some(KvField {
        label: label.to_string(),
        value: value.to_string(),
    })
}

fn push_unique(
    fields: &mut Vec<KvField>,
    seen: &mut std::collections::HashSet<String>,
    pair: KvField,
) {
    let key = pair.label.to_lowercase();
    if seen.insert(key) {
        fields.push(pair);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, x0: f32, y: f32) -> TextSpan {
        let w = text.chars().count() as f32 * 5.0;
        TextSpan {
            text: text.into(),
            x0,
            y0: y,
            x1: x0 + w,
            y1: y + 12.0,
            page: Some(1),
            font_size: 10.0,
            is_bold: false,
            is_italic: false,
        }
    }

    #[test]
    fn inline_colon_split() {
        let spans = vec![span("Invoice Number: INV-2026-001", 0.0, 0.0)];
        let pairs = detect_key_value_pairs(&spans);
        assert_eq!(
            pairs,
            vec![KvField {
                label: "Invoice Number".into(),
                value: "INV-2026-001".into()
            }]
        );
    }

    #[test]
    fn two_span_wide_gap_split() {
        let spans = vec![
            span("Invoice Number", 0.0, 0.0),
            span("INV-2026-001", 120.0, 0.0),
        ];
        let pairs = detect_key_value_pairs(&spans);
        assert_eq!(
            pairs,
            vec![KvField {
                label: "Invoice Number".into(),
                value: "INV-2026-001".into()
            }]
        );
    }

    #[test]
    fn line_item_row_is_not_a_key_value_pair() {
        // A 4-column line-item row has wide gaps too, but is not a field.
        let spans = vec![
            span("Widget", 0.0, 0.0),
            span("2", 120.0, 0.0),
            span("5.00", 200.0, 0.0),
            span("10.00", 280.0, 0.0),
        ];
        let pairs = detect_key_value_pairs(&spans);
        assert!(
            pairs.is_empty(),
            "line-item row became a KV field: {pairs:?}"
        );
    }

    #[test]
    fn two_span_row_still_detected_after_line_item_guard() {
        let spans = vec![span("Total:", 0.0, 0.0), span("$500.50", 200.0, 0.0)];
        let pairs = detect_key_value_pairs(&spans);
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].label, "Total");
        assert_eq!(pairs[0].value, "$500.50");
    }

    #[test]
    fn narrow_gap_is_not_a_split() {
        // Two spans close together (e.g. a wrapped phrase) must not split.
        let spans = vec![span("Same", 0.0, 0.0), span("Phrase", 25.0, 0.0)];
        let pairs = detect_key_value_pairs(&spans);
        assert!(pairs.is_empty());
    }

    #[test]
    fn distinct_rows_are_separate_pairs() {
        let spans = vec![
            span("Invoice Number:", 0.0, 0.0),
            span("INV-001", 200.0, 0.0),
            span("Date:", 0.0, 20.0),
            span("2026-05-23", 200.0, 20.0),
        ];
        let pairs = detect_key_value_pairs(&spans);
        assert_eq!(pairs.len(), 2);
        assert!(pairs
            .iter()
            .any(|p| p.label == "Date" && p.value == "2026-05-23"));
    }

    #[test]
    fn digit_only_label_is_rejected() {
        let spans = vec![span("2026: 55", 0.0, 0.0)];
        let pairs = detect_key_value_pairs(&spans);
        assert!(pairs.is_empty());
    }

    #[test]
    fn duplicate_labels_deduplicated() {
        let spans = vec![
            span("Total:", 0.0, 0.0),
            span("$100", 200.0, 0.0),
            span("total:", 0.0, 20.0),
            span("$101", 200.0, 20.0),
        ];
        let pairs = detect_key_value_pairs(&spans);
        assert_eq!(pairs.len(), 1);
    }

    #[test]
    fn toc_page_number_rows_rejected() {
        // TOC entry: label + bare page number across a wide gap.
        let spans = vec![span("Introduction", 0.0, 0.0), span("5", 200.0, 0.0)];
        let pairs = detect_key_value_pairs(&spans);
        assert!(pairs.is_empty(), "TOC entry became a field: {pairs:?}");
    }

    #[test]
    fn is_toc_entry_detection() {
        assert!(is_toc_entry("Introduction", "5"));
        assert!(is_toc_entry("Chapter 2", "12"));
        assert!(!is_toc_entry("Total:", "500")); // colon label keeps it
        assert!(!is_toc_entry("Date", "2026-05-23"));
        assert!(!is_toc_entry("Year", "2026")); // 4-digit field, not a page
    }

    #[test]
    fn wide_gap_long_or_digit_label_rejected() {
        let long = "a".repeat(60);
        let spans = vec![span(&long, 0.0, 0.0), span("value", 400.0, 0.0)];
        assert!(detect_key_value_pairs(&spans).is_empty());

        let spans = vec![span("12345", 0.0, 0.0), span("value", 200.0, 0.0)];
        assert!(detect_key_value_pairs(&spans).is_empty());
    }

    #[test]
    fn detects_two_column_inline_and_stacked_pairs() {
        let spans = vec![
            span("Date: 2026-01-01", 20.0, 200.0),
            span("Status: Paid", 280.0, 200.0),
            span("Bill To:", 20.0, 150.0),
            span("Acme Corp", 20.0, 130.0),
        ];
        let pairs = detect_key_value_pairs(&spans);
        assert!(pairs
            .iter()
            .any(|p| p.label == "Date" && p.value == "2026-01-01"));
        assert!(pairs
            .iter()
            .any(|p| p.label == "Status" && p.value == "Paid"));
        assert!(pairs
            .iter()
            .any(|p| p.label == "Bill To" && p.value == "Acme Corp"));
    }
}
