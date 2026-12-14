//! Tier-1 declarative `ExtractionPlan` intermediate representation.
//!
//! When an approved schema uses declarative scalar label lookups, nested
//! objects of label lookups, and date-anchored or header-anchored tables, it
//! compiles deterministically in `< 0.1 ms` to an [`ExtractionPlan`]. Evaluating
//! an `ExtractionPlan` over a [`SpatialGraph`] matches the semantics of the
//! compiled `optimus_guest` Rust→WASM helpers, while complex custom or
//! LLM-authored extractors continue through Tier-2 Rust→WASM seamlessly.

use crate::codegen::{parse_schema_fields, SchemaField};
use anyhow::{anyhow, Result};
use optimus_core::{SpatialGraph, SpatialNode};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

/// Current on-disk extraction plan format version.
pub const PLAN_VERSION: u32 = 1;

fn default_plan_version() -> u32 {
    PLAN_VERSION
}

/// A compiled declarative extraction plan for a schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtractionPlan {
    /// Plan format version. Older/unknown versions are rejected on load.
    #[serde(default = "default_plan_version")]
    pub version: u32,
    /// Canonical schema fingerprint (`normalized_schema_hash`).
    pub schema_blake3: String,
    /// BLAKE3 of the verified `.wasm` bytes this plan is bound to. Plans are
    /// only executable after exact parity verification against that module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wasm_blake3: Option<String>,
    pub fields: Vec<PlanNode>,
}

/// One node in a declarative extraction plan tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlanNode {
    Scalar {
        name: String,
        label: String,
    },
    Array {
        name: String,
        /// `(document_header, output_key)` pairs.
        columns: Vec<(String, String)>,
    },
    Object {
        name: String,
        children: Vec<PlanNode>,
    },
}

fn label_from_field_name(name: &str) -> String {
    let words: Vec<String> = name
        .replace('_', " ")
        .split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect();
    format!("{}:", words.join(" "))
}

fn build_plan_nodes(fields: &[SchemaField]) -> Option<Vec<PlanNode>> {
    let mut nodes = Vec::with_capacity(fields.len());
    for f in fields {
        match f.field_type.as_str() {
            "array" => {
                if f.columns.is_empty() {
                    return None;
                }
                nodes.push(PlanNode::Array {
                    name: f.name.clone(),
                    columns: f.columns.clone(),
                });
            }
            "object" => {
                let children = build_plan_nodes(&f.children)?;
                nodes.push(PlanNode::Object {
                    name: f.name.clone(),
                    children,
                });
            }
            "string" | "number" | "date" | "boolean" | "bool" => {
                nodes.push(PlanNode::Scalar {
                    name: f.name.clone(),
                    label: label_from_field_name(&f.name),
                });
            }
            _ => return None,
        }
    }
    Some(nodes)
}

/// Compiles a declarative JSON schema into an [`ExtractionPlan`] in `< 0.1 ms`.
/// Returns `None` if the schema is empty, invalid JSON, declares columnless
/// arrays, or uses unsupported procedural field types.
#[tracing::instrument(level = "debug", skip(schema))]
pub fn try_compile_plan(schema: &str) -> Option<ExtractionPlan> {
    let parsed = parse_schema_fields(schema).ok()?;
    if parsed.is_empty() {
        return None;
    }
    let fields = build_plan_nodes(&parsed)?;
    let schema_blake3 = crate::compiler::normalized_schema_hash(schema);
    Some(ExtractionPlan {
        version: PLAN_VERSION,
        schema_blake3,
        wasm_blake3: None,
        fields,
    })
}

fn is_schema_hash_valid(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn persist_plan_at(path: &Path, dir: &Path, plan: &ExtractionPlan) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec_pretty(plan)?;
    let mut tmp = optimus_core::staging_tempfile(dir)?;
    use std::io::Write as _;
    tmp.write_all(&json)?;
    tmp.flush()?;
    tmp.as_file().sync_all()?;
    let mut delay = std::time::Duration::from_millis(2);
    for _ in 0..5 {
        match tmp.persist(path) {
            Ok(_) => return Ok(()),
            Err(e) if e.error.kind() == std::io::ErrorKind::PermissionDenied => {
                tmp = e.file;
                std::thread::sleep(delay);
                delay *= 2;
            }
            Err(e) => return Err(e.error.into()),
        }
    }
    tmp.persist(path).map(|_| ()).map_err(|e| e.error.into())
}

/// Persists `plan` atomically to `{cache_dir}/{layout_id}/plan.json`.
#[tracing::instrument(level = "debug", skip(plan, cache_dir), fields(layout_id = %layout_id))]
pub fn persist_plan(layout_id: &str, cache_dir: &Path, plan: &ExtractionPlan) -> Result<()> {
    if !crate::compiler::is_canonical_layout_id(layout_id) {
        return Err(anyhow!("invalid layout id: {layout_id}"));
    }
    let dir = cache_dir.join(layout_id);
    persist_plan_at(&dir.join("plan.json"), &dir, plan)
}

/// Persists a schema variant's plan to
/// `{cache_dir}/{layout_id}/variants/{schema_blake3}.plan.json`.
#[tracing::instrument(level = "debug", skip(plan, cache_dir), fields(layout_id = %layout_id))]
pub fn persist_variant_plan(
    layout_id: &str,
    cache_dir: &Path,
    plan: &ExtractionPlan,
) -> Result<()> {
    if !crate::compiler::is_canonical_layout_id(layout_id) {
        return Err(anyhow!("invalid layout id: {layout_id}"));
    }
    if !is_schema_hash_valid(&plan.schema_blake3) {
        return Err(anyhow!("invalid schema hash for layout {layout_id}"));
    }
    let dir = cache_dir.join(layout_id).join("variants");
    let path = dir.join(format!("{}.plan.json", plan.schema_blake3));
    persist_plan_at(&path, &dir, plan)
}

/// Removes persisted primary and variant plans for a layout/schema pair.
/// Used when a freshly published extractor fails/waives Tier-1 eligibility so
/// no stale plan from a previous compile can shadow the new WASM artifact.
#[tracing::instrument(level = "debug", skip(cache_dir), fields(layout_id = %layout_id))]
pub fn remove_plans(layout_id: &str, cache_dir: &Path, schema: &str) {
    if !crate::compiler::is_canonical_layout_id(layout_id) {
        return;
    }
    let dir = cache_dir.join(layout_id);
    let _ = std::fs::remove_file(dir.join("plan.json"));
    let schema_hash = crate::compiler::normalized_schema_hash(schema);
    if is_schema_hash_valid(&schema_hash) {
        let _ = std::fs::remove_file(
            dir.join("variants")
                .join(format!("{schema_hash}.plan.json")),
        );
    }
}

fn read_plan_file(path: &Path) -> Option<ExtractionPlan> {
    let raw = std::fs::read_to_string(path).ok()?;
    let plan: ExtractionPlan = serde_json::from_str(&raw).ok()?;
    (plan.version == PLAN_VERSION).then_some(plan)
}

/// Loads `{cache_dir}/{layout_id}/plan.json` when present and canonical.
#[tracing::instrument(level = "debug", skip(cache_dir), fields(layout_id = %layout_id))]
pub fn load_plan(layout_id: &str, cache_dir: &Path) -> Option<ExtractionPlan> {
    if !crate::compiler::is_canonical_layout_id(layout_id) {
        return None;
    }
    read_plan_file(&cache_dir.join(layout_id).join("plan.json"))
}

/// Loads the primary plan only after verifying its version, schema identity,
/// and binding to the exact cached WASM bytes.
#[tracing::instrument(level = "debug", skip(cache_dir, schema, wasm_bytes), fields(layout_id = %layout_id))]
pub fn load_verified_plan(
    layout_id: &str,
    cache_dir: &Path,
    schema: &str,
    wasm_bytes: &[u8],
) -> Option<ExtractionPlan> {
    let plan = load_plan(layout_id, cache_dir)?;
    verified_plan_for(&plan, schema, wasm_bytes).then_some(plan)
}

/// Loads a schema-variant plan only after verifying version, schema identity,
/// path safety, and binding to the exact cached variant WASM bytes.
#[tracing::instrument(level = "debug", skip(cache_dir, schema, wasm_bytes), fields(layout_id = %layout_id))]
pub fn load_verified_variant_plan(
    layout_id: &str,
    cache_dir: &Path,
    schema: &str,
    wasm_bytes: &[u8],
) -> Option<ExtractionPlan> {
    if !crate::compiler::is_canonical_layout_id(layout_id) {
        return None;
    }
    let schema_hash = crate::compiler::normalized_schema_hash(schema);
    if !is_schema_hash_valid(&schema_hash) {
        return None;
    }
    let path = cache_dir
        .join(layout_id)
        .join("variants")
        .join(format!("{schema_hash}.plan.json"));
    let plan = read_plan_file(&path)?;
    verified_plan_for(&plan, schema, wasm_bytes).then_some(plan)
}

fn verified_plan_for(plan: &ExtractionPlan, schema: &str, wasm_bytes: &[u8]) -> bool {
    plan.version == PLAN_VERSION
        && plan.schema_blake3 == crate::compiler::normalized_schema_hash(schema)
        && plan
            .wasm_blake3
            .as_deref()
            .is_some_and(|expected| expected == blake3::hash(wasm_bytes).to_hex().as_str())
}

fn looks_like_label(s: &str) -> bool {
    let t = s.trim();
    t.ends_with(':') && t.len() > 1 && t[..t.len() - 1].chars().any(|c| c.is_alphabetic())
}

fn normalize_header_text(s: &str) -> String {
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

fn strip_date_sep(s: &str) -> &str {
    match s.as_bytes().first() {
        Some(b'-') | Some(b'/') | Some(b'.') | Some(b' ') => &s[1..],
        _ => s,
    }
}

fn looks_like_date(s: &str) -> bool {
    let s = s.trim();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 2 && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return false;
    }
    let rest = strip_date_sep(&s[i..]);
    let Some(month) = rest.get(..3) else {
        return false;
    };
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    if month.len() != 3 || !MONTHS.iter().any(|m| m.eq_ignore_ascii_case(month)) {
        return false;
    }
    let Some(rest) = rest.get(3..) else {
        return false;
    };
    let rest = strip_date_sep(rest);
    rest.len() == 4 && rest.bytes().all(|b| b.is_ascii_digit())
}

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

struct GraphIndex<'a> {
    nodes: &'a [SpatialNode],
    by_text_lower: HashMap<String, &'a SpatialNode>,
}

impl<'a> GraphIndex<'a> {
    fn new(graph: &'a SpatialGraph) -> Self {
        let mut by_text_lower = HashMap::with_capacity(graph.nodes.len());
        for node in &graph.nodes {
            let key = node.span.text.trim().to_lowercase();
            if !key.is_empty() {
                by_text_lower.entry(key).or_insert(node);
            }
        }
        Self {
            nodes: &graph.nodes,
            by_text_lower,
        }
    }

    fn neighbor_text(&self, id: Option<usize>) -> Option<&str> {
        let idx = id?;
        self.nodes.get(idx).map(|n| n.span.text.as_str())
    }

    fn resolve_label(&self, label: &str) -> Option<String> {
        let trimmed = label.trim();
        let lower = trimmed.to_lowercase();
        // Mirror `find_label_values`: quick indexed right-neighbour hit first.
        if let Some(node) = self.by_text_lower.get(&lower) {
            if let Some(right) = self.neighbor_text(node.nearest_right.as_ref().map(|n| n.index)) {
                if !right.is_empty() && !looks_like_label(right) {
                    return Some(right.to_string());
                }
            }
        }
        // Mirror `find_label_value`: right neighbour across every occurrence,
        // then below neighbour, then inline `Label: value` spans.
        for node in self.nodes {
            if node.span.text.trim().eq_ignore_ascii_case(trimmed) {
                if let Some(right) =
                    self.neighbor_text(node.nearest_right.as_ref().map(|n| n.index))
                {
                    if !right.is_empty() && !looks_like_label(right) {
                        return Some(right.to_string());
                    }
                }
            }
        }
        for node in self.nodes {
            if node.span.text.trim().eq_ignore_ascii_case(trimmed) {
                if let Some(bottom) =
                    self.neighbor_text(node.nearest_bottom.as_ref().map(|n| n.index))
                {
                    if !bottom.is_empty() && !looks_like_label(bottom) {
                        return Some(bottom.to_string());
                    }
                }
            }
        }
        for node in self.nodes {
            let t = node.span.text.trim();
            if t.len() >= trimmed.len()
                && t.is_char_boundary(trimmed.len())
                && t[..trimmed.len()].eq_ignore_ascii_case(trimmed)
            {
                if let Some(colon) = t.find(':') {
                    let val = t[colon + 1..].trim();
                    if !val.is_empty() {
                        return Some(val.to_string());
                    }
                }
            }
        }
        None
    }

    fn find_header(&self, label: &str) -> Option<&'a SpatialNode> {
        if let Some(exact) = self.nodes.iter().find(|n| n.span.text == label) {
            return Some(exact);
        }
        let target = normalize_header_text(label);
        if target.is_empty() {
            return None;
        }
        if let Some(norm) = self
            .nodes
            .iter()
            .find(|n| normalize_header_text(&n.span.text) == target)
        {
            return Some(norm);
        }
        self.nodes.iter().find(|n| {
            let cand = normalize_header_text(&n.span.text);
            cand.starts_with(&target) && cand.as_bytes().get(target.len()) == Some(&b' ')
        })
    }

    fn extract_table(&self, columns: &[(String, String)], y_tol: f32) -> serde_json::Value {
        let cols: Vec<(&str, &str)> = columns
            .iter()
            .map(|(label, key)| (label.as_str(), key.as_str()))
            .collect();
        let headers: Vec<Option<&SpatialNode>> = columns
            .iter()
            .map(|(label, _)| self.find_header(label))
            .collect();
        let Some(top_y) = headers
            .iter()
            .filter_map(|h| h.as_ref().map(|h| h.span.y0))
            .reduce(f32::max)
        else {
            return serde_json::Value::Array(Vec::new());
        };

        let has_date_column = cols
            .iter()
            .any(|(label, _)| normalize_header_text(label) == "date");
        if has_date_column {
            let mut bands: Vec<f32> = Vec::new();
            let mut rows: Vec<Vec<&SpatialNode>> = Vec::new();
            for n in self.nodes {
                if !looks_like_date(&n.span.text) {
                    continue;
                }
                if bands.iter().any(|b| (n.span.y0 - b).abs() <= y_tol) {
                    continue;
                }
                bands.push(n.span.y0);
                rows.push(
                    self.nodes
                        .iter()
                        .filter(|o| (o.span.y0 - n.span.y0).abs() <= y_tol)
                        .collect(),
                );
            }
            rows.sort_by(|a, b| {
                b.first()
                    .map(|n| n.span.y0)
                    .unwrap_or(0.0)
                    .total_cmp(&a.first().map(|n| n.span.y0).unwrap_or(0.0))
            });
            let dated: Vec<serde_json::Value> = rows
                .iter()
                .map(|row| serde_json::Value::Object(assign_row_to_columns(row, &cols, &headers)))
                .filter(|obj| {
                    obj.as_object().is_some_and(|m| {
                        m.values().any(|v| {
                            v.as_str()
                                .is_some_and(|s| s != "Unknown" && !s.trim().is_empty())
                        })
                    })
                })
                .collect();
            if !dated.is_empty() {
                return serde_json::Value::Array(dated);
            }
        }

        let mut below: Vec<&SpatialNode> =
            self.nodes.iter().filter(|n| n.span.y0 < top_y).collect();
        below.sort_by(|a, b| b.span.y0.total_cmp(&a.span.y0));

        let mut rows: Vec<Vec<&SpatialNode>> = Vec::new();
        for node in below {
            match rows.last_mut() {
                Some(row) if (row[0].span.y0 - node.span.y0).abs() <= y_tol => row.push(node),
                _ => rows.push(vec![node]),
            }
        }

        let mut out = Vec::new();
        for row in rows {
            let leftmost = row
                .iter()
                .min_by(|a, b| a.span.x0.total_cmp(&b.span.x0))
                .map(|n| n.span.text.as_str())
                .unwrap_or("");
            if is_table_footer(leftmost) {
                break;
            }
            let obj_map = assign_row_to_columns(&row, &cols, &headers);
            let header_matches = cols
                .iter()
                .filter(|(label, key)| {
                    obj_map
                        .get(*key)
                        .and_then(|v| v.as_str())
                        .is_some_and(|s| s.trim().eq_ignore_ascii_case(label.trim()))
                })
                .count();
            if header_matches >= 2 && header_matches == cols.len() {
                continue;
            }
            let meaningful = obj_map.values().any(|v| {
                v.as_str()
                    .is_some_and(|s| s != "Unknown" && !s.trim().is_empty())
            });
            if meaningful {
                out.push(serde_json::Value::Object(obj_map));
            }
        }
        serde_json::Value::Array(out)
    }
}

fn assign_row_to_columns(
    row: &[&SpatialNode],
    columns: &[(&str, &str)],
    headers: &[Option<&SpatialNode>],
) -> serde_json::Map<String, serde_json::Value> {
    let mut pairs: Vec<(f32, usize, usize)> = Vec::new();
    for (ci, header) in headers.iter().enumerate() {
        let Some(header) = header else { continue };
        let h_cx = (header.span.x0 + header.span.x1) / 2.0;
        for (ri, cell) in row.iter().enumerate() {
            let cx = (cell.span.x0 + cell.span.x1) / 2.0;
            pairs.push(((cx - h_cx).abs(), ci, ri));
        }
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut used_cells = vec![false; row.len()];
    let mut used_cols = vec![false; columns.len()];
    let mut values: Vec<Option<String>> = vec![None; columns.len()];
    for (_, ci, ri) in pairs {
        if used_cols[ci] || used_cells[ri] {
            continue;
        }
        used_cols[ci] = true;
        used_cells[ri] = true;
        values[ci] = Some(row[ri].span.text.clone());
    }

    let mut map = serde_json::Map::with_capacity(columns.len());
    for (i, (_, key)) in columns.iter().enumerate() {
        let v = values[i].take().unwrap_or_else(|| "Unknown".to_string());
        map.insert((*key).to_string(), serde_json::Value::String(v));
    }
    map
}

fn eval_nodes(
    nodes: &[PlanNode],
    idx: &GraphIndex<'_>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut out = serde_json::Map::with_capacity(nodes.len());
    for node in nodes {
        match node {
            PlanNode::Scalar { name, label } => {
                let val = idx
                    .resolve_label(label)
                    .unwrap_or_else(|| "Unknown".to_string());
                out.insert(name.clone(), serde_json::Value::String(val));
            }
            PlanNode::Array { name, columns } => {
                out.insert(name.clone(), idx.extract_table(columns, 2.0));
            }
            PlanNode::Object { name, children } => {
                out.insert(
                    name.clone(),
                    serde_json::Value::Object(eval_nodes(children, idx)),
                );
            }
        }
    }
    out
}

impl ExtractionPlan {
    /// Evaluates the declarative plan directly over a [`SpatialGraph`] without
    /// spawning WASM. Useful for Tier-1 fast execution and parity verification.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn evaluate_spatial(&self, graph: &SpatialGraph) -> BTreeMap<String, serde_json::Value> {
        let index = GraphIndex::new(graph);
        eval_nodes(&self.fields, &index).into_iter().collect()
    }

    /// Evaluates the plan as a JSON object for exact-value parity comparisons.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn evaluate_spatial_value(&self, graph: &SpatialGraph) -> serde_json::Value {
        serde_json::Value::Object(self.evaluate_spatial(graph).into_iter().collect())
    }

    /// Exact JSON parity check against an expected extraction payload.
    /// Both object key sets and array ordering/types must match.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn parity_matches(&self, graph: &SpatialGraph, expected: &serde_json::Value) -> bool {
        &self.evaluate_spatial_value(graph) == expected
    }

    /// Binds this plan to the exact WASM artifact whose output it reproduced.
    pub fn bind_to_wasm(&mut self, wasm_bytes: &[u8]) {
        self.wasm_blake3 = Some(blake3::hash(wasm_bytes).to_hex().to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use optimus_core::{build_spatial_graph, TextSpan};

    fn span(text: &str, x0: f32, y0: f32) -> TextSpan {
        TextSpan {
            text: text.into(),
            x0,
            y0,
            x1: x0 + text.len() as f32 * 6.0,
            y1: y0 + 12.0,
            page: Some(1),
            font_size: 12.0,
            is_bold: false,
            is_italic: false,
        }
    }

    #[test]
    fn try_compile_plan_handles_flat_nested_and_array() {
        let schema = r#"{
            "invoice_number": "string",
            "vendor": {"type": "object", "fields": {"name": "string"}},
            "line_items": {"type": "array", "columns": {"Description": "description", "Amount": "amount"}}
        }"#;
        let plan = try_compile_plan(schema).expect("plan compiles cleanly");
        assert_eq!(plan.fields.len(), 3);
        assert!(try_compile_plan("{}").is_none());
        assert!(try_compile_plan(r#"{"rows":{"type":"array"}}"#).is_none());
    }

    #[test]
    fn evaluate_spatial_extracts_scalars_nested_and_table() {
        let spans = vec![
            span("Invoice Number:", 50.0, 700.0),
            span("INV-42", 180.0, 700.0),
            span("Name:", 50.0, 660.0),
            span("Acme", 120.0, 660.0),
            span("Description", 50.0, 530.0),
            span("Amount", 300.0, 530.0),
            span("Hosting", 50.0, 500.0),
            span("$99.00", 300.0, 500.0),
            span("Total:", 50.0, 460.0),
            span("$99.00", 300.0, 460.0),
        ];
        let graph = build_spatial_graph(spans);
        let schema = r#"{
            "invoice_number": "string",
            "vendor": {"type": "object", "fields": {"name": "string"}},
            "line_items": {"type": "array", "columns": {"Description": "description", "Amount": "amount"}}
        }"#;
        let plan = try_compile_plan(schema).unwrap();
        let out = plan.evaluate_spatial(&graph);
        assert_eq!(out["invoice_number"], "INV-42");
        assert_eq!(out["vendor"]["name"], "Acme");
        let rows = out["line_items"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["description"], "Hosting");
        assert_eq!(rows[0]["amount"], "$99.00");
    }

    #[test]
    fn plan_binding_and_schema_identity_are_verified_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let layout_id = "a".repeat(64);
        let schema = r#"{"invoice_number":"string"}"#;
        let bytes = b"not-a-real-wasm-but-bound";
        let mut plan = try_compile_plan(schema).unwrap();
        assert_eq!(plan.version, PLAN_VERSION);
        assert_eq!(
            plan.schema_blake3,
            crate::compiler::normalized_schema_hash(schema)
        );

        // Unbound plans are never executable.
        persist_plan(&layout_id, dir.path(), &plan).unwrap();
        assert!(load_verified_plan(&layout_id, dir.path(), schema, bytes).is_none());

        plan.bind_to_wasm(bytes);
        persist_plan(&layout_id, dir.path(), &plan).unwrap();
        persist_variant_plan(&layout_id, dir.path(), &plan).unwrap();
        assert!(load_verified_plan(&layout_id, dir.path(), schema, bytes).is_some());
        assert!(load_verified_variant_plan(&layout_id, dir.path(), schema, bytes).is_some());
        // Wrong bytes or schema must reject the plan.
        assert!(load_verified_plan(&layout_id, dir.path(), schema, b"other").is_none());
        assert!(load_verified_plan(
            &layout_id,
            dir.path(),
            r#"{"invoice_number":"string","total":"number"}"#,
            bytes
        )
        .is_none());

        // Unknown plan versions are rejected on load.
        let mut future = plan.clone();
        future.version = PLAN_VERSION + 1;
        assert!(!verified_plan_for(&future, schema, bytes));

        remove_plans(&layout_id, dir.path(), schema);
        assert!(load_plan(&layout_id, dir.path()).is_none());
        assert!(load_verified_variant_plan(&layout_id, dir.path(), schema, bytes).is_none());
    }

    #[test]
    fn plan_parity_is_exact_on_keys_order_and_values() {
        let spans = vec![span("Total:", 50.0, 700.0), span("$10.00", 120.0, 700.0)];
        let graph = build_spatial_graph(spans);
        let plan = try_compile_plan(r#"{"total":"string"}"#).unwrap();
        assert!(plan.parity_matches(&graph, &serde_json::json!({"total": "$10.00"})));
        assert!(!plan.parity_matches(&graph, &serde_json::json!({"total": "$11.00"})));
        assert!(!plan.parity_matches(&graph, &serde_json::json!({"total": "$10.00", "x": "1"})));
        assert!(!plan.parity_matches(
            &graph,
            &serde_json::json!({"_confidence": {"total": "exact"}, "total": "$10.00"})
        ));
    }
}
