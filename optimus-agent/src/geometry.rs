//! Shared span geometry helpers used by the deterministic table detectors.
//!
//! `group_rows` was previously duplicated (and quadratic) in both `table_kv`
//! and `table_columns`: for every span it scanned every existing row. Sorting by
//! y and accumulating in a single pass makes it O(N log N) and keeps one
//! implementation.

use optimus_core::TextSpan;

/// Groups spans into visual rows by vertical-center proximity. Spans are sorted
/// by `y0`, then accumulated in one pass: a span joins the current row when its
/// center is within `y_tol` of the row's reference center, otherwise it starts a
/// new row.
///
/// Rows are returned in **ascending y** order — bottom-to-top for real PDFs,
/// whose coordinates are y-up (the top of a page has the LARGEST y). Callers
/// that need the visual top-most row must use the last row, not the first.
pub fn group_rows(spans: &[TextSpan], y_tol: f32) -> Vec<Vec<&TextSpan>> {
    let mut sorted: Vec<&TextSpan> = spans.iter().collect();
    // Sort by (y0, page) so y-ascending reading order is preserved while still
    // keeping distinct unstacked pages separate if two pages share y values.
    sorted.sort_by(|a, b| a.y0.total_cmp(&b.y0).then_with(|| a.page.cmp(&b.page)));

    let mut rows: Vec<Vec<&TextSpan>> = Vec::new();
    let mut row_ref_y = f32::NAN;
    let mut row_page: Option<u32> = None;
    for span in sorted {
        let center = (span.y0 + span.y1) / 2.0;
        let same_page = match (row_page, span.page) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        match rows.last_mut() {
            Some(row) if same_page && (center - row_ref_y).abs() <= y_tol => row.push(span),
            _ => {
                row_ref_y = center;
                row_page = span.page;
                rows.push(vec![span]);
            }
        }
    }
    rows
}

/// Merge tightly spaced horizontal glyph/word fragments within a single visual
/// row (`-2px <= gap < max(2.0, 0.45 * font_size)`), leaving wide column or
/// key-value gaps (`>= 10px`) untouched.
pub fn merge_row_fragments(row: &[&TextSpan]) -> Vec<TextSpan> {
    if row.is_empty() {
        return Vec::new();
    }
    let mut sorted = row.to_vec();
    sorted.sort_by(|a, b| a.x0.total_cmp(&b.x0));

    let mut merged: Vec<TextSpan> = Vec::with_capacity(sorted.len());
    for span in sorted {
        let text = span.text.trim();
        if text.is_empty() {
            continue;
        }
        if let Some(prev) = merged.last_mut() {
            let gap = span.x0 - prev.x1;
            let base_font = prev.font_size.max(span.font_size).max(8.0);
            let merge_thresh = (base_font * 0.45).clamp(2.0, 7.5);
            if (-2.0..merge_thresh).contains(&gap) {
                if gap > (base_font * 0.12).max(0.8) && !prev.text.ends_with(' ') {
                    prev.text.push(' ');
                }
                prev.text.push_str(text);
                prev.x1 = prev.x1.max(span.x1);
                prev.y0 = prev.y0.min(span.y0);
                prev.y1 = prev.y1.max(span.y1);
                prev.font_size = prev.font_size.max(span.font_size);
                prev.is_bold = prev.is_bold || span.is_bold;
                prev.is_italic = prev.is_italic || span.is_italic;
                continue;
            }
        }
        let mut owned = span.clone();
        owned.text = text.to_string();
        merged.push(owned);
    }
    merged
}

/// Partition spans by page and clean rectangular XY-cut whitespace gutters
/// (vertical column gutters `>= 28px`, horizontal band gaps `>= 24px`) so
/// multi-column and multi-block layouts are analyzed cleanly by region.
pub fn xy_cut_regions(spans: &[TextSpan]) -> Vec<Vec<&TextSpan>> {
    let mut by_page: std::collections::BTreeMap<u32, Vec<&TextSpan>> =
        std::collections::BTreeMap::new();
    for s in spans {
        if s.x0.is_finite() && s.y0.is_finite() && s.x1.is_finite() && s.y1.is_finite() {
            by_page.entry(s.page.unwrap_or(1)).or_default().push(s);
        }
    }
    let mut out = Vec::new();
    for (_, page_spans) in by_page {
        xy_cut_recursive(page_spans, &mut out);
    }
    out
}

fn xy_cut_recursive<'a>(mut block: Vec<&'a TextSpan>, out: &mut Vec<Vec<&'a TextSpan>>) {
    if block.len() <= 2 {
        if !block.is_empty() {
            out.push(block);
        }
        return;
    }

    // Try a clean horizontal band cut (largest vertical gap >= 24px).
    block.sort_by(|a, b| b.y1.total_cmp(&a.y1));
    let mut min_y_below = block[0].y0;
    let mut best_y_split: Option<(usize, f32)> = None;
    for (i, item) in block.iter().enumerate().skip(1) {
        let gap = min_y_below - item.y1;
        if gap >= 24.0 && best_y_split.is_none_or(|(_, bg)| gap > bg) {
            best_y_split = Some((i, gap));
        }
        min_y_below = min_y_below.min(item.y0);
    }
    if let Some((split_idx, _)) = best_y_split {
        let bottom = block.split_off(split_idx);
        xy_cut_recursive(block, out);
        xy_cut_recursive(bottom, out);
        return;
    }

    // Try a clean vertical column gutter cut (gap >= 28px).
    block.sort_by(|a, b| a.x0.total_cmp(&b.x0));
    let mut max_x_left = block[0].x1;
    let mut best_x_split: Option<(usize, f32)> = None;
    for (i, item) in block.iter().enumerate().skip(1) {
        let gap = item.x0 - max_x_left;
        if gap >= 28.0 && best_x_split.is_none_or(|(_, bg)| gap > bg) {
            best_x_split = Some((i, gap));
        }
        max_x_left = max_x_left.max(item.x1);
    }
    if let Some((split_idx, _)) = best_x_split {
        let right = block.split_off(split_idx);
        xy_cut_recursive(block, out);
        xy_cut_recursive(right, out);
        return;
    }

    out.push(block);
}

/// True when a cell looks like a transaction date. Accepts the common
/// `DD-MMM-YYYY` form plus separator variants (`DD/MMM/YYYY`, `DD.MMM.YYYY`,
/// `DD MMM YYYY`) and the compact `DDMMMYYYY` form used by some Indian
/// mutual-fund / bank statements.
pub fn looks_like_date(s: &str) -> bool {
    let s = s.trim();
    // Day: one or two leading ASCII digits.
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() && i < 2 && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return false;
    }
    let mut rest = &s[i..];
    rest = strip_date_sep(rest);
    // Month: three-letter English abbreviation (char-boundary safe).
    let month = match rest.get(..3) {
        Some(m) => m,
        None => return false,
    };
    if !is_month_abbrev(month) {
        return false;
    }
    rest = match rest.get(3..) {
        Some(r) => r,
        None => return false,
    };
    rest = strip_date_sep(rest);
    // Year: exactly four digits, nothing trailing.
    rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_digit())
}

/// Strips one leading date separator (`-`, `/`, `.`, space), if present.
fn strip_date_sep(s: &str) -> &str {
    match s.as_bytes().first() {
        Some(b'-') | Some(b'/') | Some(b'.') | Some(b' ') => &s[1..],
        _ => s,
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// True for the 12 English month abbreviations (case-insensitive, allocation-free).
fn is_month_abbrev(m: &str) -> bool {
    m.len() == 3 && MONTHS.iter().any(|x| m.eq_ignore_ascii_case(x))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, y: f32) -> TextSpan {
        TextSpan {
            text: text.into(),
            x0: 0.0,
            y0: y,
            x1: 10.0,
            y1: y + 10.0,
            page: Some(1),
            font_size: 10.0,
            is_bold: false,
            is_italic: false,
        }
    }

    #[test]
    fn groups_spans_sharing_a_band() {
        let spans = vec![
            span("a", 100.0),
            span("b", 101.0),
            span("c", 120.0),
            span("d", 120.5),
        ];
        let rows = group_rows(&spans, 4.0);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[1].len(), 2);
    }

    #[test]
    fn rows_are_returned_bottom_to_top() {
        // PDFs are y-up: the visually top-most row has the largest y and comes
        // LAST in the returned order.
        let spans = vec![span("bottom", 0.0), span("top", 40.0), span("middle", 20.0)];
        let rows = group_rows(&spans, 4.0);
        let order: Vec<&str> = rows.iter().map(|r| r[0].text.as_str()).collect();
        assert_eq!(order, vec!["bottom", "middle", "top"]);
    }

    #[test]
    fn dates() {
        assert!(looks_like_date("26-Jun-2025"));
        assert!(looks_like_date("1-Jan-2025"));
        assert!(looks_like_date("01-dec-2026"));
        assert!(looks_like_date("01Nov2023"));
        assert!(looks_like_date("1 Nov 2023"));
        assert!(looks_like_date("01/Nov/2023"));
        assert!(looks_like_date("01.Nov.2023"));
        assert!(!looks_like_date("01-XYZ-2025")); // bogus month rejected
        assert!(!looks_like_date("2026-05-23"));
        assert!(!looks_like_date("Total"));
        assert!(!looks_like_date(""));
        assert!(!looks_like_date("1-Jan-2025-extra"));
        assert!(!looks_like_date("01Nov2023Purchasense"));
    }

    #[test]
    fn group_rows_keeps_distinct_pages_separate() {
        let mut p1 = span("Page1", 100.0);
        p1.page = Some(1);
        let mut p2 = span("Page2", 100.0);
        p2.page = Some(2);
        let spans = [p1, p2];
        let rows = group_rows(&spans, 4.0);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn merge_row_fragments_joins_kerning_and_keeps_columns() {
        let a = TextSpan {
            text: "Invoice".into(),
            x0: 10.0,
            y0: 100.0,
            x1: 45.0,
            y1: 112.0,
            page: Some(1),
            font_size: 12.0,
            is_bold: false,
            is_italic: false,
        };
        let b = TextSpan {
            text: "Number:".into(),
            x0: 48.0,
            y0: 100.0,
            x1: 90.0,
            y1: 112.0,
            page: Some(1),
            font_size: 12.0,
            is_bold: false,
            is_italic: false,
        };
        let c = TextSpan {
            text: "INV-001".into(),
            x0: 180.0,
            y0: 100.0,
            x1: 230.0,
            y1: 112.0,
            page: Some(1),
            font_size: 12.0,
            is_bold: false,
            is_italic: false,
        };
        let merged = merge_row_fragments(&[&a, &b, &c]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].text, "Invoice Number:");
        assert_eq!(merged[1].text, "INV-001");
    }

    #[test]
    fn xy_cut_splits_side_by_side_columns() {
        let s = |t: &str, x: f32, y: f32| TextSpan {
            text: t.into(),
            x0: x,
            y0: y,
            x1: x + 40.0,
            y1: y + 10.0,
            page: Some(1),
            font_size: 10.0,
            is_bold: false,
            is_italic: false,
        };
        let spans = vec![
            s("Left1", 20.0, 500.0),
            s("Left2", 20.0, 485.0),
            s("Right1", 300.0, 500.0),
            s("Right2", 300.0, 485.0),
        ];
        let regions = xy_cut_regions(&spans);
        assert_eq!(regions.len(), 2);
    }
}
