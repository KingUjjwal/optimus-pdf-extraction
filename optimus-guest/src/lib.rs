/// A single line from the flat spatial graph.
/// Format: text|top_neighbor|bottom_neighbor|left_neighbor|right_neighbor|x0|y0|x1|y1
/// The four trailing coordinates are optional — legacy 5-field lines default to 0.0.
#[derive(Debug, Clone)]
pub struct FlatGraphLine {
    pub text: String,
    pub top: String,
    pub bottom: String,
    pub left: String,
    pub right: String,
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

fn parse_coord(s: Option<&str>, default: f32) -> f32 {
    s.and_then(|v| v.trim().parse::<f32>().ok())
        .unwrap_or(default)
}

/// Parses the flat spatial graph format into a Vec of lines.
pub fn parse_flat_graph(input: &str) -> Vec<FlatGraphLine> {
    let mut lines = Vec::new();
    for line_str in input.lines() {
        let parts: Vec<&str> = line_str.splitn(9, '|').collect();
        if parts.len() >= 5 {
            lines.push(FlatGraphLine {
                text: parts[0].to_string(),
                top: parts[1].to_string(),
                bottom: parts[2].to_string(),
                left: parts[3].to_string(),
                right: parts[4].to_string(),
                x0: parse_coord(parts.get(5).copied(), 0.0),
                y0: parse_coord(parts.get(6).copied(), 0.0),
                x1: parse_coord(parts.get(7).copied(), 0.0),
                y1: parse_coord(parts.get(8).copied(), 0.0),
            });
        }
    }
    lines
}

/// Parses either the v8 binary flat-graph ABI (`OPTG` magic + LE records) or
/// falls back to the UTF-8 text flat-graph format.
pub fn parse_flat_graph_bytes(input: &[u8]) -> Vec<FlatGraphLine> {
    if input.len() >= 12 && &input[..4] == b"OPTG" {
        let version = u32::from_le_bytes([input[4], input[5], input[6], input[7]]);
        if version == 1 {
            let count = u32::from_le_bytes([input[8], input[9], input[10], input[11]]) as usize;
            // Each binary node takes at least 36 bytes (5*4 len + 4*4 f32), bounding preallocation.
            let max_possible = (input.len() - 12) / 36;
            let mut lines = Vec::with_capacity(count.min(max_possible));
            let mut pos = 12usize;

            fn read_str(buf: &[u8], pos: &mut usize) -> Option<String> {
                let len_bytes: [u8; 4] = buf.get(*pos..*pos + 4)?.try_into().ok()?;
                *pos += 4;
                let len = u32::from_le_bytes(len_bytes);
                if len == u32::MAX {
                    return Some(String::from("None"));
                }
                let n = len as usize;
                let bytes = buf.get(*pos..*pos + n)?;
                *pos += n;
                Some(core::str::from_utf8(bytes).ok()?.to_string())
            }

            fn read_f32(buf: &[u8], pos: &mut usize) -> Option<f32> {
                let b: [u8; 4] = buf.get(*pos..*pos + 4)?.try_into().ok()?;
                *pos += 4;
                Some(f32::from_le_bytes(b))
            }

            for _ in 0..count {
                let Some(text) = read_str(input, &mut pos) else {
                    break;
                };
                let Some(top) = read_str(input, &mut pos) else {
                    break;
                };
                let Some(bottom) = read_str(input, &mut pos) else {
                    break;
                };
                let Some(left) = read_str(input, &mut pos) else {
                    break;
                };
                let Some(right) = read_str(input, &mut pos) else {
                    break;
                };
                let (Some(x0), Some(y0), Some(x1), Some(y1)) = (
                    read_f32(input, &mut pos),
                    read_f32(input, &mut pos),
                    read_f32(input, &mut pos),
                    read_f32(input, &mut pos),
                ) else {
                    break;
                };
                lines.push(FlatGraphLine {
                    text,
                    top,
                    bottom,
                    left,
                    right,
                    x0,
                    y0,
                    x1,
                    y1,
                });
            }
            return lines;
        }
    }
    match core::str::from_utf8(input) {
        Ok(s) => parse_flat_graph(s),
        Err(_) => Vec::new(),
    }
}

/// True when a candidate value is itself a label (trailing colon, e.g.
/// `"Total:"`). Such neighbours mean "value missing, next label follows" —
/// returning them as the value silently produced label-as-value garbage
/// (`date = "Total:"`) for forms with empty fields.
fn looks_like_label(s: &str) -> bool {
    s.trim_end().ends_with(':')
}

/// Finds the right neighbor of a node matching the given anchor text.
pub fn find_right_of(graph: &[FlatGraphLine], anchor: &str) -> Option<String> {
    graph.iter().find(|l| l.text == anchor).and_then(|l| {
        if l.right != "None" {
            Some(l.right.clone())
        } else {
            None
        }
    })
}

/// Finds the left neighbor of a node matching the given anchor text.
pub fn find_left_of(graph: &[FlatGraphLine], anchor: &str) -> Option<String> {
    graph.iter().find(|l| l.text == anchor).and_then(|l| {
        if l.left != "None" {
            Some(l.left.clone())
        } else {
            None
        }
    })
}

/// Finds the bottom neighbor of a node matching the given anchor text.
pub fn find_below(graph: &[FlatGraphLine], anchor: &str) -> Option<String> {
    graph.iter().find(|l| l.text == anchor).and_then(|l| {
        if l.bottom != "None" {
            Some(l.bottom.clone())
        } else {
            None
        }
    })
}

/// Finds the top neighbor of a node matching the given anchor text.
pub fn find_top_of(graph: &[FlatGraphLine], anchor: &str) -> Option<String> {
    graph.iter().find(|l| l.text == anchor).and_then(|l| {
        if l.top != "None" {
            Some(l.top.clone())
        } else {
            None
        }
    })
}

fn write_escaped_json(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use core::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn finish_length_prefixed(mut out: Vec<u8>) -> Vec<u8> {
    let payload_len = (out.len().saturating_sub(4)) as u32;
    out[0..4].copy_from_slice(&payload_len.to_le_bytes());
    out
}

/// Builds a JSON string from key-value pairs into an existing buffer.
fn append_json_fields(s: &mut String, fields: &[(&str, &str)]) {
    s.push('{');
    for (i, (key, val)) in fields.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push('"');
        write_escaped_json(s, key);
        s.push_str("\":\"");
        write_escaped_json(s, val);
        s.push('"');
    }
    s.push('}');
}

/// Builds a JSON string from key-value pairs.
pub fn build_json(fields: &[(&str, &str)]) -> String {
    let mut s = String::with_capacity(fields.len() * 24 + 2);
    append_json_fields(&mut s, fields);
    s
}

/// Serializes extraction result with 4-byte little-endian length prefix into one buffer.
pub fn emit_json(fields: &[(&str, &str)]) -> Vec<u8> {
    let mut s = String::with_capacity(fields.len() * 24 + 6);
    s.push_str("\0\0\0\0");
    append_json_fields(&mut s, fields);
    finish_length_prefixed(s.into_bytes())
}

/// A typed JSON field value supporting scalars, nested objects, homogeneous row
/// arrays (`Array`), heterogeneous/nested lists (`List`), numbers, booleans, and null.
pub enum JsonValue {
    Str(String),
    /// Vec<rows>, each row is Vec<(output_key, value)>.
    Array(Vec<Vec<(String, String)>>),
    /// Nested JSON object with arbitrary child fields.
    Object(Vec<(String, JsonValue)>),
    /// Arbitrary nested list of JSON values.
    List(Vec<JsonValue>),
    /// Finite JSON number; non-finite values serialize as `null`.
    Num(f64),
    Bool(bool),
    Null,
}

fn write_json_value(out: &mut String, val: &JsonValue) {
    match val {
        JsonValue::Str(v) => {
            out.push('"');
            write_escaped_json(out, v);
            out.push('"');
        }
        JsonValue::Array(rows) => {
            out.push('[');
            for (i, row) in rows.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push('{');
                for (j, (rk, rv)) in row.iter().enumerate() {
                    if j > 0 {
                        out.push_str(", ");
                    }
                    out.push('"');
                    write_escaped_json(out, rk);
                    out.push_str("\":\"");
                    write_escaped_json(out, rv);
                    out.push('"');
                }
                out.push('}');
            }
            out.push(']');
        }
        JsonValue::Object(entries) => {
            out.push('{');
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push('"');
                write_escaped_json(out, k);
                out.push_str("\":");
                write_json_value(out, v);
            }
            out.push('}');
        }
        JsonValue::List(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json_value(out, item);
            }
            out.push(']');
        }
        JsonValue::Num(n) => {
            if n.is_finite() {
                use core::fmt::Write as _;
                let _ = write!(out, "{n}");
            } else {
                out.push_str("null");
            }
        }
        JsonValue::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonValue::Null => out.push_str("null"),
    }
}

/// Builds a JSON object string with mixed scalar, object, and array fields.
pub fn build_json_typed(fields: &[(&str, JsonValue)]) -> String {
    let mut s = String::with_capacity(fields.len() * 32 + 2);
    append_json_typed(&mut s, fields, false);
    s
}

fn append_json_typed(s: &mut String, fields: &[(&str, JsonValue)], skip_open_brace: bool) {
    if !skip_open_brace {
        s.push('{');
    }
    let mut first = true;
    for (key, val) in fields {
        if !first {
            s.push_str(", ");
        }
        first = false;
        s.push('"');
        write_escaped_json(s, key);
        s.push_str("\":");
        write_json_value(s, val);
    }
    s.push('}');
}

/// Serializes a typed extraction result with 4-byte little-endian length prefix into one buffer.
pub fn emit_json_typed(fields: &[(&str, JsonValue)]) -> Vec<u8> {
    let mut s = String::with_capacity(fields.len() * 32 + 6);
    s.push_str("\0\0\0\0");
    append_json_typed(&mut s, fields, false);
    finish_length_prefixed(s.into_bytes())
}

/// Like `emit_json_typed`, but carries a per-field confidence level
/// (`"exact"` | `"heuristic"` | `"fuzzy"`) in a `_confidence` sibling object.
/// Additive and non-breaking: hosts that ignore `_confidence` still get the
/// same flat field values; hosts that read it can surface extraction quality.
pub fn emit_json_typed_with_confidence(
    fields: &[(&str, JsonValue)],
    confidence: &[(&str, &str)],
) -> Vec<u8> {
    let mut json = String::with_capacity(fields.len() * 32 + confidence.len() * 24 + 24);
    json.push_str("\0\0\0\0{\"_confidence\":{");
    let mut first = true;
    for (key, level) in confidence {
        if !first {
            json.push_str(", ");
        }
        first = false;
        json.push('"');
        write_escaped_json(&mut json, key);
        json.push_str("\":\"");
        write_escaped_json(&mut json, level);
        json.push('"');
    }
    json.push('}');
    if !fields.is_empty() {
        json.push_str(", ");
        append_json_typed(&mut json, fields, true);
    } else {
        json.push('}');
    }
    finish_length_prefixed(json.into_bytes())
}

fn normalize_header_text(s: &str) -> String {
    // Lowercase, drop parenthetical unit annotations like "(INR)" and collapse
    // whitespace so LLM-synthesized labels ("Cost Value (INR)") match the
    // physical span ("Cost Value").
    let mut out = String::with_capacity(s.len());
    let mut in_parens = false;
    let mut last_space = true;
    for ch in s.trim().chars() {
        if ch == '(' {
            in_parens = true;
            continue;
        }
        if ch == ')' {
            in_parens = false;
            continue;
        }
        if in_parens {
            continue;
        }
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
            continue;
        }
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
        last_space = false;
    }
    out.trim().to_string()
}

/// Resolves a column header: exact match first, then normalized (case,
/// whitespace, parenthetical units), then a token-prefix match against merged
/// multi-column header spans such as `"Price                     Unit"`.
pub fn find_header<'a>(graph: &'a [FlatGraphLine], label: &str) -> Option<&'a FlatGraphLine> {
    if let Some(exact) = graph.iter().find(|l| l.text == label) {
        return Some(exact);
    }
    let target = normalize_header_text(label);
    if target.is_empty() {
        return None;
    }
    if let Some(norm) = graph
        .iter()
        .find(|l| normalize_header_text(&l.text) == target)
    {
        return Some(norm);
    }
    graph.iter().find(|l| {
        let cand = normalize_header_text(&l.text);
        cand.starts_with(&target) && cand.as_bytes().get(target.len()) == Some(&b' ')
    })
}

/// Groups lines strictly below `above_y` into rows by y-center band tolerance.
/// Coordinates are y-up, so "below" means a *smaller* y than `above_y`.
/// Rows are returned top-to-bottom (descending y). A row is a set of spans
/// sharing roughly the same vertical position — i.e. one physical table line.
pub fn rows_below(graph: &[FlatGraphLine], above_y: f32, y_tol: f32) -> Vec<Vec<&FlatGraphLine>> {
    let mut below: Vec<&FlatGraphLine> = graph.iter().filter(|l| l.y0 < above_y).collect();
    below.sort_by(|a, b| b.y0.partial_cmp(&a.y0).unwrap_or(std::cmp::Ordering::Equal));

    let mut rows: Vec<Vec<&FlatGraphLine>> = Vec::new();
    let mut cur: Vec<&FlatGraphLine> = Vec::new();
    let mut row_y = f32::MAX;
    for l in below {
        if cur.is_empty() {
            row_y = l.y0;
            cur.push(l);
        } else if (l.y0 - row_y).abs() <= y_tol {
            cur.push(l);
        } else {
            rows.push(std::mem::take(&mut cur));
            row_y = l.y0;
            cur.push(l);
        }
    }
    if !cur.is_empty() {
        rows.push(cur);
    }
    rows
}

/// Finds transaction rows page-independently by anchoring on date-like cells.
/// Every line whose text looks like a `DD-MMM-YYYY` date starts a row; the row is
/// the set of lines sharing its vertical band. Pages are stacked downward by
/// `optimus-core::extract_spans` in one y-up coordinate space, so reading order
/// is descending y: rows come out top-to-bottom across all pages (largest y
/// first), regardless of page count.
pub fn find_transaction_rows(graph: &[FlatGraphLine], y_tol: f32) -> Vec<Vec<&FlatGraphLine>> {
    let mut bands: Vec<f32> = Vec::new();
    let mut rows: Vec<Vec<&FlatGraphLine>> = Vec::new();
    for l in graph {
        if !looks_like_date(l.text.trim()) {
            continue;
        }
        if bands.iter().any(|b| (l.y0 - b).abs() <= y_tol) {
            continue;
        }
        bands.push(l.y0);
        let row: Vec<&FlatGraphLine> = graph
            .iter()
            .filter(|o| (o.y0 - l.y0).abs() <= y_tol)
            .collect();
        rows.push(row);
    }
    rows.sort_by(|a, b| {
        b[0].y0
            .partial_cmp(&a[0].y0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    rows
}

/// Picks the cell in `row` whose x-center is closest to `header`'s x-center.
/// Returns None when the row has no span in that column's band.
pub fn cell_for_header<'a>(row: &[&'a FlatGraphLine], header: &FlatGraphLine) -> Option<&'a str> {
    let used = vec![false; row.len()];
    nearest_cell_index(row, header, &used).map(|i| row[i].text.as_str())
}

/// Index of the nearest unused cell to `header`'s x-center, or None when every
/// cell has already been claimed by another column.
fn nearest_cell_index(
    row: &[&FlatGraphLine],
    header: &FlatGraphLine,
    used: &[bool],
) -> Option<usize> {
    let header_cx = (header.x0 + header.x1) / 2.0;
    let mut best: Option<usize> = None;
    let mut best_dist = f32::MAX;
    for (i, l) in row.iter().enumerate() {
        if used.get(i).copied().unwrap_or(false) {
            continue;
        }
        let cx = (l.x0 + l.x1) / 2.0;
        let dist = (cx - header_cx).abs();
        if dist < best_dist {
            best_dist = dist;
            best = Some(i);
        }
    }
    best
}

/// True for summary/footer rows that end a table (`Total:`, `Subtotal`, ...).
fn is_table_footer(text: &str) -> bool {
    let t = text
        .trim()
        .trim_end_matches(':')
        .trim()
        .to_ascii_lowercase();
    if t.is_empty() {
        return false;
    }
    matches!(
        t.as_str(),
        "total"
            | "subtotal"
            | "sub total"
            | "grand total"
            | "amount due"
            | "balance"
            | "closing balance"
            | "net total"
    ) || t.starts_with("total ")
        || t.starts_with("subtotal ")
}

/// Extracts a non-date table in one call: resolves each `(header label, output
/// key)` column, anchors on the topmost header's y, collects the rows below it,
/// and renders each with [`row_to_object`].
///
/// This is the deterministic helper generated code should use for line-item /
/// product tables (no date cells to anchor on). Every requested output key is
/// present on every emitted row: columns whose header cannot be resolved get
/// `"Unknown"` (so schema validation still sees the approved key contract), and
/// an empty result means no header matched at all.
pub fn table_rows_below(
    graph: &[FlatGraphLine],
    columns: &[(&str, &str)],
    y_tol: f32,
) -> Vec<Vec<(String, String)>> {
    let cols: Vec<(&str, &str)> = columns.to_vec();
    let headers: Vec<Option<&FlatGraphLine>> = columns
        .iter()
        .map(|(label, _)| find_header(graph, label))
        .collect();
    let Some(top_y) = headers
        .iter()
        .filter_map(|h| h.as_ref().map(|h| h.y0))
        .reduce(f32::max)
    else {
        return Vec::new();
    };

    // Transaction tables with an explicit Date column are anchored on
    // date-like cells so unrelated statement prose/footer lines between
    // tables never become rows. Fall back to the contiguous-rows path when
    // the date column uses a format the date heuristics do not recognize.
    let has_date_column = cols
        .iter()
        .any(|(label, _)| normalize_header_text(label) == "date");
    if has_date_column {
        let mut dated_rows = Vec::new();
        for row in find_transaction_rows(graph, y_tol) {
            let obj = row_to_object_with_headers(&row, &cols, &headers);
            if obj
                .iter()
                .any(|(_, v)| v != "Unknown" && !v.trim().is_empty())
            {
                dated_rows.push(obj);
            }
        }
        if !dated_rows.is_empty() {
            return dated_rows;
        }
    }

    let mut out = Vec::new();
    for row in rows_below(graph, top_y, y_tol) {
        // Stop at a summary row ("Total:", "Subtotal", ...) so it is not
        // emitted as another line item. The leftmost cell identifies the row.
        let leftmost = row
            .iter()
            .min_by(|a, b| a.x0.total_cmp(&b.x0))
            .map(|l| l.text.as_str())
            .unwrap_or("");
        if is_table_footer(leftmost) {
            break;
        }
        let obj = row_to_object_with_headers(&row, &cols, &headers);
        // Skip repeated page-continuation header rows (`Date | Description | Amount`)
        // whose cells duplicate the table's own header labels.
        let header_matches = obj
            .iter()
            .zip(cols.iter())
            .filter(|((_, val), (header_label, _))| {
                val.trim().eq_ignore_ascii_case(header_label.trim())
            })
            .count();
        if header_matches >= 2 && header_matches == obj.len() {
            continue;
        }
        if obj
            .iter()
            .any(|(_, v)| v != "Unknown" && !v.trim().is_empty())
        {
            out.push(obj);
        }
    }
    out
}

fn row_to_object_with_headers(
    row: &[&FlatGraphLine],
    columns: &[(&str, &str)],
    headers: &[Option<&FlatGraphLine>],
) -> Vec<(String, String)> {
    // Assign each physical cell to at most one column, globally by nearest
    // x-center distance. Greedy per-column assignment let an early column steal
    // a cell that belonged to a much closer later column ("Total:" + amount).
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    for (ci, header) in headers.iter().enumerate() {
        let Some(header) = header else { continue };
        let header_cx = (header.x0 + header.x1) / 2.0;
        for (ri, cell) in row.iter().enumerate() {
            let cx = (cell.x0 + cell.x1) / 2.0;
            pairs.push(((cx - header_cx).abs(), ci, ri));
        }
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut used_cells = vec![false; row.len()];
    let mut used_cols = vec![false; columns.len()];
    let mut values: Vec<Option<String>> = vec![None; columns.len()];
    for (_, ci, ri) in pairs {
        if used_cols.get(ci).copied().unwrap_or(true) || used_cells.get(ri).copied().unwrap_or(true)
        {
            continue;
        }
        used_cols[ci] = true;
        used_cells[ri] = true;
        values[ci] = Some(row[ri].text.clone());
    }

    columns
        .iter()
        .enumerate()
        .map(|(i, (_, key))| {
            (
                key.to_string(),
                values[i].take().unwrap_or_else(|| "Unknown".to_string()),
            )
        })
        .collect()
}

/// Renders a row object for the given column (label, key) pairs using `cell_for_header`.
pub fn row_to_object(
    row: &[&FlatGraphLine],
    columns: &[(&str, &str)],
    headers: &[&FlatGraphLine],
) -> Vec<(String, String)> {
    let opt_headers: Vec<Option<&FlatGraphLine>> = headers.iter().map(|h| Some(*h)).collect();
    row_to_object_with_headers(row, columns, &opt_headers)
}

/// True when a cell looks like a transaction date. Accepts `DD-MMM-YYYY` plus
/// separator variants (`/`, `.`, space) and the compact `DDMMMYYYY` form.
pub fn looks_like_date(s: &str) -> bool {
    let s = s.trim();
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

fn is_month_abbrev(m: &str) -> bool {
    m.len() == 3 && MONTHS.iter().any(|x| m.eq_ignore_ascii_case(x))
}

/// ASCII-case-insensitive `starts_with` without allocating a lowercased copy.
fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack.len() >= prefix.len()
        && haystack.is_char_boundary(prefix.len())
        && haystack[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Extracts a label's value from the graph. Handles both layouts:
/// a standalone `Label:` line with a right-neighbor value, or an inline
/// `Label: value` span (including leading whitespace and case variations).
/// Returns None when no non-empty value is found.
///
/// Uses ASCII-case-insensitive comparison instead of `to_lowercase()` per line:
/// the old form allocated two Strings for every graph line on every call, which
/// dominated extraction cost on large documents.
pub fn find_label_value(graph: &[FlatGraphLine], label: &str) -> Option<String> {
    let label = label.trim();
    for l in graph {
        if l.text.trim().eq_ignore_ascii_case(label)
            && l.right != "None"
            && !l.right.is_empty()
            && !looks_like_label(&l.right)
        {
            return Some(l.right.clone());
        }
    }
    // Form-style labels ("Bill To:") often put the value on the next line
    // directly below rather than to the right. Only fall back after the
    // right-neighbour check so side-by-side layouts keep precedence.
    for l in graph {
        if l.text.trim().eq_ignore_ascii_case(label)
            && l.bottom != "None"
            && !l.bottom.is_empty()
            && !looks_like_label(&l.bottom)
        {
            return Some(l.bottom.clone());
        }
    }
    for l in graph {
        let t = l.text.trim();
        if starts_with_ignore_ascii_case(t, label) {
            if let Some(idx) = t.find(':') {
                let v = t[idx + 1..].trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// Resolves many labels in one pass. Builds a lowercased text index once
/// (`BTreeMap`, so no OS randomness is required in the wasm guest) making the
/// common exact-match case O(log N) per label instead of a full O(N) scan for
/// every field. Labels not found in the index fall back to `find_label_value`,
/// which also handles inline `Label: value` spans.
pub fn find_label_values(graph: &[FlatGraphLine], labels: &[&str]) -> Vec<Option<String>> {
    let mut index: std::collections::BTreeMap<String, &FlatGraphLine> =
        std::collections::BTreeMap::new();
    for l in graph {
        let key = l.text.trim().to_lowercase();
        if !key.is_empty() {
            index.entry(key).or_insert(l);
        }
    }
    labels
        .iter()
        .map(|label| {
            let key = label.trim().to_lowercase();
            if let Some(l) = index.get(&key) {
                if l.right != "None" && !l.right.is_empty() && !looks_like_label(&l.right) {
                    return Some(l.right.clone());
                }
            }
            find_label_value(graph, label)
        })
        .collect()
}

/// Guest memory allocator — uses Box<[u8]> for sound deallocation via free_buf.
#[no_mangle]
pub extern "C" fn alloc(size: usize) -> *mut u8 {
    let mut buf: Box<[u8]> = vec![0u8; size].into_boxed_slice();
    let ptr = buf.as_mut_ptr();
    std::mem::forget(buf);
    ptr
}

/// Guest memory deallocator — must only be called on pointers from alloc() or Box::from_raw.
///
/// # Safety
/// `ptr` must be a pointer previously returned by `alloc` (or `Box::into_raw`) and
/// `len` must exactly match the allocation length. Passing arbitrary pointers or
/// lengths is undefined behavior.
#[no_mangle]
pub unsafe extern "C" fn free_buf(ptr: *mut u8, len: usize) {
    if !ptr.is_null() && len > 0 {
        let slice = std::ptr::slice_from_raw_parts_mut(ptr, len);
        let _ = Box::from_raw(slice);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_flat_graph() {
        let input = "INVOICE|None|Invoice Number:|None|None\nInvoice Number:|INVOICE|Date:|None|INV-001\nDate:|Invoice Number:|None|None|2026-01-01\nINV-001|None|None|Invoice Number:|None\n2026-01-01|None|None|Date:|None\n";
        let graph = parse_flat_graph(input);
        assert_eq!(graph.len(), 5);
        assert_eq!(graph[0].text, "INVOICE");
    }

    #[test]
    fn test_find_right_of() {
        let input = "Invoice Number:|None|None|None|INV-2026-001\n";
        let graph = parse_flat_graph(input);
        let val = find_right_of(&graph, "Invoice Number:");
        assert_eq!(val, Some("INV-2026-001".into()));
    }

    #[test]
    fn test_find_right_of_none() {
        let input = "Total:|None|None|None|None\n";
        let graph = parse_flat_graph(input);
        let val = find_right_of(&graph, "Total:");
        assert_eq!(val, None);
    }

    #[test]
    fn test_find_below() {
        let input =
            "INVOICE|None|Invoice Number:|None|None\nInvoice Number:|INVOICE|None|None|None\n";
        let graph = parse_flat_graph(input);
        let val = find_below(&graph, "INVOICE");
        assert_eq!(val, Some("Invoice Number:".into()));
    }

    #[test]
    fn test_find_left_of() {
        let input = "INV-2026-001|None|None|Invoice Number:|None\n";
        let graph = parse_flat_graph(input);
        let val = find_left_of(&graph, "INV-2026-001");
        assert_eq!(val, Some("Invoice Number:".into()));
    }

    #[test]
    fn test_find_top_of() {
        let input = "Invoice Number:|INVOICE|None|None|None\n";
        let graph = parse_flat_graph(input);
        let val = find_top_of(&graph, "Invoice Number:");
        assert_eq!(val, Some("INVOICE".into()));
    }

    #[test]
    fn test_find_top_of_none() {
        let input = "Total:|None|None|None|None\n";
        let graph = parse_flat_graph(input);
        let val = find_top_of(&graph, "Total:");
        assert_eq!(val, None);
    }

    #[test]
    fn test_find_left_of_none() {
        let input = "Solo:|None|None|None|None\n";
        let graph = parse_flat_graph(input);
        let val = find_left_of(&graph, "Solo:");
        assert_eq!(val, None);
    }

    #[test]
    fn test_emit_json() {
        let result = emit_json(&[("invoice_number", "INV-001"), ("total", "$500")]);
        assert!(result.len() > 4);
        let len = u32::from_le_bytes([result[0], result[1], result[2], result[3]]) as usize;
        let json = String::from_utf8(result[4..4 + len].to_vec()).unwrap();
        assert!(json.contains("invoice_number"));
        assert!(json.contains("INV-001"));
    }

    #[test]
    fn test_parse_flat_graph_9_field() {
        let input = "Date|None|None|None|26-Jun-2025|28.9|100.0|66.4|109.4\n";
        let graph = parse_flat_graph(input);
        assert_eq!(graph.len(), 1);
        assert_eq!(graph[0].text, "Date");
        assert_eq!(graph[0].right, "26-Jun-2025");
        assert!((graph[0].x0 - 28.9).abs() < 0.001);
        assert!((graph[0].y0 - 100.0).abs() < 0.001);
    }

    #[test]
    fn test_find_header() {
        let input =
            "Date|a|b|c|d|10.0|100.0|20.0|105.0\nTransaction|x|y|z|w|30.0|100.0|40.0|105.0\n";
        let graph = parse_flat_graph(input);
        assert!(find_header(&graph, "Date").is_some());
        assert!(find_header(&graph, "Missing").is_none());
    }

    #[test]
    fn test_find_header_tolerates_units_and_merged_prefix() {
        let input = "Cost Value|None|None|None|None|278.0|586.0|330.0|598.0\n\
                     Price                     Unit|None|None|None|None|470.0|501.0|530.0|513.0\n";
        let graph = parse_flat_graph(input);
        assert_eq!(
            find_header(&graph, "cost value (INR)").map(|h| h.text.as_str()),
            Some("Cost Value")
        );
        assert_eq!(
            find_header(&graph, "Price (INR)").map(|h| h.text.as_str()),
            Some("Price                     Unit")
        );
    }

    #[test]
    fn test_table_rows_below_keeps_all_schema_keys_when_header_missing() {
        let input = "Cost Value (INR)|None|None|None|None|278.0|586.0|330.0|598.0\n\
                     Cost Value|None|None|None|None|278.0|586.0|330.0|598.0\n\
                     Mutual Fund|None|None|None|None|95.0|581.0|160.0|593.0\n\
                     Tata Mutual Fund|None|None|None|None|28.9|564.0|150.0|576.0\n\
                     96,000.00|None|None|None|None|278.0|564.0|340.0|576.0\n";
        let graph = parse_flat_graph(input);
        let cols = [
            ("Cost Value (INR)", "cost_value"),
            ("Market Value (INR)", "market_value"),
            ("Mutual Fund", "mutual_fund"),
        ];
        let rows = table_rows_below(&graph, &cols, 2.0);
        assert!(!rows.is_empty());
        for row in &rows {
            assert_eq!(row.len(), cols.len());
            for (_, key) in cols {
                assert!(row.iter().any(|(k, _)| k == key), "missing key {key}");
            }
        }
    }

    #[test]
    fn test_table_rows_below_date_column_skips_non_date_prose() {
        let input = "Date|None|None|None|None|20.0|500.0|50.0|510.0\n\
                     Description|None|None|None|None|100.0|500.0|170.0|510.0\n\
                     Notes:|None|None|None|None|20.0|520.0|60.0|530.0\n\
                     Some unrelated statement prose|None|None|None|None|20.0|490.0|120.0|500.0\n\
                     01-Jan-2026|None|None|None|None|20.0|460.0|70.0|470.0\n\
                     Opening Deposit|None|None|None|None|100.0|460.0|180.0|470.0\n\
                     15-Feb-2026|None|None|None|None|20.0|440.0|70.0|450.0\n\
                     Fee|None|None|None|None|100.0|440.0|130.0|450.0\n";
        let graph = parse_flat_graph(input);
        let rows = table_rows_below(
            &graph,
            &[("Date", "date"), ("Description", "description")],
            3.0,
        );
        assert_eq!(rows.len(), 2, "only date-anchored rows expected: {rows:?}");
        assert_eq!(rows[0][0], ("date".into(), "01-Jan-2026".into()));
        assert_eq!(rows[0][1], ("description".into(), "Opening Deposit".into()));
        assert_eq!(rows[1][0], ("date".into(), "15-Feb-2026".into()));
    }

    #[test]
    fn test_rows_below_groups_by_band() {
        // y grows upward: rows "below" a header at y=140 have smaller y.
        // Rows are returned top-to-bottom (descending y).
        let input = "H1|None|None|None|None|10.0|140.0|20.0|145.0\n\
                     H2|None|None|None|None|30.0|140.0|40.0|145.0\n\
                     r1|None|None|None|None|10.0|121.0|20.0|126.0\n\
                     r2|None|None|None|None|30.0|120.0|40.0|125.0\n\
                     r3|None|None|None|None|10.0|100.0|20.0|105.0\n";
        let graph = parse_flat_graph(input);
        let rows = rows_below(&graph, 130.0, 3.0);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[1].len(), 1);
        // Within the shared band, larger y comes first.
        assert_eq!(rows[0][0].text, "r1");
        assert_eq!(rows[0][1].text, "r2");
        assert_eq!(rows[1][0].text, "r3");
    }

    #[test]
    fn test_cell_for_header_picks_nearest_column() {
        let input = "date_h|None|None|None|None|10.0|120.0|20.0|125.0\n\
                     amount_h|None|None|None|None|40.0|120.0|50.0|125.0\n\
                     row_date|None|None|None|None|12.0|100.0|22.0|105.0\n\
                     row_amount|None|None|None|None|42.0|100.0|50.0|105.0\n";
        let graph = parse_flat_graph(input);
        let date_h = find_header(&graph, "date_h").unwrap();
        let amount_h = find_header(&graph, "amount_h").unwrap();
        let rows = rows_below(&graph, 110.0, 3.0);
        let row = &rows[0];
        assert_eq!(cell_for_header(row, date_h), Some("row_date"));
        assert_eq!(cell_for_header(row, amount_h), Some("row_amount"));
    }

    #[test]
    fn test_emit_json_typed_with_array() {
        let fields = [
            ("client_name", JsonValue::Str("Ujjwal".to_string())),
            (
                "transactions",
                JsonValue::Array(vec![vec![
                    ("date".to_string(), "26-Jun-2025".to_string()),
                    ("amount".to_string(), "7,999.60".to_string()),
                ]]),
            ),
        ];
        let result = emit_json_typed(&fields);
        let len = u32::from_le_bytes([result[0], result[1], result[2], result[3]]) as usize;
        let json = String::from_utf8(result[4..4 + len].to_vec()).unwrap();
        assert!(json.contains("\"client_name\":\"Ujjwal\""));
        assert!(json.contains("\"transactions\":[{\"date\":\"26-Jun-2025\""));
        assert!(json.contains("\"amount\":\"7,999.60\"}]"));
    }

    #[test]
    fn test_emit_json_typed_with_confidence() {
        let fields = [("invoice_number", JsonValue::Str("INV-001".to_string()))];
        let confidence = [("invoice_number", "exact")];
        let result = emit_json_typed_with_confidence(&fields, &confidence);
        let len = u32::from_le_bytes([result[0], result[1], result[2], result[3]]) as usize;
        let json = String::from_utf8(result[4..4 + len].to_vec()).unwrap();
        assert!(json.contains("\"_confidence\":{\"invoice_number\":\"exact\"}"));
        assert!(json.contains("\"invoice_number\":\"INV-001\""));
    }

    /// Decodes the 4-byte little-endian length-prefixed payload emitted by the
    /// `emit_*` functions into a JSON value.
    fn decode_emitted(bytes: &[u8]) -> serde_json::Value {
        assert!(bytes.len() >= 4, "missing length prefix");
        let len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        assert_eq!(len, bytes.len() - 4, "length prefix must match payload");
        serde_json::from_slice(&bytes[4..]).expect("emitted payload must be valid JSON")
    }

    #[test]
    fn test_emit_json_typed_with_confidence_empty_fields_is_valid_json() {
        // Previously produced `{"_confidence":{}, }` (trailing comma) and an
        // unbalanced brace — invalid JSON for the "no fields extracted" case.
        let result = emit_json_typed_with_confidence(&[], &[]);
        let value = decode_emitted(&result);
        assert_eq!(value, serde_json::json!({"_confidence": {}}));

        // Confidence entries without extracted fields are still valid JSON.
        let result = emit_json_typed_with_confidence(&[], &[("invoice_number", "fuzzy")]);
        let value = decode_emitted(&result);
        assert_eq!(value["_confidence"]["invoice_number"], "fuzzy");
        assert!(value.get("invoice_number").is_none());
    }

    #[test]
    fn test_emit_json_typed_with_confidence_parses_with_fields() {
        let fields = [
            ("client_name", JsonValue::Str("Ujjwal".to_string())),
            (
                "transactions",
                JsonValue::Array(vec![vec![
                    ("date".to_string(), "26-Jun-2025".to_string()),
                    ("amount".to_string(), "7,999.60".to_string()),
                ]]),
            ),
        ];
        let confidence = [("client_name", "exact"), ("transactions", "heuristic")];
        let result = emit_json_typed_with_confidence(&fields, &confidence);
        let value = decode_emitted(&result);
        assert_eq!(value["client_name"], "Ujjwal");
        assert_eq!(value["transactions"][0]["date"], "26-Jun-2025");
        assert_eq!(value["transactions"][0]["amount"], "7,999.60");
        assert_eq!(value["_confidence"]["client_name"], "exact");
        assert_eq!(value["_confidence"]["transactions"], "heuristic");
        assert_eq!(value.as_object().map(|o| o.len()), Some(3));
    }

    #[test]
    fn test_looks_like_date() {
        assert!(looks_like_date("26-Jun-2025"));
        assert!(looks_like_date("1-Jan-2025"));
        assert!(looks_like_date("01-Nov-2023"));
        assert!(looks_like_date("01Nov2023"));
        assert!(looks_like_date("1 Nov 2023"));
        assert!(looks_like_date("01/Nov/2023"));
        assert!(!looks_like_date("01-XYZ-2025"));
        assert!(!looks_like_date("Total"));
        assert!(!looks_like_date("Page 2 of 4"));
        assert!(!looks_like_date("2026-05-23"));
        assert!(!looks_like_date("01Nov2023Purchasense"));
        assert!(!looks_like_date(""));
    }

    #[test]
    fn test_find_label_value() {
        let input = "Email Id: ujjwal@example.com|None|None|None|None|10.0|100.0|20.0|105.0\n\
                     Mobile:|None|None|None|+919045473158|10.0|90.0|20.0|95.0\n\
                      Nominee 1: DEVENDRA KUMAR|None|None|None|None|10.0|80.0|20.0|85.0\n\
                     PAN: AMXPU9247Q|None|None|None|None|10.0|70.0|20.0|75.0\n\
                     Bill To:|None|Acme Corp|None|None|10.0|60.0|20.0|65.0\n\
                     Account:|None|Below Value|None|Right Value|10.0|50.0|20.0|55.0\n";
        let graph = parse_flat_graph(input);
        assert_eq!(
            find_label_value(&graph, "Email Id:").as_deref(),
            Some("ujjwal@example.com")
        );
        assert_eq!(
            find_label_value(&graph, "Mobile:").as_deref(),
            Some("+919045473158")
        );
        assert_eq!(
            find_label_value(&graph, "Nominee 1:").as_deref(),
            Some("DEVENDRA KUMAR")
        );
        assert_eq!(
            find_label_value(&graph, "Pan:").as_deref(),
            Some("AMXPU9247Q")
        );
        // Form-style label: value sits on the next line, not to the right.
        assert_eq!(
            find_label_value(&graph, "Bill To:").as_deref(),
            Some("Acme Corp")
        );
        // A right-hand value always wins over a below value.
        assert_eq!(
            find_label_value(&graph, "Account:").as_deref(),
            Some("Right Value")
        );
        assert_eq!(find_label_value(&graph, "Missing:"), None);
    }

    #[test]
    fn test_find_label_values_batch_matches_single() {
        let input = "Invoice Number:|None|None|None|INV-001|10.0|100.0|20.0|105.0\n\
                     Date:|None|None|None|2026-05-23|10.0|90.0|20.0|95.0\n\
                     Total: $500.50|None|None|None|None|10.0|80.0|20.0|85.0\n";
        let graph = parse_flat_graph(input);
        let labels = ["Invoice Number:", "Date:", "Total:", "Missing:"];
        let values = find_label_values(&graph, &labels);
        assert_eq!(values.len(), 4);
        assert_eq!(values[0].as_deref(), Some("INV-001"));
        assert_eq!(values[1].as_deref(), Some("2026-05-23"));
        // Inline span resolved via the fallback path.
        assert_eq!(values[2].as_deref(), Some("$500.50"));
        assert_eq!(values[3], None);
        // Batch results must agree with the single-label API.
        for (label, value) in labels.iter().zip(values.iter()) {
            assert_eq!(value, &find_label_value(&graph, label));
        }
    }

    #[test]
    fn test_find_label_value_rejects_label_like_neighbours() {
        // Empty form fields: the only neighbour is the NEXT label. Those must
        // not be returned as values (previously `date = "Total:"`).
        let input = "Invoice Number:|None|Date:|None|None\n\
                      Date:|None|Total:|None|None\n\
                      Total:|None|None|None|None\n\
                      Account:|None|None|None|Status:\n";
        let graph = parse_flat_graph(input);
        assert_eq!(find_label_value(&graph, "Invoice Number:"), None);
        assert_eq!(find_label_value(&graph, "Date:"), None);
        assert_eq!(find_label_value(&graph, "Total:"), None);
        // Right-neighbour label is rejected too.
        assert_eq!(find_label_value(&graph, "Account:"), None);
        // Batch path agrees.
        let values = find_label_values(&graph, &["Invoice Number:", "Date:", "Account:"]);
        assert_eq!(values, vec![None, None, None]);
        // A genuine below value still resolves (form-style layout).
        let input2 = "Bill To:|None|Acme Corp|None|None\n";
        let graph2 = parse_flat_graph(input2);
        assert_eq!(
            find_label_value(&graph2, "Bill To:").as_deref(),
            Some("Acme Corp")
        );
    }

    #[test]
    fn test_table_rows_below_non_date_table() {
        // Header at y=100, two rows below (y=80/60), no date cells.
        let input = "Description|None|None|None|None|10.0|100.0|80.0|108.0\n\
                     Quantity|None|None|None|None|200.0|100.0|240.0|108.0\n\
                     Cloud Hosting|None|None|None|None|10.0|80.0|80.0|88.0\n\
                     Serverless|None|None|None|None|200.0|80.0|240.0|88.0\n\
                     Widget|None|None|None|None|10.0|60.0|80.0|68.0\n\
                     Gadget|None|None|None|None|200.0|60.0|240.0|68.0\n\
                     Total:|None|None|None|None|10.0|40.0|60.0|48.0\n\
                     500.50|None|None|None|None|200.0|40.0|240.0|48.0\n";
        let graph = parse_flat_graph(input);
        let rows = table_rows_below(
            &graph,
            &[("Description", "description"), ("Quantity", "quantity")],
            3.0,
        );
        assert_eq!(
            rows.len(),
            2,
            "footer row must not be a line item: {rows:?}"
        );
        assert_eq!(rows[0][0], ("description".into(), "Cloud Hosting".into()));
        assert_eq!(rows[0][1], ("quantity".into(), "Serverless".into()));
        assert_eq!(rows[1][0], ("description".into(), "Widget".into()));
        assert_eq!(rows[1][1], ("quantity".into(), "Gadget".into()));
    }

    #[test]
    fn test_row_to_object_does_not_duplicate_a_cell() {
        let input = "Description|None|None|None|None|10.0|100.0|80.0|108.0\n\
                     Quantity|None|None|None|None|200.0|100.0|240.0|108.0\n\
                     Amount|None|None|None|None|400.0|100.0|450.0|108.0\n\
                     Total:|None|None|None|None|10.0|80.0|60.0|88.0\n\
                     500.50|None|None|None|None|400.0|80.0|450.0|88.0\n";
        let graph = parse_flat_graph(input);
        let desc = find_header(&graph, "Description").unwrap();
        let qty = find_header(&graph, "Quantity").unwrap();
        let amount = find_header(&graph, "Amount").unwrap();
        let row: Vec<&FlatGraphLine> = graph.iter().filter(|l| l.y0 < 100.0).collect();
        let obj = row_to_object(
            &row,
            &[
                ("Description", "description"),
                ("Quantity", "quantity"),
                ("Amount", "amount"),
            ],
            &[desc, qty, amount],
        );
        let total_count = obj.iter().filter(|(_, v)| v == "Total:").count();
        assert_eq!(total_count, 1, "a cell must map to one column: {obj:?}");
        assert_eq!(
            obj.iter()
                .find(|(k, _)| k == "amount")
                .map(|(_, v)| v.as_str()),
            Some("500.50")
        );
    }

    #[test]
    fn test_find_transaction_rows_page_independent() {
        // Pages stack downward: page 1 rows at large positive y, page 2 rows at
        // negative y. Reading order is descending y, so page 1 rows come first
        // (top-to-bottom), then page 2 rows.
        let input = "Date|None|None|None|None|28.0|500.0|45.0|508.0\n\
                     26-Jun-2025|None|None|None|7,999.60|28.0|480.0|65.0|488.0\n\
                     24-Jul-2025|None|None|None|7,999.60|28.0|470.0|65.0|478.0\n\
                     Date|None|None|None|None|28.0|-300.0|45.0|-292.0\n\
                     01-Jan-2026|None|None|None|7,999.60|28.0|-320.0|65.0|-312.0\n\
                     02-Feb-2026|None|None|None|7,999.60|28.0|-330.0|65.0|-322.0\n";
        let graph = parse_flat_graph(input);
        let rows = find_transaction_rows(&graph, 2.0);
        assert_eq!(rows.len(), 4);
        let dates: Vec<&str> = rows.iter().map(|r| r[0].text.as_str()).collect();
        assert_eq!(
            dates,
            vec!["26-Jun-2025", "24-Jul-2025", "01-Jan-2026", "02-Feb-2026"]
        );
    }

    #[test]
    fn test_emit_json_typed_nested_object_list_and_primitives() {
        let fields = [
            ("invoice_number", JsonValue::Str("INV-1".into())),
            ("paid", JsonValue::Bool(true)),
            ("amount", JsonValue::Num(42.5)),
            ("notes", JsonValue::Null),
            (
                "vendor",
                JsonValue::Object(vec![
                    ("name".into(), JsonValue::Str("Acme".into())),
                    (
                        "tags".into(),
                        JsonValue::List(vec![JsonValue::Str("vip".into()), JsonValue::Num(2.0)]),
                    ),
                ]),
            ),
        ];
        let payload = emit_json_typed(&fields);
        let parsed = decode_emitted(&payload);
        assert_eq!(parsed["invoice_number"], "INV-1");
        assert_eq!(parsed["paid"], true);
        assert_eq!(parsed["amount"], 42.5);
        assert!(parsed["notes"].is_null());
        assert_eq!(parsed["vendor"]["name"], "Acme");
        assert_eq!(parsed["vendor"]["tags"][0], "vip");
        assert_eq!(parsed["vendor"]["tags"][1], 2.0);
    }

    #[test]
    fn test_parse_flat_graph_bytes_binary_optg_and_text_fallback() {
        // Build valid OPTG v1 frame manually (1 node: "Total:", top None, bot None, left None, right "$50.00")
        let mut buf = Vec::new();
        buf.extend_from_slice(b"OPTG");
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        let write_str = |b: &mut Vec<u8>, s: Option<&str>| match s {
            None => b.extend_from_slice(&u32::MAX.to_le_bytes()),
            Some(t) => {
                b.extend_from_slice(&(t.len() as u32).to_le_bytes());
                b.extend_from_slice(t.as_bytes());
            }
        };
        write_str(&mut buf, Some("Total:"));
        write_str(&mut buf, None);
        write_str(&mut buf, None);
        write_str(&mut buf, None);
        write_str(&mut buf, Some("$50.00"));
        for coord in [10.0f32, 20.0, 50.0, 32.0] {
            buf.extend_from_slice(&coord.to_le_bytes());
        }
        let parsed = parse_flat_graph_bytes(&buf);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].text, "Total:");
        assert_eq!(parsed[0].top, "None");
        assert_eq!(parsed[0].right, "$50.00");
        assert!((parsed[0].x0 - 10.0).abs() < 0.001);

        // Text fallback works via parse_flat_graph_bytes too.
        let text = b"Total:|None|None|None|$50.00|10.0|20.0|50.0|32.0\n";
        let parsed_text = parse_flat_graph_bytes(text);
        assert_eq!(parsed_text.len(), 1);
        assert_eq!(parsed_text[0].right, "$50.00");
    }
}
