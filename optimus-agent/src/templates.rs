pub const SCHEMA_DISCOVERY_SYSTEM: &str = "\
You are a document schema extractor. Given an ASCII grid representation of a document, \
output ONLY a JSON object describing the fields actually present in that document.

Scalar fields use {\"<snake_case_field>\": \"type\"} where type is one of: string, number, date.

Nested object sections use either `{\"<section>\": {\"type\": \"object\", \"fields\": {\"<child>\": \"type\"}}}` or a plain nested JSON object `{\"<section>\": {\"<child>\": \"type\"}}`.

Repeated/table fields (line items, entries, rows, transactions) use:
{\"<snake_case_array_field>\": {\"type\": \"array\", \"columns\": {\"<exact header text>\": \"<snake_case_key>\"}}}

Rules:
- Derive EVERY field name and array key directly from the document's actual labels, \
headings, and table headers in snake_case. NEVER invent fields or copy generic \
placeholder names (`invoice_number`, `date`, `total`) when the document uses different \
domain labels (for example, use `policy_number`, `filing_date`, or `net_payable` if \
those are what the document prints).
- Inspect the `--font-stats--` heading tiers (when present) and every distinct section \
and table header in the ASCII grid so major sections, nested/summary blocks, and \
repeated tables are all represented accurately.
- If the document contains a repeated table of rows, emit ONE array field named after \
the table or document domain instead of flattening each column into scalar fields.
- Each `columns` entry maps the header text EXACTLY as printed in the document to a \
snake_case output key.
- Include scalar header/footer fields that appear once in the document alongside any \
array field.

Mini-examples (shapes only — always use labels from the input document):
- Invoice: {\"<invoice_id_label>\":\"string\",\"<due_date_label>\":\"date\",\"<total_label>\":\"number\",\"line_items\":{\"type\":\"array\",\"columns\":{\"<Item Header>\":\"<item_key>\",\"<Qty Header>\":\"<qty_key>\",\"<Total Header>\":\"<total_key>\"}}}
- Receipt / form: {\"<merchant_or_applicant_label>\":\"string\",\"<date_label>\":\"date\",\"<amount_label>\":\"number\"}
- Statement / register: {\"<id_or_holder_label>\":\"string\",\"<table_name>\":{\"type\":\"array\",\"columns\":{\"<Col 1>\":\"<col_1>\",\"<Col 2>\":\"<col_2>\"}}}

Reply with the JSON object only, no explanation, no markdown fences.";

/// Exact guest API surface for codegen and fix prompts. Keeping this in the user
/// message (not only the initial system prompt) stops fix loops from inventing
/// wrong method signatures or passing `&[&str]` where helpers expect `&[(&str, &str)]`.
const GUEST_API_REFERENCE: &str = "\
Guest API (`use optimus_guest::*;`):
- `parse_flat_graph_bytes(slice: &[u8]) -> Vec<FlatGraphLine>` (supports both binary OPTG and text flat graph; `parse_flat_graph(&str)` also remains supported)
- `JsonValue` variants: `Str(String)`, `Array(Vec<Vec<(String, String)>>)`, `Object(Vec<(String, JsonValue)>)`, `List(Vec<JsonValue>)`, `Num(f64)`, `Bool(bool)`, `Null`.
- Row objects in `JsonValue::Array` are `Vec<(String, String)>`; nested sections use `JsonValue::Object(vec![...])`.
- `find_label_value(&graph, \"Label:\") -> Option<String>`
- `find_label_values(&graph, &[\"A:\", \"B:\"]) -> Vec<Option<String>>`
- `find_header(&graph, \"Header\") -> Option<&FlatGraphLine>`
- `rows_below(&graph, above_y: f32, y_tol: f32) -> Vec<Vec<&FlatGraphLine>>`
- `row_to_object(row: &[&FlatGraphLine], columns: &[(&str, &str)], headers: &[&FlatGraphLine]) -> Vec<(String, String)>`
- `table_rows_below(&graph, &[(\"Header\", \"key\"), ...], y_tol) -> Vec<Vec<(String, String)>>`
  (resolves headers, anchors on the topmost header, returns rows below)
- `find_transaction_rows(&graph, y_tol) -> Vec<Vec<&FlatGraphLine>>` (date-anchored)
- `emit_json(&[(&str, &str)]) -> Vec<u8>`
- `emit_json_typed(&[(&str, JsonValue)]) -> Vec<u8>`
- `emit_json_typed_with_confidence(&[(&str, JsonValue)], &[(&str, &str)]) -> Vec<u8>`
- All emit functions already return the 4-byte length-prefixed bytes; return
  `Box::into_raw(bytes.into_boxed_slice()) as *mut u8`. Do NOT call `.into_bytes()`
  on the result (it is already `Vec<u8>`).";

/// Max characters of any single embedded blob in a prompt. Bounds token spend;
/// the model is told when content was elided so it does not hallucinate a schema
/// over a truncated tail.
const MAX_PROMPT_BLOB_CHARS: usize = 60_000;

/// Cap a prompt blob at `max` characters (char-safe), appending a marker.
pub(crate) fn cap_blob(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    format!("{cut}\n… [truncated: showing {max} of {total} chars]")
}

/// Keep only the actionable diagnostic lines from cargo/rustc stderr, then cap.
/// The full stream is mostly progress noise and duplicated source excerpts.
fn filter_stderr(stderr: &str) -> String {
    let filtered: Vec<&str> = stderr
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("error")
                || t.starts_with("warning")
                || t.contains("--> ")
                || t.starts_with('|')
        })
        .collect();
    let text = if filtered.is_empty() {
        stderr.to_string()
    } else {
        filtered.join("\n")
    };
    cap_blob(&text, 8_000)
}

pub fn schema_discovery_user(grid: &str) -> String {
    format!(
        "Extract a JSON schema from this document:\n\n{}",
        cap_blob(grid, MAX_PROMPT_BLOB_CHARS)
    )
}

pub const CODE_GENERATION_SYSTEM: &str = "\
You are a Rust code generator specialized in spatial document extraction for WASM.\
Write a complete cdylib crate with this entry point:

```rust
#[no_mangle]
pub extern \"C\" fn extract(ptr: *const u8, len: usize) -> *mut u8 { ... }
```

The input is a flat spatial graph, one line per span:
  text|top_neighbor|bottom_neighbor|left_neighbor|right_neighbor|x0|y0|x1|y1
The last four coordinate fields are optional (legacy 5-field lines default to 0.0).
Coordinates grow upward with y. Multi-page documents stack pages downward: page 1 has the
largest y, later pages have smaller y, so descending y is reading order.

Rules:
- Use `optimus_guest::*` which provides `parse_flat_graph`, `find_right_of`, `find_left_of`, `find_below`, `find_top_of`, `find_label_value`, `find_label_values`, `find_header`, `rows_below`, `cell_for_header`, `row_to_object`, `find_transaction_rows`, `looks_like_date`, `emit_json`, and `emit_json_typed`.
- Do NOT implement `alloc` and `free_buf` manually, they are provided by `optimus_guest`.
- The entry point MUST be `#[no_mangle] pub extern \"C\" fn extract(ptr: *const u8, len: usize) -> *mut u8`.
- Parse the input `ptr` and `len` into a `&str`, then call `parse_flat_graph` to get a `Vec<FlatGraphLine>`.
- For key-value fields: when there are several scalar fields, call `find_label_values(&graph, &[\"Label A:\", \"Label B:\"])` once (returns a `Vec<Option<String>>` in the same order) — it builds a text index once instead of scanning the graph per field. For a single field use `find_label_value(&graph, \"Label:\")`. Both handle a standalone `Label:` span with a right-neighbor value and an inline `Label: value` span. Fall back to `find_right_of`.
- For date-anchored transaction rows: use `find_transaction_rows(&graph, y_tol)` (anchors rows on DD-MMM-YYYY date cells, page-independent, returned top-to-bottom) then `cell_for_header(row, header)` and `row_to_object`.
- For non-date tables (line items, product lists): use `table_rows_below(&graph, &[(\"Description\",\"description\"), (\"Amount\",\"amount\")], y_tol)`; it returns `Vec<Vec<(String, String)>>` ready for `JsonValue::Array`. Do not hand-roll header/rows logic unless a helper is insufficient.
- `JsonValue` supports `Str(String)`, `Array(Vec<Vec<(String, String)>>)`, `Object(Vec<(String, JsonValue)>)`, `List(Vec<JsonValue>)`, `Num(f64)`, `Bool(bool)`, and `Null`.
- The emit functions already return length-prefixed `Vec<u8>`; return `Box::into_raw(bytes.into_boxed_slice()) as *mut u8` directly. Do not call `.into_bytes()`.
- `find_label_value` prefers a right neighbour, then a below neighbour (form-style `Bill To:` with the value on the next line), then inline `Label: value`.
- Scalars: output JSON using `emit_json(&[(\"field1\", val1), ...])` (all values strings).
- Tables/arrays: use `emit_json_typed(&[(\"field1\", JsonValue::Str(v)), (\"rows\", JsonValue::Array(rows))])` where each row is a `Vec<(String, String)>` of (output_key, value).
- Confidence: when a field came from an exact label match (e.g. `find_label_value` on a known label), use `emit_json_typed_with_confidence(&[(\"field\", JsonValue::Str(v)), ...], &[(\"field\", \"exact\")])`; use `\"heuristic\"` for right-neighbor/below guesses and `\"fuzzy\"` for unfound fields. All three emitters are valid; confidence is optional.
- Return the bytes via `Box::into_raw(bytes.into_boxed_slice()) as *mut u8`.

Return ONLY the complete Rust code, no explanation, no markdown fences.";

pub fn code_generation_user(schema: &str, flat_graph: &str, layout_priors: Option<&str>) -> String {
    // The flat graph duplicates each neighbour's text up to 5×, so it can dwarf
    // the rest of the prompt on large documents — cap it.
    let graph = cap_blob(flat_graph, MAX_PROMPT_BLOB_CHARS);
    let base = match layout_priors {
        Some(priors) if !priors.trim().is_empty() => format!(
            "Target schema: {}\n\n\
             Layout priors (deterministically detected — trust these cell/row hints):\n{}\n\n\
             Flat spatial graph:\n{}",
            schema,
            cap_blob(priors, 8_000),
            graph
        ),
        _ => format!(
            "Target schema: {}\n\nFlat spatial graph:\n{}",
            schema, graph
        ),
    };
    format!("{}\n\n{}", GUEST_API_REFERENCE, base)
}

pub const COMPILATION_FIX_SYSTEM: &str = "\
Fix the compilation errors in the following Rust WASM code.\
The errors come from `rustc --target wasm32-unknown-unknown --crate-type cdylib`.\
Return ONLY the corrected complete Rust code, no explanation, no markdown.";

pub fn compilation_fix_user(rust_code: &str, stderr: &str) -> String {
    format!(
        "{}\n\nCompilation errors:\n{}\n\nRust code:\n{}",
        GUEST_API_REFERENCE,
        filter_stderr(stderr),
        cap_blob(rust_code, 24_000)
    )
}

pub const EXTRACTION_FIX_SYSTEM: &str = "\
The Rust WASM module compiled successfully but extracts incorrect values.\
Fix the extraction logic so it correctly navigates the spatial graph.\
Return ONLY the corrected complete Rust code, no explanation, no markdown.";

pub fn extraction_fix_user(rust_code: &str, expected: &str, actual: &str) -> String {
    format!(
        "{}\n\nExpected extraction: {}\nActual extraction: {}\n\nRust code:\n{}",
        GUEST_API_REFERENCE,
        cap_blob(expected, 4_000),
        cap_blob(actual, 4_000),
        cap_blob(rust_code, 24_000)
    )
}

/// Prompt for when the WASM module compiled but crashed/trapped during
/// execution (e.g. missing `extract` export, `unreachable` trap, fuel
/// exhaustion). Includes the actual runtime error so the LLM can repair it.
pub fn extraction_runtime_fix_user(rust_code: &str, expected: &str, error: &str) -> String {
    format!(
        "{}\n\nThe WASM module crashed during extraction.\nExpected schema: {}\nRuntime error:\n{}\n\nRust code:\n{}",
        GUEST_API_REFERENCE,
        cap_blob(expected, 4_000),
        cap_blob(error, 2_000),
        cap_blob(rust_code, 24_000)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_blob_truncates_and_marks() {
        let long = "a".repeat(100);
        let capped = cap_blob(&long, 10);
        assert!(capped.starts_with("aaaaaaaaaa"));
        assert!(capped.contains("truncated"));
        assert_eq!(cap_blob("short", 10), "short");
    }

    #[test]
    fn cap_blob_is_char_boundary_safe() {
        let s = "é".repeat(20); // 2 bytes each
        let capped = cap_blob(&s, 5);
        assert!(capped.starts_with("ééééé"));
        assert!(capped.contains("truncated"));
    }

    #[test]
    fn filter_stderr_keeps_error_lines() {
        let stderr =
            "   Compiling foo\nwarning: unused\n  --> src/lib.rs:1:1\nerror[E0308]: boom\n";
        let out = filter_stderr(stderr);
        assert!(out.contains("error[E0308]"));
        assert!(out.contains("warning"));
        assert!(!out.contains("Compiling foo"));
    }

    #[test]
    fn codegen_and_fix_prompts_carry_the_exact_guest_api() {
        let user = code_generation_user("{}", "graph", None);
        assert!(user.contains("JsonValue"));
        assert!(user.contains("table_rows_below"));
        assert!(user.contains("Object(Vec<(String, JsonValue)>)"));

        let fix = compilation_fix_user("fn extract() {}", "error[E0308]: boom");
        assert!(fix.contains("table_rows_below"));
        assert!(fix.contains("Do NOT call `.into_bytes()`"));

        let extract_fix = extraction_fix_user("fn extract() {}", "{}", "{}");
        assert!(extract_fix.contains("table_rows_below"));
    }

    #[test]
    fn prompts_are_capped() {
        let huge = "x".repeat(200_000);
        let p = code_generation_user("{}", &huge, None);
        assert!(p.len() < 200_000);
        assert!(p.contains("truncated"));

        let s = schema_discovery_user(&huge);
        assert!(s.len() < 200_000);
        assert!(s.contains("truncated"));
    }
}
