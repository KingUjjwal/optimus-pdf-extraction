//! Live end-to-end exercise of the LLM schema-discovery + codegen loop.
//!
//! Ignored by default: it needs network access and `OPTIMUS_LLM_API_KEY`.
//! Run explicitly:
//!
//! ```sh
//! OPTIMUS_LLM_API_KEY=... OPTIMUS_LLM_BASE_URL=... OPTIMUS_LLM_MODEL=... \
//!   cargo test -p optimus-runtime --test llm_live -- --ignored --nocapture
//! ```
//!
//! The key is read from the environment and never written to the repo.

use optimus_agent::compiler::compile_extraction_logic_with_flat_graph;
use optimus_agent::{
    create_provider, discover_schema_llm, serialize_flat_graph, CompilationConfig, CostTracker,
    OptimusConfig,
};
use optimus_core::{build_spatial_graph, extract_spans, generate_ascii_grid};
use optimus_router::calculate_layout_id;
use optimus_runtime::{ExtractedRecord, WasmHost};

/// Enables agent debug logs (raw model responses/source) when the test fails.
fn init_live_tracing() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(
            "optimus_agent=debug,optimus_runtime=debug",
        ))
        .with_test_writer()
        .try_init();
}

#[tokio::test]
#[ignore = "requires OPTIMUS_LLM_API_KEY and network access"]
async fn live_llm_schema_and_compile() {
    init_live_tracing();
    let config = OptimusConfig::from_env();
    let provider = create_provider(&config.llm).expect(
        "set OPTIMUS_LLM_API_KEY (and optionally OPTIMUS_LLM_BASE_URL / OPTIMUS_LLM_MODEL)",
    );
    eprintln!(
        "live LLM: model={} base_url={}",
        provider.model_name(),
        config.llm.base_url
    );

    let spans = extract_spans("../optimus-core/tests/fixtures/invoice.pdf")
        .expect("extract invoice fixture");
    let graph = build_spatial_graph(&spans);
    let flat_graph = serialize_flat_graph(&graph);
    let grid = generate_ascii_grid(&spans);
    let core_spans: Vec<_> = graph.nodes.iter().map(|n| n.span.clone()).collect();
    let layout_id = calculate_layout_id(&core_spans);

    let (schema, schema_usage) = discover_schema_llm(
        &grid,
        Some(provider.as_ref()),
        Some(
            "This is an invoice. Extract the invoice number, date, bill-to name and total as \
             scalar fields.",
        ),
        None,
        None,
    )
    .await
    .expect("LLM schema discovery");
    eprintln!(
        "live schema ({} chars, {} in / {} out): {}",
        schema.len(),
        schema_usage.input_tokens,
        schema_usage.output_tokens,
        schema
    );
    let parsed: serde_json::Value = serde_json::from_str(&schema).expect("schema JSON");
    for key in ["invoice_number", "date", "total"] {
        assert!(
            parsed.get(key).is_some(),
            "LLM schema missing {key}: {schema}"
        );
    }

    let cache = tempfile::tempdir().unwrap();
    let mut tracker = CostTracker::default();
    let wasm = compile_extraction_logic_with_flat_graph(
        &layout_id,
        &graph,
        Some(&flat_graph),
        &schema,
        cache.path(),
        &CompilationConfig::default(),
        Some(provider.as_ref()),
        &mut tracker,
        None,
        None,
    )
    .await
    .expect("LLM compile loop");
    eprintln!(
        "live compile: wasm={} bytes, cost={} cents",
        wasm.len(),
        tracker
            .per_layout
            .get(&layout_id)
            .map(|u| u.estimated_cost_cents)
            .unwrap_or(0)
    );

    let host = WasmHost::new();
    let output = host
        .execute_extraction(&layout_id, &wasm, &flat_graph)
        .expect("execute generated module");
    eprintln!("live extraction: {}", output);
    let record: ExtractedRecord = serde_json::from_str(&output).expect("record JSON");
    assert_eq!(
        record.fields.get("invoice_number").and_then(|v| v.as_str()),
        Some("INV-2026-001")
    );
    assert_eq!(
        record.fields.get("date").and_then(|v| v.as_str()),
        Some("2026-05-23")
    );
    // The schema says `number`, so the LLM may legitimately emit a JSON number
    // (or a formatted string). Accept both shapes.
    let total = record.fields.get("total").expect("total field");
    let total_ok = total.as_str().is_some_and(|s| s.contains("500.50"))
        || total.as_f64().is_some_and(|n| (n - 500.50).abs() < 0.001);
    assert!(total_ok, "unexpected total value: {total}");
}

/// Exercises the array/table path on a non-date table: the invoice line items
/// have no date cells, so the LLM must use `find_header` + `rows_below` +
/// `row_to_object` rather than `find_transaction_rows`.
#[tokio::test]
#[ignore = "requires OPTIMUS_LLM_API_KEY and network access"]
async fn live_llm_non_date_table_array() {
    init_live_tracing();
    let config = OptimusConfig::from_env();
    let provider = create_provider(&config.llm).expect(
        "set OPTIMUS_LLM_API_KEY (and optionally OPTIMUS_LLM_BASE_URL / OPTIMUS_LLM_MODEL)",
    );

    let spans = extract_spans("../optimus-core/tests/fixtures/invoice.pdf")
        .expect("extract invoice fixture");
    let graph = build_spatial_graph(&spans);
    let flat_graph = serialize_flat_graph(&graph);
    let core_spans: Vec<_> = graph.nodes.iter().map(|n| n.span.clone()).collect();
    let layout_id = calculate_layout_id(&core_spans);

    let schema = r#"{
        "invoice_number": "string",
        "line_items": {
            "type": "array",
            "columns": {
                "Description": "description",
                "Quantity": "quantity",
                "Unit Price": "unit_price",
                "Amount": "amount"
            }
        }
    }"#;

    let cache = tempfile::tempdir().unwrap();
    let mut tracker = CostTracker::default();
    let wasm = compile_extraction_logic_with_flat_graph(
        &layout_id,
        &graph,
        Some(&flat_graph),
        schema,
        cache.path(),
        &CompilationConfig::default(),
        Some(provider.as_ref()),
        &mut tracker,
        None,
        None,
    )
    .await
    .expect("LLM array compile loop");

    let host = WasmHost::new();
    let output = host
        .execute_extraction(&layout_id, &wasm, &flat_graph)
        .expect("execute array module");
    eprintln!("live array extraction: {}", output);
    let record: ExtractedRecord = serde_json::from_str(&output).expect("record JSON");
    let items = record
        .fields
        .get("line_items")
        .and_then(|v| v.as_array())
        .expect("line_items array");
    assert!(
        items.len() >= 2,
        "expected at least two line items, got {items:?}"
    );
    let descriptions: Vec<&str> = items
        .iter()
        .filter_map(|row| row.get("description").and_then(|v| v.as_str()))
        .collect();
    assert!(
        descriptions.iter().any(|d| d.contains("Cloud")),
        "missing Cloud Database Hosting row: {descriptions:?}"
    );
    assert!(
        descriptions.iter().any(|d| d.contains("Serverless")),
        "missing Serverless Compute row: {descriptions:?}"
    );
}
