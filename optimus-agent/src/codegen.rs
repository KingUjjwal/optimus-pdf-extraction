use crate::config::TokenUsage;
use crate::llm::LlmProvider;
use crate::observability::{record_llm_call, LlmCallHistory, LlmCallRecord, LlmCallType};
use crate::templates;
use anyhow::Result;

/// A parsed schema field with name and type.
pub struct SchemaField {
    pub name: String,
    pub field_type: String,
    /// For array fields: (document column label, output key) pairs.
    pub columns: Vec<(String, String)>,
}

/// Parses a schema into fields. Scalar fields are `"key": "type"` strings;
/// array fields are `"key": {"type": "array", "columns": {"Label": "key", ...}}`.
#[tracing::instrument(skip_all)]
pub fn parse_schema_fields(schema: &str) -> Result<Vec<SchemaField>> {
    let parsed: serde_json::Value = serde_json::from_str(schema)?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Schema is not a JSON object"))?;
    let mut fields = Vec::new();
    for (key, val) in obj {
        let obj_val = val.as_object();
        // An array field is signalled by `columns` OR an explicit `"type":
        // "array"`. The latter previously fell through to the scalar branch, so
        // an array without a `columns` map silently became a string field and
        // the generated module dropped the table.
        let is_array = obj_val.is_some_and(|o| {
            o.contains_key("columns") || o.get("type").and_then(|t| t.as_str()) == Some("array")
        });
        if is_array {
            let mut columns: Vec<(String, String)> = obj_val
                .and_then(|o| o.get("columns"))
                .and_then(|c| c.as_object())
                .map(|cols| {
                    cols.iter()
                        .map(|(label, k)| (label.clone(), k.as_str().unwrap_or(label).to_string()))
                        .collect()
                })
                .unwrap_or_default();
            columns.sort_by(|a, b| a.0.cmp(&b.0));
            fields.push(SchemaField {
                name: key.clone(),
                field_type: "array".into(),
                columns,
            });
        } else {
            let field_type = val.as_str().unwrap_or("string").to_string();
            fields.push(SchemaField {
                name: key.clone(),
                field_type,
                columns: Vec::new(),
            });
        }
    }
    fields.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(fields)
}

fn build_label(name: &str) -> String {
    name.replace('_', " ")
        .split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + c.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Rust keywords that cannot be used as a bare identifier.
const RUST_KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "dyn", "else", "enum", "extern", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use",
    "where", "while", "async", "await", "box", "try", "abstract", "become", "do", "final", "macro",
    "override", "priv", "typeof", "unsized", "virtual", "yield",
];

/// Maps an arbitrary schema key to a valid Rust identifier. Schema keys come from
/// the LLM or the UI and may contain spaces, hyphens, quotes, parentheses, start
/// with a digit, or be a Rust keyword — all of which would emit invalid Rust (or
/// inject code) if used verbatim.
fn sanitize_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 1);
    for c in name.chars() {
        out.push(if c.is_ascii_alphanumeric() {
            c.to_ascii_lowercase()
        } else {
            '_'
        });
    }
    if out.is_empty() {
        out.push('_');
    }
    if out.as_bytes()[0].is_ascii_digit() {
        out.insert(0, '_');
    }
    if RUST_KEYWORDS.contains(&out.as_str()) {
        out.push('_');
    }
    out
}

/// Identifiers the template itself binds. A schema key that sanitizes to one of
/// these would shadow the parsed graph (or an internal accumulator) and make the
/// generated module fail to compile, so they are never handed out to fields.
const RESERVED_IDENTS: &[&str] = &[
    "graph",
    "graph_str",
    "json_bytes",
    "boxed",
    "__labels",
    "__values",
];

/// Allocates a unique Rust identifier for every schema field, in field order.
///
/// `sanitize_ident` lowercases, so distinct schema keys such as `"Total"` and
/// `"total"` (or `"Line Items"` and `"line_items"`) sanitize to the same name.
/// Emitting that name twice produced duplicate bindings / array constants and
/// JSON keys that read the wrong variable. Collisions get a `_2`, `_3`, ...
/// suffix; the emitted JSON keys remain the original schema names.
fn allocate_field_idents(fields: &[SchemaField]) -> Vec<String> {
    let mut used: std::collections::HashSet<String> =
        RESERVED_IDENTS.iter().map(|s| (*s).to_string()).collect();
    let mut idents = Vec::with_capacity(fields.len());
    for field in fields {
        let base = sanitize_ident(&field.name);
        let mut candidate = base.clone();
        let mut suffix = 2u32;
        loop {
            // Array fields derive sibling bindings from their identifier
            // (`{id}_headers`, `{id}_cols`, `{id}_rows`, `{ID}_COLS`). Reserve
            // them together with the identifier so another field literally named
            // `foo_rows` cannot shadow the array `foo`'s accumulator.
            let mut derived = vec![candidate.clone()];
            if field.field_type == "array" {
                derived.push(format!("{}_headers", candidate));
                derived.push(format!("{}_cols", candidate));
                derived.push(format!("{}_rows", candidate));
                derived.push(format!("{}_COLS", candidate.to_uppercase()));
            }
            if derived.iter().all(|name| !used.contains(name)) {
                used.extend(derived);
                break;
            }
            candidate = format!("{}_{}", base, suffix);
            suffix += 1;
        }
        idents.push(candidate);
    }
    idents
}

fn build_array_block(field: &SchemaField, ident: &str) -> String {
    let arr = ident;
    let cols_list: Vec<String> = field
        .columns
        .iter()
        .map(|(label, key)| format!("        ({:?}, {:?}),", label, key))
        .collect();
    format!(
        r#"    // -- array field: {arr} -------------------------------------------------
    const {arr_upper}_COLS: [(&str, &str); {n}] = [
{cols_list}
    ];
    // Handles date-anchored statements and non-date line-item tables alike:
    // resolves the columns' headers, collects the rows below them and stops at
    // summary/footer rows.
    let mut {arr}_rows: Vec<Vec<(String, String)>> =
        table_rows_below(&graph, &{arr_upper}_COLS, 2.0);
"#,
        arr = arr,
        arr_upper = arr.to_uppercase(),
        n = field.columns.len(),
        cols_list = cols_list.join("\n"),
    )
}

fn build_code_template(fields: &[SchemaField]) -> String {
    if fields.is_empty() {
        return HARDCODED_INVOICE_CODE.to_string();
    }
    // Resolve each field's Rust identifier exactly once; every emitted binding
    // (scalars, array state, array consts, JSON keys' values) uses this mapping.
    let idents = allocate_field_idents(fields);
    let scalar_fields: Vec<(usize, &SchemaField)> = fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.field_type != "array")
        .collect();
    let array_fields: Vec<(usize, &SchemaField)> = fields
        .iter()
        .enumerate()
        .filter(|(_, f)| f.field_type == "array")
        .collect();

    // Resolve all scalar labels in one indexed pass (`find_label_values`)
    // instead of one O(N) scan per field.
    let mut vars = String::new();
    for (idx, _) in &scalar_fields {
        vars.push_str(&format!(
            "    let mut {} = String::from(\"Unknown\");\n",
            idents[*idx]
        ));
    }

    let mut if_chain = String::new();
    if !scalar_fields.is_empty() {
        let labels: Vec<String> = scalar_fields
            .iter()
            .map(|(_, f)| format!("{:?}", format!("{}:", build_label(&f.name))))
            .collect();
        if_chain.push_str(&format!("    let __labels = [{}];\n", labels.join(", ")));
        if_chain.push_str("    let mut __values = find_label_values(&graph, &__labels);\n");
        for (i, (idx, _)) in scalar_fields.iter().enumerate() {
            if_chain.push_str(&format!(
                "    if let Some(val) = __values[{i}].take() {{\n        {} = val;\n    }}\n",
                idents[*idx]
            ));
        }
    }

    let mut array_blocks = String::new();
    for (idx, f) in &array_fields {
        array_blocks.push_str(&build_array_block(f, &idents[*idx]));
    }
    let mut emit_fields = String::new();
    for (idx, f) in &scalar_fields {
        emit_fields.push_str(&format!(
            "        ({:?}, JsonValue::Str({})),\n",
            f.name, idents[*idx]
        ));
    }
    for (idx, f) in &array_fields {
        emit_fields.push_str(&format!(
            "        ({:?}, JsonValue::Array({}_rows)),\n",
            f.name, idents[*idx]
        ));
    }

    format!(
        r##"// Auto-generated WASM extraction module
use optimus_guest::*;

#[no_mangle]
pub extern "C" fn extract(ptr: *const u8, len: usize) -> *mut u8 {{
    let graph_str = unsafe {{
        let slice = std::slice::from_raw_parts(ptr, len);
        match std::str::from_utf8(slice) {{
            Ok(s) => s,
            Err(_) => return std::ptr::null_mut(),
        }}
    }};

    let graph = parse_flat_graph(graph_str);

{vars}
{if_chain}
{array_blocks}
    let json_bytes = emit_json_typed(&[
{emit_fields}    ]);

    let boxed = json_bytes.into_boxed_slice();
    Box::into_raw(boxed) as *mut u8
}}
"##,
        vars = vars,
        if_chain = if_chain,
        array_blocks = array_blocks,
        emit_fields = emit_fields,
    )
}

const HARDCODED_INVOICE_CODE: &str = include_str!("../resources/fallback_wasm.rs");

#[tracing::instrument(skip_all)]
pub fn generate_guest_rust_code_offline(schema: &str) -> String {
    let fields = parse_schema_fields(schema).unwrap_or_default();
    // Only take the hardcoded invoice shortcut when the schema is *exactly* the
    // three fields the module extracts. Using it whenever those fields are
    // merely present silently dropped every extra field (the module never emits
    // them) and made validation fail with no LLM available to fix it.
    let is_exact_invoice_schema = fields.len() == 3
        && fields.iter().all(|f| f.field_type != "array")
        && fields.iter().any(|f| f.name == "invoice_number")
        && fields.iter().any(|f| f.name == "date")
        && fields.iter().any(|f| f.name == "total");
    if is_exact_invoice_schema {
        return HARDCODED_INVOICE_CODE.to_string();
    }
    build_code_template(&fields)
}

pub async fn generate_guest_rust_code(
    schema: &str,
    flat_graph: &str,
    layout_priors: Option<&str>,
    provider: Option<&dyn LlmProvider>,
    history: Option<&LlmCallHistory>,
    event_tx: Option<&tokio::sync::mpsc::UnboundedSender<LlmCallRecord>>,
) -> Result<(String, TokenUsage)> {
    let Some(llm) = provider else {
        tracing::info!("Code generation: using OFFLINE template");
        let code = generate_guest_rust_code_offline(schema);
        tracing::info!(
            "Generated offline Rust code: {} lines, {} bytes",
            code.lines().count(),
            code.len()
        );
        return Ok((code, TokenUsage::default()));
    };

    tracing::info!(
        "Code generation: using LLM model={} | schema keys={} | graph chars={} | priors={}",
        llm.model_name(),
        schema.len(),
        flat_graph.len(),
        layout_priors.map_or(0, |p| p.len()),
    );

    let system = templates::CODE_GENERATION_SYSTEM.to_string();
    let user_prompt = templates::code_generation_user(schema, flat_graph, layout_priors);
    let (response, usage) = match record_llm_call(
        llm,
        LlmCallType::CodeGeneration,
        &system,
        &user_prompt,
        history,
        event_tx,
    )
    .await
    {
        Ok(pair) => pair,
        Err(e) => {
            // A dead/unreachable provider must not hard-fail compilation when
            // the deterministic offline template can serve the same schema.
            // (Previously a configured-but-down LLM made Compile unusable.)
            tracing::warn!("LLM code generation failed ({e}); falling back to offline template");
            let code = generate_guest_rust_code_offline(schema);
            return Ok((code, TokenUsage::default()));
        }
    };

    tracing::debug!(
        "LLM raw codegen response ({} chars):\n{}",
        response.len(),
        response
    );

    let code = extract_code_block(&response);
    tracing::info!(
        "Code generation done: raw_response={} chars | extracted_code={} lines, {} bytes | cost=${:.4}",
        response.len(),
        code.lines().count(),
        code.len(),
        usage.estimated_cost_cents as f64 / 100.0,
    );

    if !code.contains("fn extract") {
        tracing::warn!(
            "codegen returned no `extract` function: raw_response={} chars, extracted_code={} lines — compile loop will attempt an LLM fix",
            response.len(),
            code.lines().count(),
        );
    }

    Ok((code, usage))
}

fn extract_code_block(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(start) = trimmed.find("```rust") {
        let after = &trimmed[start + 7..];
        if let Some(end) = after.find("```") {
            return after[..end].trim().to_string();
        }
    }
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        if let Some(end) = after.find("```") {
            return after[..end].trim().to_string();
        }
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_invoice_schema() {
        let fields =
            parse_schema_fields(r#"{"invoice_number":"string","date":"string","total":"string"}"#)
                .unwrap();
        assert_eq!(fields.len(), 3);
        assert!(fields.iter().any(|f| f.name == "invoice_number"));
    }

    struct FailingProvider;

    #[async_trait::async_trait]
    impl LlmProvider for FailingProvider {
        async fn complete(&self, _system: &str, _user: &str) -> Result<(String, TokenUsage)> {
            anyhow::bail!("connection refused (simulated dead provider)")
        }
        fn model_name(&self) -> &str {
            "failing-test-model"
        }
        fn cost_config(&self) -> (f64, f64) {
            (0.0, 0.0)
        }
    }

    #[tokio::test]
    async fn test_codegen_falls_back_to_offline_template_on_llm_error() {
        // A configured-but-unreachable provider must degrade to the
        // deterministic template instead of failing compilation outright.
        let provider = FailingProvider;
        let (code, usage) = generate_guest_rust_code(
            r#"{"total":"string"}"#,
            "Total:|None|None|None|$5.00\n",
            None,
            Some(&provider),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(code.contains("fn extract"), "fallback code: {code}");
        assert!(code.contains("total"), "fallback code: {code}");
        assert_eq!(usage.input_tokens, 0);
        assert_eq!(usage.output_tokens, 0);
    }

    #[test]
    fn test_code_template_contains_fields() {
        let fields = vec![
            SchemaField {
                name: "invoice_number".into(),
                field_type: "string".into(),
                columns: Vec::new(),
            },
            SchemaField {
                name: "total".into(),
                field_type: "string".into(),
                columns: Vec::new(),
            },
        ];
        let code = build_code_template(&fields);
        assert!(code.contains("invoice_number"));
        assert!(code.contains("total"));
        assert!(code.contains("#[no_mangle]"));
        assert!(code.contains("pub extern \"C\" fn extract"));
        assert!(code.contains("JsonValue::Str"));
    }

    #[test]
    fn test_parse_array_schema() {
        let schema = r#"{"client_name":"string","transactions":{"type":"array","columns":{"Date":"date","Amount":"amount","Transaction":"narration"}}}"#;
        let fields = parse_schema_fields(schema).unwrap();
        let txn = fields.iter().find(|f| f.name == "transactions").unwrap();
        assert_eq!(txn.field_type, "array");
        assert_eq!(txn.columns.len(), 3);
        assert!(txn.columns.iter().any(|(l, k)| l == "Date" && k == "date"));
        assert!(fields.iter().any(|f| f.name == "client_name"));
    }

    #[test]
    fn test_code_template_array_block() {
        let schema =
            r#"{"transactions":{"type":"array","columns":{"Date":"date","Amount":"amount"}}}"#;
        let fields = parse_schema_fields(schema).unwrap();
        let code = build_code_template(&fields);
        assert!(code.contains("TRANSACTIONS_COLS"));
        assert!(code.contains("table_rows_below"));
        assert!(code.contains("JsonValue::Array"));
    }

    #[test]
    fn test_offline_codegen_uses_hardcoded_for_invoice() {
        let schema = r#"{"invoice_number":"string","date":"string","total":"string"}"#;
        let code = generate_guest_rust_code_offline(schema);
        assert!(code.contains("INV-2026-001") || code.contains("Invoice Number:"));
    }

    #[test]
    fn test_extract_code_block_empty() {
        assert_eq!(extract_code_block(""), "");
        assert_eq!(extract_code_block("   \n  "), "");
    }

    #[test]
    fn test_extract_code_block_fence_only() {
        assert_eq!(extract_code_block("```rust\n```"), "");
        assert_eq!(extract_code_block("```\n```"), "");
    }

    #[test]
    fn test_extract_code_block_strips_fence() {
        let raw = "here is the code:\n```rust\nfn extract() {}\n```\nthanks";
        assert!(extract_code_block(raw).contains("fn extract"));
    }

    #[test]
    fn test_offline_codegen_always_contains_extract() {
        let code = generate_guest_rust_code_offline(r#"{"client_name":"string","total":"string"}"#);
        assert!(code.contains("fn extract"));
    }

    #[test]
    fn test_sanitize_ident_handles_hostile_names() {
        assert_eq!(sanitize_ident("line items"), "line_items");
        assert_eq!(sanitize_ident("total ($)"), "total____");
        assert_eq!(sanitize_ident("1st"), "_1st");
        assert_eq!(sanitize_ident("type"), "type_");
        assert_eq!(sanitize_ident(""), "_");
        assert_eq!(sanitize_ident("total\"x"), "total_x");
        // The generated module must not contain a hostile identifier verbatim.
        let fields = vec![SchemaField {
            name: "line items".into(),
            field_type: "string".into(),
            columns: Vec::new(),
        }];
        let code = build_code_template(&fields);
        assert!(code.contains("line_items"));
        assert!(!code.contains("let mut line items"));
        assert!(code.contains("\"line items\""));
    }

    #[test]
    fn test_parse_array_without_columns_is_array() {
        let fields = parse_schema_fields(r#"{"transactions":{"type":"array"}}"#).unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].field_type, "array");
        assert!(fields[0].columns.is_empty());
    }

    #[test]
    fn test_case_colliding_scalars_get_distinct_idents() {
        // "Total" and "total" both sanitize to `total`; the old code emitted two
        // `let mut total` bindings and both JSON keys read the same value.
        let fields = parse_schema_fields(r#"{"Total":"string","total":"string"}"#).unwrap();
        let code = build_code_template(&fields);

        assert_eq!(code.matches("let mut total =").count(), 1);
        assert_eq!(code.matches("let mut total_2 =").count(), 1);
        // The emitted JSON keys keep the original schema spelling.
        assert!(code.contains("\"Total\""));
        assert!(code.contains("\"total\""));
    }

    #[test]
    fn test_case_colliding_array_fields_get_distinct_idents() {
        let schema = r#"{
            "Line Items": {"type":"array","columns":{"Date":"date"}},
            "line_items": {"type":"array","columns":{"Date":"date"}}
        }"#;
        let fields = parse_schema_fields(schema).unwrap();
        let code = build_code_template(&fields);

        assert!(code.contains("LINE_ITEMS_COLS"));
        assert!(code.contains("LINE_ITEMS_2_COLS"));
        assert!(code.contains("let mut line_items_rows"));
        assert!(code.contains("let mut line_items_2_rows"));
        assert!(code.contains("\"Line Items\""));
        assert!(code.contains("\"line_items\""));
    }

    #[test]
    fn test_array_derived_bindings_do_not_collide_with_other_fields() {
        // Array `foo` derives `foo_rows`; a scalar literally named `foo_rows`
        // must not reuse that binding.
        let schema = r#"{
            "foo": {"type":"array","columns":{"Date":"date"}},
            "foo_rows": "string"
        }"#;
        let fields = parse_schema_fields(schema).unwrap();
        let code = build_code_template(&fields);

        assert_eq!(code.matches("let mut foo_rows: Vec").count(), 1);
        assert_eq!(code.matches("let mut foo_rows_2 =").count(), 1);
        assert!(code.contains("\"foo_rows\""));
        assert!(code.contains("JsonValue::Array(foo_rows)"));
        assert!(code.contains("JsonValue::Str(foo_rows_2)"));
    }

    #[test]
    fn test_keyword_scalar_ident_stays_valid() {
        let fields = parse_schema_fields(r#"{"type":"string"}"#).unwrap();
        let code = build_code_template(&fields);

        assert!(code.contains("let mut type_ ="));
        assert!(!code.contains("let mut type ="));
        assert!(code.contains("\"type\""));
    }

    #[test]
    fn test_fallback_resolves_inline_invoice_spans() {
        // Inline spans ("Invoice Number: INV-001") are only resolved by
        // find_label_value; find_right_of requires a separate neighbour span.
        assert!(HARDCODED_INVOICE_CODE.contains("find_label_value(&graph, \"Invoice Number:\")"));
        assert!(HARDCODED_INVOICE_CODE.contains("find_label_value(&graph, \"Date:\")"));
        assert!(HARDCODED_INVOICE_CODE.contains("find_label_value(&graph, \"Total:\")"));
        assert!(!HARDCODED_INVOICE_CODE.contains("find_right_of(&graph"));
    }

    #[test]
    fn test_hardcoded_fallback_only_for_exact_invoice_schema() {
        // Extra fields must not be silently dropped by the hardcoded module.
        let schema =
            r#"{"invoice_number":"string","date":"string","total":"string","vendor":"string"}"#;
        let code = generate_guest_rust_code_offline(schema);
        // The generic template resolves labels in one indexed pass; the
        // hardcoded fallback resolves them individually.
        assert!(code.contains("find_label_values"));
        assert!(code.contains("\"vendor\""));
        assert!(code.contains("emit_json_typed"));

        // The exact three-field schema still takes the fast path.
        let exact = generate_guest_rust_code_offline(
            r#"{"invoice_number":"string","date":"string","total":"string"}"#,
        );
        assert!(exact.contains("find_label_value"));
        assert!(!exact.contains("find_label_values"));
    }
}
