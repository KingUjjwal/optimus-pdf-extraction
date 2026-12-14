//! Deterministic columnar-table detection from aligned spans.
//!
//! Borderless tables (product lists, order line items) are recognized when
//! several rows split into the same x-gap-separated column groups. The
//! detected columns become a layout prior for the LLM codegen and an offline
//! fallback, so the model never has to rediscover column geometry. Adapted
//! from firecrawl/pdf-inspector `try_build_table_from_columns`.

use crate::geometry::{group_rows, merge_row_fragments, xy_cut_regions};
use optimus_core::TextSpan;

/// A detected table column with its horizontal extent.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TableColumn {
    pub header: String,
    pub x0: f32,
    pub x1: f32,
}

/// Column boundaries must align within this many px to count as the same table.
const BOUNDARY_TOL: u32 = 6;

/// Detect the primary columnar table in the span set.
pub fn detect_table_columns(spans: &[TextSpan]) -> Option<Vec<TableColumn>> {
    detect_all_tables(spans).into_iter().next()
}

/// Detect all qualifying columnar tables across pages and XY-cut layout regions,
/// ordered from largest (most rows) to smallest.
pub fn detect_all_tables(spans: &[TextSpan]) -> Vec<Vec<TableColumn>> {
    let regions = xy_cut_regions(spans);
    let mut tables: Vec<(usize, Vec<TableColumn>)> = Vec::new();
    for region in regions {
        let region_spans: Vec<TextSpan> = region.into_iter().cloned().collect();
        collect_tables_in_region(&region_spans, &mut tables);
    }
    if tables.is_empty() {
        // Whole-span fallback in case an XY-cut gutter split a wide sparse table.
        collect_tables_in_region(spans, &mut tables);
    }
    tables.sort_by_key(|a| std::cmp::Reverse(a.0));
    tables.into_iter().map(|(_, cols)| cols).collect()
}

fn collect_tables_in_region(spans: &[TextSpan], out: &mut Vec<(usize, Vec<TableColumn>)>) {
    let rows = group_rows(spans, 4.0);
    if rows.len() < 3 {
        return;
    }

    // Split every merged row into column groups at gaps >= 10px, then cluster rows
    // whose column boundaries align within BOUNDARY_TOL px of each other.
    let mut candidates: Vec<(Vec<u32>, Vec<TextSpan>)> = Vec::new();
    for row in &rows {
        let sorted = merge_row_fragments(row);
        if sorted.len() < 2 {
            continue;
        }
        let mut groups: Vec<Vec<&TextSpan>> = Vec::new();
        let mut current = vec![&sorted[0]];
        for i in 0..sorted.len() - 1 {
            let gap = sorted[i + 1].x0 - sorted[i].x1;
            if gap >= 10.0 {
                groups.push(std::mem::take(&mut current));
            }
            current.push(&sorted[i + 1]);
        }
        groups.push(current);
        if groups.len() < 2 {
            continue;
        }
        // A two-column row whose first cell ends with `:` is a `Label: value`
        // form field (e.g. `First Name:  John`), not a data table row.
        if groups.len() == 2
            && groups[0]
                .last()
                .is_some_and(|s| s.text.trim().ends_with(':'))
        {
            continue;
        }
        let boundaries: Vec<u32> = groups.iter().map(|g| g[0].x0.round() as u32).collect();
        let cells: Vec<TextSpan> = groups
            .into_iter()
            .map(|g| {
                let mut joined = g[0].clone();
                if g.len() > 1 {
                    joined.text = g
                        .iter()
                        .map(|s| s.text.trim())
                        .collect::<Vec<_>>()
                        .join(" ");
                    joined.x1 = g.last().map_or(joined.x1, |s| s.x1);
                }
                joined
            })
            .collect();
        candidates.push((boundaries, cells));
    }

    let boundaries_close = |a: &[u32], b: &[u32]| {
        a.len() == b.len()
            && a.iter()
                .zip(b.iter())
                .all(|(x, y)| (*x as i64 - *y as i64).unsigned_abs() <= BOUNDARY_TOL as u64)
    };
    let mut clusters: Vec<Vec<(Vec<u32>, Vec<TextSpan>)>> = Vec::new();
    for candidate in &candidates {
        let placed = clusters.iter_mut().find(|cluster| {
            cluster
                .iter()
                .any(|(cb, _)| boundaries_close(cb, &candidate.0))
        });
        match placed {
            Some(cluster) => cluster.push(candidate.clone()),
            None => clusters.push(vec![candidate.clone()]),
        }
    }

    for cluster in &clusters {
        if cluster[0].0.len() < 2 || cluster.len() < 3 {
            continue;
        }
        let rows: Vec<&Vec<TextSpan>> = cluster.iter().map(|(_, r)| r).collect();
        let Some(header_row) = rows.last() else {
            continue;
        };
        let header_texts: Vec<String> = header_row
            .iter()
            .map(|s| s.text.trim().to_string())
            .collect();
        if header_texts.iter().any(|t| t.ends_with(':')) {
            continue;
        }
        let alpha_headers = header_texts
            .iter()
            .filter(|t| t.chars().any(|c| c.is_alphabetic()))
            .count();
        if alpha_headers * 2 < header_texts.len() {
            continue;
        }
        let mut columns = Vec::with_capacity(header_texts.len());
        for (i, header) in header_texts.iter().enumerate() {
            let mut min_x = f32::MAX;
            let mut max_x = -f32::MAX;
            for row in &rows {
                if let Some(cell) = row.get(i) {
                    min_x = min_x.min(cell.x0);
                    max_x = max_x.max(cell.x1);
                }
            }
            columns.push(TableColumn {
                header: header.clone(),
                x0: min_x,
                x1: max_x,
            });
        }
        if columns.len() >= 2 {
            out.push((cluster.len(), columns));
        }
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
    fn detects_three_column_table() {
        // 4 rows × 3 columns, consistent x-gaps. PDF coordinates are y-up:
        // the header row has the LARGEST y.
        let mut spans = Vec::new();
        let headers = [("Item", 0.0), ("Qty", 120.0), ("Price", 240.0)];
        for (t, x) in headers {
            spans.push(span(t, x, 60.0));
        }
        let data = [
            ("Widget", 0.0, 120.0, 240.0),
            ("Gadget", 0.0, 120.0, 240.0),
            ("Doohickey", 0.0, 120.0, 240.0),
        ];
        for (row_i, (t, x0, x1, x2)) in data.iter().enumerate() {
            let y = 40.0 - row_i as f32 * 20.0;
            spans.push(span(t, *x0, y));
            spans.push(span("2", *x1, y));
            spans.push(span("5.00", *x2, y));
        }
        let cols = detect_table_columns(&spans).expect("table");
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0].header, "Item");
        assert_eq!(cols[1].header, "Qty");
        assert_eq!(cols[2].header, "Price");
        assert!(cols[2].x1 > cols[1].x1);
    }

    #[test]
    fn two_rows_is_not_a_table() {
        let spans = vec![
            span("A", 0.0, 0.0),
            span("B", 120.0, 0.0),
            span("C", 0.0, 20.0),
            span("D", 120.0, 20.0),
        ];
        assert!(detect_table_columns(&spans).is_none());
    }

    #[test]
    fn numeric_only_headers_rejected() {
        // Headers are column indices — must not be treated as a real table.
        let mut spans = Vec::new();
        for row in 0..4 {
            // y-up: row 0 is the topmost (largest y).
            let y = 60.0 - row as f32 * 20.0;
            spans.push(span("1", 0.0, y));
            spans.push(span("2", 120.0, y));
        }
        assert!(detect_table_columns(&spans).is_none());
    }

    #[test]
    fn mixed_data_row_not_treated_as_headers() {
        // Top row is data-like (only 1 of 3 cells alphabetic) — must not be
        // accepted as a header row. y-up: the top row has the largest y.
        let mut spans = Vec::new();
        spans.push(span("Widget", 0.0, 60.0));
        spans.push(span("2", 120.0, 60.0));
        spans.push(span("5.00", 240.0, 60.0));
        for row in 1..3 {
            let y = 60.0 - row as f32 * 20.0;
            spans.push(span("Gadget", 0.0, y));
            spans.push(span("3", 120.0, y));
            spans.push(span("6.00", 240.0, y));
        }
        assert!(detect_table_columns(&spans).is_none());
    }

    #[test]
    fn clusters_merge_transitively() {
        // Column x drifts 0, 5, 10, 15 px: each row is within BOUNDARY_TOL of its
        // neighbour but not of the first row. Transitive merging keeps one table
        // (previously split into two sub-threshold clusters → not detected).
        // y-up: headers at the largest y, data rows descending.
        let mut spans = Vec::new();
        for (t, x) in [("Item", 0.0f32), ("Qty", 200.0)] {
            spans.push(span(t, x, 100.0));
        }
        let drift = [0.0f32, 5.0, 10.0, 15.0];
        for (row_i, d) in drift.iter().enumerate() {
            let y = 80.0 - row_i as f32 * 20.0;
            spans.push(span("Widget", *d, y));
            spans.push(span("2", *d + 200.0, y));
        }
        let cols = detect_table_columns(&spans).expect("merged table");
        assert_eq!(cols.len(), 2);
    }

    #[test]
    fn tolerant_to_column_jitter() {
        // Column x-positions drift by up to 4px per row; boundaries still
        // cluster within BOUNDARY_TOL and the table is detected.
        // y-up: headers at the largest y, data rows descending.
        let mut spans = Vec::new();
        for (t, x) in [("Item", 0.0f32), ("Qty", 120.0), ("Price", 240.0)] {
            spans.push(span(t, x, 100.0));
        }
        let jitter = [0.0f32, 3.0, 4.0, 2.0];
        for (row_i, j) in jitter.iter().enumerate() {
            let y = 80.0 - row_i as f32 * 20.0;
            spans.push(span("Widget", j + 0.0, y));
            spans.push(span("2", j + 120.0, y));
            spans.push(span("5.00", j + 240.0, y));
        }
        let cols = detect_table_columns(&spans).expect("jittery table");
        assert_eq!(cols.len(), 3);
        assert_eq!(cols[0].header, "Item");
    }

    #[test]
    fn detects_multiple_tables_in_one_document() {
        let mut spans = Vec::new();
        // Top table
        for (t, x) in [("Item", 0.0), ("Qty", 120.0)] {
            spans.push(span(t, x, 500.0));
        }
        for row in 0..2 {
            let y = 480.0 - row as f32 * 20.0;
            spans.push(span("Part", 0.0, y));
            spans.push(span("1", 120.0, y));
        }
        // Bottom table separated by >24px gutter
        for (t, x) in [("Tax", 0.0), ("Rate", 120.0), ("Amount", 240.0)] {
            spans.push(span(t, x, 300.0));
        }
        for row in 0..3 {
            let y = 280.0 - row as f32 * 20.0;
            spans.push(span("VAT", 0.0, y));
            spans.push(span("10%", 120.0, y));
            spans.push(span("$5", 240.0, y));
        }
        let all = detect_all_tables(&spans);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].len(), 3);
        assert_eq!(all[1].len(), 2);
    }

    #[test]
    fn two_column_colon_form_is_not_treated_as_table() {
        let spans = vec![
            span("First Name:", 50.0, 700.0),
            span("John", 150.0, 700.0),
            span("Last Name:", 50.0, 670.0),
            span("Doe", 150.0, 670.0),
            span("Department:", 50.0, 640.0),
            span("Engineering", 150.0, 640.0),
        ];
        assert!(detect_table_columns(&spans).is_none());
    }
}
