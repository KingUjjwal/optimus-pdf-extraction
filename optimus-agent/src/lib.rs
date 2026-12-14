pub mod codegen;
pub mod compiler;
pub mod config;
pub mod features;
pub mod geometry;
pub mod ir;
pub mod llm;
pub mod observability;
pub mod schema;
pub mod table_columns;
pub mod table_kv;
pub mod templates;

use optimus_core::SpatialGraph;
use std::path::Path;

pub use codegen::{
    generate_guest_rust_code, generate_guest_rust_code_offline, parse_schema_fields, SchemaField,
};
pub use compiler::{
    compile_extraction_logic_detailed, compile_extraction_logic_if_missing,
    compile_extraction_logic_sync, compile_extraction_logic_sync_if_missing_with_flat_graph,
    compile_extraction_logic_sync_with_config, compile_extraction_logic_sync_with_flat_graph,
    compile_extraction_logic_sync_with_flat_graph_and_config, load_compile_attempts,
    CompilationFailure, CompilationResult, CompileAttemptLog, CompileProgressEvent, LayoutManifest,
    CACHE_VERSION,
};
pub use config::{
    CacheConfig, CompilationConfig, CoreConfig, CostTracker, LlmConfig, OptimusConfig,
    RuntimeConfig, TokenUsage,
};
pub use features::DocumentFeatures;
pub use ir::{
    load_plan, load_verified_plan, load_verified_variant_plan, persist_plan, persist_variant_plan,
    remove_plans, try_compile_plan, ExtractionPlan, PlanNode, PLAN_VERSION,
};
pub use llm::{create_provider, test_llm_connection, ChatProvider, LlmConnectionTest, LlmProvider};
pub use observability::{
    record_llm_call, LlmAggregateStats, LlmCallHistory, LlmCallRecord, LlmCallType, LlmErrorKind,
};
pub use schema::{
    discover_schema_llm, discover_schema_llm_with_config, discover_schema_llm_with_options,
    SchemaDiscoveryOptions,
};
pub use schema::{infer_schema, infer_schema_with_features};
pub use table_columns::{detect_all_tables, detect_table_columns, TableColumn};
pub use table_kv::{detect_key_value_pairs, is_toc_entry, KvField};

#[tracing::instrument(skip_all)]
pub fn display_id(id: &str) -> &str {
    // Truncate at a char boundary: `&id[..16]` panics when byte 16 lands inside
    // a multi-byte UTF-8 char.
    match id.char_indices().nth(16) {
        Some((idx, _)) => &id[..idx],
        None => id,
    }
}

/// Serializes the Spatial Graph into a flat pipe-delimited layout text format.
/// Format: `node_text|top_neighbor|bottom_neighbor|left_neighbor|right_neighbor|x0|y0|x1|y1\n`
#[tracing::instrument(level = "debug", skip_all, fields(node_count = graph.nodes.len()))]
pub fn serialize_flat_graph(graph: &SpatialGraph) -> String {
    use std::fmt::Write as _;

    fn write_sanitized(out: &mut String, text: &str) {
        for ch in text.chars() {
            if ch != '|' && ch != '\n' {
                out.push(ch);
            }
        }
    }

    fn write_neighbor(
        out: &mut String,
        nodes: &[optimus_core::SpatialNode],
        n: &Option<optimus_core::SpatialNeighbor>,
    ) {
        match n.as_ref().and_then(|nb| nodes.get(nb.index)) {
            Some(node) => write_sanitized(out, &node.span.text),
            None => out.push_str("None"),
        }
    }

    let mut res = String::with_capacity(graph.nodes.len() * 64);
    for node in &graph.nodes {
        write_sanitized(&mut res, &node.span.text);
        res.push('|');
        write_neighbor(&mut res, &graph.nodes, &node.nearest_top);
        res.push('|');
        write_neighbor(&mut res, &graph.nodes, &node.nearest_bottom);
        res.push('|');
        write_neighbor(&mut res, &graph.nodes, &node.nearest_left);
        res.push('|');
        write_neighbor(&mut res, &graph.nodes, &node.nearest_right);
        let _ = writeln!(
            res,
            "|{}|{}|{}|{}",
            node.span.x0, node.span.y0, node.span.x1, node.span.y1
        );
    }
    res
}

/// Serializes the Spatial Graph into the compact v8 binary ABI (`OPTG` magic + LE records)
/// so the WASM guest avoids UTF-8 text line splitting and `f32::parse()`.
#[tracing::instrument(level = "debug", skip_all, fields(node_count = graph.nodes.len()))]
pub fn serialize_flat_graph_bytes(graph: &SpatialGraph) -> Vec<u8> {
    fn write_opt_str(out: &mut Vec<u8>, s: Option<&str>) {
        match s {
            None => out.extend_from_slice(&u32::MAX.to_le_bytes()),
            Some(text) => {
                // Match sanitize behavior (`|` and `\n` stripped).
                let len_pos = out.len();
                out.extend_from_slice(&0u32.to_le_bytes());
                if !text.contains(['|', '\n']) {
                    out.extend_from_slice(text.as_bytes());
                } else {
                    for ch in text.chars() {
                        if ch != '|' && ch != '\n' {
                            let mut buf = [0u8; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                    }
                }
                let byte_len = (out.len() - len_pos - 4) as u32;
                out[len_pos..len_pos + 4].copy_from_slice(&byte_len.to_le_bytes());
            }
        }
    }

    let mut out = Vec::with_capacity(12 + graph.nodes.len() * 64);
    out.extend_from_slice(b"OPTG");
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&(graph.nodes.len() as u32).to_le_bytes());

    let nb_text = |n: &Option<optimus_core::SpatialNeighbor>| -> Option<&str> {
        n.as_ref()
            .and_then(|nb| graph.nodes.get(nb.index))
            .map(|node| node.span.text.as_str())
    };

    for node in &graph.nodes {
        write_opt_str(&mut out, Some(node.span.text.as_str()));
        write_opt_str(&mut out, nb_text(&node.nearest_top));
        write_opt_str(&mut out, nb_text(&node.nearest_bottom));
        write_opt_str(&mut out, nb_text(&node.nearest_left));
        write_opt_str(&mut out, nb_text(&node.nearest_right));
        out.extend_from_slice(&node.span.x0.to_le_bytes());
        out.extend_from_slice(&node.span.y0.to_le_bytes());
        out.extend_from_slice(&node.span.x1.to_le_bytes());
        out.extend_from_slice(&node.span.y1.to_le_bytes());
    }
    out
}

/// Schema discovery from spans with heuristic inference.
/// Augments label:value inference with automatic transaction-table detection so
/// the resulting schema can drive array extraction (e.g. `transactions`).
#[tracing::instrument(level = "debug", skip_all, fields(span_count = spans.len()))]
pub fn discover_schema_from_spans(spans: &[optimus_core::TextSpan]) -> String {
    let features = DocumentFeatures::compute(spans);
    discover_schema_from_spans_with_features(spans, &features)
}

/// Like `discover_schema_from_spans`, but reuses precomputed document features.
#[tracing::instrument(level = "debug", skip_all, fields(span_count = spans.len()))]
pub fn discover_schema_from_spans_with_features(
    spans: &[optimus_core::TextSpan],
    features: &DocumentFeatures,
) -> String {
    let mut base: serde_json::Map<String, serde_json::Value> =
        schema::infer_schema_with_features(spans, features)
            .parse::<serde_json::Value>()
            .unwrap_or_else(|_| serde_json::json!({}))
            .as_object()
            .cloned()
            .unwrap_or_default();

    let cols = &features.transaction_columns;
    if !cols.is_empty() {
        let columns_obj: serde_json::Map<String, serde_json::Value> = cols
            .iter()
            .map(|(l, k)| (l.clone(), serde_json::Value::String(k.clone())))
            .collect();
        base.insert(
            "transactions".to_string(),
            serde_json::json!({ "type": "array", "columns": columns_obj }),
        );
    } else if let Some(table_cols) = &features.table_columns {
        let columns_obj: serde_json::Map<String, serde_json::Value> = table_cols
            .iter()
            .map(|col| {
                (
                    col.header.clone(),
                    serde_json::Value::String(schema::header_key(&col.header)),
                )
            })
            .collect();
        if !columns_obj.is_empty() {
            base.insert(
                "line_items".to_string(),
                serde_json::json!({ "type": "array", "columns": columns_obj }),
            );
        }
    }

    serde_json::to_string(&serde_json::Value::Object(base))
        .unwrap_or_else(|_| schema::infer_schema(spans))
}

/// Backward-compatible synchronous compilation (wraps async version).
#[tracing::instrument(level = "info", skip(_graph, cache_dir), fields(layout_id = %layout_id))]
pub fn compile_extraction_logic(
    layout_id: &str,
    _graph: &SpatialGraph,
    schema: &str,
    cache_dir: &Path,
) -> anyhow::Result<Vec<u8>> {
    compile_extraction_logic_sync(layout_id, _graph, schema, cache_dir)
}

/// Returns true if a cached layout's manifest exists and matches the current CACHE_VERSION.
#[tracing::instrument(level = "debug", skip_all)]
pub fn manifest_cache_current(layout_id: &str, cache_dir: &Path) -> bool {
    // Ids are joined into a path here; reject non-canonical ids the same way
    // `LayoutDb` does even though the current callers only pass BLAKE3 hashes.
    if !crate::compiler::is_canonical_layout_id(layout_id) {
        return false;
    }
    let manifest_path = cache_dir.join(layout_id).join("manifest.json");
    match std::fs::read_to_string(&manifest_path) {
        Ok(s) => serde_json::from_str::<crate::compiler::LayoutManifest>(&s)
            .map(|m| m.cache_version == CACHE_VERSION)
            .unwrap_or(false),
        Err(_) => false,
    }
}

/// True when a manifest's JSON binding matches these exact bytes.
///
/// `wasm_blake3` absent means the manifest predates the binding and is accepted
/// (legacy); a present but non-string value is malformed and rejected; a present
/// string must match. Anything that is not a JSON object is rejected.
pub fn manifest_json_wasm_matches(manifest_json: &str, wasm_bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(manifest_json) else {
        return false;
    };
    if !value.is_object() {
        return false;
    }
    match value.get("wasm_blake3") {
        // Legacy manifests predate the hash and cannot prove a mismatch.
        None => true,
        Some(serde_json::Value::String(expected)) => {
            expected.as_str() == blake3::hash(wasm_bytes).to_hex().to_string()
        }
        // A malformed hash is a failed binding, not a legacy manifest.
        Some(_) => false,
    }
}

/// True when the cached manifest belongs to these exact bytes.
///
/// Reads `{cache_dir}/{layout_id}/manifest.json` once and defers to
/// [`manifest_json_wasm_matches`]. Manifests written before `wasm_blake3`
/// existed are accepted (legacy); a present hash must match. Missing/unreadable
/// manifests and non-canonical ids return false.
#[tracing::instrument(level = "debug", skip_all, fields(layout_id = %layout_id))]
pub fn manifest_wasm_matches(layout_id: &str, cache_dir: &Path, wasm_bytes: &[u8]) -> bool {
    // Ids are joined into a path here, so apply the same guard as every other
    // cache path: `../evil` must never reach the filesystem.
    if !crate::compiler::is_canonical_layout_id(layout_id) {
        return false;
    }
    let manifest_path = cache_dir.join(layout_id).join("manifest.json");
    let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
        return false;
    };
    manifest_json_wasm_matches(&raw, wasm_bytes)
}

/// Loads the current manifest and verifies that it describes these exact bytes.
#[tracing::instrument(level = "debug", skip_all, fields(layout_id))]
pub fn read_bound_manifest(
    layout_id: &str,
    cache_dir: &Path,
    wasm_bytes: &[u8],
) -> anyhow::Result<LayoutManifest> {
    anyhow::ensure!(
        compiler::is_canonical_layout_id(layout_id),
        "invalid layout id"
    );
    let raw = std::fs::read(cache_dir.join(layout_id).join("manifest.json"))?;
    let value: serde_json::Value = serde_json::from_slice(&raw)?;
    let hash = blake3::hash(wasm_bytes).to_hex();
    anyhow::ensure!(
        value.get("wasm_blake3").and_then(serde_json::Value::as_str) == Some(hash.as_str()),
        "cached module for {layout_id} does not match its manifest — recompile"
    );
    let manifest: LayoutManifest = serde_json::from_value(value)?;
    anyhow::ensure!(
        manifest.layout_id == layout_id,
        "manifest layout id mismatch"
    );
    anyhow::ensure!(
        manifest.cache_version == CACHE_VERSION,
        "cached layout is stale (v{} != v{}) — recompile",
        manifest.cache_version,
        CACHE_VERSION
    );
    Ok(manifest)
}

/// Looks up a cached schema-specific compiled module under
/// `{cache_dir}/{layout_id}/variants/{schema_blake3}.wasm` when an operator
/// runs multiple distinct approved schemas on the same document layout.
#[tracing::instrument(level = "debug", skip_all, fields(layout_id))]
pub fn load_bound_variant(
    layout_id: &str,
    cache_dir: &Path,
    schema: &str,
) -> Option<(Vec<u8>, String)> {
    if !compiler::is_canonical_layout_id(layout_id) {
        return None;
    }
    let schema_hash = compiler::normalized_schema_hash(schema);
    let variants_dir = cache_dir.join(layout_id).join("variants");
    let wasm_path = variants_dir.join(format!("{schema_hash}.wasm"));
    let manifest_path = variants_dir.join(format!("{schema_hash}.manifest.json"));
    let wasm_bytes = std::fs::read(wasm_path).ok()?;
    let manifest_raw = std::fs::read(manifest_path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&manifest_raw).ok()?;
    let hash = blake3::hash(&wasm_bytes).to_hex();
    if value.get("wasm_blake3").and_then(serde_json::Value::as_str) != Some(hash.as_str()) {
        return None;
    }
    let manifest: LayoutManifest = serde_json::from_value(value).ok()?;
    if !schemas_match(schema, &manifest.schema) {
        return None;
    }
    Some((wasm_bytes, format!("{layout_id}:{schema_hash}")))
}

/// Compares extraction contracts independently of JSON whitespace and key order.
#[tracing::instrument(level = "trace", skip_all)]
pub fn schemas_match(left: &str, right: &str) -> bool {
    left == right
        || serde_json::from_str::<serde_json::Value>(left).is_ok_and(|left| {
            serde_json::from_str::<serde_json::Value>(right).is_ok_and(|right| left == right)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use optimus_core::TextSpan;

    #[test]
    fn test_flat_serialization() {
        let spans = vec![
            TextSpan {
                text: "INVOICE".to_string(),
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
                text: "Invoice Number:".to_string(),
                x0: 50.0,
                y0: 700.0,
                x1: 150.0,
                y1: 715.0,
                page: None,
                font_size: 0.0,
                is_bold: false,
                is_italic: false,
            },
        ];
        let graph = optimus_core::build_spatial_graph(spans);
        let serialized = serialize_flat_graph(&graph);

        assert!(serialized.contains("INVOICE"));
        assert!(serialized.contains("Invoice Number:"));
    }

    #[test]
    fn display_id_truncates_at_char_boundary() {
        assert_eq!(display_id("short"), "short");
        assert_eq!(display_id(&"a".repeat(64)), "a".repeat(16));
        // Multi-byte chars: must not panic and must cut on a boundary.
        let multibyte = "é".repeat(40);
        let shown = display_id(&multibyte);
        assert_eq!(shown.chars().count(), 16);
        assert!(multibyte.starts_with(shown));
    }

    fn write_manifest(cache_dir: &Path, layout_id: &str, json: &str) {
        let dir = cache_dir.join(layout_id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.json"), json).unwrap();
    }

    #[test]
    fn manifest_wasm_matches_accepts_legacy_manifest_without_hash() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "a".repeat(64);
        write_manifest(dir.path(), &layout_id, r#"{"cache_version":5}"#);
        assert!(manifest_wasm_matches(&layout_id, dir.path(), b"any bytes"));
    }

    #[test]
    fn manifest_json_wasm_matches_is_fail_closed() {
        let wasm = b"\0asm\x01\0\0\0";
        let hash = blake3::hash(wasm).to_hex().to_string();

        // Legacy: a JSON object without the key cannot prove a mismatch.
        assert!(manifest_json_wasm_matches(r#"{"cache_version":6}"#, wasm));
        // A malformed hash is a failed binding, not a legacy manifest.
        assert!(!manifest_json_wasm_matches(r#"{"wasm_blake3":123}"#, wasm));
        assert!(!manifest_json_wasm_matches(r#"{"wasm_blake3":null}"#, wasm));
        // Anything that is not a JSON object is rejected, parsable or not.
        assert!(!manifest_json_wasm_matches("[]", wasm));
        assert!(!manifest_json_wasm_matches("null", wasm));
        assert!(!manifest_json_wasm_matches("\"manifest\"", wasm));
        assert!(!manifest_json_wasm_matches("not json", wasm));

        // A real hash must match exactly.
        assert!(manifest_json_wasm_matches(
            &format!(r#"{{"wasm_blake3":"{hash}"}}"#),
            wasm
        ));
        assert!(!manifest_json_wasm_matches(
            &format!(r#"{{"wasm_blake3":"{}"}}"#, "0".repeat(64)),
            wasm
        ));
    }

    #[test]
    fn manifest_wasm_matches_detects_byte_change() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "b".repeat(64);
        let wasm = b"\0asm\x01\0\0\0";
        let hash = blake3::hash(wasm).to_hex().to_string();
        write_manifest(
            dir.path(),
            &layout_id,
            &format!(r#"{{"cache_version":5,"wasm_blake3":"{hash}"}}"#),
        );

        assert!(manifest_wasm_matches(&layout_id, dir.path(), wasm));
        assert!(!manifest_wasm_matches(
            &layout_id,
            dir.path(),
            b"\0asm\x01\0\0\0\xff"
        ));
    }

    #[test]
    fn manifest_wasm_matches_rejects_invalid_id_and_missing_manifest() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!manifest_wasm_matches("../evil", dir.path(), b"any bytes"));
        assert!(!manifest_wasm_matches(
            &"c".repeat(64),
            dir.path(),
            b"any bytes"
        ));

        // An unparsable manifest is a mismatch, not a legacy pass.
        let layout_id = "d".repeat(64);
        write_manifest(dir.path(), &layout_id, "not json");
        assert!(!manifest_wasm_matches(&layout_id, dir.path(), b"any bytes"));

        // A parsable but non-object manifest is rejected too (fail-closed).
        write_manifest(dir.path(), &layout_id, "[]");
        assert!(!manifest_wasm_matches(&layout_id, dir.path(), b"any bytes"));
    }
}
