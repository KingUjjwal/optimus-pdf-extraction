//! Deterministic quality evaluation for the Optimus extraction pipeline.
//!
//! Runs the offline (no-LLM) path over a scored corpus and reports field-F1
//! (schema field keys vs ground truth) and key-value precision/recall. The
//! optional extraction pass checks exact values and measures cache reuse.

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path, time::Instant};

/// Hand-authored expectations for one document.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GroundTruth {
    /// Expected schema field keys (snake_case), e.g. `["invoice_number", "date"]`.
    pub fields: Vec<String>,
    /// Optional expected key-value pairs (label -> value substrings).
    #[serde(default)]
    pub kv: Vec<(String, String)>,
    /// Exact output values for independently labeled fields. Arrays compare
    /// recursively and in order. Unlabeled fields are outside this score.
    #[serde(default)]
    pub values: BTreeMap<String, serde_json::Value>,
    /// Optional sibling holdout PDF sharing this layout with changed values.
    #[serde(default)]
    pub holdout_pdf: Option<String>,
    /// Expected extracted values on `holdout_pdf` when reusing the cached module.
    #[serde(default)]
    pub holdout_values: BTreeMap<String, serde_json::Value>,
}

/// Evaluation result for one document.
#[derive(Debug, Clone, Serialize)]
pub struct CaseResult {
    pub name: String,
    pub spans: usize,
    pub field_precision: f64,
    pub field_recall: f64,
    pub field_f1: f64,
    pub kv_precision: f64,
    pub kv_recall: f64,
    pub schema: String,
}

/// Computes the schema the deterministic (offline) pipeline would produce.
///
/// Mirrors production schema discovery: `infer_schema` alone omits the
/// `transactions` array that `discover_schema_from_spans` adds, so scoring with
/// it systematically under-measured table extraction.
fn schema_for_spans(spans: &[optimus_core::TextSpan]) -> String {
    optimus_agent::discover_schema_from_spans(spans)
}

/// Run the offline pipeline on one PDF and score it against ground truth.
#[tracing::instrument(skip_all, fields(pdf = %pdf_path.display()))]
pub fn evaluate_fixture(pdf_path: &Path, gt_path: &Path) -> Result<CaseResult> {
    let (gt, spans) = read_fixture(pdf_path, gt_path)?;
    Ok(score_detectors(pdf_path, &gt, &spans))
}

fn read_fixture(
    pdf_path: &Path,
    gt_path: &Path,
) -> Result<(GroundTruth, Vec<optimus_core::TextSpan>)> {
    let gt_str = std::fs::read_to_string(gt_path)
        .with_context(|| format!("read ground truth {:?}", gt_path))?;
    let gt: GroundTruth = serde_json::from_str(&gt_str)
        .with_context(|| format!("parse ground truth {:?}", gt_path))?;

    let spans = optimus_core::extract_spans(pdf_path)
        .with_context(|| format!("extract spans from {:?}", pdf_path))?;
    Ok((gt, spans))
}

fn score_detectors(
    pdf_path: &Path,
    gt: &GroundTruth,
    spans: &[optimus_core::TextSpan],
) -> CaseResult {
    let schema = schema_for_spans(spans);

    let predicted: std::collections::HashSet<String> =
        serde_json::from_str::<serde_json::Value>(&schema)
            .ok()
            .and_then(|v| {
                v.as_object()
                    .map(|o| o.keys().map(|k| k.to_lowercase()).collect())
            })
            .unwrap_or_default();
    let expected: std::collections::HashSet<String> =
        gt.fields.iter().map(|f| f.to_lowercase()).collect();

    let tp = predicted.intersection(&expected).count();
    let field_precision = if predicted.is_empty() {
        0.0
    } else {
        tp as f64 / predicted.len() as f64
    };
    let field_recall = if expected.is_empty() {
        0.0
    } else {
        tp as f64 / expected.len() as f64
    };
    let field_f1 = if field_precision + field_recall > 0.0 {
        2.0 * field_precision * field_recall / (field_precision + field_recall)
    } else {
        0.0
    };

    // Key-value precision/recall over the deterministic KV detector.
    let kv = optimus_agent::detect_key_value_pairs(spans);
    let mut kv_precision = 0.0;
    let mut kv_recall = 0.0;
    if !gt.kv.is_empty() {
        let mut hits = 0usize;
        for (label, value_sub) in &gt.kv {
            if kv.iter().any(|p| {
                p.label.to_lowercase().contains(&label.to_lowercase())
                    && p.value.contains(value_sub)
            }) {
                hits += 1;
            }
        }
        kv_recall = hits as f64 / gt.kv.len() as f64;
        kv_precision = if kv.is_empty() {
            0.0
        } else {
            hits as f64 / kv.len().max(1) as f64
        };
    }

    CaseResult {
        name: pdf_path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "?".into()),
        spans: spans.len(),
        field_precision,
        field_recall,
        field_f1,
        kv_precision,
        kv_recall,
        schema,
    }
}

/// Evaluate every `*.pdf` in `fixtures_dir` that has a sibling
/// `*.ground_truth.json`.
#[tracing::instrument(skip_all)]
pub fn evaluate_corpus(fixtures_dir: &Path) -> Result<Vec<CaseResult>> {
    let mut results: Vec<CaseResult> = fixture_pairs(fixtures_dir)?
        .into_par_iter()
        .map(|(pdf, truth)| evaluate_fixture(&pdf, &truth))
        .collect::<Result<Vec<_>>>()?;
    results.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(results)
}

fn ground_truth_path_for(pdf_path: &Path) -> std::path::PathBuf {
    let stem = pdf_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    pdf_path.with_file_name(format!("{stem}.ground_truth.json"))
}

fn fixture_pairs(fixtures_dir: &Path) -> Result<Vec<(std::path::PathBuf, std::path::PathBuf)>> {
    let mut pairs = Vec::new();
    for entry in std::fs::read_dir(fixtures_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_none_or(|e| !e.eq_ignore_ascii_case("pdf"))
        {
            continue;
        }
        let gt_path = ground_truth_path_for(&path);
        if !gt_path.exists() {
            continue;
        }
        pairs.push((path, gt_path));
    }
    pairs.sort_unstable();
    Ok(pairs)
}

/// Evaluate exact values through the offline production extraction path.
/// Each fixture gets its own cold artifact cache, followed by 100 warm runs
/// and optional holdout reuse checks on a second PDF with changed values.
#[tracing::instrument(skip_all)]
pub fn evaluate_extraction(fixtures_dir: &Path) -> Result<()> {
    let host = optimus_runtime::WasmHost::new();
    let mut scored = 0;
    let mut failed = 0;
    println!(
        "case                   labels  tier-1  ingest ms    cold ms   warm p50   warm p95   warm p99"
    );
    for (pdf, truth) in fixture_pairs(fixtures_dir)? {
        let file = pdf.file_name().unwrap_or_default().to_string_lossy();
        let start = Instant::now();
        let (gt, spans) = read_fixture(&pdf, &truth)?;
        let ingest_ms = start.elapsed().as_secs_f64() * 1000.0;
        if gt.values.is_empty() {
            continue;
        }
        scored += 1;
        let cache = tempfile::tempdir()?;
        let start = Instant::now();
        let (cold, _, layout, hit) =
            optimus_runtime::extract_from_spans(&host, &spans, cache.path())
                .with_context(|| format!("cold extraction for {file}"))?;
        let cold_ms = start.elapsed().as_secs_f64() * 1000.0;
        anyhow::ensure!(!hit, "unexpected cold cache hit for {file}");
        // Verify exact Tier-1 plan parity against raw WASM output when a plan
        // was published for this layout. Extraction stays on WASM otherwise.
        let wasm = std::fs::read(cache.path().join(format!("{layout}.wasm")))
            .with_context(|| format!("read compiled module for {file}"))?;
        let raw_output = {
            let graph = optimus_core::build_spatial_graph(&spans);
            let flat_graph = optimus_agent::serialize_flat_graph(&graph);
            host.execute_extraction(&layout, &wasm, &flat_graph)?
        };
        let (raw_record, _) = optimus_runtime::parse_extracted_with_confidence(&raw_output)?;
        anyhow::ensure!(
            raw_record.fields == cold.fields,
            "cold extraction for {file} diverged from raw WASM output"
        );
        let plan = optimus_agent::load_verified_plan(
            &layout,
            cache.path(),
            &optimus_agent::read_bound_manifest(&layout, cache.path(), &wasm)?.schema,
            &wasm,
        );
        if let Some(ref plan) = plan {
            let graph = optimus_core::build_spatial_graph(&spans);
            let expected =
                serde_json::Value::Object(raw_record.fields.clone().into_iter().collect());
            anyhow::ensure!(
                plan.parity_matches(&graph, &expected),
                "Tier-1 plan parity mismatch on seed {file}"
            );
        }
        let tier1_label = if plan.is_some() { "plan" } else { "wasm" };
        // Include a disk-cache hit after discarding the previously loaded module.
        host.invalidate(&layout);
        let (reopened, _, _, hit) =
            optimus_runtime::extract_from_spans(&host, &spans, cache.path())?;
        anyhow::ensure!(
            hit && reopened.fields == cold.fields,
            "disk cache mismatch for {file}"
        );
        let mut warm = Vec::with_capacity(100);
        for _ in 0..100 {
            let start = Instant::now();
            let (record, _, _, hit) =
                optimus_runtime::extract_from_spans(&host, &spans, cache.path())?;
            warm.push(start.elapsed().as_secs_f64() * 1000.0);
            anyhow::ensure!(
                hit && record.fields == cold.fields,
                "warm cache mismatch for {file}"
            );
        }
        warm.sort_by(f64::total_cmp);
        println!(
            "{file:<20} {:>8} {:>7} {ingest_ms:>11.3} {cold_ms:>10.3} {:>10.3} {:>10.3} {:>10.3}",
            gt.values.len(),
            tier1_label,
            warm[49],
            warm[94],
            warm[98]
        );
        for (key, expected) in &gt.values {
            let actual = cold.fields.get(key);
            if actual != Some(expected) {
                failed += 1;
                eprintln!("{file}: {key}: expected {expected}, got {actual:?}");
            }
        }
        if let Some(holdout_name) = &gt.holdout_pdf {
            anyhow::ensure!(
                !gt.holdout_values.is_empty(),
                "holdout {holdout_name} has no labeled extraction values"
            );
            let holdout_path = fixtures_dir.join(holdout_name);
            let holdout_spans = optimus_core::extract_spans(&holdout_path)
                .with_context(|| format!("extract holdout spans from {:?}", holdout_path))?;
            let h_start = Instant::now();
            let (holdout_record, _, holdout_layout, holdout_hit) =
                optimus_runtime::extract_from_spans(&host, &holdout_spans, cache.path())
                    .with_context(|| format!("holdout extraction for {holdout_name}"))?;
            let holdout_ms = h_start.elapsed().as_secs_f64() * 1000.0;
            anyhow::ensure!(
                holdout_hit && holdout_layout == layout,
                "holdout {holdout_name} did not reuse cached layout {layout} (got {holdout_layout}, hit={holdout_hit})"
            );
            if let Some(ref plan) = plan {
                let holdout_graph = optimus_core::build_spatial_graph(&holdout_spans);
                let raw_holdout_out = host.execute_extraction(
                    &layout,
                    &wasm,
                    &optimus_agent::serialize_flat_graph(&holdout_graph),
                )?;
                let (raw_holdout, _) =
                    optimus_runtime::parse_extracted_with_confidence(&raw_holdout_out)?;
                anyhow::ensure!(
                    raw_holdout.fields == holdout_record.fields,
                    "holdout {holdout_name} diverged from raw WASM output"
                );
                let expected =
                    serde_json::Value::Object(raw_holdout.fields.clone().into_iter().collect());
                anyhow::ensure!(
                    plan.parity_matches(&holdout_graph, &expected),
                    "Tier-1 plan parity mismatch on holdout {holdout_name}"
                );
            }
            println!(
                "  └─ holdout {holdout_name:<15} {:>4} labels   cached=true  tier-1={tier1_label}  extract={holdout_ms:.3} ms",
                gt.holdout_values.len()
            );
            for (key, expected) in &gt.holdout_values {
                let actual = holdout_record.fields.get(key);
                if actual != Some(expected) {
                    failed += 1;
                    eprintln!("holdout {holdout_name}: {key}: expected {expected}, got {actual:?}");
                }
            }
        }
    }
    anyhow::ensure!(scored > 0, "no fixtures with labeled extraction values");
    anyhow::ensure!(failed == 0, "{failed} extraction values mismatched");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, x0: f32, y0: f32) -> optimus_core::TextSpan {
        optimus_core::TextSpan {
            text: text.into(),
            x0,
            y0,
            x1: x0 + 60.0,
            y1: y0 + 12.0,
            page: None,
            font_size: 10.0,
            is_bold: false,
            is_italic: false,
        }
    }

    #[test]
    fn gt_parses_from_json() {
        let gt: GroundTruth = serde_json::from_str(
            r#"{"fields":["invoice_number","date","total"],"kv":[["Invoice Number","INV"]]}"#,
        )
        .unwrap();
        assert_eq!(gt.fields.len(), 3);
        assert_eq!(gt.kv[0].0, "Invoice Number");
    }

    #[test]
    fn scoring_schema_includes_deterministic_transactions_array() {
        // Header row above three date-aligned transaction rows. `infer_schema`
        // alone would omit the `transactions` array; the evaluator must use the
        // same discovery path as production.
        let mut spans = vec![
            span("Date", 100.0, 720.0),
            span("Description", 200.0, 720.0),
            span("Amount", 300.0, 720.0),
        ];
        for (i, amount) in ["100.00", "200.00", "300.00"].iter().enumerate() {
            let y = 700.0 - i as f32 * 20.0;
            spans.push(span("01-Jun-2025", 100.0, y));
            spans.push(span("Payment", 200.0, y));
            spans.push(span(amount, 300.0, y));
        }

        let schema: serde_json::Value = serde_json::from_str(&schema_for_spans(&spans)).unwrap();
        assert_eq!(
            schema.get("transactions").and_then(|v| v.get("type")),
            Some(&serde_json::Value::String("array".into())),
            "schema should contain the deterministic transactions array: {}",
            schema
        );
    }

    #[test]
    fn ground_truth_path_preserves_dots_in_stem() {
        assert_eq!(
            ground_truth_path_for(Path::new("/tmp/v1.2.pdf")),
            Path::new("/tmp/v1.2.ground_truth.json")
        );
    }
}
