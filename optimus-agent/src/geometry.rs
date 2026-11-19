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
    sorted.sort_by(|a, b| a.y0.total_cmp(&b.y0));

    let mut rows: Vec<Vec<&TextSpan>> = Vec::new();
    let mut row_ref_y = f32::NAN;
    for span in sorted {
        let center = (span.y0 + span.y1) / 2.0;
        match rows.last_mut() {
            Some(row) if (center - row_ref_y).abs() <= y_tol => row.push(span),
            _ => {
                row_ref_y = center;
                rows.push(vec![span]);
            }
        }
    }
    rows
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
}
